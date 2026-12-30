//! Use case: run one agent turn (model → tool → model … → answer).
//!
//! There is no round *budget* to spend. Termination comes from the model
//! producing a completed visible reply, cooperative cancellation through
//! [`CancelToken`], or the ceilings in `ravyra-domain::turn`: [`LoopGuard`],
//! the unparsable-tool counters, and `MAX_TOOL_ROUNDS` — the futility ceiling
//! the guard cannot be, since it compares calls for identity and never sees a
//! turn making slightly different versions of the same useless work.
//! Context compaction is checked at the start of the turn via the gate and,
//! when it fires, delegates to [`CompactContext`] through its public interface.

use std::format;
use std::string::String;
use std::sync::Arc;
use std::vec::Vec;

use ravyra_domain::compaction::TokenMeter;
use ravyra_domain::compaction::{CompactionOutcome, CompactionPolicy};
use ravyra_domain::error::DomainError;
use ravyra_domain::message::{Content, ContentPart, ImageRef, Message, Role, TOOL_RESULT_PREFIX};
use ravyra_domain::ports::{
    CancelToken, DomainEvent, MessageCodec, ModelGateway, ProgressSink, SessionRepository,
    ToolExecutor,
};
use ravyra_domain::session::{CompactionGate, GateVerdict, SessionId};
use ravyra_domain::tokens::TokenProfile;
use ravyra_domain::turn::{
    LoopGuard, LoopVerdict, MAX_EMPTY_VISIBLE_REPLIES, MAX_MID_TASK_NUDGES, MAX_TOOL_ROUNDS,
    MAX_UNPARSABLE_TOOL_BLOCKS, MAX_UNPARSABLE_TOOL_CALLS, TurnState, WRAP_UP_ROUNDS, fingerprint,
    looks_incomplete_reply,
};

use crate::compact_context::CompactContext;
use crate::error::ApplicationError;

/// The compaction half of a turn: the policy and the use case that applies it.
///
/// `CompactionPolicy::for_window` returns `None` below `MIN_WINDOW`, where the
/// hysteresis band cannot keep T_lo < T_hi. The turn then runs uncompacted
/// rather than inventing a policy for a window the endpoint does not have: a
/// policy derived from a larger window sets its trigger *above* the real limit,
/// so it never fires and the overflow arrives anyway — with compaction
/// apparently enabled.
///
/// These were two `Option` fields that had to be `None` or `Some` together, and
/// nothing in the type said so. One field with two states makes the agreement
/// structural: there is no way to hold a policy with no runner, or a runner with
/// no policy, so a careless call site cannot break the invariant.
pub enum Compaction {
    /// The window is too small for a policy to exist, so there is nothing to run.
    Off,
    /// A policy and the use case that applies it.
    On {
        policy: CompactionPolicy,
        runner: Arc<CompactContext>,
    },
}

impl Compaction {
    /// A policy paired with the use case that applies it.
    pub fn on(policy: CompactionPolicy, runner: Arc<CompactContext>) -> Self {
        Self::On { policy, runner }
    }

    /// No compaction: the resolved window is too small to carry a policy.
    pub fn off() -> Self {
        Self::Off
    }

    /// The policy, or `None` when the window is too small to have one.
    pub fn policy(&self) -> Option<CompactionPolicy> {
        match self {
            Self::On { policy, .. } => Some(*policy),
            Self::Off => None,
        }
    }

    /// The use case that applies the policy.
    pub fn runner(&self) -> Option<&Arc<CompactContext>> {
        match self {
            Self::On { runner, .. } => Some(runner),
            Self::Off => None,
        }
    }
}

/// Everything a turn needs that it cannot discover for itself.
///
/// These were positional parameters, and the call site carried
/// fix both problems: nothing can be transposed silently between two
/// `Arc<dyn …>` parameters of different ports, and the next dependency is a
/// field rather than a new position every caller has to learn.
pub struct RunTurnDeps {
    pub sessions: Arc<dyn SessionRepository>,
    pub codec: Arc<dyn MessageCodec>,
    pub gateway: Arc<dyn ModelGateway>,
    pub tools: Arc<dyn ToolExecutor>,
    pub compaction: Compaction,
    pub sink: Arc<dyn ProgressSink>,
    pub profile: TokenProfile,
    /// Whether the current model can see images. Resolved once by the
    /// composition root from the vision mode and the capability probe: the use
    /// case must choose between a multimodal message and a stated omission, and
    /// it cannot ask the model.
    pub image_capable: bool,
    /// The session's system prompt, or `None` when the caller has none.
    ///
    /// The transcript never carries it: the prompt is derived from live config
    /// (persona, tool schemas, skills, memory, journal) and re-seeded per
    /// session, so persisting it would freeze a stale snapshot. That makes the
    /// caller the only source — without it the model would work with no
    /// identity, no tool schemas and no memory, and compaction would have
    /// nothing to preserve.
    pub system: Option<Message>,
}

/// Dependencies of one turn, injected through domain ports.
pub struct RunTurn {
    sessions: Arc<dyn SessionRepository>,
    codec: Arc<dyn MessageCodec>,
    gateway: Arc<dyn ModelGateway>,
    tools: Arc<dyn ToolExecutor>,
    compaction: Compaction,
    sink: Arc<dyn ProgressSink>,
    profile: TokenProfile,
    /// Whether the current model can see images. Resolved once by the
    /// composition root from the vision mode and the capability probe: the use
    /// case must choose between a multimodal message and a stated omission, and
    /// it cannot ask the model.
    image_capable: bool,
    /// The session's system prompt, or `None` when the caller has none.
    ///
    /// The transcript never carries it: the prompt is derived from live config
    /// (persona, tool schemas, skills, memory, journal) and re-seeded per
    /// session, so persisting it would freeze a stale snapshot. That makes the
    /// caller the only source — without it the model would work with no
    /// identity, no tool schemas and no memory, and compaction would have
    /// nothing to preserve.
    system: Option<Message>,
    meter: std::sync::Mutex<TokenMeter>,
    state: std::sync::Mutex<SessionState>,
}

