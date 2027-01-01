//! The interactive worker: command handling and worker state.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use scoville::types::{ContextGauge, Usage};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::tui::app::{ToolDiff, UiEvent};
use ravyra_infrastructure::compaction::{self, CompactionPolicy, TokenMeter};
use ravyra_infrastructure::llm::{LlmClient, visible_reply};
use ravyra_infrastructure::models::{ModelConfig, VisionMode};
use ravyra_infrastructure::session::Session;
use ravyra_infrastructure::tools;
use ravyra_infrastructure::tools::ToolContext;

use super::WorkerCommand;
use super::attach::{parse_user_attachments, resolve_image_paths};
use super::diff::{build_preview, pre_edit_content};
use super::loop_guard::{
    LoopGuard, LoopVerdict, MAX_MID_TASK_NUDGES, MAX_TOOL_ROUNDS, MAX_UNPARSABLE_TOOL_BLOCKS,
    MAX_UNPARSABLE_TOOL_CALLS, WRAP_UP_ROUNDS, looks_incomplete_reply,
};
use super::prompt::{init_session, system_message};
use super::summarize::{describe_tool, format_tool_result_text, summarize_result};
use super::turn::{CompactionCheck, CompactionGate, compact_if_needed};
use super::vision::{
    build_user_message, effective_user_text, tool_image_payload, tool_result_message,
};
use ravyra_infrastructure::tools::fanout;

/// Shared state for one interactive worker lifetime.
pub(crate) struct Worker {
    client: LlmClient,
    pub(crate) tools: ToolContext,
    pub(crate) session: Session,
    /// Compaction policy for the context window; `None` when the window is
    /// too small for the margin math (compaction disabled, doc §5.8).
    policy: Option<CompactionPolicy>,
    /// Planning mode: when on, every model call gets the planning
    /// instructions plus a fresh PLAN.md reminder (transient, not persisted).
    plan_mode: bool,
    /// Compaction give-up state for this session (Review Bug 1).
    compaction_gate: CompactionGate,
    /// What compaction has dropped, newest first — published so the `context`
    /// tool can say what was lost rather than only what is left.
    evicted: Vec<String>,
    /// M11: prices this endpoint's context — the configured character weights
    /// plus the correction learned from the server's own `usage.prompt_tokens`.
    /// Uncalibrated on a server that never reports usage, where the plain
    /// heuristic stands alone.
    token_meter: TokenMeter,
    events: mpsc::UnboundedSender<UiEvent>,
    /// Messages the user typed mid-turn. Drained only at clean boundaries —
    /// never inside a tool call — so a correction lands as a complete message
    /// instead of a fragment. See [`Worker::weave_in_interjections`].
    interject: mpsc::UnboundedReceiver<String>,
    cancel: Arc<AtomicBool>,
    next_tool_id: u64,
    /// Mid-task continuation nudges spent this turn. Per turn, never reset by a
    /// tool call — see [`Worker::nudge`].
    nudge_count: usize,
}

/// The three channel ends the worker task is plugged into.
///
/// They always travel together, so they get one name: `worker` was drifting
/// toward a parameter list where a caller could pass the right count and still
/// wire the wrong end. Bundling them makes the wrong pairing a type error.
pub struct WorkerPorts {
    /// Commands from the TUI, drained only between turns.
    pub commands: mpsc::UnboundedReceiver<WorkerCommand>,
    /// Progress streamed back to the TUI.
    pub events: mpsc::UnboundedSender<UiEvent>,
    /// Messages typed mid-turn, polled at clean boundaries.
    pub interject: mpsc::UnboundedReceiver<String>,
}

