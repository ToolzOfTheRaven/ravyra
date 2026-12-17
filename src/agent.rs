//! The agent loop: prompt -> model -> tool calls -> results -> repeat.
//!
//! The interactive TUI drives the worker through `WorkerCommand`s; all
//! progress is streamed back as `UiEvent`s. `Cancel` interrupts mid-turn.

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
use crate::llm::{tool_args_summary_of, visible_reply, LlmClient};
use crate::memory;
use crate::models::{ModelConfig, VisionMode};
use crate::prompt::system_prompt;
use crate::session::Session;
use crate::tools;
use crate::tools::ToolContext;
use crate::ui::app::{ToolDiff, UiEvent};

/// Commands the TUI sends to the background agent worker.
pub enum WorkerCommand {
    /// Start (or queue) a user turn.
    Message(String),
    /// Apply and persist a new local model configuration.
    SetModel(ModelConfig),
    /// Turn planning mode on or off for this worker lifetime.
    SetPlanMode(bool),
    /// Replace the live session with a saved transcript for this workdir.
    RestoreSession(Session),
    /// Fetch available models from the configured local inference server.
    ListModels,
    /// Interrupt the running turn; partial output is kept.
    Cancel,
    /// Stop the worker and exit.
    Shutdown,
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
    let mut ctx = tools::ToolContext::new(config.clone());
    // Best-effort probe so one-shot and TUI share the same capability/context behavior.
    let vision_probe = match config.vision {
        VisionMode::Auto => client.fetch_model_supports_images().await,
        _ => None,
    };
    ctx.config.vision_probe = vision_probe;
    ctx.config.model_supports_images =
        crate::models::resolve_image_support(config.vision, vision_probe);
    let context_window = compaction::resolve_context_window(client.fetch_context_window().await);
    let policy = CompactionPolicy::for_window(context_window);
    conversation_loop(&client, &mut ctx, &mut session, policy).await
}

/// The system message for a session: persona + tool schemas + durable
/// memory facts + image capability note.
fn system_message(config: &Config) -> Value {
    json!({
        "role": "system",
        "content": format!(
            "{}\n\nAvailable tools:\n{}{}{}",
            system_prompt(&config.settings),
            tools::tool_schemas(),
            memory_note(config),
            image_capability_note(config)
        ),
    })
}