/// Per-session mutable state that has to outlive a single `execute` call.
///
/// The compaction gate belongs to a *session*, not a turn: one whose compaction
/// freed nothing must stop trying for the rest of its life, even though every
/// turn is a fresh `execute`. Keyed by session id so switching or restoring a
/// session reopens the gate.
#[derive(Default)]
struct SessionState {
    id: Option<SessionId>,
    gate: CompactionGate,
}

impl SessionState {
    /// The gate for `id`, reopened when the session changes.
    fn gate_for(&mut self, id: &SessionId) -> &mut CompactionGate {
        if self.id.as_ref() != Some(id) {
            self.id = Some(id.clone());
            self.gate = CompactionGate::default();
        }
        &mut self.gate
    }
}

/// The outcome of one completed (or stopped) turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnResult {
    pub text: String,
    pub state: TurnState,
    pub tool_rounds: usize,
    pub compaction: Option<CompactionOutcome>,
}

impl RunTurn {
    pub fn new(deps: RunTurnDeps) -> Self {
        let RunTurnDeps {
            sessions,
            codec,
            gateway,
            tools,
            compaction,
            sink,
            profile,
            image_capable,
            system,
        } = deps;
        Self {
            sessions,
            codec,
            gateway,
            tools,
            compaction,
            sink,
            profile,
            image_capable,
            system,
            meter: std::sync::Mutex::new(TokenMeter::new(profile)),
            state: std::sync::Mutex::new(SessionState::default()),
        }
    }

    /// Lock the per-session state, poisoning-tolerant like the meter.
    fn lock_state(&self) -> std::sync::MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reset live token calibration (e.g. on a model or profile change).
    pub fn reset_calibration(&self) {
        self.meter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset_calibration();
    }