/// Background agent task: owns the session, streams events to the TUI.
/// The cancel flag is owned by the caller (the TUI) so it can interrupt a
/// stuck stream from outside — e.g. on quit, before the bounded join.
pub async fn worker(
    client: LlmClient,
    tools: ToolContext,
    session: Session,
    context_window: usize,
    ports: WorkerPorts,
    cancel: Arc<AtomicBool>,
) {
    let WorkerPorts {
        mut commands,
        events,
        interject,
    } = ports;
    // Read the profile before `tools` moves into the worker.
    let token_profile = tools.config.token_profile;
    let mut worker = Worker {
        client,
        tools,
        session,
        policy: CompactionPolicy::for_window(context_window),
        plan_mode: false,
        compaction_gate: CompactionGate::default(),
        evicted: Vec::new(),
        token_meter: TokenMeter::new(token_profile),
        events,
        interject,
        cancel: cancel.clone(),
        next_tool_id: 1,
        nudge_count: 0,
    };
    // Process-spawning tools share the worker's flag, so Esc kills a running
    // child instead of waiting out that command's timeout.
    worker.tools.set_cancel(cancel);

    // The session is seeded with the system prompt at startup, so the meter
    // must not wait for the first user turn to report a non-zero size.
    let _ = worker.events.send(UiEvent::ContextUsage {
        tokens: worker.token_meter.messages(&worker.request_messages()),
    });

    while let Some(command) = commands.recv().await {
        match command {
            WorkerCommand::Message(text) => {
                worker.reset_cancel();
                let outcome = worker.run_turn(&text).await;
                match outcome {
                    Ok(()) => {
                        let _ = worker.events.send(UiEvent::TurnDone);
                    }
                    Err(error) => {
                        let _ = worker.events.send(UiEvent::Error(error.to_string()));
                    }
                }
            }
            WorkerCommand::SetModel(cfg) => match worker.apply_model_config(cfg).await {
                Ok((cfg, supports_images, context_window)) => {
                    let _ = worker.events.send(UiEvent::ModelChanged(
                        cfg.clone(),
                        supports_images,
                        context_window,
                    ));
                    // The system prompt is re-seeded for the new model (and
                    // its capability note can change), so the meter must be
                    // refreshed even before the next user turn.
                    let _ = worker.events.send(UiEvent::ContextUsage {
                        tokens: worker.token_meter.messages(&worker.request_messages()),
                    });
                    let _ = worker.events.send(UiEvent::Note(format!(
                        "model config saved: {}",
                        cfg.summary()
                    )));
                }
                Err(error) => {
                    let _ = worker.events.send(UiEvent::Error(format!(
                        "failed to set model config: {error}"
                    )));
                }
            },
            WorkerCommand::SetPlanMode(enabled) => {
                worker.plan_mode = enabled;
                let note = if enabled {
                    "planning mode ON — PLAN.md reminders will accompany every turn".to_string()
                } else {
                    "planning mode OFF".to_string()
                };
                let _ = worker.events.send(UiEvent::Note(note));
                // The reminder counts toward the request payload. Update the
                // meter at the moment the mode changes, not on the next turn.
                let _ = worker.events.send(UiEvent::ContextUsage {
                    tokens: worker.token_meter.messages(&worker.request_messages()),
                });
            }
            WorkerCommand::RestoreSession(session) => worker.restore_session(session),
            WorkerCommand::Clear => worker.clear_session(),
            WorkerCommand::ListModels => match worker.client.fetch_models(&worker.cancel).await {
                // The whole catalog travels, however long it is: the picker
                // scrolls, and a truncated list would hide the one model the
                // user came for. An empty list is the UI's call to explain.
                Ok(models) => {
                    let _ = worker.events.send(UiEvent::ModelList(models));
                }
                Err(error) => {
                    let _ = worker
                        .events
                        .send(UiEvent::Error(format!("failed to list models: {error}")));
                }
            },
            WorkerCommand::Doctor => worker.report_doctor().await,
            WorkerCommand::Mcp(action) => {
                let home = worker.tools.config.home.clone();
                match worker.tools.mcp.apply(&home, action).await {
                    Ok(report) => {
                        worker.session.messages[0] = system_message(&worker.tools.config);
                        let _ = worker.events.send(UiEvent::ContextUsage {
                            tokens: worker.token_meter.messages(&worker.request_messages()),
                        });
                        let _ = worker.events.send(UiEvent::Note(report));
                    }
                    Err(error) => {
                        let _ = worker.events.send(UiEvent::Error(format!("{error:#}")));
                    }
                }
            }
            WorkerCommand::Cancel => worker.cancel_turn(),
            WorkerCommand::Shutdown => break,
        }
    }
    // Review 2.1: reap every background job before exiting, or the children
    // outlive the harness reparented to init. Drop the shared Tor connection
    // here too — agent shutdown closes the one established at startup.
    worker.tools.shutdown().await;
}

impl Worker {
    fn reset_cancel(&mut self) {
        self.cancel.store(false, Ordering::Relaxed);
    }

    async fn apply_model_config(&mut self, cfg: ModelConfig) -> Result<(ModelConfig, bool, usize)> {
        // Persist in config/home and update runtime client + tool context config.
        self.tools.config.apply_model_config(&cfg)?;
        self.client.set_model_config(&cfg);
        // The new model invalidates the old probe; re-probe so an Auto setting
        // reflects the new model instead of staying stuck on stale data.
        let probe = if matches!(cfg.vision, VisionMode::Auto) {
            self.client.fetch_model_supports_images().await
        } else {
            None
        };
        ravyra_infrastructure::models::warn_if_vision_unknown(cfg.vision, probe);
        self.client.set_vision_probe(probe);
        self.tools.config.vision_probe = probe;
        self.tools.config.model_supports_images =
            ravyra_infrastructure::models::resolve_image_support(cfg.vision, probe);
        // Review (Low): the system message carries the tool schemas and the
        // image-capability note, both derived from the config. Re-seed it so
        // later turns don't send the previous model's prompt. The JSONL keeps
        // the old line (append-only by design); only the in-memory copy moves.
        if self
            .session
            .messages
            .first()
            .is_some_and(|message| message["role"] == json!("system"))
        {
            self.session.messages[0] = system_message(&self.tools.config);
        }
        // The window is a property of the active model/endpoint, not of the
        // worker: refetch it after the client has been switched and rebuild the
        // compaction policy before the next turn. `resolve_context_window`
        // re-applies any RAVYRA_CONTEXT_WINDOW override.
        let context_window =
            compaction::resolve_context_window(self.client.fetch_context_window().await);
        // Tag the new model's window onto requests so scoville echoes it back
        // on `ContextUsage` instead of carrying the previous model's.
        self.client.set_context_window(Some(context_window));
        self.policy = CompactionPolicy::for_window(context_window);
        // Exhaustion was decided against the old policy. A different window
        // (or even a changed system prompt) can make compaction viable again,
        // so give the session a fresh gate under the new policy.
        self.compaction_gate = CompactionGate::default();
        // M11: the learned correction describes the *previous* tokenizer. Keep
        // the new endpoint's configured profile and forget what the old server
        // taught us — a correction measured against the wrong tokenizer is
        // worse than no correction at all.
        self.token_meter = TokenMeter::new(self.tools.config.token_profile);
        Ok((
            self.client.model_config(),
            self.tools.config.model_supports_images,
            context_window,
        ))
    }