/// Durable-memory section: the most recent facts stored via the `remember`
/// tool in earlier sessions (the tool was write-only before Review M3).
fn memory_note(config: &Config) -> String {
    let facts = memory::load_recent_facts(&config.home);
    if facts.is_empty() {
        return String::new();
    }
    let mut note = String::from(
        "\n\nDurable memory (facts stored via the remember tool in earlier sessions, most recent last):",
    );
    for fact in &facts {
        note.push_str("\n- ");
        note.push_str(fact);
    }
    note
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
    /// Planning mode: when on, every model call gets the planning
    /// instructions plus a fresh PLAN.md reminder (transient, not persisted).
    plan_mode: bool,
    events: mpsc::UnboundedSender<UiEvent>,
    cancel: Arc<AtomicBool>,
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
        plan_mode: false,
        events,
        cancel: Arc::new(AtomicBool::new(false)),
        inbox: VecDeque::new(),
        next_tool_id: 1,
    };

    while let Some(command) = commands.recv().await {
        match command {
            WorkerCommand::Message(text) => {
                worker.reset_cancel();
                let outcome = worker.run_turn(&text).await;
                match outcome {
                    Ok(()) => {
                        let _ = worker.events.send(UiEvent::TurnDone);
                        // Drain messages that queued up during the turn.
                        while let Some(next) = worker.inbox.pop_front() {
                            worker.reset_cancel();
                            if worker.run_turn(&next).await.is_err() {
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
                Ok((cfg, supports_images)) => {
                    let _ = worker
                        .events
                        .send(UiEvent::ModelChanged(cfg.clone(), supports_images));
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
            }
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
            WorkerCommand::Shutdown => break,
        }
    }
}

impl Worker {
    fn reset_cancel(&mut self) {
        self.cancel.store(false, Ordering::Relaxed);
    }

    async fn apply_model_config(&mut self, cfg: ModelConfig) -> Result<(ModelConfig, bool)> {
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
        self.client.set_vision_probe(probe);
        self.tools.config.vision_probe = probe;
        self.tools.config.model_supports_images =
            crate::models::resolve_image_support(cfg.vision, probe);
        Ok((
            self.client.model_config(),
            self.tools.config.model_supports_images,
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
        self.tools = ToolContext::new(self.tools.config.clone());
        self.next_tool_id = 1;
        let _ = self.events.send(UiEvent::Note(note));
    }

    fn cancel_turn(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// One full turn: stream the model, run tools, repeat.
    async fn run_turn(&mut self, text: &str) -> Result<()> {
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
            let _ = self.events.send(UiEvent::Error(
                "image(s) were attached, but the current model is not configured as image-capable. Enable vision or use a vision model.".to_string(),
            ));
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
                return Ok(());
            }
        };
        self.session.push_message(message)?;
        self.streaming_conversation().await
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

    /// Tool loop with streaming: deltas go to the UI as they arrive.
    /// No artificial round limit: the loop runs until the model answers,
    /// the user cancels, or an error occurs.
    async fn streaming_conversation(&mut self) -> Result<()> {
        let mut empty_visible_replies = 0usize;
        loop {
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
            let request_messages = self.request_messages();
            let turn = self
                .client
                .chat_stream(&request_messages, &cancel, move |delta: &str| {
                    let _ = stream_events.send(UiEvent::Delta(delta.to_string()));
                })
                .await?;

            if self.cancel.load(Ordering::Relaxed) {
                let _ = self.events.send(UiEvent::Cancelled);
                return Ok(());
            }

            let Some(call) = turn.tool_call else {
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
                self.session.push("assistant", &visible)?;
                let _ = self.events.send(UiEvent::Message { content: visible });
                return Ok(());
            };
            empty_visible_replies = 0;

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

            // Capture pre-mutation content BEFORE the tool runs, so the TUI
            // diff shows real old/new instead of post-write garbage.
            let pre_content = pre_edit_content(&self.tools.config, &call);
            let _ = self.events.send(UiEvent::ToolRunning { id });
            let result = tools::dispatch(&mut self.tools, &call).await;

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
                output: if ok {
                    format_tool_result_text(&tool, &call, &output)
                } else {
                    output
                },
                ok,
                diff,
            });

            let result_json =
                result.unwrap_or_else(|error| json!({"ok": false, "error": error.to_string()}));
            self.session.push_message(json!({
                "role": "user",
                "content": format!("TOOL_RESULT: {result_json}"),
            }))?;

            if self.cancel.load(Ordering::Relaxed) {
                let _ = self.events.send(UiEvent::Cancelled);
                return Ok(());
            }
        }
    }
}

/// Buffered tool loop for one-shot mode: prints the final answer.
/// No artificial round limit: runs until the model produces a visible answer.
async fn conversation_loop(
    client: &LlmClient,
    ctx: &mut ToolContext,
    session: &mut Session,
    policy: Option<CompactionPolicy>,
) -> Result<()> {
    let never = AtomicBool::new(false);
    let mut empty_visible_replies = 0usize;
    loop {
        compact_if_needed(client, &never, policy, session).await;
        let turn = client.chat(&session.messages, &never).await?;

        let Some(call) = turn.tool_call else {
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
            session.push("assistant", &visible)?;
            println!("{visible}");
            return Ok(());
        };
        empty_visible_replies = 0;

        // Persist assistant turn for model context: keep tool block, strip thinking markup.
        let stored_turn = crate::llm::text_without_thinking(&turn.content)
            .trim()
            .to_string();
        session.push("assistant", &stored_turn)?;
        let result = match tools::dispatch(ctx, &call).await {
            Ok(value) => value,
            Err(error) => json!({"ok": false, "error": error.to_string()}),
        };
        session.push_message(json!({
            "role": "user",
            "content": format!("TOOL_RESULT: {result}"),
        }))?;
    }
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
/// For edits this shows the actual replacement (old_string -> new_string).
/// For writes it shows previous content (when overwriting) vs new content.
fn build_diff(call: &Value, previous_content: Option<String>) -> Option<ToolDiff> {
    let tool = call["tool"].as_str()?;
    if !matches!(tool, "edit" | "write") {
        return None;
    }
    let path = call["file_path"].as_str()?.to_string();
    let (old, new) = match tool {
        "edit" => {
            if let (Some(old), Some(new)) =
                (call["old_string"].as_str(), call["new_string"].as_str())
            {
                (old.to_string(), new.to_string())
            } else if let Some(edits) = call["edits"].as_array() {
                let mut olds = Vec::new();
                let mut news = Vec::new();
                for (i, e) in edits.iter().enumerate() {
                    let o = e["old_string"].as_str().unwrap_or("");
                    let n = e["new_string"].as_str().unwrap_or("");
                    olds.push(format!("// edit {}\n{}", i + 1, o));
                    news.push(format!("// edit {}\n{}", i + 1, n));
                }
                if olds.is_empty() {
                    return None;
                }
                (olds.join("\n\n"), news.join("\n\n"))
            } else {
                return None;
            }
        }
        "write" => (
            previous_content.unwrap_or_default(),
            call["content"].as_str()?.to_string(),
        ),
        _ => return None,
    };
    Some(ToolDiff { path, old, new })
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

/// Resolve attachment candidates leniently: existing files become paths,
/// everything else is reported back as an unresolved reference. A filename
/// *mentioned* in prose must never abort the user's turn (Review M1) — the
/// caller surfaces unresolved refs as a transcript Note.
fn resolve_image_paths(config: &Config, paths: &[String]) -> (Vec<PathBuf>, Vec<String>) {
    let mut resolved = Vec::new();
    let mut unresolved = Vec::new();
    for raw in paths {
        let p = Path::new(raw);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            config.workdir.join(p)
        };
        match std::fs::metadata(&full) {
            Ok(meta) if meta.is_file() => resolved.push(full),
            _ => unresolved.push(raw.clone()),
        }
    }
    (resolved, unresolved)
}

/// Text actually sent to the model: the cleaned text, except when every
/// token was an image ref that failed to resolve — then the original prose
/// is kept so the turn is not reduced to an empty "analyze nothing" message.
fn effective_user_text(
    original: &str,
    cleaned: &str,
    candidates: &[String],
    resolved: &[PathBuf],
) -> String {
    if cleaned.is_empty() && !candidates.is_empty() && resolved.is_empty() {
        original.to_string()
    } else {
        cleaned.to_string()
    }
}

const MAX_IMAGE_ATTACHMENTS: usize = 4;
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

fn build_user_message(text: &str, image_paths: &[PathBuf]) -> Result<Value> {
    if image_paths.is_empty() {
        return Ok(json!({"role":"user","content": text}));
    }
    anyhow::ensure!(
        image_paths.len() <= MAX_IMAGE_ATTACHMENTS,
        "too many images attached ({}). Maximum is {MAX_IMAGE_ATTACHMENTS}.",
        image_paths.len()
    );
    let mut parts: Vec<Value> = Vec::new();
    let prompt = if text.trim().is_empty() {
        "Please analyze the attached image(s).".to_string()
    } else {
        text.to_string()
    };
    parts.push(json!({"type":"text","text": prompt}));
    for path in image_paths {
        let meta = std::fs::metadata(path)
            .with_context(|| format!("reading image metadata {}", path.display()))?;
        anyhow::ensure!(
            meta.len() <= MAX_IMAGE_BYTES,
            "image {} is too large ({} bytes, max {MAX_IMAGE_BYTES} bytes)",
            path.display(),
            meta.len()
        );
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

/// Make tool result cards more verbose/readable for common mutation tools.
fn format_tool_result_text(tool: &str, call: &Value, fallback: &str) -> String {
    match tool {
        "write" => {
            let path = call["file_path"].as_str().unwrap_or("?");
            let bytes = call["content"].as_str().map(|s| s.len()).unwrap_or(0);
            format!(
                "wrote {path} ({bytes} bytes)
{fallback}"
            )
        }
        "edit" => {
            let path = call["file_path"].as_str().unwrap_or("?");
            format!(
                "edited {path}
{fallback}"
            )
        }
        _ => fallback.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use std::sync::atomic::{AtomicU32, Ordering};

    static DIR_SEQ: AtomicU32 = AtomicU32::new(0);

    /// A Config over a unique temp dir (same pattern as the tool-layer tests).
    fn temp_config() -> (Config, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "pixy-agent-test-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            base_url: String::new(),
            model: String::new(),
            thinking: Default::default(),
            vision: Default::default(),
            model_supports_images: false,
            vision_probe: None,
            workdir: dir.clone(),
            home: dir.clone(),
            initial_message: None,
            settings: Settings::default(),
        };
        (config, dir)
    }

    #[test]
    fn prose_mentioning_missing_images_keeps_the_turn() {
        let (config, _dir) = temp_config();
        let original = "rename logo.png to banner.png";
        let (text, candidates) = parse_user_attachments(original);
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert_eq!(candidates.len(), 2);
        assert!(resolved.is_empty());
        assert_eq!(
            unresolved,
            vec!["logo.png".to_string(), "banner.png".to_string()]
        );
        assert_eq!(text, original, "prose is kept verbatim");
        assert_eq!(
            effective_user_text(original, &text, &candidates, &resolved),
            original
        );
    }

    #[test]
    fn existing_image_refs_resolve_and_prose_survives() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("shot.png"), "fake png").unwrap();
        let (text, candidates) = parse_user_attachments("look at shot.png please");
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert_eq!(resolved, vec![dir.join("shot.png")]);
        assert!(unresolved.is_empty());
        assert_eq!(text, "look at shot.png please");
    }

    #[test]
    fn directories_are_unresolved_not_attached() {
        let (config, dir) = temp_config();
        std::fs::create_dir_all(dir.join("pics.png")).unwrap();
        let (_, candidates) = parse_user_attachments("pics.png");
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert!(resolved.is_empty());
        assert_eq!(unresolved, vec!["pics.png".to_string()]);
    }

    #[test]
    fn all_refs_unresolved_falls_back_to_original_text() {
        let (config, _dir) = temp_config();
        let original = "@missing.png";
        let (text, candidates) = parse_user_attachments(original);
        assert!(text.is_empty(), "an all-refs message strips to empty");
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert!(resolved.is_empty());
        assert_eq!(unresolved, vec!["missing.png".to_string()]);
        assert_eq!(
            effective_user_text(original, &text, &candidates, &resolved),
            original
        );
    }

    #[test]
    fn build_user_message_rejects_oversized_images() {
        let (_config, dir) = temp_config();
        let path = dir.join("big.png");
        std::fs::write(&path, vec![0u8; (MAX_IMAGE_BYTES as usize) + 1]).unwrap();
        let err = build_user_message("x", &[path]).unwrap_err().to_string();
        assert!(err.contains("too large"));
    }

    #[test]
    fn resolved_all_refs_keeps_empty_text_for_the_analyze_prompt() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("real.png"), "x").unwrap();
        let (text, candidates) = parse_user_attachments("real.png");
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert!(unresolved.is_empty());
        assert_eq!(
            effective_user_text("real.png", &text, &candidates, &resolved),
            "",
            "build_user_message substitutes the analyze prompt for empty text"
        );
    }

    #[test]
    fn system_message_injects_stored_memory_facts() {
        let (config, dir) = temp_config();
        std::fs::write(
            dir.join("memory.jsonl"),
            "{\"fact\":\"Mike likes Berlin\"}\nnot json\n{\"nope\":true}\n{\"fact\":\"prefers dark themes\"}\n",
        )
        .unwrap();
        let content = system_message(&config)["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(content.contains("Durable memory"), "section present");
        assert!(content.contains("Mike likes Berlin"), "fact injected");
        assert!(content.contains("prefers dark themes"), "latest included");
        assert!(!content.contains("not json"), "malformed line skipped");
    }

    #[test]
    fn system_message_omits_the_memory_section_without_facts() {
        let (config, _dir) = temp_config();
        let message = system_message(&config);
        let content = message["content"].as_str().unwrap();
        assert!(!content.contains("Durable memory"));
    }
}
