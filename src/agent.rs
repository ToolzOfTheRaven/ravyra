//! The agent loop: prompt -> model -> tool calls -> results -> repeat.
//!
//! The interactive TUI drives the worker through `WorkerCommand`s; all
//! progress is streamed back as `UiEvent`s. Side-effectful tools pause for
//! approval; `Cancel` interrupts mid-stream or mid-approval.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use base64::Engine as _;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

use crate::compaction::{
    self, compact_session, count_tokens, CompactionOutcome, CompactionPolicy, SessionView,
};
use crate::config::Config;
use crate::llm::{text_without_tool_call, tool_args_summary_of, LlmClient};
use crate::models::ModelConfig;
use crate::prompt::system_prompt;
use crate::session::Session;
use crate::tools;
use crate::tools::ToolContext;
use crate::ui::app::{ToolDiff, UiEvent};

const MAX_TOOL_ROUNDS: usize = 25;

/// Commands the TUI sends to the background agent worker.
pub enum WorkerCommand {
    /// Start (or queue) a user turn.
    Message(String),
    /// The user's answer to a pending approval request.
    Approval(ApprovalDecision),
    /// Apply and persist a new local model configuration.
    SetModel(ModelConfig),
    /// Replace the live session with a saved transcript for this workdir.
    RestoreSession(Session),
    /// Fetch available models from the configured local inference server.
    ListModels,
    /// Interrupt the running turn; partial output is kept.
    Cancel,
    /// Stop the worker and exit.
    Shutdown,
}

/// The user's answer to an approval modal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ApprovalDecision {
    Approve,
    ApproveAlways,
    Reject,
}

/// Run one conversation: single message (one-shot) or interactive TUI.
pub async fn run(config: Config) -> Result<()> {
    match config.initial_message.clone() {
        Some(message) => one_shot(config, message).await,
        None => crate::tui::run_tui(config).await,
    }
}

/// Buffered single-shot mode: print the final answer and exit.
async fn one_shot(config: Config, message: String) -> Result<()> {
    let client = LlmClient::new(config.clone());
    let mut session = init_session(&config)?;
    session.push("user", &message)?;
    let mut ctx = tools::ToolContext::new(config);
    // One-shot never probes the server, so the window comes from the env
    // override or the conservative fallback.
    let policy = CompactionPolicy::for_window(compaction::resolve_context_window(None));
    conversation_loop(&client, &mut ctx, &mut session, policy).await
}

/// The system message for a session: persona + current tool schemas.
fn system_message(config: &Config) -> Value {
    json!({
        "role": "system",
        "content": format!(
            "{}\n\nAvailable tools:\n{}{}",
            system_prompt(&config.settings),
            tools::tool_schemas(),
            image_capability_note(config)
        ),
    })
}

/// Note about multimodal image input so the model knows how to use it.
fn image_capability_note(config: &Config) -> String {
    if !config.model_supports_images {
        return String::new();
    }
    "\n\nImage input: enabled for this model. The user can attach local images by including image paths (e.g. @/path/to/image.png or a plain path). Attached images are sent to the model as vision inputs; analyze them directly when present.".to_string()
}

/// Create a session seeded with the system prompt + tool schemas.
pub fn init_session(config: &Config) -> Result<Session> {
    let mut session = Session::new(config)?;
    session.messages.push(system_message(config));
    Ok(session)
}

/// Shared state for one interactive worker lifetime.
struct Worker {
    client: LlmClient,
    tools: ToolContext,
    session: Session,
    /// Compaction policy for the context window; `None` when the window is
    /// too small for the margin math (compaction disabled, doc §5.8).
    policy: Option<CompactionPolicy>,
    events: mpsc::UnboundedSender<UiEvent>,
    cancel: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
    /// Tools the user approved with "always this session".
    always_approved: Vec<String>,
    /// Messages that arrived while a turn was running.
    inbox: VecDeque<String>,
    next_tool_id: u64,
}

