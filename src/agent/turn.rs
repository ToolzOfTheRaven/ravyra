//! One turn: streaming, tool dispatch, and compaction gating.
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;

use anyhow::Result;
use serde_json::json;

use crate::compaction::{
    compact_session, CompactionOutcome, CompactionPolicy, SessionView, TokenMeter,
};
use crate::llm::{visible_reply, LlmClient};
use crate::notify;
use crate::session::Session;
use crate::tools;
use crate::tools::ToolContext;
use crate::tui::app::UiEvent;

use super::loop_guard::{
    looks_incomplete_reply, LoopGuard, LoopVerdict, MAX_MID_TASK_NUDGES,
    MAX_UNPARSABLE_TOOL_BLOCKS, MAX_UNPARSABLE_TOOL_CALLS,
};
use super::vision::tool_result_message;

/// Per-session compaction state.
///
/// Review Bug 1: if a compaction leaves usage at or above the trigger line,
/// the trigger fires again next round, compacts again, and frees nothing —
/// a paid-for loop with no progress. Once that happens the gate closes for
/// the rest of the session and the user is told to start a new one.
#[derive(Default)]
pub(crate) struct CompactionGate {
    exhausted: bool,
}

impl CompactionGate {
    /// Close the gate. Returns `true` only on the first call, so the caller
    /// can warn the user exactly once instead of every round.
    /// Whether the gate has already closed for this session.
    pub(crate) fn exhausted(&self) -> bool {
        self.exhausted
    }

    pub(crate) fn give_up(&mut self) -> bool {
        if self.exhausted {
            false
        } else {
            self.exhausted = true;
            true
        }
    }
}

/// Buffered tool loop for one-shot mode: prints the final answer.
/// No artificial round limit: runs until the model produces a visible answer.
pub(crate) async fn conversation_loop(
    client: &LlmClient,
    ctx: &mut ToolContext,
    session: &mut Session,
    policy: Option<CompactionPolicy>,
) -> Result<()> {
    let never = AtomicBool::new(false);
    // One-shot mode has no UI: drop compaction progress events on the floor.
    let (events, _sink) = mpsc::unbounded_channel();
    // Separate budgets per failure kind: see the matching note in `worker.rs`.
    let mut unparsable_tool_calls = 0usize;
    let mut empty_visible_replies = 0usize;
    // Per turn, never reset by a tool round: see MAX_MID_TASK_NUDGES.
    let mut nudges = 0usize;
    let mut tool_rounds = 0usize;
    let mut gate = CompactionGate::default();
    let mut loop_guard = LoopGuard::default();
    loop {
        compact_if_needed(
            client,
            &events,
            &never,
            CompactionCheck {
                policy,
                meter: TokenMeter::new(ctx.config.token_profile),
                session,
                gate: &mut gate,
                transient_tokens: 0,
            },
        )
        .await;
        let turn = client.chat(&session.messages, &never).await?;

        let Some(call) = turn.tool_call else {
            if crate::llm::has_tool_block(&turn.content) && tool_rounds < 200 {
                unparsable_tool_calls += 1;
                let reason = crate::llm::unparsable_tool_block_reason(&turn.content);
                session.push(
                    "assistant",
                    &crate::llm::text_without_thinking(&turn.content),
                )?;
                // The turn survives this: ending it here discards every tool
                // result already earned, over a formatting mistake.
                if unparsable_tool_calls > MAX_UNPARSABLE_TOOL_BLOCKS {
                    anyhow::bail!(
                        "model emitted an unparsable tool call after multiple retries ({reason})"
                    );
                }
                // Past the retry budget, asking for a resend again is not a
                // correction, it is a loop. Name the count, offer the way out.
                let note = if unparsable_tool_calls > MAX_UNPARSABLE_TOOL_CALLS {
                    format!(
                        "SYSTEM_NOTE: Your tool block has failed to parse \
                         {unparsable_tool_calls} times now. {reason} Do not resend the same \
                         block. Write it differently, or answer the user directly."
                    )
                } else {
                    format!(
                        "SYSTEM_NOTE: Your previous tool call did not run. {reason} Resend it \
                         as a single valid tool block, or answer the user directly."
                    )
                };
                session.push_message(json!({
                    "role": "user",
                    "content": note
                }))?;
                continue;
            }
            let visible = visible_reply(&turn.content);
            if visible.trim().is_empty() {
                empty_visible_replies += 1;
                session.push("assistant", "")?;
                if empty_visible_replies > 2 {
                    anyhow::bail!("model produced no visible answer after multiple retries");
                }
                session.push_message(json!({
                    "role": "user",
                    "content": "SYSTEM_NOTE: Your previous reply had no user-visible answer. Continue and provide the final answer (or the next tool call)."
                }))?;
                continue;
            }
            // Same mid-task pause guard as the streaming worker: if tools have
            // already run this turn, don't accept an obvious progress update as
            // the final answer.
            if tool_rounds > 0 && nudges < MAX_MID_TASK_NUDGES && looks_incomplete_reply(&visible) {
                nudges += 1;
                session.push("assistant", &visible)?;
                session.push_message(json!({
                    "role": "user",
                    "content": "SYSTEM_NOTE: The task is not complete yet. Do not stop with a progress update. Continue now: make the next tool call, or provide the final completed answer."
                }))?;
                continue;
            }
            session.push("assistant", &visible)?;
            println!("{visible}");
            return Ok(());
        };
        unparsable_tool_calls = 0;
        empty_visible_replies = 0;
        tool_rounds += 1;

        // Persist assistant turn for model context: keep tool block, strip thinking markup.
        let stored_turn = crate::llm::text_without_thinking(&turn.content)
            .trim()
            .to_string();
        session.push("assistant", &stored_turn)?;
        let result = match tools::dispatch(ctx, &call).await {
            Ok(value) => value,
            Err(error) => json!({"ok": false, "error": error.to_string()}),
        };
        session.push_message(tool_result_message(
            result.clone(),
            ctx.config.model_supports_images,
        ))?;

        match loop_guard.check(&call, &result) {
            LoopVerdict::Ok => {}
            LoopVerdict::Warn(note) => {
                session.push_message(json!({
                    "role": "user",
                    "content": note
                }))?;
                continue;
            }
            LoopVerdict::Stop(msg) => {
                session.push_message(json!({
                    "role": "user",
                    "content": format!("SYSTEM_NOTE: {msg}")
                }))?;
                anyhow::bail!(msg);
            }
        }
    }
}