    /// Swap in a saved transcript and re-seed the system message with the
    /// current persona/tool schemas (a restored file contains only the
    /// conversation messages). Tool/runtime state starts fresh so read guards,
    /// cwd, and background jobs cannot leak across sessions.
    fn restore_session(&mut self, mut session: Session) {
        session
            .messages
            .retain(|message| message["role"] != json!("system"));
        session
            .messages
            .insert(0, system_message(&self.tools.config));
        let note = format!("session restored: {}", session.id());
        self.session = session;
        // The exhaustion gate belongs to one session. Carrying it into a
        // restored (possibly much smaller) transcript would silently disable
        // compaction there for the rest of the worker's lifetime.
        self.compaction_gate = CompactionGate::default();
        // Reset per-session state. The cancel flag carries over: a fresh
        // context builds its own, and handing it the worker's keeps Esc able to
        // kill a running command after a restore.
        let cancel = self.cancel.clone();
        // M1: the old context owns real OS resources — background children and
        // the loopback SOCKS listener. Dropping it kills neither, so tear it
        // down explicitly before replacing it, or repeated restores accumulate
        // reparented jobs and orphaned ports.
        self.tools.release_session();
        self.tools = ToolContext::new(self.tools.config.clone());
        self.tools.set_cancel(cancel);
        // Review (Low): keep tool ids monotonic for the whole worker
        // lifetime. The TUI correlates tool events by id and may still hold
        // timers from before the restore; restarting at 1 could re-issue one.
        let _ = self.events.send(UiEvent::Note(note));
        // The restored transcript has a freshly seeded system prompt (and a
        // plan reminder when plan mode is on) that the UI cannot see. Report
        // the real request size immediately instead of waiting for the first
        // turn's ContextUsage and briefly showing a too-low number.
        let _ = self.events.send(UiEvent::ContextUsage {
            tokens: self.token_meter.messages(&self.request_messages()),
        });
    }

