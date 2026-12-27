//! Use case: compact one session's working context.
//!
//! This is the archive-first pipeline in application terms: load the aggregate
//! → archive the full pre-compaction transcript through a port → prune and
//! summarize with pure domain rules → append a checkpoint → emit a domain
//! event. Every side effect is behind a trait from `ravyra-domain::ports`, so
//! the whole pipeline is testable with in-memory fakes and no filesystem or LLM.
//!
//! Journal and checkpoint writes are observability, not correctness: a failure
//! there emits a diagnostic instead of aborting a compaction that already
//! archived and rewrote the working context (the legacy pipeline's contract).

use std::format;
use std::string::{String, ToString};
use std::sync::Arc;
use std::vec::Vec;

use ravyra_domain::compaction::TokenMeter;
use ravyra_domain::compaction::{
    self, CompactionEvent, CompactionOutcome, CompactionPolicy, KEEP_RECENT_RESULTS,
    apply_compacted_messages, check_summary_contract, fallback_summary_text, last_summary_text,
    sticky_sections_from, summarizer_prompt, tombstone_stale_tool_results, truncate_to_tail,
};
use ravyra_domain::error::DomainError;
use ravyra_domain::message::{Message, Role};
use ravyra_domain::ports::{
    CancelToken, Clock, CompactionArchive, DomainEvent, MessageCodec, ModelGateway, ProgressSink,
    SessionRepository,
};
use ravyra_domain::session::{CompactionCheckpoint, SessionId};
use ravyra_domain::tokens::TokenProfile;

use crate::error::ApplicationError;

/// Dependencies of the compaction use case, all injected through domain ports.
pub struct CompactContext {
    sessions: Arc<dyn SessionRepository>,
    archive: Arc<dyn CompactionArchive>,
    gateway: Arc<dyn ModelGateway>,
    codec: Arc<dyn MessageCodec>,
    clock: Arc<dyn Clock>,
    sink: Arc<dyn ProgressSink>,
    policy: CompactionPolicy,
    profile: TokenProfile,
}

/// The compacted working context and the event describing what happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionResult {
    /// New in-memory message list; the raw JSONL transcript stays untouched
    /// except for the appended checkpoint record.
    pub messages: Vec<Message>,
    pub outcome: CompactionOutcome,
    pub event: CompactionEvent,
}