    /// Append `user_message`, run the turn and return the final visible answer.
    pub async fn execute(
        &self,
        id: SessionId,
        user_message: Message,
        cancel: CancelToken,
    ) -> Result<TurnResult, ApplicationError> {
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
        // Seed the system prompt the transcript cannot carry. A checkpoint
        // written by an earlier compaction does hold one, so an existing
        // system message wins rather than being duplicated.
        if let Some(prompt) = &self.system
            && !messages.iter().any(|message| message.role == Role::System)
        {
            messages.insert(0, prompt.clone());
        }

        // Compaction gate: fires before the request that would overflow the
        // window, not after the server rejects it. A session whose compaction
        // freed nothing stops trying — the trigger would only fire again.
        //
        // No policy means no compaction at all: the window is too small for one
        // to exist, and substituting a larger window would place the trigger
        // beyond the real limit.
        let mut compaction_outcome = None;
        // Cloned out of `self` so the borrow of the use case does not outlive
        // the mutable borrows of the gate and the meter below it.
        let compaction = self.compaction.runner().cloned();
        let policy = self.compaction.policy();
        if let (Some(policy), Some(compactor)) = (policy, compaction.as_ref())
            && !self.lock_state().gate_for(&id).exhausted()
        {
            let used = self
                .meter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .messages(&messages);
            if policy.should_compact(used) {
                let result = compactor
                    .execute(id.clone(), self.system.clone(), cancel.clone())
                    .await?;
                let after = TokenMeter::new(self.profile).messages(&result.messages);
                let tokens_freed = result.outcome.tokens_freed;
                let note = result.outcome.note;
                messages = result.messages;
                let verdict = self
                    .lock_state()
                    .gate_for(&id)
                    .settle(&policy, after, note.clone());
                compaction_outcome = Some(match verdict {
                    GateVerdict::Open => CompactionOutcome { tokens_freed, note },
                    GateVerdict::PermanentlyClosed(note) => {
                        CompactionOutcome { tokens_freed, note }
                    }
                });
                if let Some(outcome) = compaction_outcome.as_ref() {
                    self.sink
                        .emit(DomainEvent::Diagnostic(outcome.note.clone()));
                }
            }
        }

        self.append(&id, &mut messages, user_message).await?;

        let mut guard = LoopGuard::default();
        let mut tool_rounds = 0usize;
        let mut nudges = 0usize;
        let mut unparsable = 0usize;
        let mut unparsable_calls = 0usize;
        let mut empty_replies = 0usize;

        loop {
            if cancel.is_cancelled() {
                self.sink
                    .emit(DomainEvent::TurnFinished(TurnState::Cancelled));
                return Err(ApplicationError::Cancelled);
            }
            // Futility ceiling. `LoopGuard` compares calls for *identity*, so a
            // turn making slightly different versions of the same useless work
            // trips neither of its triggers; counting rounds is the only
            // detector that sees that shape. Checked before the gateway is
            // called, so hitting the ceiling costs no request.
            if tool_rounds >= MAX_TOOL_ROUNDS {
                let message = format!(
                    "turn stopped: {tool_rounds} tool rounds reached the per-turn ceiling ({MAX_TOOL_ROUNDS})"
                );
                self.sink.emit(DomainEvent::Diagnostic(message.clone()));
                self.sink.emit(DomainEvent::TurnFinished(TurnState::Error));
                return Err(ApplicationError::TurnStopped(message));
            }
            // Warn once while rounds are still left, so a model that can wrap up
            // produces an answer instead of hitting the ceiling silently.
            if tool_rounds + WRAP_UP_ROUNDS == MAX_TOOL_ROUNDS {
                self.append(
                    &id,
                    &mut messages,
                    Message::text(
                        Role::User,
                        format!("SYSTEM_NOTE: This turn has used {tool_rounds} of {MAX_TOOL_ROUNDS} tool rounds. Wrap up now: at most a couple more calls, then answer with what you have and what is still open."),
                    ),
                )
                .await?;
            }
            let wire = self.codec.encode(&messages)?;
            let estimate = TokenMeter::new(self.profile).messages(&messages);
            let reply = self.gateway.chat(&wire, cancel.clone()).await?;
            if let Some(reported) = reply.prompt_tokens {
                self.meter
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .observe(estimate, reported);
            }
            if cancel.is_cancelled() {
                self.sink
                    .emit(DomainEvent::TurnFinished(TurnState::Cancelled));
                return Err(ApplicationError::Cancelled);
            }
            if let Some(thinking) = reply.thinking {
                self.sink.emit(DomainEvent::Thinking(thinking));
            }
            if !reply.text.is_empty() {
                self.sink.emit(DomainEvent::Delta(reply.text.clone()));
            }
            unparsable += reply.unparsable_tool_blocks;
            if unparsable >= MAX_UNPARSABLE_TOOL_BLOCKS {
                let message = format!(
                    "turn stopped: {unparsable} unparsable tool blocks reached the per-turn ceiling ({MAX_UNPARSABLE_TOOL_BLOCKS})"
                );
                self.sink.emit(DomainEvent::Diagnostic(message.clone()));
                self.sink.emit(DomainEvent::TurnFinished(TurnState::Error));
                return Err(ApplicationError::TurnStopped(message));
            }

            if let Some(call) = reply.tool_call {
                // A real call is progress: both retry budgets start over.
                unparsable_calls = 0;
                empty_replies = 0;
                self.sink.emit(DomainEvent::ToolStarted(call.clone()));
                // Persist the assistant turn *with* its tool block before the
                // result, so the next request pairs that result with its call.
                // Persisting only the visible text would leave an orphan
                // `TOOL_RESULT` the model cannot interpret.
                self.append(
                    &id,
                    &mut messages,
                    Message::text(Role::Assistant, reply.stored_turn.clone()),
                )
                .await?;
                let mut result = self.tools.execute(&call, cancel.clone()).await?;
                let verdict = guard.check(
                    call.as_str(),
                    fingerprint(result.json.as_bytes()),
                    &call_label(&call),
                    self.tools.is_repetition_exempt(&call),
                );
                self.append(
                    &id,
                    &mut messages,
                    tool_result_message(
                        result.json.clone(),
                        result.image.take(),
                        self.image_capable,
                    ),
                )
                .await?;
                self.sink.emit(DomainEvent::ToolFinished(call, result));
                tool_rounds += 1;

                match verdict {
                    LoopVerdict::Ok => {}
                    LoopVerdict::Warn(note) => {
                        self.append(&id, &mut messages, Message::text(Role::User, note.clone()))
                            .await?;
                        self.sink.emit(DomainEvent::Diagnostic(note));
                    }
                    LoopVerdict::Stop(reason) => {
                        self.sink.emit(DomainEvent::Diagnostic(reason.clone()));
                        self.sink.emit(DomainEvent::TurnFinished(TurnState::Error));
                        return Err(ApplicationError::TurnStopped(reason));
                    }
                }
                continue;
            }

            // An unparsable tool block is a formatting mistake, not a failed
            // turn: the work already earned survives it. Persist the assistant
            // turn and ask for a resend, escalating once the retry budget is
            // spent — past that, asking again is a loop, not a correction.
            if reply.unparsable_tool_blocks > 0 {
                unparsable_calls += 1;
                self.append(
                    &id,
                    &mut messages,
                    Message::text(Role::Assistant, reply.stored_turn.clone()),
                )
                .await?;
                let note = if unparsable_calls > MAX_UNPARSABLE_TOOL_CALLS {
                    format!(
                        "SYSTEM_NOTE: Your tool block has failed to parse {unparsable_calls} times \
                         now. Do not resend the same block. Write it differently, or answer the \
                         user directly."
                    )
                } else {
                    "SYSTEM_NOTE: Your previous tool call did not run. Resend it as a single \
                     valid tool block, or answer the user directly."
                        .to_string()
                };
                self.append(&id, &mut messages, Message::text(Role::User, note))
                    .await?;
                continue;
            }

            // Neither a tool call nor any visible text. Ending here would report
            // `Done` for an answer nobody got, so ask once more first.
            if reply.text.trim().is_empty() {
                empty_replies += 1;
                if empty_replies > MAX_EMPTY_VISIBLE_REPLIES {
                    let message = "turn stopped: the model produced no visible answer after \
                                   multiple retries"
                        .to_string();
                    self.sink.emit(DomainEvent::Diagnostic(message.clone()));
                    self.sink.emit(DomainEvent::TurnFinished(TurnState::Error));
                    return Err(ApplicationError::TurnStopped(message));
                }
                self.append(
                    &id,
                    &mut messages,
                    Message::text(Role::Assistant, String::new()),
                )
                .await?;
                self.append(
                    &id,
                    &mut messages,
                    Message::text(
                        Role::User,
                        "SYSTEM_NOTE: Your previous reply had no user-visible answer. Continue \
                         and provide the final answer (or the next tool call).",
                    ),
                )
                .await?;
                continue;
            }

            // Visible answer. A mid-task promise after tool work gets a bounded
            // nudge instead of ending the turn prematurely.
            if tool_rounds > 0
                && nudges < MAX_MID_TASK_NUDGES
                && looks_incomplete_reply(&reply.text)
            {
                nudges += 1;
                self.append(
                    &id,
                    &mut messages,
                    Message::text(Role::Assistant, reply.text),
                )
                .await?;
                self.append(
                    &id,
                    &mut messages,
                    Message::text(
                        Role::User,
                        "Continue with the task: finish the remaining work or report clearly what is blocking you.",
                    ),
                )
                .await?;
                continue;
            }

            self.append(
                &id,
                &mut messages,
                Message::text(Role::Assistant, reply.text.clone()),
            )
            .await?;
            self.sink.emit(DomainEvent::TurnFinished(TurnState::Done));
            return Ok(TurnResult {
                text: reply.text,
                state: TurnState::Done,
                tool_rounds,
                compaction: compaction_outcome,
            });
        }
    }