    fn cancel_turn(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Start the context over (`/clear`).
    ///
    /// Rotates onto a *fresh* transcript rather than emptying this one in place.
    /// The JSONL is append-only, so clearing `messages` alone would leave every
    /// old line on disk while the next `push` appended after them — and a
    /// `/sessions` restore would then replay a history the model no longer has,
    /// paying for it in context on the very next turn. The old transcript stays
    /// exactly as it was: clearing context is not deleting history.
    ///
    /// The token meter is deliberately *not* reset. Its learned correction
    /// describes this endpoint's tokenizer, which a new conversation does not
    /// change; discarding it would make the first turns after a clear less
    /// accurate for no reason.
    ///
    /// Tool/runtime state is left alone too. `/clear` is about the conversation,
    /// not the process: tearing the `ToolContext` down here would kill
    /// background jobs the user may well still want running.
    fn clear_session(&mut self) {
        let session = match init_session(&self.tools.config) {
            Ok(session) => session,
            Err(error) => {
                let _ = self.events.send(UiEvent::Error(format!(
                    "could not clear the context: {error}"
                )));
                return;
            }
        };
        let previous = self.session.id();
        self.session = session;
        // Exhaustion was decided against a transcript that no longer exists, and
        // the eviction list describes what compaction dropped *from it*. Both
        // would be lies about a context that is now just the system prompt.
        self.compaction_gate = CompactionGate::default();
        self.evicted.clear();
        self.publish_context();
        // Report the real size now: waiting for the first turn's ContextUsage
        // would leave the bar claiming a full window over an empty context.
        let _ = self.events.send(UiEvent::ContextUsage {
            tokens: self.token_meter.messages(&self.request_messages()),
        });
        let _ = self.events.send(UiEvent::Note(format!(
            "context cleared — {previous} stays on disk and can be restored with /sessions"
        )));
    }

    /// Probe the endpoint and the well-known local backends at once, and
    /// report both.
    ///
    /// The probes are independent, so they run concurrently: in sequence the
    /// report would cost the *sum* of their timeouts instead of the slowest one.
    ///
    /// The endpoint probe gets a fresh cancel flag rather than the worker's.
    /// A flag left set by an interrupted turn would make `/doctor` report the
    /// endpoint as unreachable without ever asking it — the one command a user
    /// reaches for precisely when something is already broken, giving them a
    /// diagnosis it never earned.
    async fn report_doctor(&self) {
        let never = AtomicBool::new(false);
        let cfg = self.client.model_config();
        let (endpoint, ready) = tokio::join!(
            self.client.fetch_models(&never),
            scoville::providers::discover_local_ready(),
        );

        let mut report = super::doctor::format_header(&cfg.model, &cfg.base_url);
        report.push('\n');
        report.push_str(&super::doctor::format_endpoint(&endpoint));
        report.push('\n');
        report.push_str(&super::doctor::format_local_backends(&ready));
        let _ = self.events.send(UiEvent::Note(report));
    }

    /// One full turn: stream the model, run tools, repeat.
    pub(crate) async fn run_turn(&mut self, text: &str) -> Result<()> {
        // The nudge budget belongs to the turn, so a fresh turn gets a fresh
        // one. Resetting it here and not in the tool loop is the whole point:
        // per turn, never per tool call.
        self.nudge_count = 0;
        if self.cancel.load(Ordering::Relaxed) {
            let _ = self.events.send(UiEvent::Cancelled);
            return Ok(());
        }
        let (user_text, candidates) = parse_user_attachments(text);
        let (image_paths, unresolved) = resolve_image_paths(&self.tools.config, &candidates);
        if !unresolved.is_empty() {
            let _ = self.events.send(UiEvent::Note(format!(
                "ignored unresolvable image reference(s): {}",
                unresolved.join(", ")
            )));
        }
        let user_text = effective_user_text(text, &user_text, &candidates, &image_paths);
        if !image_paths.is_empty() && !self.tools.config.model_supports_images {
            let error = anyhow::anyhow!(
                "the current model is not configured as image-capable; enable vision or use a vision model"
            );
            let _ = self.events.send(UiEvent::Error(error.to_string()));
            // M3: the TUI already shows the user's text. Dropping the turn here
            // would leave the durable transcript without it, so the model never
            // sees the request and a `/sessions` restore loses it too.
            self.persist_attachment_error(&user_text, &error)?;
            return Ok(());
        }
        if !image_paths.is_empty() {
            let names = image_paths
                .iter()
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = self.events.send(UiEvent::Note(format!(
                "attached {} image(s): {names}",
                image_paths.len()
            )));
        }
        let message = match build_user_message(&user_text, &image_paths) {
            Ok(message) => message,
            Err(error) => {
                let _ = self.events.send(UiEvent::Error(error.to_string()));
                self.persist_attachment_error(&user_text, &error)?;
                return Ok(());
            }
        };
        self.session.push_message(message)?;
        self.streaming_conversation().await
    }

    /// Persist the user's prose as plain text with an explicit note about why
    /// the attachment could not be sent (M3). Without this the UI and the
    /// session diverge: the user sees their message, the transcript does not.
    fn persist_attachment_error(&mut self, user_text: &str, error: &anyhow::Error) -> Result<()> {
        let content = format!(
            "{user_text}\n\n[attachment not sent: {error}]",
            user_text = user_text.trim(),
            error = error
        );
        self.session.push("user", &content)
    }

    /// Publish the session's context so the `context` tool reports real numbers
    /// instead of a second guess. Called at the turn boundary.
    fn publish_context(&self) {
        let system = self
            .session
            .messages
            .first()
            .map(|m| self.token_meter.messages(std::slice::from_ref(m)))
            .unwrap_or(0);
        let total = self.token_meter.messages(&self.session.messages);
        let snapshot = ravyra_infrastructure::context::ContextSnapshot {
            sections: vec![
                ("system".to_string(), system),
                ("history".to_string(), total.saturating_sub(system)),
            ],
            budget: self.policy.as_ref().map_or(0, |policy| policy.window),
            evicted: self.evicted.clone(),
            exhausted: self.compaction_gate.exhausted(),
        };
        if let Ok(mut guard) = self.tools.context.write() {
            *guard = snapshot;
        }
    }

    /// Messages for the next model call: the session plus a transient
    /// `<plan_reminder>` while planning mode is on. The reminder is never
    /// appended to the session, so the JSONL transcript stays clean.
    fn request_messages(&self) -> Vec<Value> {
        let mut messages = self.session.messages.clone();
        if !self.plan_mode {
            return messages;
        }
        let plan_file = ravyra_infrastructure::plan::load(&self.tools.config.workdir)
            .ok()
            .flatten();
        messages.push(json!({
            "role": "user",
            "content": ravyra_infrastructure::plan::reminder(plan_file.as_deref()),
        }));
        messages
    }

    /// One full turn, then hand back anything typed mid-turn that never
    /// reached a boundary. The release is in a wrapper rather than at each
    /// `return` because `stream_rounds` has eight exits — including the `?`
    /// paths — and every one of them has to leave the inbox empty.
    async fn streaming_conversation(&mut self) -> Result<()> {
        let outcome = self.stream_rounds().await;
        self.release_interjections();
        outcome
    }

    /// Tool loop with streaming: deltas go to the UI as they arrive.
    ///
    /// Bounded by [`MAX_TOOL_ROUNDS`], which is a futility ceiling rather than
    /// an arbitrary round cap: it exists to end a turn making no progress, and
    /// `LoopGuard` alone cannot see that shape (see the constant's docs).
    /// Otherwise the loop runs until the model answers, the user cancels, or an
    /// error occurs.
    async fn stream_rounds(&mut self) -> Result<()> {
        // Two separate budgets. A model that fumbles one unparsable tool call
        // and one empty reply has not looped — it made two different mistakes —
        // so sharing one counter let unrelated fumbles spend each other's
        // allowance and end the turn at three.
        let mut unparsable_tool_calls = 0usize;
        let mut empty_visible_replies = 0usize;
        let mut tool_rounds = 0usize;
        let mut loop_guard = LoopGuard::default();
        'turn: loop {
            if self.cancel.load(Ordering::Relaxed) {
                let _ = self.events.send(UiEvent::Cancelled);
                return Ok(());
            }
            // Futility ceiling. `LoopGuard` compares calls for *identity*, so a
            // turn making slightly different versions of the same useless work
            // trips neither of its triggers. Counting rounds is the only
            // detector that sees it, and it is checked before the model is
            // called again so the ceiling costs no request.
            if tool_rounds >= MAX_TOOL_ROUNDS {
                let _ = self.events.send(UiEvent::Note(format!(
                    "turn stopped at the {MAX_TOOL_ROUNDS}-tool-round ceiling"
                )));
                // Recorded, not just shown: the next turn has to know the sweep
                // was cut short, or it restarts the same one from round one.
                self.session.push_message(json!({
                    "role": "user",
                    "content": format!("SYSTEM_NOTE: The previous turn was stopped at the {MAX_TOOL_ROUNDS}-tool-round ceiling without a final answer. Do not restart the same sweep. Answer with what was found and what is still open.")
                }))?;
                // Same convention as every other ceiling here: an Err becomes one
                // UiEvent::Error and no TurnDone, so the UI does not report a turn
                // that never finished as Done.
                return Err(anyhow::anyhow!(
                    "turn stopped at the {MAX_TOOL_ROUNDS}-tool-round ceiling"
                ));
            }
            // Warn once, while rounds are still left, so a model that can wrap
            // up produces an answer instead of hitting the ceiling silently.
            if tool_rounds + WRAP_UP_ROUNDS == MAX_TOOL_ROUNDS {
                let _ = self.events.send(UiEvent::Note(format!(
                    "approaching the {MAX_TOOL_ROUNDS}-tool-round ceiling; asking for a final answer"
                )));
                self.session.push_message(json!({
                    "role": "user",
                    "content": format!("SYSTEM_NOTE: This turn has used {tool_rounds} of {MAX_TOOL_ROUNDS} tool rounds. Wrap up now: at most a couple more calls, then answer with what you have and what is still open.")
                }))?;
            }
            // The plan reminder is injected into the request but never stored
            // in the session. Measure that transient part once so the compaction
            // trigger, the exhaustion check and the UI meter all use the same
            // token count as the payload actually sent to the model.
            self.publish_context();
            let planned_request = self.request_messages();
            let transient_tokens = self
                .token_meter
                .messages(&planned_request)
                .saturating_sub(self.token_meter.messages(&self.session.messages));
            if let Some(outcome) = compact_if_needed(
                &self.client,
                &self.events,
                &self.cancel,
                CompactionCheck::new(
                    self.policy,
                    self.token_meter,
                    &mut self.session,
                    &mut self.compaction_gate,
                    transient_tokens,
                ),
            )
            .await
            {
                self.evicted.insert(0, outcome.note.clone());
                let exhausted = self.compaction_gate.exhausted();
                let _ = self.events.send(UiEvent::Compacted {
                    tokens_freed: outcome.tokens_freed,
                    note: outcome.note,
                });
                if exhausted {
                    let _ = self.events.send(UiEvent::Note(
                        "compaction could not free enough context — this session is full. \
                         Start a new session to continue."
                            .to_string(),
                    ));
                }
            }
            let stream_events = self.events.clone();
            let cancel = self.cancel.clone();
            // Rebuild after compaction so the payload (and the meter) reflect
            // the rewritten session rather than the pre-compaction snapshot.
            let request_messages = self.request_messages();
            let _ = self.events.send(UiEvent::ContextUsage {
                tokens: self.token_meter.messages(&request_messages),
            });
            // M11: the estimate we compared against the trigger line, paired
            // with whatever the server says it actually counted. This is the
            // only ground truth available for this endpoint's tokenizer.
            let estimated = self.token_meter.messages(&request_messages);
            // Headroom: cap this reply at the room left in the window after
            // compaction's reserve, so a long answer cannot overshoot the
            // context mid-stream. `None` when the window is unknown or the
            // room is below the usable-reply floor — see `output_cap`.
            let max_tokens = self
                .policy
                .as_ref()
                .and_then(|policy| output_cap(estimated, policy));
            let turn = self
                .client
                .chat_stream(
                    &request_messages,
                    max_tokens,
                    &cancel,
                    move |delta: &str| {
                        let _ = stream_events.send(UiEvent::Delta(delta.to_string()));
                    },
                )
                .await?;
            // Provider-reported calibration through scoville's gauge: the
            // typed report wins when the window is known and the report is
            // not silent; the raw parse covers servers whose usage shape
            // scoville does not recognize (Ollama's `prompt_eval_count`).
            let window = self.policy.as_ref().map_or(0, |policy| policy.window);
            let reported = reported_context_tokens(turn.usage.as_ref(), turn.prompt_tokens, window);
            if let Some(reported) = reported {
                self.token_meter.observe(estimated, reported);
            }

            if self.cancel.load(Ordering::Relaxed) {
                let _ = self.events.send(UiEvent::Cancelled);
                return Ok(());
            }

            let mut calls = turn.tool_calls.clone();
            // A model emitting fifty tool blocks is misbehaving, and running
            // fifty reads is not how you find that out. The overflow is named
            // and dropped, so a runaway batch costs one turn instead of fifty.
            let ceiling = fanout::MAX_BATCH;
            if calls.len() > ceiling {
                let _ = self.events.send(UiEvent::Note(format!(
                    "this turn carried {} tool calls; running the first {ceiling}",
                    calls.len()
                )));
                calls.truncate(ceiling);
            }
            if calls.is_empty() {
                // If a tool block was present but unparsable, ask the model to
                // resend a valid tool call instead of silently dropping the turn.
                if ravyra_infrastructure::llm::has_tool_block(&turn.content) && tool_rounds < 200 {
                    unparsable_tool_calls += 1;
                    // Name the actual failure. "Resend valid JSON" is useless
                    // when the JSON parsed and only the tool name was unknown:
                    // the model resends the same block, spends the budget, and
                    // trips the loop guard the retry was meant to avoid.
                    let reason =
                        ravyra_infrastructure::llm::unparsable_tool_block_reason(&turn.content);
                    self.session.push(
                        "assistant",
                        &ravyra_infrastructure::llm::text_without_thinking(&turn.content),
                    )?;
                    // The turn survives this. Ending it here threw away every tool
                    // result the model had already earned, over a formatting mistake
                    // it can usually correct once told what broke.
                    if unparsable_tool_calls > MAX_UNPARSABLE_TOOL_BLOCKS {
                        let _ = self.events.send(UiEvent::Error(
                            "model emitted an unparsable tool call repeatedly".to_string(),
                        ));
                        return Ok(());
                    }
                    // Past the retry budget the note changes shape: asking for a
                    // resend a fourth time is not a correction, it is a loop. Name
                    // the count and hand the model the way out.
                    let note = if unparsable_tool_calls > MAX_UNPARSABLE_TOOL_CALLS {
                        format!(
                            "SYSTEM_NOTE: Your tool block has failed to parse \
                             {unparsable_tool_calls} times now. {reason} Do not resend the same \
                             block. Write it differently, or answer the user directly with what \
                             you have so far."
                        )
                    } else {
                        format!(
                            "SYSTEM_NOTE: Your previous tool call did not run. {reason} Resend it \
                             as a single valid tool block, or answer the user directly."
                        )
                    };
                    self.session.push_message(json!({
                        "role": "user",
                        "content": note
                    }))?;
                    let _ = self.events.send(UiEvent::Note(format!(
                        "model emitted unparsable tool call; requesting retry \
                         {unparsable_tool_calls}/{MAX_UNPARSABLE_TOOL_BLOCKS} ({reason})"
                    )));
                    continue;
                }
                let visible = visible_reply(&turn.content);
                if visible.trim().is_empty() {
                    empty_visible_replies += 1;
                    self.session.push("assistant", "")?;
                    if empty_visible_replies > 2 {
                        let _ = self.events.send(UiEvent::Error(
                            "model produced no visible answer after multiple retries".to_string(),
                        ));
                        return Ok(());
                    }
                    self.session.push_message(json!({
                        "role": "user",
                        "content": "SYSTEM_NOTE: Your previous reply had no user-visible answer. Continue and provide the final answer (or the next tool call)."
                    }))?;
                    let _ = self.events.send(UiEvent::Note(
                        "model returned no visible answer; requesting continuation".to_string(),
                    ));
                    continue;
                }
                // Some models stop mid-task with a progress/continuation message
                // instead of the next tool call or a real final answer. When we've
                // already done tool work this turn, nudge the model to continue a
                // few times so the user doesn't have to type "continue".
                if tool_rounds > 0 && looks_incomplete_reply(&visible) && self.nudge(&visible)? {
                    let _ = self.events.send(UiEvent::Note(format!(
                        "model paused mid-task; requesting continuation ({}/{})",
                        self.nudge_count, MAX_MID_TASK_NUDGES
                    )));
                    continue;
                }
                self.session.push("assistant", &visible)?;
                // Send the reasoning along with the answer. Only tool markup is
                // dropped here: the TUI boxes a turn's thinking, and stripping
                // it in the worker would throw away the box's whole contents.
                let _ = self.events.send(UiEvent::Message {
                    content: ravyra_infrastructure::llm::text_without_tool_call(&turn.content),
                });
                return Ok(());
            }
            unparsable_tool_calls = 0;
            empty_visible_replies = 0;
            tool_rounds += 1;

            // Persist assistant turn for model context: keep tool block, strip thinking markup.
            // This is critical for the dev loop: the next model call must see the tool
            // call it issued, followed by TOOL_RESULT, or it will lose track and stop.
            let stored_turn = ravyra_infrastructure::llm::text_without_thinking(&turn.content)
                .trim()
                .to_string();
            self.session.push("assistant", &stored_turn)?;

            // Run the batch in issue order, coalescing only the runs that can
            // execute at once. `plan` splits on *consecutive* independence, not
            // pairwise: a `cd` between two reads breaks the run, because the read
            // after it has to resolve against the directory the `cd` left behind.
            let groups = fanout::plan(&calls);

            // A batch that quietly ran one call at a time looks like a bug, so
            // name what ran alone and why. Only when there was something to
            // coalesce — a single call is not a dropped parallelism.
            if calls.len() > 1 {
                let alone: Vec<String> = groups
                    .iter()
                    .filter_map(|group| {
                        let reason = group.alone?;
                        Some(format!(
                            "`{}` ran alone — {}",
                            describe_tool(&calls[group.indices[0]]),
                            reason.reason()
                        ))
                    })
                    .collect();
                if !alone.is_empty() {
                    let _ = self.events.send(UiEvent::Note(alone.join("; ")));
                }
            }

            for group in groups {
                let group_calls: Vec<Value> = group
                    .indices
                    .iter()
                    .map(|index| calls[*index].clone())
                    .collect();
                // Siblings go out at once; a lone call dispatches by itself. Both
                // answers land in `answered` in issue order, so the bookkeeping
                // below never has to know which way a call arrived.
                //
                // KNOWN TRADE-OFF: a group's work finishes before its `ToolStart`
                // events fire, so a batch reports as a burst rather than a trickle
                // and the UI goes quiet while it runs. Left alone deliberately —
                // hoisting the announcement above `run_safe` would move the cancel
                // check ahead of calls that may never run, which trades a cosmetic
                // pause for wrong Esc semantics.
                //
                // Mutations can be in a group now, so the quiet window is no longer
                // guaranteed sub-second: a batch of writes to different files runs
                // as one burst. Still the right trade — an Esc landing mid-batch
                // stops at the next clean boundary either way.
                let concurrent = group.concurrent();
                let mut answered = if concurrent {
                    fanout::run_safe(&self.tools, &group_calls)
                        .await
                        .into_iter()
                } else {
                    Vec::new().into_iter()
                };

                // `answered` is a queue in issue order, so no index is needed to
                // pick a result: popping in order *is* picking the right one.
                for pending in &group_calls {
                    let call = pending.clone();
                    let id = self.next_tool_id;
                    self.next_tool_id += 1;
                    let tool = call["tool"].as_str().unwrap_or("?").to_string();
                    let summary = describe_tool(&call);
                    let _ = self.events.send(UiEvent::ToolStart {
                        id,
                        tool: tool.clone(),
                        summary: summary.clone(),
                    });

                    let _ = self.events.send(UiEvent::ToolRunning { id });
                    // Esc that landed while the model was still streaming: stop at a
                    // clean boundary instead of executing one more mutation nobody
                    // asked for. The result is still recorded, so the transcript stays
                    // consistent and the session resumes cleanly with a new message.
                    //
                    // Pre-mutation content is captured inside the `else`, so a turn
                    // that is already cancelled costs no disk read: nothing will run,
                    // so no diff preview can be shown.
                    let (result, pre_content) = if self.cancel.load(Ordering::Relaxed) {
                        (
                            Err(anyhow::anyhow!(
                                "interrupted by Esc before `{tool}` ran — nothing was changed"
                            )),
                            None,
                        )
                    } else {
                        // Captured BEFORE the tool runs, so the diff shows real old/new
                        // instead of post-write garbage. Only `write` needs it: an `edit`
                        // diff is built from `old_string`/`new_string` in the call itself,
                        // so reading the file first was pure waste.
                        let pre_content = (tool == "write")
                            .then(|| pre_edit_content(&self.tools, &call))
                            .flatten();
                        // A whitelisted call was already answered by the fan-out above,
                        // Whether a result is already in hand depends on how the
                        // *group* ran, not on what the tool is: a lone `read` is
                        // parallel-safe but was never fanned out, so it dispatches
                        // like everything else.
                        let result = if concurrent {
                            // The group went out as one fan-out, so its answers are
                            // already here in issue order — popping is picking.
                            // It answers rather than panicking anyway: a drifted
                            // invariant should cost one bad tool result, not the
                            // session Friend is talking in.
                            answered.next().unwrap_or_else(|| {
                                Err(anyhow::anyhow!(
                                    "internal: fan-out ran out of results for `{tool}` — the \
                                 parallel-safe filter and the fan-out batch disagree"
                                ))
                            })
                        } else {
                            tools::dispatch(&mut self.tools, &call).await
                        };
                        (result, pre_content)
                    };

                    let (ok, output) = match &result {
                        Ok(value) => (
                            value["ok"].as_bool().unwrap_or(true),
                            summarize_result(value),
                        ),
                        Err(error) => (false, error.to_string()),
                    };
                    // `diff.rs` hands back a neutral `EditPreview`; the UI type is
                    // chosen here, at the event boundary, so the agent layer never
                    // depends on `tui::app`.
                    let diff = result
                        .as_ref()
                        .ok()
                        .and_then(|_| build_preview(&call, pre_content))
                        .map(|preview| ToolDiff {
                            path: preview.path,
                            old: preview.old,
                            new: preview.new,
                        });
                    // Extract the inline-display payload BEFORE the model message
                    // consumes the base64 `image` key below.
                    let image = result
                        .as_ref()
                        .ok()
                        .and_then(|value| tool_image_payload(&tool, value));
                    let _ = self.events.send(UiEvent::ToolOutput {
                        id,
                        output: if ok {
                            format_tool_result_text(&tool, &call, &output)
                        } else {
                            output
                        },
                        ok,
                        diff,
                        image,
                    });
                    // A durable store just changed, so the Recall section can move now
                    // instead of waiting for the next turn boundary. Only on success: a
                    // failed `remember` stored nothing.
                    if ok && wrote_durable_store(&tool, &call) {
                        let _ = self.events.send(UiEvent::RecallChanged);
                    }

                    // `{:#}` keeps the whole anyhow chain: the outermost context
                    // alone ("fetching <url> through Tor") hides the cause, which
                    // is the only part worth acting on.
                    let result_json = result.unwrap_or_else(
                        |error| json!({"ok": false, "error": format!("{error:#}")}),
                    );
                    self.session.push_message(tool_result_message(
                        result_json.clone(),
                        self.tools.config.model_supports_images,
                    ))?;

                    // Loop protection runs on the completed call: identical arguments
                    // are fine when the result changes (polls, edits, re-reads). Only
                    // unchanged results count as no-progress repetition.
                    match loop_guard.check(&call, &result_json) {
                        LoopVerdict::Ok => {}
                        LoopVerdict::Warn(note) => {
                            let _ = self.events.send(UiEvent::Note(note.clone()));
                            self.session.push_message(json!({
                                "role": "user",
                                "content": note
                            }))?;
                            // Stop the rest of the batch: the note asks the model to
                            // change course, so running its siblings would be doing work
                            // it is already being told not to do.
                            continue 'turn;
                        }
                        LoopVerdict::Stop(msg) => {
                            self.session.push_message(json!({
                                "role": "user",
                                "content": format!("SYSTEM_NOTE: {msg}")
                            }))?;
                            // The worker turns an Err into one UiEvent::Error and no
                            // TurnDone, so the UI stays in its error state.
                            return Err(anyhow::anyhow!(msg));
                        }
                    }

                    if self.cancel.load(Ordering::Relaxed) {
                        let _ = self.events.send(UiEvent::Cancelled);
                        return Ok(());
                    }
                }
            }

            // A clean boundary: the tool result is recorded, the loop guard
            // passed, nothing is cancelled. This is the moment a message typed
            // mid-turn can join the conversation — the next model call sees it
            // as a whole message between a result and the following request.
            self.weave_in_interjections()?;
        }
    }

