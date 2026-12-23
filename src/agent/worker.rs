//! The interactive worker: command handling and worker state.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use scoville::{AuthState, CostLedger, LoginAction};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::compaction::{self, CompactionPolicy, TokenMeter};
use crate::llm::{visible_reply, LlmClient};
use crate::models::{ModelConfig, ProviderKind, VisionMode, DEFAULT_MODEL};
use crate::session::Session;
use crate::tools;
use crate::tools::ToolContext;
use crate::tui::app::{ToolDiff, UiEvent};

use super::attach::{parse_user_attachments, resolve_image_paths};
use super::diff::{build_preview, pre_edit_content};
use super::loop_guard::{looks_incomplete_reply, LoopGuard, LoopVerdict, MAX_MID_TASK_NUDGES};
use super::prompt::system_message;
use super::summarize::{describe_tool, format_tool_result_text, summarize_result};
use super::turn::{compact_if_needed, CompactionCheck, CompactionGate};
use super::vision::{
    build_user_message, effective_user_text, tool_image_payload, tool_result_message,
};
use super::WorkerCommand;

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
    /// M11: prices this endpoint's context — the configured character weights
    /// plus the correction learned from the server's own `usage.prompt_tokens`.
    /// Uncalibrated on a server that never reports usage, where the plain
    /// heuristic stands alone.
    token_meter: TokenMeter,
    /// Session-scoped spend: every model call is priced through scoville's
    /// catalog and folded in, priced or not. Resets with the session, because
    /// a restored transcript is a different conversation's bill.
    cost_ledger: CostLedger,
    /// The most recent call's cost in USD, `None` when that call went unpriced
    /// or no call has happened yet.
    last_turn_usd: Option<f64>,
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
        token_meter: TokenMeter::new(token_profile),
        cost_ledger: CostLedger::default(),
        last_turn_usd: None,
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
    // The sidebar needs the cost state from the first frame: a zero ledger is
    // still state, and waiting for the first turn would leave the Model info
    // block silent about spend.
    let _ = worker.events.send(worker.cost_update());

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
            WorkerCommand::AuthStatus => worker.report_auth_status().await,
            WorkerCommand::Login(provider) => {
                // Clear a stale flag first: a cancel left over from an
                // interrupted turn would otherwise abort the login instantly.
                worker.reset_cancel();
                worker.run_login(provider).await;
            }
            WorkerCommand::Logout => worker.report_logout().await,
            WorkerCommand::Doctor => worker.report_doctor().await,
            WorkerCommand::Cancel => worker.cancel_turn(),
            WorkerCommand::Shutdown => break,
        }
    }
    // Review 2.1: reap every background job before exiting, or the children
    // outlive the harness reparented to init. Drop the shared Tor connection
    // here too — agent shutdown closes the one established at startup.
    worker.tools.shutdown();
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
        crate::models::warn_if_vision_unknown(cfg.vision, probe);
        self.client.set_vision_probe(probe);
        self.tools.config.vision_probe = probe;
        self.tools.config.model_supports_images =
            crate::models::resolve_image_support(cfg.vision, probe);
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
        // Reset per-session state, but keep the startup Tor connection: it is
        // owned by the agent, not by any one session.
        let tor = self.tools.take_tor();
        // … and the cancel flag. A fresh context builds its own flag; handing it
        // the worker's keeps Esc able to kill a running command after a restore.
        let cancel = self.cancel.clone();
        // M1: the old context owns real OS resources — background children and
        // the loopback SOCKS listener. Dropping it kills neither, so tear it
        // down explicitly before replacing it, or repeated restores accumulate
        // reparented jobs and orphaned ports.
        self.tools.release_session();
        self.tools = ToolContext::new(self.tools.config.clone());
        self.tools.set_cancel(cancel);
        if let Some(tor) = tor {
            self.tools.set_tor(tor);
        }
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
        // A restored transcript is a different conversation's bill: the old
        // session's spend must not leak into the new one. Report the fresh
        // zero state so the sidebar does not keep showing the previous total.
        self.cost_ledger = CostLedger::default();
        self.last_turn_usd = None;
        let _ = self.events.send(self.cost_update());
    }

    /// Snapshot the session's cost ledger as the event the sidebar draws.
    fn cost_update(&self) -> UiEvent {
        UiEvent::CostUpdate {
            session_usd: self.cost_ledger.total(),
            last_turn_usd: self.last_turn_usd,
            priced_calls: self.cost_ledger.priced_calls(),
            unpriced_calls: self.cost_ledger.unpriced_calls(),
        }
    }

    fn cancel_turn(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Report the active provider's credential state.
    async fn report_auth_status(&self) {
        match self.client.auth_status().await {
            Ok(status) => {
                let _ = self
                    .events
                    .send(UiEvent::Note(super::auth::format_auth_status(&status)));
            }
            Err(error) => {
                let _ = self.events.send(UiEvent::Error(format!(
                    "could not read auth status: {error}"
                )));
            }
        }
    }

    /// Keep checking the credential store while a device flow is open.
    ///
    /// The dialog promises the user it is waiting, and one status read taken the
    /// instant the code appears would make that a lie — nobody has typed anything
    /// yet. So this polls until the provider reports a signed-in state or the
    /// deadline passes, and says the outcome out loud exactly once.
    async fn await_device_flow(&self) {
        const DEADLINE: Duration = Duration::from_secs(600);
        const INTERVAL: Duration = Duration::from_secs(3);
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            tokio::select! {
                status = self.client.auth_status() => {
                    let logged_in = matches!(&status, Ok(found) if found.state == AuthState::LoggedIn);
                    if logged_in {
                        if let Ok(status) = status {
                            let _ = self
                                .events
                                .send(UiEvent::Note(super::auth::format_auth_status(&status)));
                        }
                        return;
                    }
                }
                _ = crate::llm::wait_for_cancel(&self.cancel) => {
                    let _ = self
                        .events
                        .send(UiEvent::Note("device flow abandoned".to_string()));
                    return;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                let _ = self.events.send(UiEvent::Note(
                    "device flow timed out — no credentials arrived".to_string(),
                ));
                return;
            }
            tokio::time::sleep(INTERVAL).await;
        }
    }

    /// Run the provider's login flow, abortable with Esc.
    ///
    /// The flow blocks on a vendor CLI plus a credential poll (up to 180s), so
    /// it is raced against the cancel flag. Without that race, Esc would be dead
    /// for the whole flow and the only escape would be killing the harness.
    /// Dropping the future is safe here: scoville spawns the CLI with
    /// `kill_on_drop`, so abandoning the flow takes the child with it.
    async fn run_login(&mut self, provider: Option<String>) {
        // A named provider is switched to *before* authenticating, so
        // `/login anthropic` is one command instead of a model-dialog detour.
        if let Some(name) = provider.as_deref() {
            if let Err(message) = self.switch_provider_for_login(name).await {
                let _ = self.events.send(UiEvent::Error(message));
                return;
            }
        }
        // Checked *after* the optional switch: `/login anthropic` from a custom
        // provider must still sign in, and that is only visible once the switch
        // has happened. A custom endpoint is pointed at a server the user
        // controls with a key they supply, so there is nothing to authenticate
        // against — saying so beats letting scoville fail with something opaque.
        if !self.client.model_config().provider.has_signin_flow() {
            let _ = self.events.send(UiEvent::Note(
                "the active provider is a custom endpoint with no login flow — set its key via \
                 /customprovider, or `/login <provider>` to sign in to a hosted one."
                    .to_string(),
            ));
            return;
        }
        let _ = self
            .events
            .send(UiEvent::Note("starting login — Esc to abandon".to_string()));
        let outcome = tokio::select! {
            result = self.client.login(super::auth::login_options()) => Some(result),
            _ = crate::llm::wait_for_cancel(&self.cancel) => None,
        };
        match outcome {
            None => {
                let _ = self.events.send(UiEvent::Note(
                    "login abandoned — no credentials were imported".to_string(),
                ));
            }
            Some(Ok(action)) => {
                // A device flow needs the URL and the code on screen *while* the
                // user types them, so it gets its own event; every other outcome
                // is just a line of text.
                let mut device_flow = false;
                match &action {
                    LoginAction::DeviceCode {
                        message,
                        verification_url,
                        user_code,
                        ..
                    } => {
                        device_flow = true;
                        let _ = self.events.send(UiEvent::DeviceCode {
                            message: message.clone(),
                            verification_url: verification_url.clone(),
                            user_code: user_code.clone(),
                        });
                    }
                    _ => {
                        let _ = self
                            .events
                            .send(UiEvent::Note(super::auth::format_login_action(&action)));
                    }
                }
                // A login that claims success is a claim; the credential store
                // is the proof. Report what scoville actually finds.
                if device_flow {
                    self.await_device_flow().await;
                } else {
                    self.report_auth_status().await;
                }
            }
            Some(Err(error)) => {
                let _ = self
                    .events
                    .send(UiEvent::Error(format!("login failed: {error}")));
            }
        }
    }

    /// Point the harness at `name`'s provider before signing in to it.
    ///
    /// The endpoint and default model come from the provider itself, so a stale
    /// localhost URL cannot follow the user to Anthropic. Returns the text to
    /// show when the name is unknown or the switch fails.
    async fn switch_provider_for_login(&mut self, name: &str) -> std::result::Result<(), String> {
        let kind = ProviderKind::from_name(name).ok_or_else(|| {
            let known = ProviderKind::all()
                .iter()
                .map(|kind| kind.label())
                .collect::<Vec<_>>()
                .join(", ");
            format!("unknown provider '{name}' — try one of: {known}")
        })?;
        if kind == self.tools.config.provider {
            return Ok(());
        }
        let mut cfg = self.tools.config.model_config();
        cfg.provider = kind;
        cfg.base_url = kind.default_base_url().to_string();
        if let Some(default) = kind.default_model() {
            cfg.model = default.to_string();
        }
        // A key belonging to the previous vendor must not follow the switch:
        // it would be sent to the new provider's endpoint.
        cfg.api_key = None;
        match self.apply_model_config(cfg).await {
            Ok(_) => {
                let _ = self
                    .events
                    .send(UiEvent::Note(format!("switched to {name}")));
                Ok(())
            }
            Err(error) => Err(format!("could not switch to {name}: {error}")),
        }
    }

    /// The config that replaces a signed-out hosted provider's.
    ///
    /// Logging out clears the credential store, but `models.yaml` still names
    /// the vendor endpoint, the vendor's model id and possibly the vendor's
    /// key — every later turn would fail against a server that no longer
    /// accepts us. The same staleness logic as a provider switch applies to all
    /// three: the endpoint returns to the local default, the model falls back
    /// to the harness default (a `claude-*` id means nothing to llama.cpp),
    /// and the key goes with the login that carried it.
    fn signed_out_reset(current: &ModelConfig) -> ModelConfig {
        let mut cfg = current.clone();
        cfg.provider = ProviderKind::OpenAiCompatible;
        cfg.base_url = ProviderKind::OpenAiCompatible
            .default_base_url()
            .to_string();
        cfg.model = DEFAULT_MODEL.to_string();
        cfg.api_key = None;
        cfg
    }

    /// Clear the active provider's credentials, then show what is left.
    ///
    /// A custom provider's credential is the key in `/customprovider`, which is
    /// configuration rather than a session — there is nothing to log out of, and
    /// clearing it would only break the endpoint.
    async fn report_logout(&mut self) {
        if !self.client.model_config().provider.has_signin_flow() {
            let _ = self.events.send(UiEvent::Note(
                "the active provider is a custom endpoint — its key lives in /customprovider and \
                 is not a login session."
                    .to_string(),
            ));
            return;
        }
        // The state *before* the call decides whether a sign-out was needed at
        // all. A provider that is already signed out is not a failure waiting to
        // happen: scoville's `logout` shells out to `claude auth logout`, and
        // with no CLI installed that errors even though there was nothing to
        // clear. Reading first turns that into a plain "nothing to do".
        let before = self
            .client
            .auth_status()
            .await
            .ok()
            .map(|status| status.state);
        let report = super::auth::classify_logout(before, self.client.logout().await);
        let _ = self
            .events
            .send(UiEvent::Note(super::auth::format_logout_report(&report)));
        // Clearing the credential store leaves the vendor's endpoint, model id
        // and key sitting in `models.yaml` — stale config that fails every
        // later turn. Fall back to the local default setup so the harness
        // keeps working; a logout with nothing to clear changes nothing.
        if !matches!(report, super::auth::LogoutReport::AlreadyClear) {
            let cfg = Self::signed_out_reset(&self.tools.config.model_config());
            let endpoint = cfg.base_url.clone();
            match self.apply_model_config(cfg).await {
                Ok(_) => {
                    let _ = self.events.send(UiEvent::Note(format!(
                        "back to the local default endpoint {endpoint}"
                    )));
                }
                Err(error) => {
                    let _ = self.events.send(UiEvent::Error(format!(
                        "signed out, but could not restore the local defaults: {error}"
                    )));
                }
            }
        }
        // Always re-read: the outcome above says what we asked for, this says
        // what is actually left in the credential store.
        self.report_auth_status().await;
    }

    /// Probe the endpoint, the well-known local backends and the vendor CLI at
    /// once, and report all three.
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
        let (endpoint, backends, cli) = tokio::join!(
            self.client.fetch_models(&never),
            scoville::providers::discover_local_backends(),
            scoville::providers::copilot_cli_version(None),
        );

        let mut report =
            super::doctor::format_header(cfg.provider.label(), &cfg.model, &cfg.base_url);
        report.push('\n');
        report.push_str(&super::doctor::format_endpoint(&endpoint));
        report.push('\n');
        report.push_str(&super::doctor::format_local_backends(&backends));
        // The vendor CLI only means something for the providers that shell out to
        // one; "copilot cli: not found" is noise to someone pointed at Ollama.
        if matches!(
            cfg.provider,
            crate::models::ProviderKind::Copilot | crate::models::ProviderKind::CopilotCli
        ) {
            report.push('\n');
            report.push_str(&super::doctor::format_copilot_cli(&cli));
        }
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

    /// Messages for the next model call: the session plus a transient
    /// `<plan_reminder>` while planning mode is on. The reminder is never
    /// appended to the session, so the JSONL transcript stays clean.
    fn request_messages(&self) -> Vec<Value> {
        let mut messages = self.session.messages.clone();
        if !self.plan_mode {
            return messages;
        }
        let plan_file = crate::plan::load(&self.tools.config.workdir).ok().flatten();
        messages.push(json!({
            "role": "user",
            "content": crate::plan::reminder(plan_file.as_deref()),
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
    /// No artificial round limit: the loop runs until the model answers,
    /// the user cancels, or an error occurs.
    async fn stream_rounds(&mut self) -> Result<()> {
        let mut empty_visible_replies = 0usize;
        let mut tool_rounds = 0usize;
        let mut loop_guard = LoopGuard::default();
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                let _ = self.events.send(UiEvent::Cancelled);
                return Ok(());
            }
            // The plan reminder is injected into the request but never stored
            // in the session. Measure that transient part once so the compaction
            // trigger, the exhaustion check and the UI meter all use the same
            // token count as the payload actually sent to the model.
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
            let turn = self
                .client
                .chat_stream(&request_messages, &cancel, move |delta: &str| {
                    let _ = stream_events.send(UiEvent::Delta(delta.to_string()));
                })
                .await?;
            if let Some(reported) = turn.prompt_tokens {
                self.token_meter.observe(estimated, reported);
            }

            // alpha.7: price this call and fold it into the session ledger.
            // Recorded before the cancel check: the tokens were spent even if
            // Esc killed the turn right after the stream ended.
            self.last_turn_usd = turn.turn_cost.as_ref().map(|cost| cost.total);
            self.cost_ledger.record(turn.turn_cost);
            let _ = self.events.send(self.cost_update());

            if self.cancel.load(Ordering::Relaxed) {
                let _ = self.events.send(UiEvent::Cancelled);
                return Ok(());
            }

            let Some(call) = turn.tool_call else {
                // If a tool block was present but unparsable, ask the model to
                // resend a valid tool call instead of silently dropping the turn.
                if crate::llm::has_tool_block(&turn.content) && tool_rounds < 200 {
                    empty_visible_replies += 1;
                    self.session.push(
                        "assistant",
                        &crate::llm::text_without_thinking(&turn.content),
                    )?;
                    if empty_visible_replies > 2 {
                        let _ = self.events.send(UiEvent::Error(
                            "model emitted an unparsable tool call repeatedly".to_string(),
                        ));
                        return Ok(());
                    }
                    self.session.push_message(json!({
                        "role": "user",
                        "content": "SYSTEM_NOTE: Your previous message contained a tool call that could not be parsed. Resend the tool call as a single valid ```tool JSON block, or answer the user directly."
                    }))?;
                    let _ = self.events.send(UiEvent::Note(
                        "model emitted unparsable tool call; requesting retry".to_string(),
                    ));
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
                    content: crate::llm::text_without_tool_call(&turn.content),
                });
                return Ok(());
            };
            empty_visible_replies = 0;
            tool_rounds += 1;

            // Persist assistant turn for model context: keep tool block, strip thinking markup.
            // This is critical for the dev loop: the next model call must see the tool
            // call it issued, followed by TOOL_RESULT, or it will lose track and stop.
            let stored_turn = crate::llm::text_without_thinking(&turn.content)
                .trim()
                .to_string();
            self.session.push("assistant", &stored_turn)?;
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
                (tools::dispatch(&mut self.tools, &call).await, pre_content)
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

            let result_json =
                result.unwrap_or_else(|error| json!({"ok": false, "error": error.to_string()}));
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
                    continue;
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

#[cfg(test)]
mod tests {
    use super::super::prompt::init_session;
    use super::super::turn::{settle_compaction, CompactionGate};
    use super::*;
    use crate::agent::testutil::{no_interjections, temp_config, CONTRACT_VALID_SUMMARY};
    use crate::compaction::{compact_session, count_tokens, CompactionOutcome};
    use std::sync::atomic::AtomicU32;
    use std::sync::Arc;

    use crate::llm::LlmClient;
    use crate::tools::ToolContext;
    use serde_json::json;

    /// A `/logout` must not leave the vendor's endpoint, model id or key
    /// behind in the saved config: they are stale the moment the credential
    /// store is cleared, and every later turn would fail against them.
    #[test]
    fn signing_out_restores_the_local_default_setup() {
        let mut stale = ModelConfig::new(
            "https://api.anthropic.com",
            "claude-sonnet-4-5",
            crate::models::ThinkingMode::Off,
        );
        stale.provider = ProviderKind::Anthropic;
        stale.api_key = Some("sk-ant-secret".to_string());

        let reset = Worker::signed_out_reset(&stale);

        assert_eq!(reset.provider, ProviderKind::OpenAiCompatible);
        assert_eq!(reset.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(reset.model, DEFAULT_MODEL);
        assert_eq!(reset.api_key, None, "the old vendor key must not survive");
    }

    /// M1: a restore must tear down the outgoing context's OS resources.
    /// Dropping a `Child` does not kill the process, so without an explicit
    /// teardown every `/sessions` switch leaves a job reparented to init.
    #[test]
    fn restoring_session_reaps_jobs_and_stops_relay() {
        let (config, _dir) = temp_config();
        let (events, _received) = mpsc::unbounded_channel();
        let mut worker = Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: CompactionGate::default(),
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject: no_interjections(),
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
            cost_ledger: CostLedger::default(),
            last_turn_usd: None,
        };

        // Spawned the way the bash tool spawns: its own process group, so this
        // exercises the group kill rather than falling through to `child.kill()`.
        let mut command = std::process::Command::new("sleep");
        tools::own_process_group(&mut command);
        let child = command
            .arg("30")
            .spawn()
            .expect("spawning the background job");
        let pid = child.id() as i32;
        worker.tools.jobs.insert(
            "job-1".to_string(),
            tools::JobRecord {
                command: "sleep 30".to_string(),
                child,
                out_path: _dir.join("job-1.out"),
            },
        );

        let mut restored = Session::new(&config).unwrap();
        restored.push("user", "switch me").unwrap();
        worker.restore_session(restored);

        assert!(worker.tools.jobs.is_empty(), "the old job registry is gone");
        // Give the signal a moment to land, then confirm the process is dead.
        std::thread::sleep(std::time::Duration::from_millis(300));
        // `kill(pid, 0)` probes liveness without sending a signal. Probing the
        // pid directly, not the group: after `child.wait()` reaps it the pid is
        // gone either way, so this pins "the job died" — it does *not* by itself
        // prove the whole group was signalled.
        // SAFETY: `kill` is async-signal-safe; signal 0 performs error checking
        // only and delivers nothing.
        let alive = unsafe { libc::kill(pid, 0) == 0 };
        assert!(!alive, "job {pid} must not survive the restore");
    }

    #[tokio::test]
    async fn toggling_plan_mode_refreshes_the_context_meter() {
        let (config, _dir) = temp_config();
        let (commands, cmd_rx) = mpsc::unbounded_channel();
        let (events, mut received) = mpsc::unbounded_channel();
        let handle = tokio::spawn(worker(
            LlmClient::new(config.clone()),
            ToolContext::new(config.clone()),
            init_session(&config).unwrap(),
            32_768,
            WorkerPorts {
                commands: cmd_rx,
                events,
                interject: no_interjections(),
            },
            Arc::new(AtomicBool::new(false)),
        ));
        commands.send(WorkerCommand::SetPlanMode(true)).unwrap();
        commands.send(WorkerCommand::Shutdown).unwrap();
        handle.await.unwrap();

        let mut usages = Vec::new();
        while let Ok(event) = received.try_recv() {
            if let UiEvent::ContextUsage { tokens } = event {
                usages.push(tokens);
            }
        }
        assert_eq!(usages.len(), 2, "startup and plan-toggle measurements");
        assert!(
            usages[1] > usages[0],
            "the reminder is part of the next request: {:?}",
            usages
        );
    }

    #[test]
    fn restoring_a_session_resets_the_compaction_gate_and_reports_usage() {
        let (config, _dir) = temp_config();
        let (events, mut received) = mpsc::unbounded_channel();
        let mut worker = Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: {
                let mut gate = CompactionGate::default();
                gate.give_up();
                gate
            },
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject: no_interjections(),
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
            cost_ledger: CostLedger::default(),
            last_turn_usd: None,
        };
        assert!(worker.compaction_gate.exhausted(), "gate starts exhausted");

        let mut restored = Session::new(&config).unwrap();
        restored.push("user", "hello again").unwrap();
        worker.restore_session(restored);

        assert!(
            !worker.compaction_gate.exhausted(),
            "a different session must compact normally"
        );
        assert!(
            received
                .try_recv()
                .is_ok_and(|event| matches!(event, UiEvent::Note(_))),
            "restore note is still sent"
        );
        assert!(
            matches!(received.try_recv(), Ok(UiEvent::ContextUsage { tokens }) if tokens > 0),
            "the UI gets the real size of the restored request"
        );
    }

    /// Review Bug 1: a compaction that leaves usage at the trigger line must
    /// close the gate, so the tool loop stops paying for summarizer calls that
    /// free nothing. Before, the trigger re-fired every round, forever.
    #[tokio::test]
    async fn compaction_stops_when_it_cannot_free_enough() {
        let (config, dir) = temp_config();
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let mut session = init_session(&config).unwrap();
        // A system prompt that alone sits above the trigger line: no summary can
        // shrink it, so every compaction is a no-op and the trigger re-fires.
        // Sized through the estimator itself, so this fixture does not break
        // when the token costing changes.
        let sample = "x".repeat(1_000);
        let sample_tokens = compaction::estimate_tokens(&sample);
        let huge = sample.repeat((policy.trigger_hi + 1).div_ceil(sample_tokens));
        assert!(
            compaction::estimate_tokens(&huge) > policy.trigger_hi,
            "the fixture must actually sit above the trigger line"
        );
        session.messages[0]["content"] = json!(huge);
        session.push("user", "keep going").unwrap();
        session.push("assistant", "ok").unwrap();
        let mut gate = CompactionGate::default();
        let transcript = dir.join("session.jsonl");

        // The summarizer counts its calls: a looping implementation would be
        // called once per round.
        let calls = AtomicU32::new(0);
        let mut rounds_without_compaction = 0usize;
        for _round in 0..5 {
            if gate.exhausted() {
                rounds_without_compaction += 1;
                continue;
            }
            if !policy.should_compact(count_tokens(&session.messages)) {
                rounds_without_compaction += 1;
                continue;
            }
            let outcome = compact_session(
                &mut compaction::SessionView {
                    transcript_path: &transcript,
                    messages: &mut session.messages,
                },
                &policy,
                |_prompt: String| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Ok(CONTRACT_VALID_SUMMARY.to_string()))
                },
            )
            .await
            .unwrap();
            let settled =
                settle_compaction(policy, count_tokens(&session.messages), &mut gate, outcome);
            assert!(
                settled
                    .note
                    .contains("compaction disabled for this session"),
                "the outcome says the session is full: {}",
                settled.note
            );
        }

        assert!(
            calls.load(Ordering::SeqCst) <= 1,
            "at most one summarizer call, not one per round (zero when there is no new history to summarise)"
        );
        assert!(gate.exhausted(), "the gate is closed");
        assert_eq!(
            rounds_without_compaction, 4,
            "rounds 2..5 skip the pipeline"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A compaction that *does* get under the trigger line leaves the gate open,
    /// so later compactions still happen.
    #[test]
    fn compaction_that_helps_keeps_the_gate_open() {
        let policy = CompactionPolicy::for_window(131_072).unwrap();
        let mut gate = CompactionGate::default();
        let below = vec![json!({"role": "user", "content": "small"})];
        let outcome = settle_compaction(
            policy,
            count_tokens(&below),
            &mut gate,
            CompactionOutcome {
                tokens_freed: 5_000,
                note: "llm summary".to_string(),
            },
        );
        assert!(!gate.exhausted());
        assert_eq!(outcome.tokens_freed, 5_000);
        assert!(
            !outcome.note.contains("disabled"),
            "no give-up note: {}",
            outcome.note
        );
    }
    /// M3: an attachment error must not swallow the user's message. The TUI has
    /// already rendered it, so the transcript needs a plain-text copy or the
    /// model and any later `/sessions` restore never see the request.
    #[tokio::test]
    async fn image_validation_failure_still_persists_user_text() {
        let (config, dir) = temp_config();
        let shot = dir.join("shot.png");
        std::fs::write(&shot, b"not really a png").unwrap();
        let (events, _received) = mpsc::unbounded_channel();
        let mut worker = Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: CompactionGate::default(),
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject: no_interjections(),
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
            cost_ledger: CostLedger::default(),
            last_turn_usd: None,
        };
        worker.tools.config.model_supports_images = false;

        worker.run_turn("compare @shot.png for me").await.unwrap();

        let last = worker.session.messages.last().unwrap();
        let content = last["content"].as_str().unwrap();
        assert_eq!(last["role"], json!("user"));
        assert!(content.contains("compare"), "prose was lost: {content}");
        assert!(content.contains("attachment not sent"), "{content}");
    }

    /// Read a request's headers and declared body, then discard both.
    async fn drain_request(socket: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buffer[..end]).to_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buffer.len() >= end + 4 + length {
                    return String::from_utf8_lossy(&buffer[end + 4..end + 4 + length]).to_string();
                }
            }
            match tokio::time::timeout(
                std::time::Duration::from_millis(500),
                socket.read(&mut chunk),
            )
            .await
            {
                Ok(Ok(0)) | Err(_) => return String::from_utf8_lossy(&buffer).to_string(),
                Ok(Ok(read)) => buffer.extend_from_slice(&chunk[..read]),
                Ok(Err(_)) => return String::from_utf8_lossy(&buffer).to_string(),
            }
        }
    }

    /// Request bodies a stub server recorded, shared with the test that asserts
    /// on them.
    type RecordedRequests = Arc<std::sync::Mutex<Vec<String>>>;

    /// A server that answers one tool call, then prose: exactly one tool round.
    ///
    /// Interjection tests need the real tool loop. The boundary they exercise is
    /// *inside* `stream_rounds`, so no unit-level call to
    /// [`Worker::weave_in_interjections`] can reach it — and a test that calls
    /// the helper directly would still pass if the call site were deleted.
    ///
    /// Every request body is recorded, because the claim worth testing is what
    /// the *next model call* carried, not merely that the session changed.
    async fn tool_then_answer_server(target: &str) -> (String, RecordedRequests) {
        use tokio::io::AsyncWriteExt;

        let first =
            format!("<tool_call>{{\"tool\": \"read\", \"file_path\": \"{target}\"}}</tool_call>");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        let recorded: RecordedRequests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let serving = Arc::clone(&recorded);
        tokio::spawn(async move {
            let mut round = 0;
            loop {
                let Ok((mut socket, _peer)) = listener.accept().await else {
                    return;
                };
                let body = drain_request(&mut socket).await;
                serving.lock().unwrap().push(body);
                let content = if round == 0 {
                    first.clone()
                } else {
                    "done".to_string()
                };
                round += 1;
                let payload = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"choices": [{"delta": {"content": content}}]})
                );
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                );
                if socket.write_all(head.as_bytes()).await.is_err()
                    || socket.write_all(payload.as_bytes()).await.is_err()
                {
                    return;
                }
                let _ = socket.shutdown().await;
                if round > 1 {
                    return;
                }
            }
        });
        (format!("http://{addr}"), recorded)
    }

    /// The real fix: a message typed mid-turn joins the conversation *during* the
    /// turn, not after it.
    ///
    /// The stub server records every request body, so this asserts the claim that
    /// was actually broken — that the *next model call* carried the user's
    /// correction. Checking only the session would pass even if the model never
    /// saw it, which is the whole point of the fix.
    #[tokio::test]
    async fn a_message_typed_mid_turn_is_woven_in_before_the_next_model_call() {
        let (config, dir) = temp_config();
        let target = dir.join("notes.txt");
        std::fs::write(&target, "hello").unwrap();
        let (base, recorded) = tool_then_answer_server(target.to_str().unwrap()).await;

        let mut config = config;
        config.base_url = base;
        config.model = "stub-model".to_string();

        let (interject_tx, interject) = mpsc::unbounded_channel();
        let (events, mut received) = mpsc::unbounded_channel();
        let mut worker = Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: CompactionGate::default(),
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject,
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
            cost_ledger: CostLedger::default(),
            last_turn_usd: None,
        };

        // Typed while the turn is running, before any tool has finished.
        interject_tx
            .send("actually, ignore the file".to_string())
            .unwrap();
        worker.run_turn("read the notes").await.unwrap();

        // The model made two calls: the tool round and the final answer.
        let bodies = recorded.lock().unwrap();
        assert_eq!(bodies.len(), 2, "expected one tool round plus the answer");
        assert!(
            !bodies[0].contains("actually, ignore the file"),
            "the first call predates the interruption"
        );
        assert!(
            bodies[1].contains("actually, ignore the file"),
            "the model answered without ever seeing the interruption: {}",
            bodies[1]
        );
        drop(bodies);

        // … and the UI is told, so the staged copy leaves the queue.
        let mut told = false;
        while let Ok(event) = received.try_recv() {
            told |= matches!(event, UiEvent::Interjection { woven: true, .. });
        }
        assert!(told, "the TUI must hear that the message was woven in");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A server that never stops: tool call, progress update, tool call, …
    ///
    /// The model alternates a tool round with "let me look further", so it never
    /// produces a real final answer. Every tool call reads a *different* file on
    /// purpose — identical repeats would trip `LoopGuard` and stop the turn for
    /// the wrong reason, hiding the nudge budget this test is about.
    async fn progress_forever_server(dir: &std::path::Path) -> String {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        let dir = dir.to_path_buf();
        tokio::spawn(async move {
            let mut round = 0u32;
            loop {
                let Ok((mut socket, _peer)) = listener.accept().await else {
                    return;
                };
                let _body = drain_request(&mut socket).await;
                let content = if round.is_multiple_of(2) {
                    let path = dir.join(format!("probe{round}.txt"));
                    std::fs::write(&path, "data").ok();
                    format!(
                        "<tool_call>{{\"tool\": \"read\", \"file_path\": \"{}\"}}</tool_call>",
                        path.display()
                    )
                } else {
                    "Let me look further into this.".to_string()
                };
                round += 1;
                let payload = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"choices": [{"delta": {"content": content}}]})
                );
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                );
                if socket.write_all(head.as_bytes()).await.is_err()
                    || socket.write_all(payload.as_bytes()).await.is_err()
                {
                    return;
                }
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    /// The nudge budget is per turn, so a model that keeps announcing progress
    /// gets nudged `MAX_MID_TASK_NUDGES` times and then has to be believed.
    ///
    /// This is an endless loop the loop guard cannot see: the guard watches tool
    /// calls, and the nudged replies carry none. When the counter reset on every
    /// tool round, this server held the turn open forever — the worker would keep
    /// asking "is the task complete?" for a task that never completed. The
    /// timeout is the assertion that matters: without the fix this test hangs
    /// instead of failing.
    #[tokio::test]
    async fn a_model_that_only_announces_progress_is_nudged_a_bounded_number_of_times() {
        let (config, dir) = temp_config();
        let base = progress_forever_server(&dir).await;

        let mut config = config;
        config.base_url = base;
        config.model = "stub-model".to_string();

        let (events, mut received) = mpsc::unbounded_channel();
        let mut worker = Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: CompactionGate::default(),
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject: no_interjections(),
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
            cost_ledger: CostLedger::default(),
            last_turn_usd: None,
        };

        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            worker.run_turn("keep going"),
        )
        .await
        .expect("the turn must end: an endless progress-update loop never returns")
        .unwrap();

        // Exactly the budget spent, then the progress update stands as the answer.
        assert_eq!(
            worker.nudge_count, MAX_MID_TASK_NUDGES,
            "the nudge budget must be spent exactly once per turn"
        );

        let mut nudges = 0;
        while let Ok(event) = received.try_recv() {
            if let UiEvent::Note(note) = event {
                if note.contains("requesting continuation") {
                    nudges += 1;
                }
            }
        }
        assert_eq!(
            nudges, MAX_MID_TASK_NUDGES,
            "the TUI must see exactly {MAX_MID_TASK_NUDGES} continuation nudges"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