/// The per-session inputs one compaction trigger check needs.
///
/// Grouped because they always travel together and describe a single decision
/// about *this* session: how it is priced, the session itself, its give-up
/// gate, and the transient part of the request that never reaches the
/// transcript.
pub(crate) struct CompactionCheck<'a> {
    /// `None` when the window is too small for compaction (doc §5.8).
    policy: Option<CompactionPolicy>,
    meter: TokenMeter,
    session: &'a mut Session,
    gate: &'a mut CompactionGate,
    /// Tokens of request content that is not persisted (the plan reminder).
    transient_tokens: usize,
}

impl<'a> CompactionCheck<'a> {
    /// Bundle the live session state a compaction check needs.
    pub(crate) fn new(
        policy: Option<CompactionPolicy>,
        meter: TokenMeter,
        session: &'a mut Session,
        gate: &'a mut CompactionGate,
        transient_tokens: usize,
    ) -> Self {
        Self {
            policy,
            meter,
            session,
            gate,
            transient_tokens,
        }
    }
}

/// One compaction check at the top of a tool round: when the policy's
/// hysteresis trigger fires, run the full archive-first pipeline (doc §5)
/// with `client` as the summarizer. Returns the outcome for UI display, or
/// `None` when nothing ran or the pipeline failed — compaction must never
/// break the turn (R8), so failures are logged and the trigger simply
/// re-fires on the next round.
pub(crate) async fn compact_if_needed(
    client: &LlmClient,
    events: &mpsc::UnboundedSender<UiEvent>,
    cancel: &AtomicBool,
    check: CompactionCheck<'_>,
) -> Option<CompactionOutcome> {
    // Destructured up front: `compact_session` below needs `&mut` access to the
    // message list, which a `&self` borrow cannot survive across the await.
    let CompactionCheck {
        policy,
        meter,
        session,
        gate,
        transient_tokens,
    } = check;
    let policy = policy?;
    if gate.exhausted {
        return None;
    }
    // `transient_tokens` covers messages injected into the request but not
    // persisted (currently only the plan reminder). Include them in both the
    // trigger and the post-compaction exhaustion check so neither disagrees
    // with the context meter or the payload sent to the server. Both use the
    // same `meter`, so a session calibrated mid-run is judged by the number
    // the server actually reports rather than by a reset heuristic.
    // M11: priced through the meter — the trigger compares against the same
    // corrected number the UI shows and the server confirms.
    let used = meter
        .messages(&session.messages)
        .saturating_add(transient_tokens);
    if !policy.should_compact(used) {
        return None;
    }
    // Owned copy so the transcript path and the mutable message list can be
    // borrowed into the SessionView at the same time.
    let transcript_path = session.transcript_path().to_path_buf();
    // The summarizer is a real LLM round-trip and can take seconds. Announce
    // it so the status bar reads "compacting" instead of a frozen "thinking"
    // with no tokens arriving.
    let _ = events.send(UiEvent::CompactionStarted);
    let outcome = compact_session(
        &mut SessionView {
            transcript_path: &transcript_path,
            messages: &mut session.messages,
        },
        &policy,
        |prompt: String| async move {
            client
                .chat(&[json!({"role": "user", "content": prompt})], cancel)
                .await
                .map(|turn| turn.content)
                .map_err(|error| error.to_string())
        },
    )
    .await;
    match outcome {
        Ok(outcome) => {
            let after = meter
                .messages(&session.messages)
                .saturating_add(transient_tokens);
            Some(settle_compaction(policy, after, gate, outcome))
        }
        Err(error) => {
            // m2: the `CompactionFailed` event is what the user actually reads;
            // a stderr line here would only smudge the frame being drawn.
            let _ = events.send(UiEvent::CompactionFailed(error.to_string()));
            None
        }
    }
}

/// Decide what a finished compaction means for this session (Review Bug 1).
///
/// If usage is still at the trigger line the next round would pay for another
/// summarizer call and free nothing — the loop would run forever with no
/// progress. So the gate closes and the outcome says so. Returns the outcome
/// to display; `gate.exhausted` is true once the session is declared full.
pub(crate) fn settle_compaction(
    policy: CompactionPolicy,
    used_tokens: usize,
    gate: &mut CompactionGate,
    outcome: CompactionOutcome,
) -> CompactionOutcome {
    if !policy.should_compact(used_tokens) {
        return outcome;
    }
    if gate.give_up() {
        // m2: the outcome note carries this to the UI; stderr would smudge the
        // frame it is drawn into.
        notify::note("compaction exhausted: still at/above the trigger line after compaction");
    }
    CompactionOutcome {
        tokens_freed: outcome.tokens_freed,
        note: format!(
            "{} — still at the trigger line; compaction disabled for this session",
            outcome.note
        ),
    }
}