/// Background agent task: owns the session, streams events to the TUI.
pub async fn worker(
    client: LlmClient,
    config: Config,
    session: Session,
    context_window: usize,
    mut commands: mpsc::UnboundedReceiver<WorkerCommand>,
    events: mpsc::UnboundedSender<UiEvent>,
) {
    let mut worker = Worker {
        client,
        tools: ToolContext::new(config),
        session,
        policy: CompactionPolicy::for_window(context_window),
        events,
        cancel: Arc::new(AtomicBool::new(false)),
        notify: Arc::new(tokio::sync::Notify::new()),
        always_approved: Vec::new(),
        inbox: VecDeque::new(),
        next_tool_id: 1,
    };

    while let Some(command) = commands.recv().await {
        match command {
            WorkerCommand::Message(text) => {
                worker.reset_cancel();
                let outcome = worker.run_turn(&text, &mut commands).await;
                match outcome {
                    Ok(()) => {
                        let _ = worker.events.send(UiEvent::TurnDone);
                        // Drain messages that queued up during the turn.
                        while let Some(next) = worker.inbox.pop_front() {
                            worker.reset_cancel();
                            if worker.run_turn(&next, &mut commands).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        let _ = worker.events.send(UiEvent::Error(error.to_string()));
                    }
                }
            }
            WorkerCommand::SetModel(cfg) => match worker.apply_model_config(cfg).await {
                Ok(cfg) => {
                    let _ = worker.events.send(UiEvent::ModelChanged(cfg.clone()));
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
            WorkerCommand::RestoreSession(session) => worker.restore_session(session),
            WorkerCommand::ListModels => match worker.client.fetch_models().await {
                Ok(models) if models.is_empty() => {
                    let _ = worker.events.send(UiEvent::Note(
                        "no models reported by server (GET /models returned empty list)"
                            .to_string(),
                    ));
                }
                Ok(models) => {
                    let mut lines = String::from(
                        "available local models:
",
                    );
                    for (i, m) in models.iter().take(50).enumerate() {
                        lines.push_str(&format!(
                            "  {}. {}
",
                            i + 1,
                            m
                        ));
                    }
                    if models.len() > 50 {
                        lines.push_str(&format!("  … and {} more", models.len() - 50));
                    }
                    let _ = worker
                        .events
                        .send(UiEvent::Note(lines.trim_end().to_string()));
                }
                Err(error) => {
                    let _ = worker
                        .events
                        .send(UiEvent::Error(format!("failed to list models: {error}")));
                }
            },
            WorkerCommand::Cancel => worker.cancel_turn(),
            WorkerCommand::Approval(_) => {}
            WorkerCommand::Shutdown => break,
        }
    }
}

impl Worker {
    fn reset_cancel(&mut self) {
        self.cancel.store(false, Ordering::Relaxed);
    }

    async fn apply_model_config(&mut self, cfg: ModelConfig) -> Result<ModelConfig> {
        // Persist in config/home and update runtime client + tool context config.
        self.tools.config.apply_model_config(&cfg)?;
        self.client.set_model_config(&cfg);
        Ok(self.client.model_config())
    }

    /// Swap in a saved transcript and re-seed the system message with the
    /// current persona/tool schemas (a restored file contains only the
    /// conversation messages). Approvals and tool ids start fresh.
    fn restore_session(&mut self, mut session: Session) {
        session
            .messages
            .retain(|message| message["role"] != json!("system"));
        session
            .messages
            .insert(0, system_message(&self.tools.config));
        let note = format!("session restored: {}", session.id());
        self.session = session;
        self.next_tool_id = 1;
        self.always_approved.clear();
        let _ = self.events.send(UiEvent::Note(note));
    }

    fn cancel_turn(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.notify.notify_waiters();
    }

    /// One full turn: stream the model, run approved tools, repeat.
    /// `commands` stays reachable so approvals/cancels are not missed
    /// while the turn is mid-flight.
    async fn run_turn(
        &mut self,
        text: &str,
        commands: &mut mpsc::UnboundedReceiver<WorkerCommand>,
    ) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            let _ = self.events.send(UiEvent::Cancelled);
            return Ok(());
        }
        let (user_text, image_paths) = parse_user_attachments(text);
        let image_paths = match resolve_image_paths(&self.tools.config, &image_paths) {
            Ok(paths) => paths,
            Err(error) => {
                let _ = self.events.send(UiEvent::Error(error.to_string()));
                return Ok(());
            }
        };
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
                return Ok(());
            }
        };
        self.session.push_message(message)?;
        self.streaming_conversation(commands).await
    }

    /// Tool loop with streaming: deltas go to the UI as they arrive.
    async fn streaming_conversation(
        &mut self,
        commands: &mut mpsc::UnboundedReceiver<WorkerCommand>,
    ) -> Result<()> {
        for _ in 0..MAX_TOOL_ROUNDS {
            if self.cancel.load(Ordering::Relaxed) {
                let _ = self.events.send(UiEvent::Cancelled);
                return Ok(());
            }
            if let Some(outcome) =
                compact_if_needed(&self.client, &self.cancel, self.policy, &mut self.session).await
            {
                let _ = self.events.send(UiEvent::Compacted {
                    tokens_freed: outcome.tokens_freed,
                    note: outcome.note,
                });
            }
            let stream_events = self.events.clone();
            let cancel = self.cancel.clone();
            let turn = self
                .client
                .chat_stream(&self.session.messages, &cancel, move |delta: &str| {
                    let _ = stream_events.send(UiEvent::Delta(delta.to_string()));
                })
                .await?;

            if self.cancel.load(Ordering::Relaxed) {
                let _ = self.events.send(UiEvent::Cancelled);
                return Ok(());
            }

            let Some(call) = turn.tool_call else {
                self.session.push("assistant", &turn.content)?;
                let visible = text_without_tool_call(&turn.content);
                if !visible.trim().is_empty() {
                    let _ = self.events.send(UiEvent::Message { content: visible });
                }
                return Ok(());
            };

            self.session.push("assistant", &turn.content)?;
            let id = self.next_tool_id;
            self.next_tool_id += 1;
            let tool = call["tool"].as_str().unwrap_or("?").to_string();
            let summary = describe_tool(&call);
            let _ = self.events.send(UiEvent::ToolStart {
                id,
                tool: tool.clone(),
                summary: summary.clone(),
            });

            // Capture pre-mutation content BEFORE the tool runs, so the TUI
            // diff shows real old/new instead of post-write garbage.
            let pre_content = pre_edit_content(&self.tools.config, &call);
            let result = self
                .run_tool_with_approval(&call, id, &tool, &summary, commands)
                .await;

            let (ok, output) = match &result {
                Ok(value) => (
                    value["ok"].as_bool().unwrap_or(true),
                    summarize_result(value),
                ),
                Err(error) => (false, error.to_string()),
            };
            let diff = result
                .as_ref()
                .ok()
                .and_then(|_| build_diff(&call, pre_content));
            let _ = self.events.send(UiEvent::ToolOutput {
                id,
                output,
                ok,
                diff,
            });

            let result_json =
                result.unwrap_or_else(|error| json!({"ok": false, "error": error.to_string()}));
            self.session.messages.push(json!({
                "role": "user",
                "content": format!("TOOL_RESULT: {result_json}"),
            }));

            if self.cancel.load(Ordering::Relaxed) {
                let _ = self.events.send(UiEvent::Cancelled);
                return Ok(());
            }
        }
        anyhow::bail!("agent exceeded {MAX_TOOL_ROUNDS} tool rounds")
    }

    /// Dispatch a tool, gating side-effectful ones behind the approval modal.
    async fn run_tool_with_approval(
        &mut self,
        call: &Value,
        id: u64,
        tool: &str,
        summary: &str,
        commands: &mut mpsc::UnboundedReceiver<WorkerCommand>,
    ) -> Result<Value> {
        let needs_approval =
            tools::is_side_effectful(tool) && !self.always_approved.iter().any(|t| t == tool);
        if !needs_approval {
            let _ = self.events.send(UiEvent::ToolRunning { id });
            return tools::dispatch(&mut self.tools, call).await;
        }

        let _ = self.events.send(UiEvent::ApprovalRequest {
            id,
            tool: tool.to_string(),
            summary: summary.to_string(),
        });
        match self.await_approval(commands).await {
            ApprovalDecision::Approve => {
                let _ = self.events.send(UiEvent::ToolRunning { id });
                tools::dispatch(&mut self.tools, call).await
            }
            ApprovalDecision::ApproveAlways => {
                self.always_approved.push(tool.to_string());
                let _ = self.events.send(UiEvent::ToolRunning { id });
                tools::dispatch(&mut self.tools, call).await
            }
            ApprovalDecision::Reject => Ok(json!({"ok": false, "error": "rejected by user"})),
        }
    }

    /// Wait for an approval decision, noticing cancels and shutdowns.
    async fn await_approval(
        &mut self,
        commands: &mut mpsc::UnboundedReceiver<WorkerCommand>,
    ) -> ApprovalDecision {
        let notify = self.notify.clone();
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(WorkerCommand::Approval(decision)) => return decision,
                    Some(WorkerCommand::Message(text)) => {
                        self.inbox.push_back(text);
                    }
                    Some(WorkerCommand::SetModel(_))
                    | Some(WorkerCommand::RestoreSession(_))
                    | Some(WorkerCommand::ListModels) => {
                        // Ignore config/restore commands while waiting for approval; retry after.
                    }
                    Some(WorkerCommand::Cancel) => {
                        self.cancel_turn();
                        return ApprovalDecision::Reject;
                    }
                    Some(WorkerCommand::Shutdown) | None => {
                        return ApprovalDecision::Reject;
                    }
                },
                _ = notify.notified() => {
                    if self.cancel.load(Ordering::Relaxed) {
                        return ApprovalDecision::Reject;
                    }
                }
            }
        }
    }
}