    /// Mid-task continuation nudge, at most [`MAX_MID_TASK_NUDGES`] per turn.
    ///
    /// The budget is per *turn*, not per tool round. A counter reset on every
    /// tool call lets the model emit a progress update, run one tool, emit
    /// another progress update, and be nudged forever with the turn never
    /// ending. That is an endless loop in the one place the loop guard cannot
    /// see: the guard watches tool calls, and this path has none.
    fn nudge(&mut self, visible: &str) -> Result<bool> {
        if self.nudge_count >= MAX_MID_TASK_NUDGES {
            // Out of budget: the progress update stands as the turn's answer.
            return Ok(false);
        }
        self.nudge_count += 1;
        self.session.push("assistant", visible)?;
        self.session.push_message(json!({
            "role": "user",
            "content": "SYSTEM_NOTE: The task is not complete yet. Do not stop with a progress update. Continue now: make the next tool call, or provide the final completed answer."
        }))?;
        Ok(true)
    }

    /// Weave every message typed mid-turn into the running conversation.
    ///
    /// Only ever called at a clean boundary (see [`Worker::stream_rounds`]), so
    /// the user's correction arrives as a complete message between a tool
    /// result and the next model call. Each one is reported to the TUI so its
    /// staged copy leaves the queue and lands in the chat.
    fn weave_in_interjections(&mut self) -> Result<()> {
        while let Ok(content) = self.interject.try_recv() {
            self.session
                .push_message(json!({ "role": "user", "content": content }))?;
            let _ = self.events.send(UiEvent::Interjection {
                content,
                woven: true,
            });
        }
        Ok(())
    }