impl CompactContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        sessions: Arc<dyn SessionRepository>,
        archive: Arc<dyn CompactionArchive>,
        gateway: Arc<dyn ModelGateway>,
        codec: Arc<dyn MessageCodec>,
        clock: Arc<dyn Clock>,
        sink: Arc<dyn ProgressSink>,
        policy: CompactionPolicy,
        profile: TokenProfile,
    ) -> Self {
        Self {
            sessions,
            archive,
            gateway,
            codec,
            clock,
            sink,
            policy,
            profile,
        }
    }

    pub fn policy(&self) -> &CompactionPolicy {
        &self.policy
    }

    /// Compact `id` once, returning the replacement working context.
    ///
    /// `system` is the system prompt the compacted context must lead with. The
    /// transcript deliberately carries none: the prompt is derived from live
    /// config (persona, tool schemas, skills, memory) and re-seeded on restore,
    /// so persisting it would freeze a stale snapshot. A caller that omits it
    /// gets whatever system message the transcript happens to hold — nothing on
    /// a session that has never been compacted — and the compacted context
    /// would then have no system prompt at all. The agent would wake up without
    /// its identity, its tools or its memory.
    pub async fn execute(
        &self,
        id: SessionId,
        system: Option<Message>,
        cancel: CancelToken,
    ) -> Result<CompactionResult, ApplicationError> {
        if cancel.is_cancelled() {
            return Err(ApplicationError::Cancelled);
        }
        let session = match self.sessions.load(&id).await {
            Ok(session) => session,
            Err(DomainError::SessionNotFound { .. }) => {
                return Err(ApplicationError::SessionNotFound(id));
            }
            Err(error) => return Err(error.into()),
        };
        let mut messages = session.messages;
        // The authoritative head: the caller's prompt when it has one, else any
        // system message the transcript already carries (a checkpoint written by
        // an earlier compaction does).
        let head: Vec<Message> = match system {
            Some(prompt) => vec![prompt],
            None => messages
                .iter()
                .filter(|message| message.role == Role::System)
                .cloned()
                .collect(),
        };
        if messages.len() <= 2 {
            let mut untouched = head.clone();
            untouched.extend(
                messages
                    .iter()
                    .filter(|message| message.role != Role::System)
                    .cloned(),
            );
            return Ok(CompactionResult {
                messages: untouched,
                outcome: CompactionOutcome {
                    tokens_freed: 0,
                    note: "nothing to compact".to_string(),
                },
                event: CompactionEvent {
                    archive_name: String::new(),
                    tokens_freed: 0,
                    llm_summary: false,
                    note: "nothing to compact".to_string(),
                },
            });
        }

        // 1. Archive first: the complete pre-compaction state, before any
        //    mutation, so a tombstone can honestly point at the raw transcript.
        let raw = self.codec.encode(&messages)?;
        let archive_name = self.archive.archive(&id, &raw).await?;
        if cancel.is_cancelled() {
            return Err(ApplicationError::Cancelled);
        }

        // 2. L1: deterministic tombstoning of stale tool results.
        let tombstoned = tombstone_stale_tool_results(&mut messages, KEEP_RECENT_RESULTS);
        let tombstone_note = format!("{tombstoned} tokens tombstoned");

        // 3. Split: verbatim tail and the history to summarize. The head is
        //    already resolved, and is never summarized or pruned.
        let body: Vec<Message> = messages
            .iter()
            .filter(|message| message.role != Role::System)
            .cloned()
            .collect();
        let tail = truncate_to_tail(&body, self.policy.tail_budget);
        let history = &body[..body.len().saturating_sub(tail.len())];

        // 4. L2: contract-verified summary, one retry with double budget, then
        //    a mechanical fallback. When there is no new history, carry the
        //    previous summary forward verbatim instead of paying for a call.
        let previous_text = last_summary_text(&messages);
        let previous = sticky_sections_from(&previous_text);
        let mut summary_text = None;
        let mut llm_summary = false;
        let note;
        if history.is_empty() {
            if previous_text.is_empty() {
                note = format!("no new history to summarise; verbatim tail only, {tombstone_note}");
            } else {
                summary_text = Some(
                    previous_text
                        .strip_prefix(ravyra_domain::message::SUMMARY_PREFIX)
                        .unwrap_or(&previous_text)
                        .to_string(),
                );
                note = format!("carried previous summary (no new history), {tombstone_note}");
            }
        } else {
            match self
                .attempt_summary(
                    history,
                    previous.as_deref(),
                    self.policy.summary_budget,
                    &cancel,
                )
                .await
            {
                Ok(text) => {
                    summary_text = Some(text);
                    llm_summary = true;
                    note = format!("llm summary, {tombstone_note}");
                }
                Err(first) => {
                    if cancel.is_cancelled() {
                        return Err(ApplicationError::Cancelled);
                    }
                    match self
                        .attempt_summary(
                            history,
                            previous.as_deref(),
                            self.policy.summary_budget * 2,
                            &cancel,
                        )
                        .await
                    {
                        Ok(text) => {
                            summary_text = Some(text);
                            llm_summary = true;
                            note = format!("llm summary (retry), {tombstone_note}");
                        }
                        Err(second) => {
                            note = format!(
                                "fallback after summary failure ({first}; retry: {second}), {tombstone_note}"
                            );
                        }
                    }
                }
            }
        }
        let summary_text = summary_text.or_else(|| {
            (!history.is_empty()).then(|| fallback_summary_text(history, previous.as_deref()))
        });

        // 5. Apply and measure: the gate compares against T_hi with the fixed
        //    cost broken out, so a structural overload says what is eating the
        //    window instead of looping on compaction.
        let meter = TokenMeter::new(self.profile);
        let before = meter.messages(&messages);
        let compacted = apply_compacted_messages(head, summary_text, tail);
        let after = meter.messages(&compacted);
        let fixed_tokens = compacted
            .iter()
            .filter(|message| message.role == Role::System || message.is_summary())
            .map(|message| compaction::message_tokens(message, self.profile))
            .sum();
        let tokens_freed = before.saturating_sub(after);
        let note = self
            .policy
            .overload_note(after, fixed_tokens)
            .map(|diagnostic| format!("{note} — {diagnostic}"))
            .unwrap_or(note);

        let event = CompactionEvent {
            archive_name: archive_name.clone(),
            tokens_freed,
            llm_summary,
            note: note.clone(),
        };

        // 6. Persist the checkpoint and journal. Both are best-effort: the
        //    archive is durable and the working context is already replaced.
        if let Err(error) = self
            .sessions
            .append_checkpoint(
                &id,
                &CompactionCheckpoint {
                    archive_name: archive_name.clone(),
                    tokens_freed,
                    messages: compacted.clone(),
                },
            )
            .await
        {
            self.sink.emit(DomainEvent::Diagnostic(format!(
                "compaction checkpoint write failed: {error}"
            )));
        }
        if let Err(error) = self.archive.journal(&event).await {
            self.sink.emit(DomainEvent::Diagnostic(format!(
                "compaction journal write failed: {error}"
            )));
        }
        self.sink
            .emit(DomainEvent::CompactionFinished(event.clone()));

        Ok(CompactionResult {
            messages: compacted,
            outcome: CompactionOutcome { tokens_freed, note },
            event,
        })
    }

    /// One contract-checked summarizer call. Errors are returned as strings so
    /// the caller can report both the first attempt and the retry in the note.
    async fn attempt_summary(
        &self,
        history: &[Message],
        sticky: Option<&str>,
        budget: usize,
        cancel: &CancelToken,
    ) -> Result<String, String> {
        if cancel.is_cancelled() {
            return Err("cancelled".to_string());
        }
        let prompt = summarizer_prompt(history, sticky, budget);
        let request = self
            .codec
            .encode(&[Message::text(Role::User, prompt)])
            .map_err(|error| format!("serializing summary prompt: {error}"))?;
        let reply = self
            .gateway
            .chat(&request, cancel.clone())
            .await
            .map_err(|error| error.to_string())?;
        check_summary_contract(&reply.text).map_err(|error| {
            format!(
                "{error}; summarizer output began: {}",
                truncate(&reply.text, 120)
            )
        })?;
        Ok(reply.text)
    }

    /// Wall-clock timestamp of this compaction, for diagnostics.
    pub fn now_unix_secs(&self) -> u64 {
        self.clock.now_unix_secs()
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravyra_domain::ports::{BoxFuture, CanonicalMessage, ModelReply};
    use std::collections::BTreeMap;
    use std::string::ToString;
    use std::sync::Arc;

    struct MemorySessions {
        sessions: std::sync::Mutex<BTreeMap<String, Vec<Message>>>,
        checkpoints: std::sync::Mutex<Vec<(String, CompactionCheckpoint)>>,
    }

    impl MemorySessions {
        fn new(id: &str, messages: Vec<Message>) -> Self {
            let mut sessions = BTreeMap::new();
            sessions.insert(id.to_string(), messages);
            Self {
                sessions: std::sync::Mutex::new(sessions),
                checkpoints: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl SessionRepository for MemorySessions {
        fn load<'a>(
            &'a self,
            id: &'a SessionId,
        ) -> BoxFuture<'a, Result<ravyra_domain::session::Session, DomainError>> {
            Box::pin(async move {
                let sessions = self.sessions.lock().unwrap();
                let messages = sessions
                    .get(id.as_str())
                    .ok_or_else(|| DomainError::SessionNotFound {
                        id: id.as_str().to_string(),
                    })?
                    .clone();
                Ok(ravyra_domain::session::Session {
                    id: id.clone(),
                    working_dir: "/work".to_string(),
                    messages,
                })
            })
        }
        fn list<'a>(
            &'a self,
            _working_dir: &'a str,
        ) -> BoxFuture<'a, Result<Vec<ravyra_domain::session::SessionSummary>, DomainError>>
        {
            Box::pin(async move { Ok(Vec::new()) })
        }
        fn append<'a>(
            &'a self,
            id: &'a SessionId,
            messages: &'a [CanonicalMessage],
        ) -> BoxFuture<'a, Result<(), DomainError>> {
            Box::pin(async move {
                let codec = JsonCodec;
                let mut decoded = codec.decode(messages)?;
                self.sessions
                    .lock()
                    .unwrap()
                    .entry(id.as_str().to_string())
                    .or_default()
                    .append(&mut decoded);
                Ok(())
            })
        }
        fn append_checkpoint<'a>(
            &'a self,
            id: &'a SessionId,
            checkpoint: &'a CompactionCheckpoint,
        ) -> BoxFuture<'a, Result<(), DomainError>> {
            Box::pin(async move {
                self.checkpoints
                    .lock()
                    .unwrap()
                    .push((id.as_str().to_string(), checkpoint.clone()));
                Ok(())
            })
        }
    }

    struct MemoryArchive {
        archives: std::sync::Mutex<Vec<Vec<CanonicalMessage>>>,
        journal: std::sync::Mutex<Vec<CompactionEvent>>,
    }

    impl CompactionArchive for MemoryArchive {
        fn archive<'a>(
            &'a self,
            _id: &'a SessionId,
            messages: &'a [CanonicalMessage],
        ) -> BoxFuture<'a, Result<String, DomainError>> {
            Box::pin(async move {
                self.archives.lock().unwrap().push(messages.to_vec());
                Ok("compaction-test.jsonl".to_string())
            })
        }
        fn journal<'a>(
            &'a self,
            event: &'a CompactionEvent,
        ) -> BoxFuture<'a, Result<(), DomainError>> {
            Box::pin(async move {
                self.journal.lock().unwrap().push(event.clone());
                Ok(())
            })
        }
    }

    struct JsonCodec;

    impl MessageCodec for JsonCodec {
        fn encode(&self, messages: &[Message]) -> Result<Vec<CanonicalMessage>, DomainError> {
            messages
                .iter()
                .map(|message| {
                    let payload = match &message.content {
                        ravyra_domain::message::Content::Text(text) => {
                            serde_json::Value::String(text.clone())
                        }
                        ravyra_domain::message::Content::Parts(_) => {
                            serde_json::Value::String(message.text_content())
                        }
                    };
                    Ok(CanonicalMessage(
                        serde_json::json!({"role": message.role.as_str(), "content": payload})
                            .to_string(),
                    ))
                })
                .collect()
        }
        fn decode(&self, messages: &[CanonicalMessage]) -> Result<Vec<Message>, DomainError> {
            messages
                .iter()
                .map(|canonical| {
                    let value: serde_json::Value = serde_json::from_str(canonical.as_str())
                        .map_err(|error| DomainError::port("codec", error.to_string()))?;
                    let role = value["role"]
                        .as_str()
                        .and_then(Role::from_name)
                        .ok_or_else(|| DomainError::port("codec", "missing role"))?;
                    let text = value["content"].as_str().unwrap_or_default().to_string();
                    Ok(Message::text(role, text))
                })
                .collect()
        }
    }

    struct FixedGateway {
        reply: String,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl ModelGateway for FixedGateway {
        fn chat<'a>(
            &'a self,
            _messages: &'a [CanonicalMessage],
            _cancel: CancelToken,
        ) -> BoxFuture<'a, Result<ModelReply, DomainError>> {
            Box::pin(async move {
                self.calls
                    .fetch_add(1, core::sync::atomic::Ordering::SeqCst);
                Ok(ModelReply {
                    text: self.reply.clone(),
                    ..Default::default()
                })
            })
        }
        fn context_window<'a>(&'a self) -> BoxFuture<'a, Result<Option<usize>, DomainError>> {
            Box::pin(async move { Ok(None) })
        }
    }

    /// An endpoint that is entirely down, so the mechanical fallback is the
    /// only thing left standing between compaction and amnesia.
    struct DownGateway;

    impl ModelGateway for DownGateway {
        fn chat<'a>(
            &'a self,
            _messages: &'a [CanonicalMessage],
            _cancel: CancelToken,
        ) -> BoxFuture<'a, Result<ModelReply, DomainError>> {
            Box::pin(async move { Err(DomainError::port("gateway", "endpoint down")) })
        }
        fn context_window<'a>(&'a self) -> BoxFuture<'a, Result<Option<usize>, DomainError>> {
            Box::pin(async move { Ok(None) })
        }
    }

    struct FixedClock;

    impl Clock for FixedClock {
        fn now_unix_secs(&self) -> u64 {
            1_700_000_000
        }
    }

    /// The live system prompt, handed to the use case by the caller — the one
    /// thing the transcript can never supply.
    fn system_prompt() -> Message {
        Message::text(Role::System, "system prompt")
    }

    fn valid_summary() -> String {
        "1. OBJECTIVE: fix the build\n2. ENVIRONMENT: rust\n3. STATE: edited main\n4. DECISIONS: tombstones\n5. ERRORS & LESSONS: fmt failed\n6. USER FACTS: terse\n7. VOICE: \"Do not guess.\"\n8. SELF NOTES: I like care\n9. NEXT STEP: test\n10. OPEN QUESTIONS: none".to_string()
    }

    fn fixture(
        gateway: Arc<dyn ModelGateway>,
    ) -> (
        Arc<MemorySessions>,
        Arc<MemoryArchive>,
        Arc<crate::testutil::CollectingSink>,
        CompactContext,
    ) {
        let big = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(40);
        // Production shape: the transcript carries NO system message, because
        // the prompt is derived from live config and never persisted. Seeding
        // one here would test a session that cannot exist.
        let messages = vec![
            Message::text(Role::User, "Fix the build"),
            Message::text(Role::Assistant, "Reading the error first."),
            Message::text(
                Role::User,
                format!("TOOL_RESULT: {{\"ok\": true, \"output\": \"{big}\"}}"),
            ),
            Message::text(Role::Assistant, "Now I'll fix it:"),
            Message::text(
                Role::User,
                "TOOL_RESULT: {\"ok\": true, \"output\": \"done\"}",
            ),
            Message::text(Role::Assistant, "All done."),
        ];
        let sessions = Arc::new(MemorySessions::new("session-1", messages));
        let archive = Arc::new(MemoryArchive {
            archives: std::sync::Mutex::new(Vec::new()),
            journal: std::sync::Mutex::new(Vec::new()),
        });
        let sink = Arc::new(crate::testutil::CollectingSink::default());
        let use_case = CompactContext::new(
            sessions.clone(),
            archive.clone(),
            gateway,
            Arc::new(JsonCodec),
            Arc::new(FixedClock),
            sink.clone(),
            CompactionPolicy {
                tail_budget: 100,
                ..CompactionPolicy::for_window(32_768).unwrap()
            },
            TokenProfile::Generic,
        );
        (sessions, archive, sink, use_case)
    }

    #[tokio::test]
    async fn archives_before_mutation_and_appends_a_checkpoint_and_event() {
        let gateway = Arc::new(FixedGateway {
            reply: valid_summary(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let (sessions, archive, sink, use_case) = fixture(gateway.clone());

        let result = use_case
            .execute(
                SessionId::new("session-1").unwrap(),
                Some(system_prompt()),
                CancelToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(archive.archives.lock().unwrap().len(), 1);
        assert_eq!(archive.archives.lock().unwrap()[0].len(), 6);
        assert_eq!(archive.journal.lock().unwrap().len(), 1);
        assert_eq!(sessions.checkpoints.lock().unwrap().len(), 1);
        assert_eq!(result.event.archive_name, "compaction-test.jsonl");
        assert!(result.event.llm_summary);
        assert!(result.messages[0].role == Role::System);
        assert!(result.messages[1].is_summary());
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event, DomainEvent::CompactionFinished(_)))
        );
        assert_eq!(gateway.calls.load(core::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bad_summary_retries_once_then_falls_back_with_the_contract_intact() {
        let gateway = Arc::new(FixedGateway {
            reply: "1. OBJECTIVE: only one section".to_string(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let (_sessions, _archive, _sink, use_case) = fixture(gateway.clone());

        let result = use_case
            .execute(
                SessionId::new("session-1").unwrap(),
                Some(system_prompt()),
                CancelToken::new(),
            )
            .await
            .unwrap();

        assert!(!result.event.llm_summary);
        assert!(result.event.note.contains("fallback"));
        assert_eq!(gateway.calls.load(core::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            result.messages[1]
                .text_content()
                .contains("10. OPEN QUESTIONS:")
        );
    }

    #[tokio::test]
    async fn missing_session_is_an_application_error() {
        let gateway = Arc::new(FixedGateway {
            reply: valid_summary(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let (_sessions, _archive, _sink, use_case) = fixture(gateway);
        let error = use_case
            .execute(
                SessionId::new("session-404").unwrap(),
                Some(system_prompt()),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ApplicationError::SessionNotFound(_)));
    }

    #[tokio::test]
    async fn cancellation_stops_before_archiving() {
        let gateway = Arc::new(FixedGateway {
            reply: valid_summary(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let (_sessions, archive, _sink, use_case) = fixture(gateway);
        let cancel = CancelToken::new();
        cancel.cancel();
        let error = use_case
            .execute(
                SessionId::new("session-1").unwrap(),
                Some(system_prompt()),
                cancel,
            )
            .await
            .unwrap_err();
        assert!(error.is_cancelled());
        assert!(archive.archives.lock().unwrap().is_empty());
    }

    /// The transcript never carries a system message, so the prompt can only
    /// survive if the caller hands it over. Without that, the first compaction
    /// would silently delete the agent's identity, its tools and its memory.
    #[tokio::test]
    async fn the_system_prompt_survives_a_transcript_that_never_carried_one() {
        let gateway = Arc::new(FixedGateway {
            reply: valid_summary(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let (_sessions, _archive, _sink, use_case) = fixture(gateway);

        let result = use_case
            .execute(
                SessionId::new("session-1").unwrap(),
                Some(system_prompt()),
                CancelToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(result.messages[0].role, Role::System);
        assert_eq!(result.messages[0].text_content(), "system prompt");
        assert_eq!(
            result
                .messages
                .iter()
                .filter(|message| message.role == Role::System)
                .count(),
            1,
            "exactly one system prompt, never a duplicate"
        );
    }

    /// The guarantee: however the summarizer behaves, a compaction that pruned
    /// history must leave a contract-valid summary behind. A missing summary is
    /// worse than a crude one, because the agent then has no account at all of
    /// what it was doing or who it was being.
    #[tokio::test]
    async fn a_pruned_history_always_leaves_a_contract_valid_summary() {
        let gateways: Vec<Arc<dyn ModelGateway>> = vec![
            Arc::new(FixedGateway {
                reply: valid_summary(),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
            Arc::new(FixedGateway {
                reply: "1. OBJECTIVE: only one section".to_string(),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
            Arc::new(DownGateway),
        ];

        for gateway in gateways {
            let (_sessions, _archive, _sink, use_case) = fixture(gateway);
            let result = use_case
                .execute(
                    SessionId::new("session-1").unwrap(),
                    Some(system_prompt()),
                    CancelToken::new(),
                )
                .await
                .unwrap();

            let summary = result
                .messages
                .iter()
                .find(|message| message.is_summary())
                .expect("a compaction that pruned history must leave a summary");
            let text = summary.text_content();
            let body = text
                .strip_prefix(ravyra_domain::message::SUMMARY_PREFIX)
                .unwrap_or(&text);
            check_summary_contract(body)
                .expect("the summary must satisfy the contract, however it was produced");
            assert_eq!(result.messages[0].role, Role::System);
        }
    }
}