/// Buffered tool loop for one-shot mode: prints the final answer.
async fn conversation_loop(
    client: &LlmClient,
    ctx: &mut ToolContext,
    session: &mut Session,
    policy: Option<CompactionPolicy>,
) -> Result<()> {
    let never = AtomicBool::new(false);
    for _ in 0..MAX_TOOL_ROUNDS {
        compact_if_needed(client, &never, policy, session).await;
        let turn = client.chat(&session.messages, &never).await?;

        let Some(call) = turn.tool_call else {
            session.push("assistant", &turn.content)?;
            println!("{}", turn.content);
            return Ok(());
        };

        session.push("assistant", &turn.content)?;
        let result = match tools::dispatch(ctx, &call).await {
            Ok(value) => value,
            Err(error) => json!({"ok": false, "error": error.to_string()}),
        };
        session.messages.push(json!({
            "role": "user",
            "content": format!("TOOL_RESULT: {result}"),
        }));
    }
    anyhow::bail!("agent exceeded {MAX_TOOL_ROUNDS} tool rounds")
}

/// One compaction check at the top of a tool round: when the policy's
/// hysteresis trigger fires, run the full archive-first pipeline (doc §5)
/// with `client` as the summarizer. Returns the outcome for UI display, or
/// `None` when nothing ran or the pipeline failed — compaction must never
/// break the turn (R8), so failures are logged and the trigger simply
/// re-fires on the next round.
async fn compact_if_needed(
    client: &LlmClient,
    cancel: &AtomicBool,
    policy: Option<CompactionPolicy>,
    session: &mut Session,
) -> Option<CompactionOutcome> {
    let policy = policy?;
    if !policy.should_compact(count_tokens(&session.messages)) {
        return None;
    }
    // Owned copy so the transcript path and the mutable message list can be
    // borrowed into the SessionView at the same time.
    let transcript_path = session.transcript_path().to_path_buf();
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
        Ok(outcome) => Some(outcome),
        Err(error) => {
            eprintln!("compaction skipped (pipeline error): {error:#}");
            None
        }
    }
}