    async fn append(
        &self,
        id: &SessionId,
        messages: &mut Vec<Message>,
        message: Message,
    ) -> Result<(), ApplicationError> {
        let wire = self.codec.encode(core::slice::from_ref(&message))?;
        self.sessions.append(id, &wire).await?;
        messages.push(message);
        Ok(())
    }
}

/// The transcript message for one tool result.
///
/// A generated image travels as its own content part, never as base64 inside
/// the JSON text: a data URL in the transcript would be priced as text tokens
/// on every later request, forever. When the model cannot see images the
/// omission is *stated*, so a missing picture is not mistaken for a broken
/// tool.
fn tool_result_message(json: String, image: Option<ImageRef>, image_capable: bool) -> Message {
    let text = format!("{TOOL_RESULT_PREFIX}{json}");
    match image {
        Some(image) if image_capable => Message {
            role: Role::User,
            content: Content::Parts(vec![ContentPart::Text(text), ContentPart::Image(image)]),
        },
        Some(_) => Message::text(
            Role::User,
            format!("{text}\n(image omitted: the current model is not image-capable)"),
        ),
        None => Message::text(Role::User, text),
    }
}

/// Short diagnostic label for a canonical tool-call JSON string, without
/// parsing JSON in the application layer.
fn call_label(call: &ravyra_domain::message::ToolCall) -> String {
    let text = call.as_str();
    let mut label = String::new();
    for key in [
        "file_path",
        "path",
        "command",
        "query",
        "url",
        "action",
        "name",
    ] {
        let needle = format!("\"{key}\":\"");
        if let Some(pos) = text.find(&needle) {
            let rest = &text[pos + needle.len()..];
            if let Some(end) = rest.find('"') {
                label = rest[..end].chars().take(60).collect();
                break;
            }
        }
    }
    if label.is_empty() {
        text.chars().take(80).collect()
    } else {
        label
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravyra_domain::ports::{BoxFuture, CanonicalMessage, ModelReply, NullProgressSink};
    use ravyra_domain::session::{CompactionCheckpoint, Session, SessionSummary};
    use std::collections::VecDeque;
    use std::sync::Arc;

    struct MemorySessions {
        messages: std::sync::Mutex<Vec<Message>>,
        appended: std::sync::atomic::AtomicUsize,
    }

    impl SessionRepository for MemorySessions {
        fn load<'a>(&'a self, id: &'a SessionId) -> BoxFuture<'a, Result<Session, DomainError>> {
            Box::pin(async move {
                Ok(Session {
                    id: id.clone(),
                    working_dir: "/work".to_string(),
                    messages: self.messages.lock().unwrap().clone(),
                })
            })
        }
        fn list<'a>(
            &'a self,
            _working_dir: &'a str,
        ) -> BoxFuture<'a, Result<Vec<SessionSummary>, DomainError>> {
            Box::pin(async move { Ok(Vec::new()) })
        }
        fn append<'a>(
            &'a self,
            _id: &'a SessionId,
            messages: &'a [CanonicalMessage],
        ) -> BoxFuture<'a, Result<(), DomainError>> {
            Box::pin(async move {
                let codec = JsonCodec;
                let mut decoded = codec.decode(messages)?;
                self.messages.lock().unwrap().append(&mut decoded);
                self.appended
                    .fetch_add(1, core::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
        }
        fn append_checkpoint<'a>(
            &'a self,
            _id: &'a SessionId,
            _checkpoint: &'a CompactionCheckpoint,
        ) -> BoxFuture<'a, Result<(), DomainError>> {
            Box::pin(async move { Ok(()) })
        }
    }

    /// Mirrors the real `JsonlMessageCodec` closely enough for the use case:
    /// text stays text, parts stay parts. A codec that flattened to text would
    /// hide every multimodal regression it was written to catch.
    struct JsonCodec;

    impl MessageCodec for JsonCodec {
        fn encode(&self, messages: &[Message]) -> Result<Vec<CanonicalMessage>, DomainError> {
            messages
                .iter()
                .map(|message| {
                    let content = match &message.content {
                        Content::Text(text) => serde_json::Value::String(text.clone()),
                        Content::Parts(parts) => serde_json::Value::Array(
                            parts
                                .iter()
                                .map(|part| match part {
                                    ContentPart::Text(text) => serde_json::json!({
                                        "type": "text",
                                        "text": text,
                                    }),
                                    ContentPart::Image(image) => serde_json::json!({
                                        "type": "image_url",
                                        "image_url": {"url": image.url},
                                    }),
                                })
                                .collect(),
                        ),
                    };
                    Ok(CanonicalMessage(
                        serde_json::json!({
                            "role": message.role.as_str(),
                            "content": content,
                        })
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
                    let role = Role::from_name(value["role"].as_str().unwrap_or("user"))
                        .unwrap_or(Role::User);
                    match &value["content"] {
                        serde_json::Value::Array(parts) => Ok(Message {
                            role,
                            content: Content::Parts(
                                parts
                                    .iter()
                                    .map(|part| match part["type"].as_str() {
                                        Some("image_url") => ContentPart::Image(ImageRef {
                                            url: part["image_url"]["url"]
                                                .as_str()
                                                .unwrap_or_default()
                                                .to_string(),
                                            // Header pricing is not under test here.
                                            header: Vec::new(),
                                        }),
                                        _ => ContentPart::Text(
                                            part["text"].as_str().unwrap_or_default().to_string(),
                                        ),
                                    })
                                    .collect(),
                            ),
                        }),
                        other => Ok(Message::text(role, other.as_str().unwrap_or_default())),
                    }
                })
                .collect()
        }
    }

    struct ScriptedGateway {
        replies: std::sync::Mutex<VecDeque<ModelReply>>,
    }

    impl ModelGateway for ScriptedGateway {
        fn chat<'a>(
            &'a self,
            _messages: &'a [CanonicalMessage],
            _cancel: CancelToken,
        ) -> BoxFuture<'a, Result<ModelReply, DomainError>> {
            Box::pin(async move {
                Ok(self
                    .replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| ModelReply {
                        text: "fallback answer".to_string(),
                        ..Default::default()
                    }))
            })
        }
        fn context_window<'a>(&'a self) -> BoxFuture<'a, Result<Option<usize>, DomainError>> {
            Box::pin(async move { Ok(None) })
        }
    }

    struct FixedTools {
        result: String,
        exempt: bool,
    }

    impl ToolExecutor for FixedTools {
        fn execute<'a>(
            &'a self,
            _call: &'a ravyra_domain::message::ToolCall,
            _cancel: CancelToken,
        ) -> BoxFuture<'a, Result<ravyra_domain::message::ToolResult, DomainError>> {
            Box::pin(async move {
                Ok(ravyra_domain::message::ToolResult {
                    json: self.result.clone(),
                    image: None,
                })
            })
        }
        fn is_repetition_exempt(&self, _call: &ravyra_domain::message::ToolCall) -> bool {
            self.exempt
        }
    }

    struct NoopArchive;

    impl ravyra_domain::ports::CompactionArchive for NoopArchive {
        fn archive<'a>(
            &'a self,
            _id: &'a SessionId,
            _messages: &'a [CanonicalMessage],
        ) -> BoxFuture<'a, Result<String, DomainError>> {
            Box::pin(async move { Ok("archive.jsonl".to_string()) })
        }
        fn journal<'a>(
            &'a self,
            _event: &'a ravyra_domain::compaction::CompactionEvent,
        ) -> BoxFuture<'a, Result<(), DomainError>> {
            Box::pin(async move { Ok(()) })
        }
    }

    struct FixedClock;

    impl ravyra_domain::ports::Clock for FixedClock {
        fn now_unix_secs(&self) -> u64 {
            1_700_000_000
        }
    }

    fn use_case(
        sessions: Arc<MemorySessions>,
        gateway: Arc<ScriptedGateway>,
        tools: Arc<FixedTools>,
        sink: Arc<dyn ProgressSink>,
    ) -> RunTurn {
        let codec: Arc<dyn MessageCodec> = Arc::new(JsonCodec);
        let compaction = Arc::new(CompactContext::new(
            sessions.clone(),
            Arc::new(NoopArchive),
            gateway.clone(),
            codec.clone(),
            Arc::new(FixedClock),
            sink.clone(),
            CompactionPolicy::for_window(32_768).unwrap(),
            TokenProfile::Generic,
        ));
        use_case_with_images(sessions, codec, gateway, tools, compaction, sink, false)
    }

    /// The same use case, but told whether the model can see images.
    fn use_case_with_images<T>(
        sessions: Arc<MemorySessions>,
        codec: Arc<dyn MessageCodec>,
        gateway: Arc<ScriptedGateway>,
        tools: Arc<T>,
        compaction: Arc<CompactContext>,
        sink: Arc<dyn ProgressSink>,
        image_capable: bool,
    ) -> RunTurn
    where
        T: ToolExecutor + 'static,
    {
        RunTurn::new(RunTurnDeps {
            sessions,
            codec,
            gateway,
            tools,
            compaction: Compaction::on(CompactionPolicy::for_window(32_768).unwrap(), compaction),
            sink,
            profile: TokenProfile::Generic,
            image_capable,
            system: None,
        })
    }

    /// Records what the model was actually sent, so a test can assert on the
    /// wire rather than on internal state.
    struct RecordingGateway {
        seen: std::sync::Mutex<Vec<CanonicalMessage>>,
    }

    impl ModelGateway for RecordingGateway {
        fn chat<'a>(
            &'a self,
            messages: &'a [CanonicalMessage],
            _cancel: CancelToken,
        ) -> BoxFuture<'a, Result<ModelReply, DomainError>> {
            Box::pin(async move {
                self.seen.lock().unwrap().extend_from_slice(messages);
                Ok(ModelReply {
                    text: "Done.".to_string(),
                    ..Default::default()
                })
            })
        }
        fn context_window<'a>(&'a self) -> BoxFuture<'a, Result<Option<usize>, DomainError>> {
            Box::pin(async move { Ok(None) })
        }
    }

    /// The transcript never carries the system prompt, so the use case seeds it
    /// from the caller. Without that the model would be asked to work with no
    /// identity, no tool schemas and no memory — and a later compaction would
    /// have nothing to preserve.
    #[tokio::test]
    async fn the_system_prompt_is_seeded_onto_the_wire() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(Vec::new()),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let gateway = Arc::new(RecordingGateway {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let codec: Arc<dyn MessageCodec> = Arc::new(JsonCodec);
        let compaction = Arc::new(CompactContext::new(
            sessions.clone(),
            Arc::new(NoopArchive),
            gateway.clone(),
            codec.clone(),
            Arc::new(FixedClock),
            Arc::new(NullProgressSink),
            CompactionPolicy::for_window(32_768).unwrap(),
            TokenProfile::Generic,
        ));
        RunTurn::new(RunTurnDeps {
            sessions,
            codec,
            gateway: gateway.clone(),
            tools: Arc::new(FixedTools {
                result: "{}".to_string(),
                exempt: false,
            }),
            compaction: Compaction::on(CompactionPolicy::for_window(32_768).unwrap(), compaction),
            sink: Arc::new(NullProgressSink),
            profile: TokenProfile::Generic,
            image_capable: false,
            system: Some(Message::text(Role::System, "you are Ravyra")),
        })
        .execute(
            SessionId::new("session-1").unwrap(),
            Message::text(Role::User, "hi"),
            CancelToken::new(),
        )
        .await
        .unwrap();

        let seen = gateway.seen.lock().unwrap();
        let first = seen.first().expect("the model was sent something");
        assert!(
            first.as_str().contains("\"role\":\"system\""),
            "the system prompt leads the request: {}",
            first.as_str()
        );
        assert!(first.as_str().contains("you are Ravyra"));
    }

    /// A checkpoint written by an earlier compaction *does* carry the prompt.
    /// Seeding a second one would duplicate identity and waste the window.
    #[tokio::test]
    async fn an_existing_system_prompt_is_not_duplicated() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(vec![Message::text(Role::System, "sys")]),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let gateway = Arc::new(RecordingGateway {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let codec: Arc<dyn MessageCodec> = Arc::new(JsonCodec);
        let compaction = Arc::new(CompactContext::new(
            sessions.clone(),
            Arc::new(NoopArchive),
            gateway.clone(),
            codec.clone(),
            Arc::new(FixedClock),
            Arc::new(NullProgressSink),
            CompactionPolicy::for_window(32_768).unwrap(),
            TokenProfile::Generic,
        ));
        RunTurn::new(RunTurnDeps {
            sessions,
            codec,
            gateway: gateway.clone(),
            tools: Arc::new(FixedTools {
                result: "{}".to_string(),
                exempt: false,
            }),
            compaction: Compaction::on(CompactionPolicy::for_window(32_768).unwrap(), compaction),
            sink: Arc::new(NullProgressSink),
            profile: TokenProfile::Generic,
            image_capable: false,
            system: Some(Message::text(Role::System, "you are Ravyra")),
        })
        .execute(
            SessionId::new("session-1").unwrap(),
            Message::text(Role::User, "hi"),
            CancelToken::new(),
        )
        .await
        .unwrap();

        let seen = gateway.seen.lock().unwrap();
        let system_count = seen
            .iter()
            .filter(|message| message.as_str().contains("\"role\":\"system\""))
            .count();
        assert_eq!(system_count, 1, "exactly one system prompt on the wire");
    }

    fn call(json: &str) -> Option<ravyra_domain::message::ToolCall> {
        Some(ravyra_domain::message::ToolCall(json.to_string()))
    }

    /// A tool that produces an image, the way `draw` does: the payload
    /// travels beside the JSON, never inside it.
    struct ImageTools;

    impl ToolExecutor for ImageTools {
        fn execute<'a>(
            &'a self,
            _call: &'a ravyra_domain::message::ToolCall,
            _cancel: CancelToken,
        ) -> BoxFuture<'a, Result<ravyra_domain::message::ToolResult, DomainError>> {
            Box::pin(async move {
                Ok(ravyra_domain::message::ToolResult {
                    json: "{\"ok\":true,\"path\":\"drawing.png\"}".to_string(),
                    image: Some(ravyra_domain::message::ImageRef {
                        url: "data:image/png;base64,iVBORw0KGgo=".to_string(),
                        header: vec![137, 80, 78, 71],
                    }),
                })
            })
        }
    }

    #[tokio::test]
    async fn a_generated_image_reaches_the_transcript_as_its_own_content_part() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(vec![Message::text(Role::System, "sys")]),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let gateway = Arc::new(ScriptedGateway {
            replies: std::sync::Mutex::new(VecDeque::from([
                ModelReply {
                    text: String::new(),
                    stored_turn: "drawing\n```tool\n{\"tool\":\"draw\"}\n```".to_string(),
                    tool_call: call("{\"tool\":\"draw\"}"),
                    ..Default::default()
                },
                ModelReply {
                    text: "Drawn.".to_string(),
                    ..Default::default()
                },
            ])),
        });
        let tools = Arc::new(ImageTools);
        use_case_with_images(
            sessions.clone(),
            Arc::new(JsonCodec),
            gateway.clone(),
            tools,
            Arc::new(CompactContext::new(
                sessions.clone(),
                Arc::new(NoopArchive),
                gateway.clone(),
                Arc::new(JsonCodec),
                Arc::new(FixedClock),
                Arc::new(NullProgressSink),
                CompactionPolicy::for_window(32_768).unwrap(),
                TokenProfile::Generic,
            )),
            Arc::new(NullProgressSink),
            true,
        )
        .execute(
            SessionId::new("session-1").unwrap(),
            Message::text(Role::User, "draw"),
            CancelToken::new(),
        )
        .await
        .unwrap();

        let persisted = sessions.messages.lock().unwrap();
        let result_message = persisted
            .iter()
            .find(|m| m.text_content().starts_with(TOOL_RESULT_PREFIX))
            .expect("the tool result is persisted");
        match &result_message.content {
            Content::Parts(parts) => {
                let first = match parts.first() {
                    Some(ContentPart::Text(text)) => text.clone(),
                    other => panic!("expected text first, got {other:?}"),
                };
                assert!(
                    parts.iter().any(|p| matches!(p, ContentPart::Image(_))),
                    "the image survives as its own part"
                );
                assert!(
                    !first.contains("base64"),
                    "no base64 in the text part: it would be priced as tokens forever"
                );
            }
            other => panic!("expected multimodal parts, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_generated_image_is_omitted_with_a_reason_when_the_model_cannot_see() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(vec![Message::text(Role::System, "sys")]),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let gateway = Arc::new(ScriptedGateway {
            replies: std::sync::Mutex::new(VecDeque::from([
                ModelReply {
                    text: String::new(),
                    stored_turn: "drawing\n```tool\n{\"tool\":\"draw\"}\n```".to_string(),
                    tool_call: call("{\"tool\":\"draw\"}"),
                    ..Default::default()
                },
                ModelReply {
                    text: "Drawn.".to_string(),
                    ..Default::default()
                },
            ])),
        });
        use_case_with_images(
            sessions.clone(),
            Arc::new(JsonCodec),
            gateway.clone(),
            Arc::new(ImageTools),
            Arc::new(CompactContext::new(
                sessions.clone(),
                Arc::new(NoopArchive),
                gateway.clone(),
                Arc::new(JsonCodec),
                Arc::new(FixedClock),
                Arc::new(NullProgressSink),
                CompactionPolicy::for_window(32_768).unwrap(),
                TokenProfile::Generic,
            )),
            Arc::new(NullProgressSink),
            false,
        )
        .execute(
            SessionId::new("session-1").unwrap(),
            Message::text(Role::User, "draw"),
            CancelToken::new(),
        )
        .await
        .unwrap();

        let persisted = sessions.messages.lock().unwrap();
        let text = persisted
            .iter()
            .find(|m| m.text_content().starts_with(TOOL_RESULT_PREFIX))
            .map(|m| m.text_content())
            .expect("the tool result is persisted");
        assert!(
            text.contains("image omitted: the current model is not image-capable"),
            "the omission is stated, not silent"
        );
        assert!(!text.contains("base64"), "no base64 in the text");
    }

    #[tokio::test]
    async fn executes_one_tool_then_returns_the_visible_answer() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(vec![Message::text(Role::System, "sys")]),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let gateway = Arc::new(ScriptedGateway {
            replies: std::sync::Mutex::new(VecDeque::from([
                ModelReply {
                    text: String::new(),
                    stored_turn: "reading it\n```tool\n{\"tool\":\"read\"}\n```".to_string(),
                    tool_call: call("{\"tool\":\"read\",\"file_path\":\"main.rs\"}"),
                    ..Default::default()
                },
                ModelReply {
                    text: "Done. All checks pass.".to_string(),
                    ..Default::default()
                },
            ])),
        });
        let tools = Arc::new(FixedTools {
            result: "{\"ok\":true}".to_string(),
            exempt: false,
        });
        let sink = Arc::new(crate::testutil::CollectingSink::default());
        let result = use_case(sessions.clone(), gateway, tools, sink.clone())
            .execute(
                SessionId::new("session-1").unwrap(),
                Message::text(Role::User, "check it"),
                CancelToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(result.state, TurnState::Done);
        assert_eq!(result.tool_rounds, 1);
        assert_eq!(result.text, "Done. All checks pass.");
        // user message + assistant turn (with tool block) + tool result + final
        // answer.
        assert_eq!(
            sessions.appended.load(core::sync::atomic::Ordering::SeqCst),
            4
        );
        // The tool result must stay paired with the assistant call that earned
        // it: an orphan result is a request the model cannot interpret.
        let persisted = sessions.messages.lock().unwrap();
        let call_position = persisted
            .iter()
            .position(|message| message.text_content().contains("```tool"))
            .expect("assistant turn keeps its tool block");
        let result_position = persisted
            .iter()
            .position(|message| message.text_content().starts_with(TOOL_RESULT_PREFIX))
            .expect("tool result is persisted");
        assert!(
            call_position < result_position,
            "the assistant turn must be persisted before its tool result"
        );
        assert!(
            persisted[call_position]
                .text_content()
                .contains("reading it")
        );
        drop(persisted);
        assert!(
            sink.events()
                .iter()
                .any(|e| matches!(e, DomainEvent::ToolFinished(_, _)))
        );
        assert!(
            sink.events()
                .iter()
                .any(|e| matches!(e, DomainEvent::TurnFinished(TurnState::Done)))
        );
    }

    #[tokio::test]
    async fn loop_guard_stops_a_repeating_tool_call() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(Vec::new()),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let replies = (0..20)
            .map(|_| ModelReply {
                text: String::new(),
                tool_call: call("{\"tool\":\"read\",\"file_path\":\"main.rs\"}"),
                ..Default::default()
            })
            .collect();
        let gateway = Arc::new(ScriptedGateway {
            replies: std::sync::Mutex::new(replies),
        });
        let tools = Arc::new(FixedTools {
            result: "{\"ok\":true}".to_string(),
            exempt: false,
        });
        let sink = Arc::new(crate::testutil::CollectingSink::default());
        let error = use_case(sessions, gateway, tools, sink.clone())
            .execute(
                SessionId::new("session-1").unwrap(),
                Message::text(Role::User, "loop"),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ApplicationError::TurnStopped(_)));
        assert!(
            sink.events()
                .iter()
                .any(|e| matches!(e, DomainEvent::TurnFinished(TurnState::Error)))
        );
    }

    #[tokio::test]
    async fn exempt_tools_can_repeat_without_tripping_the_guard() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(Vec::new()),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut replies: VecDeque<ModelReply> = (0..10)
            .map(|_| ModelReply {
                text: String::new(),
                tool_call: call("{\"tool\":\"jobs\",\"action\":\"poll\"}"),
                ..Default::default()
            })
            .collect();
        replies.push_back(ModelReply {
            text: "All done.".to_string(),
            ..Default::default()
        });
        let gateway = Arc::new(ScriptedGateway {
            replies: std::sync::Mutex::new(replies),
        });
        let tools = Arc::new(FixedTools {
            result: "{\"ok\":true}".to_string(),
            exempt: true,
        });
        let result = use_case(sessions, gateway, tools, Arc::new(NullProgressSink))
            .execute(
                SessionId::new("session-1").unwrap(),
                Message::text(Role::User, "wait"),
                CancelToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(result.tool_rounds, 10);
    }

    /// The shape the loop guard cannot see: every call is *different*, so both
    /// of its triggers stay silent and the turn would run forever.
    ///
    /// Four `seek` queries with four different match sets is real work that goes
    /// nowhere. Only counting rounds ends it, which is why the ceiling exists.
    #[tokio::test]
    async fn varied_but_useless_calls_stop_at_the_round_ceiling() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(Vec::new()),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        // Every call differs, so `LoopGuard` sees no repetition at all.
        let replies: VecDeque<ModelReply> = (0..(MAX_TOOL_ROUNDS + 5))
            .map(|i| ModelReply {
                text: String::new(),
                tool_call: call(&format!("{{\"tool\":\"seek\",\"query\":\"term {i}\"}}")),
                ..Default::default()
            })
            .collect();
        let gateway = Arc::new(ScriptedGateway {
            replies: std::sync::Mutex::new(replies),
        });
        let error = use_case(
            sessions,
            gateway,
            Arc::new(FixedTools {
                result: "{\"ok\":true}".to_string(),
                exempt: false,
            }),
            Arc::new(NullProgressSink),
        )
        .execute(
            SessionId::new("session-1").unwrap(),
            Message::text(Role::User, "keep looking"),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
        match error {
            ApplicationError::TurnStopped(message) => assert!(
                message.contains(&MAX_TOOL_ROUNDS.to_string()),
                "the ceiling should be named in the stop: {message}"
            ),
            other => panic!("expected TurnStopped, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unparsable_tool_blocks_end_the_turn_at_the_ceiling() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(Vec::new()),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let gateway = Arc::new(ScriptedGateway {
            replies: std::sync::Mutex::new(VecDeque::from([ModelReply {
                text: "trying again".to_string(),
                unparsable_tool_blocks: MAX_UNPARSABLE_TOOL_BLOCKS,
                ..Default::default()
            }])),
        });
        let error = use_case(
            sessions,
            gateway,
            Arc::new(FixedTools {
                result: "{}".to_string(),
                exempt: false,
            }),
            Arc::new(NullProgressSink),
        )
        .execute(
            SessionId::new("session-1").unwrap(),
            Message::text(Role::User, "hi"),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ApplicationError::TurnStopped(_)));
    }

    #[tokio::test]
    async fn an_unparsable_tool_block_asks_for_a_resend_instead_of_ending_the_turn() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(Vec::new()),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let gateway = Arc::new(ScriptedGateway {
            replies: std::sync::Mutex::new(VecDeque::from([
                ModelReply {
                    text: "let me read that".to_string(),
                    stored_turn: "let me read that".to_string(),
                    unparsable_tool_blocks: 1,
                    ..Default::default()
                },
                ModelReply {
                    text: "Done. Fixed.".to_string(),
                    ..Default::default()
                },
            ])),
        });
        let result = use_case(
            sessions.clone(),
            gateway,
            Arc::new(FixedTools {
                result: "{}".to_string(),
                exempt: false,
            }),
            Arc::new(NullProgressSink),
        )
        .execute(
            SessionId::new("session-1").unwrap(),
            Message::text(Role::User, "hi"),
            CancelToken::new(),
        )
        .await
        .unwrap();

        // The turn survived a formatting mistake instead of discarding it.
        assert_eq!(result.text, "Done. Fixed.");
        let persisted = sessions.messages.lock().unwrap();
        assert!(
            persisted
                .iter()
                .any(|m| m.text_content().contains("did not run")),
            "the model is told to resend the block"
        );
        assert!(
            persisted
                .iter()
                .any(|m| m.text_content() == "let me read that"),
            "the assistant turn is still persisted"
        );
    }

    #[tokio::test]
    async fn a_silent_reply_is_retried_then_stops_rather_than_reporting_done() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(Vec::new()),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        // Silence forever: the retry budget must end this, not burn the window.
        let replies: VecDeque<ModelReply> = (0..10)
            .map(|_| ModelReply {
                text: String::new(),
                ..Default::default()
            })
            .collect();
        let error = use_case(
            sessions,
            Arc::new(ScriptedGateway {
                replies: std::sync::Mutex::new(replies),
            }),
            Arc::new(FixedTools {
                result: "{}".to_string(),
                exempt: false,
            }),
            Arc::new(NullProgressSink),
        )
        .execute(
            SessionId::new("session-1").unwrap(),
            Message::text(Role::User, "hi"),
            CancelToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ApplicationError::TurnStopped(_)));
    }

    /// A window below `MIN_WINDOW` yields no policy, and the turn must then run
    /// uncompacted rather than fail or invent a policy.
    ///
    /// This is the contract the composition root depends on: it passes `None`
    /// through instead of substituting a larger window, because a policy derived
    /// from a bigger window sets its trigger beyond the real limit and never
    /// fires. If that substitution ever returns, this test is where it shows.
    #[tokio::test]
    async fn a_turn_without_a_policy_runs_uncompacted() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(vec![Message::text(Role::System, "sys")]),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let gateway = Arc::new(ScriptedGateway {
            replies: std::sync::Mutex::new(VecDeque::from([ModelReply {
                text: "Done.".to_string(),
                ..Default::default()
            }])),
        });
        let result = RunTurn::new(RunTurnDeps {
            sessions: sessions.clone(),
            codec: Arc::new(JsonCodec),
            gateway,
            tools: Arc::new(FixedTools {
                result: "{}".to_string(),
                exempt: false,
            }),
            // No policy means no compaction use case: one state, not two Options
            // that have to agree.
            compaction: Compaction::off(),
            sink: Arc::new(NullProgressSink),
            profile: TokenProfile::Generic,
            image_capable: false,
            system: None,
        })
        .execute(
            SessionId::new("session-1").unwrap(),
            Message::text(Role::User, "hi"),
            CancelToken::new(),
        )
        .await
        .expect("a turn with no compaction policy still completes");

        assert_eq!(result.state, TurnState::Done);
        assert_eq!(result.text, "Done.");
        // No compaction ran, so nothing was rewritten or archived.
        assert_eq!(result.compaction, None);
    }

    #[tokio::test]
    async fn cancellation_is_reported_without_a_turn_finished_done() {
        let sessions = Arc::new(MemorySessions {
            messages: std::sync::Mutex::new(Vec::new()),
            appended: std::sync::atomic::AtomicUsize::new(0),
        });
        let cancel = CancelToken::new();
        cancel.cancel();
        let error = use_case(
            sessions,
            Arc::new(ScriptedGateway {
                replies: std::sync::Mutex::new(VecDeque::new()),
            }),
            Arc::new(FixedTools {
                result: "{}".to_string(),
                exempt: false,
            }),
            Arc::new(NullProgressSink),
        )
        .execute(
            SessionId::new("session-1").unwrap(),
            Message::text(Role::User, "hi"),
            cancel,
        )
        .await
        .unwrap_err();
        assert!(error.is_cancelled());
    }
}