    /// Hand back anything typed mid-turn that never reached a boundary.
    ///
    /// The turn is over, so those messages cannot be woven in — but they must
    /// leave the inbox either way. Keeping them would deliver them a second
    /// time on the next turn; dropping them would lose what the user typed.
    /// The TUI still has them staged, so it sends them as their own turn.
    fn release_interjections(&mut self) {
        while let Ok(content) = self.interject.try_recv() {
            let _ = self.events.send(UiEvent::Interjection {
                content,
                woven: false,
            });
        }
    }
}

/// Whether a completed tool call changed a store the Recall panel counts.
///
/// `remember` always writes when it succeeds. `journal` reads as often as it
/// writes — `read_recent` is its default action — so it is matched on the action:
/// a read must not make the panel re-stat two files for nothing.
fn wrote_durable_store(tool: &str, call: &serde_json::Value) -> bool {
    match tool {
        "remember" => true,
        "journal" => call["action"].as_str().unwrap_or("read_recent") == "append",
        _ => false,
    }
}

/// The context count the meter should learn from this turn.
///
/// The provider's typed report wins when the window is known and the report
/// is not silent: `ContextGauge` encodes exactly that gate (zero window, zero
/// input tokens) and adds the cached buckets back. A server whose usage shape
/// scoville does not parse falls through to the raw metadata reader.
fn reported_context_tokens(
    usage: Option<&Usage>,
    prompt_tokens: Option<usize>,
    window: usize,
) -> Option<usize> {
    usage
        .and_then(|usage| ContextGauge::new(window as u32, usage))
        .map(|gauge| gauge.used() as usize)
        .or(prompt_tokens)
}