/// Old/new text of a file edit/write, for diff rendering in the TUI.
/// `old` must be the pre-mutation content captured before the tool ran.
fn build_diff(call: &Value, old: Option<String>) -> Option<ToolDiff> {
    let tool = call["tool"].as_str()?;
    if !matches!(tool, "edit" | "write") {
        return None;
    }
    let new = match tool {
        "edit" => call["new_string"].as_str()?.to_string(),
        "write" => call["content"].as_str()?.to_string(),
        _ => return None,
    };
    Some(ToolDiff {
        old: old.unwrap_or_default(),
        new,
    })
}

/// Read a file's current content before a mutation tool runs (best-effort).
fn pre_edit_content(config: &Config, call: &Value) -> Option<String> {
    let raw_path = call["file_path"].as_str()?;
    let path = if std::path::Path::new(raw_path).is_absolute() {
        std::path::PathBuf::from(raw_path)
    } else {
        config.workdir.join(raw_path)
    };
    std::fs::read_to_string(path).ok()
}

/// Parse image attachments from user text.
/// Supports `@/path/to/img.png` tokens and bare existing image paths.
fn parse_user_attachments(text: &str) -> (String, Vec<String>) {
    let mut paths = Vec::new();
    let mut kept = Vec::new();
    for token in text.split_whitespace() {
        let raw = token.strip_prefix('@').unwrap_or(token);
        let cleaned = raw.trim_matches(|c: char| "\"'()[]{}<>,".contains(c));
        if looks_like_image_path(cleaned) {
            paths.push(cleaned.to_string());
        } else {
            kept.push(token.to_string());
        }
    }
    // Preserve original text except when it was only image refs.
    let cleaned = if kept.is_empty() {
        String::new()
    } else {
        text.to_string()
    };
    // Dedup while preserving order.
    let mut uniq = Vec::new();
    for p in paths {
        if !uniq.iter().any(|x: &String| x == &p) {
            uniq.push(p);
        }
    }
    (cleaned, uniq)
}

fn looks_like_image_path(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn resolve_image_paths(config: &Config, paths: &[String]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for raw in paths {
        let p = Path::new(raw);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            config.workdir.join(p)
        };
        let meta = std::fs::metadata(&full)
            .with_context(|| format!("image not found: {}", full.display()))?;
        if !meta.is_file() {
            anyhow::bail!("image path is not a file: {}", full.display());
        }
        out.push(full);
    }
    Ok(out)
}

fn build_user_message(text: &str, image_paths: &[PathBuf]) -> Result<Value> {
    if image_paths.is_empty() {
        return Ok(json!({"role":"user","content": text}));
    }
    let mut parts: Vec<Value> = Vec::new();
    let prompt = if text.trim().is_empty() {
        "Please analyze the attached image(s).".to_string()
    } else {
        text.to_string()
    };
    parts.push(json!({"type":"text","text": prompt}));
    for path in image_paths {
        let bytes =
            std::fs::read(path).with_context(|| format!("reading image {}", path.display()))?;
        let mime = image_mime_type(path);
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        let url = format!("data:{mime};base64,{b64}");
        parts.push(json!({"type":"image_url","image_url":{"url": url}}));
    }
    Ok(json!({"role":"user","content": parts}))
}

fn image_mime_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => "application/octet-stream",
    }
}

/// Compact one-screen summary of a tool result for the card body.
fn summarize_result(value: &Value) -> String {
    if let Some(output) = value["output"].as_str() {
        return truncate_lines(output, 20);
    }
    if let Some(content) = value["content"].as_str() {
        return truncate_lines(content, 20);
    }
    truncate_lines(&value.to_string(), 5)
}

/// Keep at most `max` lines, noting how many were dropped.
fn truncate_lines(text: &str, max: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max {
        return text.to_string();
    }
    let hidden = lines.len() - max;
    format!("{}\n… {hidden} lines hidden", lines[..max].join("\n"))
}

/// Short human-readable description of a tool call for the card arg line:
/// the shared formatter hides file payloads behind a size receipt, so a
/// `write` card shows `snakris.html · 12.4 KB`, never the content.
fn describe_tool(call: &Value) -> String {
    let summary = tool_args_summary_of(call);
    if summary.is_empty() || summary == "?" {
        call["tool"].as_str().unwrap_or("?").to_string()
    } else {
        summary
    }
}