/// Smallest reply worth capping for. Below it the turn is a truncation
/// apology, and a window that full means compaction should have run first —
/// the right remedy there is a summary, not a 40-token answer.
const MIN_REPLY_HEADROOM: u32 = 256;

/// How many tokens this reply may use before it would push the context past
/// the usable budget.
///
/// The worker owns the numbers: only it knows how full the window is (the
/// calibrated meter) and what compaction reserves. The cap is
/// `ContextGauge::room_for` with compaction's own output reserve held back,
/// so prompt + reply stay inside `usable_budget` — the same line the
/// compaction trigger defends. `None` when the window is unknown, the
/// estimate is silent, or the room left is below the floor.
fn output_cap(estimated_prompt_tokens: usize, policy: &CompactionPolicy) -> Option<u32> {
    let window = u32::try_from(policy.window).ok()?;
    let used = u32::try_from(estimated_prompt_tokens).unwrap_or(u32::MAX);
    let usage = Usage {
        prompt_tokens: Some(used),
        ..Usage::default()
    };
    let reserve =
        u32::try_from(policy.window.saturating_sub(policy.usable_budget)).unwrap_or(u32::MAX);
    let room = ContextGauge::new(window, &usage)?.room_for(reserve);
    (room >= MIN_REPLY_HEADROOM).then_some(room)
}

#[cfg(test)]
mod tests;
