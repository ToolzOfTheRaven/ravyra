//! Application state: the agent-loop state machine, an append-only
//! transcript, input editing, and key handling. The view is a pure function
//! of this state (Elm-style): events update state, rendering never mutates.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    layout::{Constraint, Layout, Rect},
    style::Style,
    text::{Line, Span},
    widgets::Block,
    Frame,
};
use serde_json::Value;
use unicode_width::UnicodeWidthChar;

use super::{glyphs, kitty, markdown, preview, settings_dialog, theme, widgets, wrap};
use crate::compaction;
use crate::llm::{salvage_live_tool_call, split_tool_block, text_without_tool_call};
use crate::models::{
    is_local_base_url, normalize_base_url, ModelConfig, ThinkingMode, ThinkingStyle,
};
use crate::persona::Persona;
use crate::session::{Session, SessionInfo};
use widgets::truncate_chars;

/// Columns of empty space between the conversation pane and the side panel.
/// Without it the two rounded borders sit flush against each other and share
/// a column, which reads as one pane overriding the other.
const PANE_GUTTER: u16 = 1;

/// Vertical/horizontal split of the terminal into header, conversation pane,
/// side panel, input pane and status bar.
///
/// The conversation pane and the side panel are kept disjoint *and* separated
/// by `PANE_GUTTER`: flush against each other their rounded borders share a
/// column, which reads as one box overriding the other.
struct PaneLayout {
    header: Rect,
    chat: Rect,
    side: Option<Rect>,
    input: Rect,
    status: Rect,
}

/// Width of the side panel for a terminal that is `width` columns wide.
/// `0` drops the panel entirely so the conversation keeps the full width.
fn side_panel_width(width: u16) -> u16 {
    if width >= 84 {
        32
    } else if width >= 68 {
        28
    } else {
        0
    }
}

/// Split `area` into the five panes. `input_height` is the measured input pane
/// height; the conversation pane takes whatever vertical space is left.
fn pane_layout(area: Rect, input_height: u16) -> PaneLayout {
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(input_height),
        Constraint::Length(1),
    ])
    .split(area);

    let side_width = side_panel_width(chunks[1].width);
    // Below ten rows the panel cannot show its content; the conversation keeps
    // the whole width instead of squeezing both panes into nothing.
    if side_width == 0 || chunks[1].height < 10 {
        return PaneLayout {
            header: chunks[0],
            chat: chunks[1],
            side: None,
            input: chunks[2],
            status: chunks[3],
        };
    }

    let cols = Layout::horizontal([
        Constraint::Min(32),
        Constraint::Length(PANE_GUTTER),
        Constraint::Length(side_width),
    ])
    .split(chunks[1]);
    PaneLayout {
        header: chunks[0],
        chat: cols[0],
        side: Some(cols[2]),
        input: chunks[2],
        status: chunks[3],
    }
}

/// Events the agent worker sends to the UI.
pub enum UiEvent {
    /// A streamed token from the model.
    Delta(String),
    /// A tool call announced (card appears in the queued state).
    ToolStart {
        id: u64,
        tool: String,
        summary: String,
    },
    /// A queued tool begins execution.
    ToolRunning { id: u64 },
    /// A tool finished; `diff` is set for file edits/writes and `image`
    /// carries the inline-display payload for image-attaching tools.
    ToolOutput {
        id: u64,
        output: String,
        ok: bool,
        diff: Option<ToolDiff>,
        image: Option<ToolImage>,
    },
    /// A completed assistant message.
    Message { content: String },
    /// The turn is fully finished.
    TurnDone,
    /// The user cancelled; partial output is kept and marked.
    Cancelled,
    /// A compaction pass is starting: the summarizer call is in flight and
    /// the UI must say so instead of pretending the model is thinking.
    CompactionStarted,
    /// A compaction pass finished (L2 summary or L1 prune).
    Compacted { tokens_freed: usize, note: String },
    /// A compaction pass failed; the turn continues uncompacted. Surfaced so a
    /// failed summarizer is not invisible (it used to go to stderr only).
    CompactionFailed(String),
    /// Authoritative context size, measured worker-side over the full
    /// message list. The UI cannot derive this: tool results, the system
    /// prompt and tool schemas never stream through it as deltas.
    ContextUsage { tokens: usize },
    /// Active model configuration changed; the bool is the freshly resolved
    /// image-support flag (probe-aware, resolved worker-side).
    ModelChanged(ModelConfig, bool, usize),
    /// A note to show in the transcript.
    Note(String),
    /// An error occurred.
    Error(String),
}

/// Old/new text of a file edit, for diff rendering. `path` names the mutated
/// file so the full-preview overlay can derive language + title.
#[derive(Clone)]
pub struct ToolDiff {
    pub path: String,
    pub old: String,
    pub new: String,
}

/// How a chat message is styled in the viewport.
#[derive(Clone, Copy, PartialEq)]
pub enum DisplayRole {
    User,
    Error,
    /// A harness-level notice (session stopped), drawn in the error colour.
    System,
}

/// The agent-loop state machine (design notes §6).
#[derive(Clone, Copy, PartialEq)]
pub enum AgentState {
    Idle,
    Thinking,
    Running,
    Cancelled,
    Errored,
}

/// Lifecycle of a single tool call (design notes §4).
#[derive(Clone, Copy, PartialEq)]
pub enum ToolStatus {
    Queued,
    Running,
    Ok,
    Err,
}

impl ToolStatus {
    /// Glyph + word: meaning is never encoded in color alone.
    fn label(self) -> (&'static str, &'static str) {
        match self {
            ToolStatus::Queued => (glyphs::queued(), "queued"),
            ToolStatus::Running => (glyphs::running(), "running"),
            ToolStatus::Ok => (glyphs::ok(), "ok"),
            ToolStatus::Err => (glyphs::err(), "error"),
        }
    }
}

/// One entry of the append-only transcript.
pub enum TranscriptItem {
    User(String),
    Assistant {
        content: String,
        cancelled: bool,
    },
    Tool(ToolCard),
    Error(String),
    /// A harness-level notice printed in the error colour — e.g. the red
    /// "session stopped" line Esc puts on the chat.
    System(String),
    Note(String),
}

/// Inline-display payload attached to a tool result: decoded PNG bytes,
/// their dimensions, and a human-readable label for the transcript
/// placeholder. Produced by the worker before the model message consumes
/// the base64 `image` key; rendered via the Kitty graphics layer.
pub struct ToolImage {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub label: String,
}

/// A collapsible tool-call card.
pub struct ToolCard {
    pub id: u64,
    pub tool: String,
    pub summary: String,
    pub status: ToolStatus,
    pub output: String,
    pub diff: Option<ToolDiff>,
    /// Inline image for image-attaching tools (view_image, draw_picture view).
    /// Boxed: the PNG payload is heavy and most cards carry no image.
    pub image: Option<Box<ToolImage>>,
    pub expanded: bool,
    pub started: Instant,
    pub finished: Option<Instant>,
}

/// Text streamed so far this turn, with its start time.
struct StreamingBuf {
    text: String,
    started: Instant,
}

/// A cell position in the *virtual* transcript: `row` counts wrapped visual
/// rows from the top of the scrollback; `col` counts display cells within it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellPos {
    row: u16,
    col: u16,
}

impl CellPos {
    fn key(self) -> (u16, u16) {
        (self.row, self.col)
    }
}

/// A mouse-selected span, stored as two cell positions so it stays anchored
/// to transcript text while scrolling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TextSelection {
    start: CellPos,
    end: CellPos,
}

impl TextSelection {
    fn ordered(self) -> (CellPos, CellPos) {
        if self.start.key() <= self.end.key() {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }
}

/// State of an in-progress left-button drag. A press that never moves is a
/// click (card toggle / path copy), not a selection.
#[derive(Clone, Copy, Debug)]
struct PendingDrag {
    start: CellPos,
    current: CellPos,
    moved: bool,
}

/// One wrapped visual row, mapped back to its logical transcript line and
/// the inclusive cell range it covers there.
#[derive(Clone, Copy, Debug)]
struct VisualRow {
    line: usize,
    start: usize,
    end: usize,
}

/// One logical transcript row before wrapping: the line to draw, the styled
/// prefix that wrapped continuation lines repeat (hanging indent — thinking
/// gutter, quote bar, list marker), and the tool card that owns the row for
/// click routing. Replaces parallel lines/owners vectors so the three never
/// drift apart.
struct TranscriptRow {
    line: Line<'static>,
    hanging: Vec<Span<'static>>,
    owner: Option<u64>,
}

impl TranscriptRow {
    /// A plain row: no hanging prefix, no card owner.
    fn plain(line: Line<'static>) -> Self {
        Self {
            line,
            hanging: Vec::new(),
            owner: None,
        }
    }

    /// A row owned by a tool card (click routing).
    fn owned(line: Line<'static>, owner: u64) -> Self {
        Self {
            line,
            hanging: Vec::new(),
            owner: Some(owner),
        }
    }

    /// One thinking line: gutter bar on the first row, repeated as the
    /// hanging prefix so wrapped continuations stay attached to the block.
    fn thinking(line: &str) -> Self {
        let gutter = Span::styled("   │ ".to_string(), theme::reasoning_gutter());
        Self {
            line: Line::from(vec![
                gutter.clone(),
                Span::styled(line.to_string(), theme::reasoning_text()),
            ]),
            hanging: vec![gutter],
            owner: None,
        }
    }

    /// A markdown-rendered line with its reported hanging prefix.
    fn from_rendered(rendered: markdown::RenderedLine) -> Self {
        Self {
            line: rendered.line,
            hanging: rendered.hanging,
            owner: None,
        }
    }
}

/// What a key press should cause in the outer loop.
pub enum InputAction {
    None,
    Send(String),
    SetModel(ModelConfig),
    /// Turn planning mode on/off in the agent worker.
    SetPlanMode(bool),
    ListModels,
    /// Swap the agent worker onto a saved session for this workdir.
    RestoreSession(Session),
    Cancel,
    Quit,
}

pub struct App {
    pub model: String,
    pub base_url: Option<String>,
    pub thinking: Option<String>,
    /// Pixy home dir (`~/.pixy`), where settings.yaml + models.yaml live.
    home: PathBuf,
    /// Interactive /model or /themes dialog, when one is open.
    dialog: Option<settings_dialog::SettingsDialog>,
    /// Full write/edit preview overlay (Ctrl+O), when one is open.
    preview: Option<preview::PreviewOverlay>,
    /// Theme active when the dialog opened, restored when it is cancelled.
    opening_theme: Option<theme::ThemeName>,
    state: AgentState,
    transcript: Vec<TranscriptItem>,
    /// User messages typed while the agent runs; editable + cancellable.
    queue: Vec<String>,
    /// Set when a cancel left `queue` waiting: the session is paused, and the
    /// queued messages resume with the next message the user sends.
    queue_on_hold: bool,
    /// True from the moment Esc is pressed until the next message is sent.
    /// The UI is already stopped; late worker events must not revive it.
    cancel_pending: bool,
    input: String,
    /// Byte offset of the cursor within `input` (multi-line aware, §7).
    cursor: usize,
    /// Bracketed-paste attachments waiting to be sent (§7).
    attachments: Vec<String>,
    /// Selected row of the slash-command palette.
    palette_sel: usize,
    history: Vec<String>,
    history_pos: Option<usize>,
    scroll: u16,
    auto_scroll: bool,
    /// Largest valid scroll offset, refreshed on every render.
    max_scroll: u16,
    /// Scroll offset the current frame is easing towards. `view_scroll` moves
    /// a few rows per frame instead of teleporting, so wheel and auto-follow
    /// both read as motion rather than a jump.
    scroll_target: u16,
    streaming: Option<StreamingBuf>,
    tokens: usize,
    /// Cumulative token estimate for the whole session (context meter).
    session_tokens: usize,
    /// Working directory shown in the status bar.
    workdir: PathBuf,
    /// Git branch of the workdir, refreshed at turn start.
    git_branch: Option<String>,
    /// Model price per 1M tokens (USD), from PIXY_PRICE_PER_M.
    price_per_m: Option<f64>,
    /// Model context window in tokens: PIXY_CONTEXT_WINDOW override, else
    /// the server-reported value, else 32K fallback.
    context_window: usize,
    /// Geometry of the chat viewport, refreshed on every render so mouse
    /// clicks can be mapped back to transcript lines.
    chat_area: Rect,
    /// Geometry of the input pane, so wheel-over-input pages history (§2).
    input_area: Rect,
    /// Scroll offset actually displayed (auto-follow resolved).
    view_scroll: u16,
    /// New output arrived while the user was scrolled up (pill shows).
    new_output: bool,
    /// Highlighted transcript text from the last completed mouse drag.
    selection: Option<TextSelection>,
    /// Left-button press awaiting either a click or a drag release.
    pending_drag: Option<PendingDrag>,
    /// True while a compaction pass is running. Orthogonal to `state`: the
    /// turn is busy either way, but the status bar must distinguish a
    /// summarizer call from a model stream.
    compacting: bool,
    /// When the running compaction started, for its elapsed timer.
    compaction_started: Option<Instant>,
    /// App-born instant used to phase the status-bar spinner.
    /// Vision mode (auto/on/off) for the active model.
    vision: crate::models::VisionMode,
    /// Whether the active model is known to accept image inputs.
    model_supports_images: bool,
    /// Whether inline image layers are enabled (terminal capability, set by
    /// the TUI at startup). Off renders a text placeholder line only.
    inline_images: bool,
    /// Terminal-absolute anchors for the last frame's visible image blocks;
    /// the event loop syncs kitty layers from this after each draw.
    image_anchors: Vec<kitty::ImageAnchor>,
    born: Instant,
}

impl App {
    /// `server_context` is the context window reported by the inference
    /// server (see `LlmClient::fetch_context_window`), if available.
    // A constructor aggregating every App input from config + env probes;
    // a parameter struct would only rename the same eight fields.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_vision(
        model: String,
        base_url: String,
        thinking: crate::models::ThinkingMode,
        vision: crate::models::VisionMode,
        workdir: PathBuf,
        home: PathBuf,
        server_context: Option<usize>,
        model_supports_images: bool,
    ) -> Self {
        let price_per_m = env_number("PIXY_PRICE_PER_M");
        let context_window = compaction::resolve_context_window(server_context);
        Self {
            model,
            base_url: Some(base_url),
            thinking: Some(thinking.label().to_string()),
            home,
            dialog: None,
            preview: None,
            opening_theme: None,
            workdir: workdir.clone(),
            state: AgentState::Idle,
            transcript: Vec::new(),
            queue: Vec::new(),
            queue_on_hold: false,
            cancel_pending: false,
            input: String::new(),
            cursor: 0,
            attachments: Vec::new(),
            palette_sel: 0,
            history: Vec::new(),
            history_pos: None,
            scroll: 0,
            auto_scroll: true,
            max_scroll: 0,
            scroll_target: 0,
            streaming: None,
            tokens: 0,
            session_tokens: 0,
            git_branch: detect_git_branch(&workdir),
            price_per_m,
            context_window,
            chat_area: Rect::default(),
            input_area: Rect::default(),
            view_scroll: 0,
            new_output: false,
            selection: None,
            pending_drag: None,
            compacting: false,
            compaction_started: None,
            vision,
            model_supports_images,
            inline_images: false,
            image_anchors: Vec::new(),
            born: Instant::now(),
        }
    }

    pub fn push_user(&mut self, text: &str) {
        self.transcript.push(TranscriptItem::User(text.to_string()));
    }

    /// Set inline-image mode from terminal capability (called by the TUI at
    /// startup). Off renders a labeled text placeholder instead of layers.
    pub fn set_inline_images(&mut self, on: bool) {
        self.inline_images = on;
    }

    /// Terminal-absolute image anchors from the most recent render; the
    /// event loop passes them to the graphics layer after each draw.
    pub fn image_anchors(&self) -> &[kitty::ImageAnchor] {
        &self.image_anchors
    }

    /// Mark the start of a turn (called when a message is dispatched).
    pub fn begin_turn(&mut self) {
        self.state = AgentState::Thinking;
        self.tokens = 0;
        self.compacting = false;
        self.compaction_started = None;
        self.git_branch = detect_git_branch(&self.workdir);
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.state, AgentState::Thinking | AgentState::Running)
    }

    /// Remove and return every queued message for delivery to the worker (§6).
    pub fn take_queued(&mut self) -> Vec<String> {
        std::mem::take(&mut self.queue)
    }

    /// Hold the queued messages until the user sends a new one.
    ///
    /// After an Esc the session is *paused*, not rescheduled: flushing the
    /// queue would start a turn the user just interrupted. The messages stay
    /// visible (status bar counter, transcript) and resume with the next
    /// message the user sends.
    fn hold_queue_after_cancel(&mut self) {
        if !self.queue.is_empty() {
            self.queue_on_hold = true;
        }
    }

    /// True while a cancel left queued messages waiting for a new message.
    pub fn queue_is_on_hold(&self) -> bool {
        self.queue_on_hold
    }

    /// Apply one event from the agent worker.
    pub fn apply_event(&mut self, event: UiEvent) {
        let appends_output = matches!(
            &event,
            UiEvent::Delta(_)
                | UiEvent::Message { .. }
                | UiEvent::ToolOutput { .. }
                | UiEvent::Compacted { .. }
        );
        match event {
            UiEvent::Delta(delta) => {
                if !self.cancel_pending {
                    self.state = AgentState::Thinking;
                }
                let est = delta.chars().count() / 4;
                // Per-turn output estimate for the spinner only. The context
                // meter is driven by ContextUsage, not by this accumulator —
                // adding deltas here left the meter blind to every tool
                // result, system prompt and tool schema.
                self.tokens += est;
                self.streaming
                    .get_or_insert_with(|| StreamingBuf {
                        text: String::new(),
                        started: Instant::now(),
                    })
                    .text
                    .push_str(&delta);
            }
            UiEvent::ToolStart { id, tool, summary } => {
                // Drop raw streamed tool markup; keep only visible preamble text.
                if let Some(buf) = self.streaming.take() {
                    let visible = crate::llm::visible_reply(&buf.text);
                    if !visible.trim().is_empty() {
                        self.transcript.push(TranscriptItem::Assistant {
                            content: visible,
                            cancelled: false,
                        });
                    }
                }
                self.transcript.push(TranscriptItem::Tool(ToolCard {
                    id,
                    tool,
                    summary,
                    status: ToolStatus::Queued,
                    output: String::new(),
                    diff: None,
                    image: None,
                    expanded: false,
                    started: Instant::now(),
                    finished: None,
                }));
                if !self.cancel_pending {
                    self.state = AgentState::Running;
                }
            }
            UiEvent::ToolRunning { id } => {
                if let Some(card) = self.tool_card_mut(id) {
                    card.status = ToolStatus::Running;
                }
            }
            UiEvent::ToolOutput {
                id,
                output,
                ok,
                diff,
                image,
            } => {
                if let Some(card) = self.tool_card_mut(id) {
                    card.output = output;
                    card.diff = diff;
                    card.image = image.map(Box::new);
                    card.status = if ok { ToolStatus::Ok } else { ToolStatus::Err };
                    card.finished = Some(Instant::now());
                }
                self.state = AgentState::Thinking;
            }
            UiEvent::Message { content } => {
                // The worker streamed this same text as deltas; drop the
                // live tail instead of flushing it, otherwise the message
                // would enter the transcript a second time.
                self.streaming = None;
                if !content.trim().is_empty() {
                    self.transcript.push(TranscriptItem::Assistant {
                        content,
                        cancelled: false,
                    });
                }
            }
            UiEvent::ContextUsage { tokens } => {
                self.session_tokens = tokens;
            }
            UiEvent::TurnDone => {
                self.flush_streaming(false);
                // A turn that ends always ends its compaction too, even when
                // the worker never reported an outcome (panic, cancel mid-pass).
                self.compacting = false;
                self.compaction_started = None;
                self.state = AgentState::Idle;
            }
            UiEvent::Cancelled => {
                self.compacting = false;
                self.compaction_started = None;
                self.flush_streaming(true);
                // Esc already put the red "session stopped" line on the chat;
                // this event only confirms it, so never print a second notice.
                if !self.cancel_pending {
                    self.transcript.push(TranscriptItem::Note(format!(
                        "{} turn cancelled — partial output kept",
                        glyphs::cancelled()
                    )));
                }
                self.state = AgentState::Cancelled;
                self.hold_queue_after_cancel();
            }
            UiEvent::CompactionStarted => {
                self.compacting = true;
                self.compaction_started = Some(Instant::now());
            }
            UiEvent::Compacted { tokens_freed, note } => {
                self.compacting = false;
                self.compaction_started = None;
                self.flush_streaming(false);
                self.transcript.push(TranscriptItem::Note(format!(
                    "{} context compacted — freed ~{tokens_freed} tokens · {note}",
                    glyphs::gear()
                )));
            }
            UiEvent::CompactionFailed(reason) => {
                self.compacting = false;
                self.compaction_started = None;
                self.transcript.push(TranscriptItem::Note(format!(
                    "{} compaction skipped — {reason}",
                    glyphs::gear()
                )));
            }
            UiEvent::ModelChanged(cfg, supports_images, context_window) => {
                self.model = cfg.model.clone();
                self.base_url = Some(cfg.base_url.clone());
                self.thinking = Some(cfg.thinking.label().to_string());
                self.vision = cfg.vision;
                self.model_supports_images = supports_images;
                // A different model can report a different context window.
                // Keep the meter's denominator in step with the worker's new
                // compaction policy instead of showing last model's budget.
                self.context_window = context_window.max(1);
            }
            UiEvent::Note(text) => {
                self.transcript.push(TranscriptItem::Note(text));
            }
            UiEvent::Error(message) => {
                // Includes the worker-died note: a worker that dies inside a
                // compaction pass must not leave the bar pinned on "compacting".
                self.compacting = false;
                self.compaction_started = None;
                self.flush_streaming(false);
                self.transcript.push(TranscriptItem::Error(message));
                self.state = AgentState::Errored;
            }
        }
        if appends_output && !self.auto_scroll {
            self.new_output = true;
        }
    }

    /// Turn the streaming buffer into a final transcript entry.
    fn flush_streaming(&mut self, cancelled: bool) {
        let Some(streaming) = self.streaming.take() else {
            return;
        };
        let visible = text_without_tool_call(&streaming.text);
        if !visible.trim().is_empty() {
            self.transcript.push(TranscriptItem::Assistant {
                content: visible,
                cancelled,
            });
        }
    }

    fn tool_card_mut(&mut self, id: u64) -> Option<&mut ToolCard> {
        self.transcript
            .iter_mut()
            .rev()
            .find_map(|item| match item {
                TranscriptItem::Tool(card) if card.id == id => Some(card),
                _ => None,
            })
    }

    /// Toggle expansion of the most recent tool card (Ctrl+T key).
    fn toggle_last_card(&mut self) {
        let last = self.transcript.iter().rev().find_map(|item| match item {
            TranscriptItem::Tool(card) => Some(card.id),
            _ => None,
        });
        if let Some(id) = last {
            self.toggle_card(id);
        }
    }

    /// Toggle expansion of the card with this id.
    fn toggle_card(&mut self, id: u64) {
        if let Some(card) = self.tool_card_mut(id) {
            card.expanded = !card.expanded;
        }
    }

    /// Begin a mouse interaction. A press starts a potential selection; a
    /// press that is released without moving is dispatched as a click.
    pub fn handle_mouse_down(&mut self, x: u16, y: u16) {
        let pill = widgets::follow_pill_rect(self.chat_area);
        if x >= pill.x && x < pill.right() && y >= pill.y && y < pill.bottom() {
            self.auto_scroll = true;
            self.new_output = false;
            self.pending_drag = None;
            return;
        }
        if let Some(cell) = self.mouse_cell(x, y, false) {
            self.selection = None;
            self.pending_drag = Some(PendingDrag {
                start: cell,
                current: cell,
                moved: false,
            });
        }
    }

    /// Extend the selection while the left button is held. Coordinates
    /// outside the viewport are clamped so dragging past an edge still works.
    pub fn handle_mouse_drag(&mut self, x: u16, y: u16) {
        let Some(drag) = self.pending_drag else {
            return;
        };
        let Some(cell) = self.mouse_cell(x, y, true) else {
            return;
        };
        let moved = drag.moved || cell != drag.start;
        self.pending_drag = Some(PendingDrag {
            current: cell,
            moved,
            ..drag
        });
        self.selection = Some(TextSelection {
            start: drag.start,
            end: cell,
        });
    }

    /// Finish a drag: copy the highlighted text. A no-movement press keeps
    /// the old click behavior (tool cards, click-to-copy paths).
    pub fn handle_mouse_up(&mut self, x: u16, y: u16) {
        let Some(drag) = self.pending_drag.take() else {
            return;
        };
        let end = self.mouse_cell(x, y, true).unwrap_or(drag.current);
        if !drag.moved && end == drag.start {
            self.selection = None;
            self.handle_click_cell(drag.start);
            return;
        }
        let selection = TextSelection {
            start: drag.start,
            end,
        };
        self.selection = Some(selection);
        let width = self.chat_area.width.saturating_sub(2).max(1);
        let (lines, _) = self.chat_lines(width);
        let text = selection_text(&lines, width, selection);
        if !text.is_empty() {
            let _ = copy_to_clipboard(&text);
        }
    }

    /// Map a screen point to a virtual transcript cell. With `clamp`, points
    /// outside the viewport snap to the nearest visible cell (drag release).
    fn mouse_cell(&self, x: u16, y: u16, clamp: bool) -> Option<CellPos> {
        let area = self.chat_area;
        if area.width < 3 || area.height < 3 {
            return None;
        }
        let left = area.x + 1;
        let top = area.y + 1;
        let right = area.right() - 1; // exclusive inner edge
        let bottom = area.bottom() - 1;
        if !clamp && (x < left || y < top || x >= right || y >= bottom) {
            return None;
        }
        Some(CellPos {
            row: (y.clamp(top, bottom - 1) - top).saturating_add(self.view_scroll),
            col: x.clamp(left, right - 1) - left,
        })
    }

    /// Route a no-drag click to the tool card or path under the pointer.
    fn handle_click_cell(&mut self, cell: CellPos) {
        let width = self.chat_area.width.saturating_sub(2).max(1);
        let (lines, owners) = self.chat_lines(width);
        let rows = visual_rows_map(&lines, width);
        let Some(row) = rows.get(cell.row as usize) else {
            return;
        };
        match owners.get(row.line).copied().flatten() {
            Some(id) => self.toggle_card(id),
            None => self.maybe_copy_path(&lines[row.line]),
        }
    }

    /// Wheel routing (§2): over the input pane pages editor history,
    /// anywhere else it scrolls the transcript scrollback.
    pub fn handle_wheel(&mut self, row: u16, up: bool) {
        // An open preview overlay owns the wheel: it scrolls the file view.
        if let Some(mut overlay) = self.preview.take() {
            overlay.scroll_wheel(if up { -1 } else { 1 });
            self.preview = Some(overlay);
            return;
        }
        if row >= self.input_area.y && row < self.input_area.bottom() {
            if up {
                self.history_prev();
            } else {
                self.history_next();
            }
            return;
        }
        if up {
            self.scroll_to(self.scroll.saturating_sub(self.wheel_step()));
            return;
        }
        self.scroll_to(self.scroll.saturating_add(self.wheel_step()));
    }

    /// Rows one wheel notch moves. Derived from the pane height so the same
    /// gesture scrolls a similar fraction of the screen on a laptop and on a
    /// tall window, instead of a fixed three rows everywhere.
    fn wheel_step(&self) -> u16 {
        let inner = self.chat_area.height.saturating_sub(2);
        (inner / 8).clamp(2, 6)
    }

    /// Click-to-open (§2): a line that is nothing but a filesystem path gets
    /// copied to the system clipboard — the TUI cannot spawn an editor.
    fn maybe_copy_path(&mut self, line: &Line<'static>) {
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        let text = text.trim();
        if !looks_like_path(text) {
            return;
        }
        if copy_to_clipboard(text) {
            self.transcript
                .push(TranscriptItem::Note(format!("{} {text}", glyphs::copied())));
        } else {
            self.transcript.push(TranscriptItem::Note(format!(
                "{} {text} (no clipboard tool found)",
                glyphs::link()
            )));
        }
    }

    /// Translate a key press into an input action and UI state change.
    pub fn handle_key(&mut self, key: KeyEvent) -> InputAction {
        // An open preview overlay owns every key (layered Esc: dismiss it
        // before dialogs, streams or the input line).
        if self.preview.is_some() {
            return self.handle_preview_key(key);
        }
        // An open settings dialog owns every key (layered Esc: dismiss it
        // before cancelling the stream or clearing the input).
        if self.dialog.is_some() {
            return self.handle_dialog_key(key);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.handle_control_key(key);
        }
        match key.code {
            KeyCode::Esc => self.handle_esc(),
            KeyCode::Char(c) => {
                self.insert_at_cursor(&c.to_string());
                InputAction::None
            }
            KeyCode::Backspace => {
                self.backspace();
                InputAction::None
            }
            KeyCode::Delete => {
                self.delete_forward();
                InputAction::None
            }
            // Alt+Enter inserts a newline; plain Enter sends (§7).
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
                self.insert_at_cursor("\n");
                InputAction::None
            }
            KeyCode::Enter => self.handle_enter(),
            KeyCode::Tab => {
                self.complete_token();
                InputAction::None
            }
            KeyCode::Left => {
                self.move_cursor(-1);
                InputAction::None
            }
            KeyCode::Right => {
                self.move_cursor(1);
                InputAction::None
            }
            KeyCode::Up => {
                if self.palette_active() {
                    self.palette_move(-1);
                } else {
                    self.history_prev();
                }
                InputAction::None
            }
            KeyCode::Down => {
                if self.palette_active() {
                    self.palette_move(1);
                } else {
                    self.history_next();
                }
                InputAction::None
            }
            KeyCode::PageUp => {
                self.page_scroll(-1);
                InputAction::None
            }
            KeyCode::PageDown => {
                self.page_scroll(1);
                InputAction::None
            }
            KeyCode::Home => {
                self.scroll_to(0);
                InputAction::None
            }
            KeyCode::End => {
                self.snap_to_tail();
                InputAction::None
            }
            _ => InputAction::None,
        }
    }

    /// Route a key to the open preview overlay. Esc / Ctrl+C / Ctrl+O close
    /// it; everything else scrolls or is ignored (the overlay owns all keys).
    fn handle_preview_key(&mut self, key: KeyEvent) -> InputAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc
            || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C' | 'o' | 'O')))
        {
            self.preview = None;
            return InputAction::None;
        }
        if let Some(mut overlay) = self.preview.take() {
            match overlay.handle_key(key.code) {
                preview::PreviewAction::Continue => {
                    self.preview = Some(overlay);
                }
                preview::PreviewAction::Closed => self.preview = None,
            }
        }
        InputAction::None
    }

    /// Open the full preview of the most recent tool card that carries a
    /// write/edit diff (Ctrl+O). No-op when there is nothing to preview.
    fn open_preview(&mut self) {
        let target = self.transcript.iter().rev().find_map(|item| match item {
            TranscriptItem::Tool(card) if card.diff.is_some() => Some(card),
            _ => None,
        });
        let Some(card) = target else { return };
        let diff = card.diff.clone().expect("checked above");
        let tool = card.tool.clone();
        self.preview = Some(preview::PreviewOverlay::new(&tool, &diff));
    }

    /// Route a key to the open settings dialog and apply its result.
    fn handle_dialog_key(&mut self, key: KeyEvent) -> InputAction {
        // Ctrl+C dismisses the dialog too, matching the layered-Esc contract.
        if key.code == KeyCode::Esc
            || (key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('c' | 'C')))
        {
            if let Some(settings_dialog::SettingsDialog::Themes(_)) = self.dialog {
                theme::set_theme(self.opening_theme.unwrap_or(theme::ThemeName::Cherry));
            }
            self.dialog = None;
            return InputAction::None;
        }
        let Some(mut dialog) = self.dialog.take() else {
            return InputAction::None;
        };
        match dialog.handle_key(key.code) {
            settings_dialog::DialogAction::Continue => {
                self.dialog = Some(dialog);
                InputAction::None
            }
            settings_dialog::DialogAction::Cancelled => {
                if let settings_dialog::SettingsDialog::Themes(_) = dialog {
                    theme::set_theme(self.opening_theme.unwrap_or(theme::ThemeName::Cherry));
                }
                InputAction::None
            }
            settings_dialog::DialogAction::Model(cfg) => {
                self.transcript.push(TranscriptItem::Note(format!(
                    "applying local model config: {}",
                    cfg.summary()
                )));
                InputAction::SetModel(cfg)
            }
            settings_dialog::DialogAction::Preview(name) => {
                theme::set_theme(name);
                self.dialog = Some(dialog);
                InputAction::None
            }
            settings_dialog::DialogAction::Theme(name) => {
                self.apply_theme(name);
                InputAction::None
            }
            settings_dialog::DialogAction::Restore(info) => self.restore_session(&info),
            settings_dialog::DialogAction::Persona(persona) => {
                self.dialog = None;
                self.save_persona(&persona)
            }
        }
    }

    /// Persist a submitted persona form to `~/.pixy/persona.yaml`.
    fn save_persona(&mut self, persona: &Persona) -> InputAction {
        match persona.save(&self.home) {
            Ok(()) => {
                self.transcript.push(TranscriptItem::Note(
                    "persona saved to ~/.pixy/persona.yaml (applies from the next session)"
                        .to_string(),
                ));
            }
            Err(error) => self.transcript.push(TranscriptItem::Error(format!(
                "could not save persona: {error}"
            ))),
        }
        InputAction::None
    }

    /// Load the chosen transcript, rebuild the visible transcript from it and
    /// hand the session to the worker so the next turn continues it.
    fn restore_session(&mut self, info: &SessionInfo) -> InputAction {
        match Session::load(&info.path) {
            Ok(session) => {
                self.show_session(&session);
                InputAction::RestoreSession(session)
            }
            Err(error) => {
                self.transcript.push(TranscriptItem::Error(format!(
                    "could not restore {}: {error}",
                    info.id
                )));
                InputAction::None
            }
        }
    }

    /// Replace the chat view with the persisted messages of `session`.
    fn show_session(&mut self, session: &Session) {
        self.transcript.clear();
        self.queue.clear();
        self.selection = None;
        self.pending_drag = None;
        self.streaming = None;
        self.scroll = 0;
        self.auto_scroll = true;
        self.state = AgentState::Idle;
        self.compacting = false;
        self.compaction_started = None;
        self.session_tokens = compaction::count_tokens(&session.messages);
        self.tokens = 0;

        let mut shown = 0;
        for message in &session.messages {
            let role = message["role"].as_str().unwrap_or("");
            let Some(content) = message_text(message.get("content")) else {
                continue;
            };
            let item = match role {
                "user" if content.starts_with("TOOL_RESULT: ") => continue,
                "user" if content.starts_with(compaction::SUMMARY_PREFIX) => {
                    TranscriptItem::Note("earlier turns compacted into a summary".to_string())
                }
                "user" => TranscriptItem::User(content.to_string()),
                "assistant" => {
                    let visible = text_without_tool_call(&content);
                    if visible.trim().is_empty() {
                        continue;
                    }
                    TranscriptItem::Assistant {
                        content: visible,
                        cancelled: false,
                    }
                }
                _ => continue,
            };
            shown += 1;
            self.transcript.push(item);
        }
        self.transcript.push(TranscriptItem::Note(format!(
            "restored {} ({shown} messages) from {}",
            session.id(),
            session.workdir().display()
        )));
    }

    /// Apply a theme immediately and persist it to ~/.pixy/settings.yaml.
    fn apply_theme(&mut self, name: theme::ThemeName) {
        theme::set_theme(name);
        self.opening_theme = Some(name);
        let mut settings = crate::settings::Settings::load(&self.home).unwrap_or_default();
        settings.theme = Some(name.label().to_string());
        match settings.save(&self.home) {
            Ok(()) => self.transcript.push(TranscriptItem::Note(format!(
                "theme set to {} (saved to ~/.pixy/settings.yaml)",
                name.label()
            ))),
            Err(error) => self.transcript.push(TranscriptItem::Error(format!(
                "theme applied for this session but could not save: {error}"
            ))),
        }
    }

    fn handle_control_key(&mut self, key: KeyEvent) -> InputAction {
        match key.code {
            KeyCode::Char('c') => InputAction::Quit,
            // Full write/edit preview overlay for the latest diff card (§4).
            KeyCode::Char('o') | KeyCode::Char('O') => {
                self.open_preview();
                InputAction::None
            }
            // Keyboard path for the card toggle (click also toggles, §2).
            // Was a bare `e` on an empty input line, which swallowed the
            // first character of every message starting with "e".
            KeyCode::Char('t') | KeyCode::Char('T') => {
                self.toggle_last_card();
                InputAction::None
            }
            // Cancel the last queued message (design notes §6).
            KeyCode::Char('k') => {
                self.queue.pop();
                InputAction::None
            }
            // Recall the last queued message into the input for editing (§6).
            KeyCode::Char('r') => {
                self.recall_queued();
                InputAction::None
            }
            KeyCode::Char('u') => {
                self.input.clear();
                self.attachments.clear();
                self.cursor = 0;
                InputAction::None
            }
            KeyCode::Char('w') => {
                self.delete_word_back();
                InputAction::None
            }
            // Emacs-style line motion (§7 "may offer vi/emacs editing").
            KeyCode::Char('a') => {
                self.cursor = self.line_start();
                InputAction::None
            }
            KeyCode::Char('e') => {
                self.cursor = self.line_end();
                InputAction::None
            }
            KeyCode::Char('p') => {
                self.move_line(-1);
                InputAction::None
            }
            KeyCode::Char('n') => {
                self.move_line(1);
                InputAction::None
            }
            _ => InputAction::None,
        }
    }

    /// Layered Esc: cancel stream > clear input.
    fn handle_esc(&mut self) -> InputAction {
        if self.is_busy() {
            self.stop_now();
            return InputAction::Cancel;
        }
        if !self.input.is_empty() || !self.attachments.is_empty() {
            self.input.clear();
            self.attachments.clear();
            self.cursor = 0;
        }
        InputAction::None
    }

    /// Stop the turn locally, the instant Esc is pressed.
    ///
    /// The worker needs a round-trip to notice the cancel flag (and a running
    /// command even longer); the UI must not keep the spinner and the live
    /// THINKING block up until then. So the thinking buffer is dropped here,
    /// the state goes to `Cancelled`, and the red stop line lands on the chat —
    /// all before the `Cancel` command is even sent.
    fn stop_now(&mut self) {
        self.cancel_pending = true;
        // Drop the live thinking/reply tail: it is no longer being produced.
        self.flush_streaming(true);
        self.streaming = None;
        self.compacting = false;
        self.compaction_started = None;
        self.state = AgentState::Cancelled;
        self.transcript.push(TranscriptItem::System(format!(
            "{} session stopped — press Enter with a new message to continue",
            glyphs::cancelled()
        )));
        self.auto_scroll = true;
    }

    fn handle_enter(&mut self) -> InputAction {
        let mut text = self.input.trim().to_string();
        // With the palette open, ↑/↓ only moves the highlight — the input may
        // still be just "/". Enter must run the highlighted command, not that
        // partial text. Tab keeps its old behavior (complete without running).
        if self.palette_active() {
            let candidates = self.palette_candidates();
            if !candidates.is_empty() {
                let sel = self.palette_sel.min(candidates.len() - 1);
                text = candidates[sel].0.to_string();
                self.input = text.clone();
                self.cursor = self.input.len();
            }
        }
        if text.starts_with('/') {
            if let Some(action) = self.run_command(&text) {
                self.reset_input();
                return action;
            }
        }
        if text.is_empty() && self.attachments.is_empty() {
            return InputAction::None;
        }
        let sent = self.compose_message(&text);
        self.reset_input();
        // A new message lifts the stop: the session resumes, it is not paused.
        self.cancel_pending = false;
        self.history.push(text);
        self.history_pos = None;
        self.auto_scroll = true;
        // A paused session resumes here: the messages held back by the last
        // cancel go out ahead of the new one, so nothing typed is ever dropped.
        let mut held = std::mem::take(&mut self.queue);
        self.queue_on_hold = false;
        if self.is_busy() {
            // Queue while the agent runs; Ctrl+K cancels the last entry.
            self.queue.push(sent);
            return InputAction::None;
        }
        held.push(sent);
        // The oldest held message starts the turn; the rest stay queued and
        // flush once the worker goes idle.
        let first = held.remove(0);
        self.queue = held;
        InputAction::Send(first)
    }

    /// Pull the last queued message back into the input so it can be edited (§6).
    fn recall_queued(&mut self) {
        if let Some(text) = self.queue.pop() {
            self.input = text;
            self.cursor = self.input.len();
            self.auto_scroll = true;
        }
    }

    /// Clear input, attachments, cursor and palette selection.
    fn reset_input(&mut self) {
        self.input.clear();
        self.attachments.clear();
        self.cursor = 0;
        self.palette_sel = 0;
    }

    /// Final message text: typed input plus any paste attachments (§7).
    fn compose_message(&self, text: &str) -> String {
        if self.attachments.is_empty() {
            return text.to_string();
        }
        let mut full = String::from(text);
        full.push_str("\n\n[pasted attachments]\n");
        for attachment in &self.attachments {
            full.push_str(attachment);
            full.push('\n');
        }
        full
    }

    /// Run an exact local slash command; None when the text isn't one.
    fn run_command(&mut self, text: &str) -> Option<InputAction> {
        let (name, rest) = text.split_once(' ').unwrap_or((text, ""));
        let arg = rest.trim();
        match name {
            "/plan" => match arg.to_ascii_lowercase().as_str() {
                "" | "status" => {
                    match crate::plan::load(&self.workdir) {
                        Ok(Some(content)) => {
                            let plan = crate::plan::parse(&content);
                            let note = if plan.steps.is_empty() {
                                "plan status: PLAN.md exists but has no checkbox steps yet"
                                    .to_string()
                            } else {
                                format!("plan status:\n{}", plan.status_line())
                            };
                            self.transcript.push(TranscriptItem::Note(note));
                        }
                        Ok(None) => self.transcript.push(TranscriptItem::Note(
                            "plan status: no PLAN.md in this folder yet".to_string(),
                        )),
                        Err(error) => self.transcript.push(TranscriptItem::Error(format!(
                            "could not read PLAN.md: {error}"
                        ))),
                    }
                    Some(InputAction::None)
                }
                "on" | "off" => Some(InputAction::SetPlanMode(arg.eq_ignore_ascii_case("on"))),
                _ => {
                    self.transcript.push(TranscriptItem::Error(
                        "usage: /plan {on|off|status}".to_string(),
                    ));
                    Some(InputAction::None)
                }
            },
            "/quit" => Some(InputAction::Quit),
            "/clear" => {
                // Wipe the view *and* the state anchored to it: a leftover
                // selection or drag would keep highlighting rows (and routing
                // clicks) against a transcript that is no longer there.
                self.transcript.clear();
                self.selection = None;
                self.pending_drag = None;
                self.scroll = 0;
                self.scroll_target = 0;
                self.view_scroll = 0;
                self.auto_scroll = true;
                self.new_output = false;
                Some(InputAction::None)
            }
            "/help" => {
                self.transcript
                    .push(TranscriptItem::Note(HELP_TEXT.to_string()));
                Some(InputAction::None)
            }
            "/sessions" | "/session" | "/resume" => {
                let sessions = match Session::list_for_workdir(&self.home, &self.workdir) {
                    Ok(sessions) => sessions,
                    Err(error) => {
                        self.transcript.push(TranscriptItem::Error(format!(
                            "could not list sessions for {}: {error}",
                            self.workdir.display()
                        )));
                        return Some(InputAction::None);
                    }
                };
                if arg == "list" {
                    if sessions.is_empty() {
                        self.transcript.push(TranscriptItem::Note(format!(
                            "no saved sessions for {}",
                            self.workdir.display()
                        )));
                    } else {
                        let lines: Vec<String> = sessions
                            .iter()
                            .map(|session| {
                                format!(
                                    "  {} ({} msgs) {}",
                                    session.id, session.message_count, session.preview
                                )
                            })
                            .collect();
                        self.transcript.push(TranscriptItem::Note(format!(
                            "sessions for {}:\n{}",
                            self.workdir.display(),
                            lines.join("\n")
                        )));
                    }
                    return Some(InputAction::None);
                }
                if !arg.is_empty() {
                    self.transcript.push(TranscriptItem::Error(
                        "usage: /sessions (opens the picker) · /sessions list".to_string(),
                    ));
                    return Some(InputAction::None);
                }
                if self.is_busy() {
                    self.transcript.push(TranscriptItem::Error(
                        "finish or cancel the current turn before restoring a session".to_string(),
                    ));
                    return Some(InputAction::None);
                }
                if sessions.is_empty() {
                    self.transcript.push(TranscriptItem::Note(format!(
                        "no saved sessions for {}",
                        self.workdir.display()
                    )));
                    return Some(InputAction::None);
                }
                self.dialog = Some(settings_dialog::SettingsDialog::Sessions(
                    settings_dialog::SessionPicker::new(sessions),
                ));
                Some(InputAction::None)
            }
            "/persona" => {
                let stored = crate::persona::Persona::load(&self.home).unwrap_or_default();
                self.dialog = Some(settings_dialog::SettingsDialog::Persona(
                    super::persona::PersonaForm::new(&stored),
                ));
                Some(InputAction::None)
            }
            "/themes" | "/theme" => {
                if arg.is_empty() {
                    let current = theme::current_theme();
                    self.opening_theme = Some(current);
                    self.dialog = Some(settings_dialog::SettingsDialog::Themes(
                        settings_dialog::ThemesDialog::new(current),
                    ));
                    return Some(InputAction::None);
                }
                // Direct form remains as a shortcut; the dialog is the normal path.
                let Some(name) = theme::ThemeName::from_name(arg) else {
                    self.transcript.push(TranscriptItem::Error(format!(
                        "unknown theme '{}'. choose: Cherry | Purple | Green | Blue | Orange",
                        arg
                    )));
                    return Some(InputAction::None);
                };
                self.apply_theme(name);
                Some(InputAction::None)
            }
            "/model" => {
                if arg.is_empty() {
                    let cfg = ModelConfig::new(
                        self.base_url
                            .clone()
                            .unwrap_or_else(|| "http://127.0.0.1:8080/v1".to_string()),
                        self.model.clone(),
                        self.thinking
                            .as_deref()
                            .and_then(ThinkingMode::from_name)
                            .unwrap_or(ThinkingMode::Off),
                    );
                    self.dialog = Some(settings_dialog::SettingsDialog::Model(
                        settings_dialog::ModelDialog::new(&cfg),
                    ));
                    return Some(InputAction::None);
                }
                if arg == "list" {
                    self.transcript.push(TranscriptItem::Note(
                        "requesting model list from local server…".to_string(),
                    ));
                    return Some(InputAction::ListModels);
                }
                let mut cfg = ModelConfig::new(
                    self.base_url
                        .clone()
                        .unwrap_or_else(|| "http://127.0.0.1:8080/v1".to_string()),
                    self.model.clone(),
                    self.thinking
                        .as_deref()
                        .and_then(ThinkingMode::from_name)
                        .unwrap_or(ThinkingMode::Off),
                );
                let mut changed = false;
                let parts: Vec<&str> = arg.split_whitespace().collect();
                let mut i = 0;
                while i < parts.len() {
                    match parts[i] {
                        "set" | "name" | "model" => {
                            if let Some(v) = parts.get(i + 1) {
                                cfg.model = (*v).to_string();
                                changed = true;
                                i += 2;
                                continue;
                            } else {
                                self.transcript.push(TranscriptItem::Error(
                                    "usage: /model set <model-name>".to_string(),
                                ));
                                return Some(InputAction::None);
                            }
                        }
                        "url" | "base" | "base_url" => {
                            if let Some(v) = parts.get(i + 1) {
                                let url = normalize_base_url(v);
                                if !is_local_base_url(&url) {
                                    self.transcript.push(TranscriptItem::Error(format!(
                                        "refusing non-local URL '{}'. /model supports local models only (http://127.0.0.1/... or http://localhost/...).",
                                        url
                                    )));
                                    return Some(InputAction::None);
                                }
                                cfg.base_url = url;
                                changed = true;
                                i += 2;
                                continue;
                            } else {
                                self.transcript.push(TranscriptItem::Error(
                                    "usage: /model url <http://127.0.0.1:8080/v1>".to_string(),
                                ));
                                return Some(InputAction::None);
                            }
                        }
                        "thinking" | "think" => {
                            if let Some(v) = parts.get(i + 1) {
                                if let Some(mode) = ThinkingMode::from_name(v) {
                                    cfg.thinking = mode;
                                    changed = true;
                                    i += 2;
                                    continue;
                                } else {
                                    self.transcript.push(TranscriptItem::Error(format!(
                                        "unknown thinking mode '{}'. use: off|low|medium|high|extra_high",
                                        v
                                    )));
                                    return Some(InputAction::None);
                                }
                            } else {
                                self.transcript.push(TranscriptItem::Error(
                                    "usage: /model thinking <off|low|medium|high|extra_high>"
                                        .to_string(),
                                ));
                                return Some(InputAction::None);
                            }
                        }
                        "style" | "shape" => {
                            // M10: which backend's reasoning request shape this
                            // endpoint expects. One shape per request, never all.
                            if let Some(v) = parts.get(i + 1) {
                                match ThinkingStyle::from_name(v) {
                                    Some(style) => {
                                        cfg.thinking_style = style;
                                        changed = true;
                                        i += 2;
                                        continue;
                                    }
                                    None => {
                                        self.transcript.push(TranscriptItem::Error(format!(
                                            "unknown thinking style '{}'. use: none|openai|nested|chat_template",
                                            v
                                        )));
                                        return Some(InputAction::None);
                                    }
                                }
                            } else {
                                self.transcript.push(TranscriptItem::Error(
                                    "usage: /model style <none|openai|nested|chat_template>"
                                        .to_string(),
                                ));
                                return Some(InputAction::None);
                            }
                        }
                        "use" => {
                            // /model use <url?> <name?> <thinking?> (best-effort parse)
                            i += 1;
                            continue;
                        }
                        v => {
                            if let Some(mode) = ThinkingMode::from_name(v) {
                                cfg.thinking = mode;
                                changed = true;
                            } else if v.starts_with("http://") || v.starts_with("https://") {
                                let url = normalize_base_url(v);
                                if !is_local_base_url(&url) {
                                    self.transcript.push(TranscriptItem::Error(format!(
                                        "refusing non-local URL '{}'. /model supports local models only (http://127.0.0.1/... or http://localhost/...).",
                                        url
                                    )));
                                    return Some(InputAction::None);
                                }
                                cfg.base_url = url;
                                changed = true;
                            } else {
                                // Treat as model name (allow slashes/colons).
                                cfg.model = v.to_string();
                                changed = true;
                            }
                        }
                    }
                    i += 1;
                }
                if !changed {
                    self.transcript.push(TranscriptItem::Error(
                        "could not parse /model arguments. try /model for help.".to_string(),
                    ));
                    return Some(InputAction::None);
                }
                self.transcript.push(TranscriptItem::Note(format!(
                    "applying model config: {}",
                    cfg.summary()
                )));
                Some(InputAction::SetModel(cfg))
            }
            _ => None,
        }
    }

    /// True while the user is typing a `/command` (no space yet).
    fn palette_active(&self) -> bool {
        self.input.starts_with('/') && !self.input.contains(' ')
    }

    /// Fuzzy-ranked commands for the current `/query` (§7).
    fn palette_candidates(&self) -> Vec<(&'static str, &'static str)> {
        if !self.palette_active() {
            return Vec::new();
        }
        let query = &self.input[1..];
        let mut matches: Vec<(&'static str, &'static str)> = SLASH_COMMANDS
            .iter()
            .copied()
            .filter(|(name, _)| query.is_empty() || fuzzy_match(query, name))
            .collect();
        matches.sort_by(|a, b| {
            b.0.starts_with(query)
                .cmp(&a.0.starts_with(query))
                .then_with(|| a.0.cmp(b.0))
        });
        matches
    }

    fn palette_move(&mut self, dir: i32) {
        let count = self.palette_candidates().len();
        if count == 0 {
            return;
        }
        let last = count - 1;
        self.palette_sel = if dir < 0 {
            if self.palette_sel == 0 {
                last
            } else {
                self.palette_sel - 1
            }
        } else {
            (self.palette_sel + 1).min(last)
        };
    }

    /// Tab: complete the slash command, else an `@path` token (§7).
    fn complete_token(&mut self) {
        let candidates = self.palette_candidates();
        if !candidates.is_empty() {
            let sel = self.palette_sel.min(candidates.len() - 1);
            let (name, _) = candidates[sel];
            self.input = name.to_string();
            self.cursor = self.input.len();
            self.palette_sel = 0;
            return;
        }
        self.complete_at_path();
    }

    /// Complete the `@path` token under the cursor with filesystem matches.
    fn complete_at_path(&mut self) {
        let Some(at) = self.input[..self.cursor].rfind('@') else {
            return;
        };
        let partial = &self.input[at + 1..self.cursor];
        if partial.contains([' ', '\t', '\n']) {
            return;
        }
        let (dir, stem) = match partial.rfind('/') {
            Some(i) => (&partial[..i], &partial[i + 1..]),
            None => ("", partial),
        };
        let dir_path = if dir.is_empty() { "." } else { dir };
        let Ok(entries) = std::fs::read_dir(dir_path) else {
            return;
        };
        let dir_prefix = &partial[..partial.rfind('/').map_or(0, |i| i + 1)];
        let mut hits: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                if !name.starts_with(stem) {
                    return None;
                }
                let slash = if entry.path().is_dir() { "/" } else { "" };
                Some(format!("@{dir_prefix}{name}{slash}"))
            })
            .collect();
        if hits.is_empty() {
            return;
        }
        hits.sort();
        let completion = match hits.as_slice() {
            [only] => only.clone(),
            _ => common_prefix(&hits),
        };
        if completion == self.input[at..self.cursor] {
            return;
        }
        self.input.replace_range(at..self.cursor, &completion);
        self.cursor = at + completion.len();
        self.palette_sel = 0;
    }

    fn insert_at_cursor(&mut self, text: &str) {
        self.input.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.palette_sel = 0;
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.input[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        self.input.remove(prev);
        self.cursor = prev;
        self.palette_sel = 0;
    }

    fn delete_forward(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        self.input.remove(self.cursor);
        self.palette_sel = 0;
    }

    fn move_cursor(&mut self, dir: i32) {
        if dir < 0 {
            self.cursor = self.input[..self.cursor]
                .char_indices()
                .next_back()
                .map_or(0, |(i, _)| i);
        } else {
            self.cursor = self.input[self.cursor..]
                .char_indices()
                .nth(1)
                .map_or(self.input.len(), |(i, _)| self.cursor + i);
        }
    }

    fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let head = &self.input[..self.cursor];
        let cut = head
            .trim_end_matches(|c: char| {
                c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '/'
            })
            .len();
        let cut = if cut == head.len() {
            head.trim_end().len()
        } else {
            cut
        };
        self.input.drain(cut..self.cursor);
        self.cursor = cut;
        self.palette_sel = 0;
    }

    fn line_start(&self) -> usize {
        self.input[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.input[self.cursor..]
            .find('\n')
            .map_or(self.input.len(), |i| self.cursor + i)
    }

    /// Move the cursor one line up/down, keeping the char column (§7).
    fn move_line(&mut self, dir: i32) {
        let start = self.line_start();
        let col = self.input[start..self.cursor].chars().count();
        if dir < 0 {
            if start == 0 {
                return;
            }
            let prev_start = self.input[..start - 1].rfind('\n').map_or(0, |i| i + 1);
            let line = &self.input[prev_start..start - 1];
            self.cursor = prev_start + char_offset(line, col);
        } else {
            let end = self.line_end();
            if end >= self.input.len() {
                return;
            }
            let next_start = end + 1;
            let next_nl = self.input[next_start..]
                .find('\n')
                .map_or(self.input.len(), |i| next_start + i);
            let line = &self.input[next_start..next_nl];
            self.cursor = next_start + char_offset(line, col);
        }
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let pos = self
            .history_pos
            .take()
            .map_or(self.history.len() - 1, |p| p.saturating_sub(1));
        self.history_pos = Some(pos);
        self.input = self.history[pos].clone();
        self.cursor = self.input.len();
    }

    fn history_next(&mut self) {
        let Some(pos) = self.history_pos else {
            return;
        };
        if pos + 1 >= self.history.len() {
            self.history_pos = None;
            self.input.clear();
            self.cursor = 0;
        } else {
            self.history_pos = Some(pos + 1);
            self.input = self.history[pos + 1].clone();
            self.cursor = self.input.len();
        }
    }

    /// Handle a bracketed paste: big pastes become attachment chips (§7),
    /// small ones insert at the cursor.
    pub fn handle_paste(&mut self, text: &str) {
        const CHIP_MIN_CHARS: usize = 300;
        const CHIP_MAX_LINES: usize = 3;
        if text.chars().count() > CHIP_MIN_CHARS || text.lines().count() > CHIP_MAX_LINES {
            self.attachments.push(text.to_string());
            self.palette_sel = 0;
        } else {
            self.insert_at_cursor(text);
        }
    }

    pub fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        frame.render_widget(
            Block::default().style(Style::default().bg(theme::bg())),
            area,
        );

        let layout = pane_layout(area, self.input_pane_height(area.width));

        let workdir_label = truncate_chars(&self.workdir.display().to_string(), 48);
        widgets::draw_header(
            frame,
            layout.header,
            &widgets::HeaderInfo {
                workdir: &workdir_label,
            },
        );
        let main_area = layout.chat;
        self.chat_area = main_area;
        self.input_area = layout.input;
        let chat_width = main_area.width.saturating_sub(2);
        let (lines, owners) = self.chat_lines(chat_width);
        let lines = apply_selection(lines, chat_width, self.selection);
        let scroll = self.chat_scroll(&lines, main_area);
        self.view_scroll = scroll;
        let inner_height = main_area.height.saturating_sub(2);
        let total_visual = visual_line_count(&lines, chat_width);
        if main_area.width < 20 || main_area.height < 3 {
            self.image_anchors = Vec::new();
            let msg = ratatui::widgets::Paragraph::new("terminal too small")
                .style(theme::error_text())
                .block(
                    ratatui::widgets::Block::default()
                        .borders(ratatui::widgets::Borders::ALL)
                        .border_type(ratatui::widgets::BorderType::Rounded)
                        .border_style(theme::chat_border()),
                );
            frame.render_widget(msg, main_area);
        } else {
            self.image_anchors = self.image_anchors_for(&lines, &owners, main_area, scroll);
            widgets::draw_chat(frame, main_area, lines, scroll, total_visual, inner_height);
        }
        if let Some(side) = layout.side {
            let tor = crate::tools::internet::tor_status();
            widgets::draw_side_panel(
                frame,
                side,
                &widgets::SidePanelInfo {
                    model: &self.model,
                    thinking: self.thinking.as_deref().unwrap_or("off"),
                    vision: self.vision.label(),
                    context_pct: self.context_percent(),
                    session_tokens: self.session_tokens,
                    context_window: self.context_window,
                    offline: tor.offline,
                    tor_bootstrapped: tor.bootstrapped,
                    tor_state: &tor.bootstrap_state,
                    tor_last_action: &tor.last_action,
                    tor_last_target: &tor.last_target,
                    tor_last_result: &tor.last_result,
                    tor_requests: tor.requests,
                    tor_rotations: tor.circuit_rotations,
                },
            );
        }
        if !self.auto_scroll && self.new_output {
            widgets::draw_follow_pill(frame, main_area);
        }
        let candidates = self.palette_candidates();
        if !candidates.is_empty() {
            widgets::draw_command_palette(frame, main_area, &candidates, self.palette_sel);
        }
        // Modals and the palette cover the chat: hide image layers instead of
        // floating them above the overlay.
        if !candidates.is_empty() || self.dialog.is_some() || self.preview.is_some() {
            self.image_anchors = Vec::new();
        }
        widgets::draw_input(
            frame,
            layout.input,
            &widgets::InputView {
                text: &self.input,
                cursor: self.cursor,
                chips: &self.attachments,
                queued: self.queue.len(),
                active: !self.is_busy(),
            },
        );
        widgets::draw_status(frame, layout.status, self.status_line(layout.status.width));
        if let Some(dialog) = &mut self.dialog {
            dialog.draw(frame, main_area);
        }
        if let Some(overlay) = &self.preview {
            overlay.draw(frame, main_area);
        }
    }

    /// Height of the input pane: attachment chips, the input's *wrapped* rows
    /// (not its newline count — a long single line wraps to several screen
    /// rows), plus the border. Capped so a runaway paste cannot squeeze the
    /// chat out; `draw_input` scrolls the overflow and marks it.
    fn input_pane_height(&self, area_width: u16) -> u16 {
        const MAX_ROWS: u16 = 8;
        let rows = widgets::input_content_rows(&self.input, self.attachments.len(), area_width);
        let rows = rows.max(1).min(MAX_ROWS as usize);
        (rows as u16) + 2
    }

    /// The tool currently running (or queued), for the status bar (§5).
    fn running_tool(&self) -> Option<&str> {
        self.transcript.iter().rev().find_map(|item| match item {
            TranscriptItem::Tool(card)
                if card.status == ToolStatus::Running || card.status == ToolStatus::Queued =>
            {
                Some(card.tool.as_str())
            }
            _ => None,
        })
    }

    /// Page the transcript by roughly one screenful (`dir` -1 up, +1 down).
    /// Paging is expressed against the *visible* rows so it scales with the
    /// pane instead of moving a fixed three rows on every terminal size.
    fn page_scroll(&mut self, dir: i32) {
        let page = self.chat_area.height.saturating_sub(2).max(1);
        let rows = i32::from(page).saturating_mul(dir);
        let target = if rows < 0 {
            self.scroll.saturating_sub(rows.unsigned_abs() as u16)
        } else {
            self.scroll.saturating_add(rows as u16)
        };
        self.scroll_to(target);
    }

    /// Aim the transcript at `target`, clamped to the scrollback. This records
    /// the gesture's intent immediately — `scroll_target` follows the press, so
    /// callers can ask `is_animating` right away instead of after a frame, and
    /// the view glides there from wherever it currently sits.
    fn scroll_to(&mut self, target: u16) {
        self.scroll = target.min(self.max_scroll);
        self.scroll_target = self.scroll;
        self.auto_scroll = self.scroll >= self.max_scroll;
        if self.auto_scroll {
            self.new_output = false;
        }
    }

    /// Snap straight to the transcript tail and stay pinned there.
    fn snap_to_tail(&mut self) {
        self.scroll = self.max_scroll;
        self.scroll_target = self.max_scroll;
        self.view_scroll = self.max_scroll;
        self.auto_scroll = true;
        self.new_output = false;
    }

    /// True while `view_scroll` is still easing towards its target, so the
    /// event loop keeps drawing frames until the motion settles.
    pub fn is_animating(&self) -> bool {
        self.view_scroll != self.scroll_target
    }

    /// Compute the chat viewport's scroll offset and refresh `max_scroll`.
    /// Auto-follow pins to the bottom in one step (streaming output must never
    /// lag behind the transcript tail); a manual scroll eases towards its
    /// target so a wheel flick or a page jump glides instead of teleporting.
    fn chat_scroll(&mut self, lines: &[Line<'static>], area: Rect) -> u16 {
        let inner_width = area.width.saturating_sub(2);
        let inner_height = area.height.saturating_sub(2);
        let visual_rows = visual_line_count(lines, inner_width);
        self.max_scroll = visual_rows.saturating_sub(inner_height);
        // Keep the authoritative offset clamped: after a resize (or a card
        // collapse) it can sit past the end, which made the next wheel-down
        // jump instead of continuing the scroll.
        self.scroll = self.scroll.min(self.max_scroll);
        if self.auto_scroll {
            // Follow snaps: while streaming, the target grows every frame, so
            // easing here would leave the view permanently behind the tail.
            // The authoritative offset has to track the tail too, or the next
            // manual gesture would page from a stale 0 instead of the bottom.
            self.scroll = self.max_scroll;
            self.scroll_target = self.max_scroll;
            return self.max_scroll;
        }
        // A user gesture eases over a few frames instead of teleporting.
        // `scroll_to` records the target at press time so a gesture is already
        // animating before its first frame; reconciling again here keeps direct
        // offset writes (resize, card collapse, tests) driving the view too.
        self.scroll_target = self.scroll;
        ease_scroll(self.view_scroll, self.scroll_target)
    }

    /// Cell rect an image's placeholder occupies at the given pane width —
    /// the single source of truth shared by the row reservation (chat_lines)
    /// and the anchor scan, so both always agree.
    fn image_cell_rect(&self, image: &ToolImage, width: u16) -> (u16, u16) {
        let (cell_w, cell_h) = kitty::cell_size();
        kitty::cell_rect(image.width, image.height, cell_w, cell_h, width)
    }

    /// Terminal-absolute anchors for every image block intersecting the chat
    /// viewport. An image block is a label row followed by blank rows owned
    /// by the same card; the scan walks the owner map and keeps blank runs
    /// whose preceding row is that card's label. Blocks cut by a viewport
    /// edge get a source-cropped anchor, never a shrunken one, so scrolling
    /// reveals the hidden part of the image at its original scale.
    fn image_anchors_for(
        &self,
        lines: &[Line<'static>],
        owners: &[Option<u64>],
        main_area: Rect,
        scroll: u16,
    ) -> Vec<kitty::ImageAnchor> {
        let prefix = Self::image_label_prefix();
        let mut anchors = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let Some(card_id) = owners[i] else {
                i += 1;
                continue;
            };
            if !is_blank_line(&lines[i]) {
                i += 1;
                continue;
            }
            let start = i;
            while i < lines.len() && owners[i] == Some(card_id) && is_blank_line(&lines[i]) {
                i += 1;
            }
            let labelled = start > 0
                && owners[start - 1] == Some(card_id)
                && line_text(&lines[start - 1]).starts_with(&prefix);
            if labelled {
                anchors.extend(self.anchor_for_block(
                    card_id,
                    start,
                    (i - start) as u16,
                    main_area,
                    scroll,
                ));
            }
        }
        anchors
    }

    /// Anchor for one image block when any of its rows are visible. Visibility
    /// is decided in transcript indices *before* any screen row exists: the
    /// bottom edge crops the source height, the top edge advances the source
    /// y offset. The destination keeps the image's full width; only its height
    /// follows the visible rows. Scaling the destination down made images
    /// shrink while scrolling, so the hidden part is selected in source pixels
    /// instead and displayed at the same scale.
    fn anchor_for_block(
        &self,
        card_id: u64,
        line_idx: usize,
        rows: u16,
        main_area: Rect,
        scroll: u16,
    ) -> Option<kitty::ImageAnchor> {
        let image = self.transcript.iter().rev().find_map(|item| match item {
            TranscriptItem::Tool(card) if card.id == card_id => card.image.as_deref(),
            _ => None,
        })?;
        let inner_width = main_area.width.saturating_sub(2);
        let (cols, _) = self.image_cell_rect(image, inner_width);
        let top = main_area.y + 1;
        let inner_height = main_area.height.saturating_sub(2);
        // The viewport shows transcript rows [scroll, scroll + inner_height).
        let viewport_start = scroll as usize;
        let viewport_end = viewport_start + inner_height as usize;
        let block_end = line_idx + rows as usize;
        let visible_start = line_idx.max(viewport_start);
        let visible_end = block_end.min(viewport_end);
        if visible_start >= visible_end {
            return None;
        }
        let skip_rows = (visible_start - line_idx) as u16;
        let visible_rows = (visible_end - visible_start) as u16;
        Some(kitty::ImageAnchor {
            card_id,
            row: top + (visible_start - viewport_start) as u16,
            col: main_area.x + 1,
            cols,
            rows: visible_rows,
            crop: Self::image_crop(image, rows, skip_rows, visible_rows),
        })
    }

    /// Source-pixel crop matching `skip_rows..skip_rows + visible_rows` of a
    /// placeholder block. `FULL` avoids emitting crop keys for the common case
    /// so a fully visible image is placed exactly as before.
    fn image_crop(
        image: &ToolImage,
        rows: u16,
        skip_rows: u16,
        visible_rows: u16,
    ) -> kitty::ImageCrop {
        let rows = rows.max(1) as u64;
        if skip_rows == 0 && visible_rows as u64 == rows {
            return kitty::ImageCrop::FULL;
        }
        let height = image.height.max(1) as u64;
        let y0 = (height * skip_rows as u64 / rows).min(height - 1);
        let y1 = (height * (skip_rows as u64 + visible_rows as u64) / rows)
            .max(y0 + 1)
            .min(height);
        kitty::ImageCrop {
            x: 0,
            y: y0 as u32,
            w: image.width.max(1),
            h: (y1 - y0) as u32,
        }
    }

    /// Prefix marking an image block's label row. The anchor scan uses it to
    /// tell image blocks apart from incidental blank rows inside cards.
    fn image_label_prefix() -> String {
        format!("  {} ", glyphs::image())
    }

    /// One-line label above an inline image: glyph + tool label + dimensions.
    /// Truncated to the pane width so it never wraps — a block is always
    /// exactly one label row + N blank rows.
    fn image_label_line(image: &ToolImage, width: u16) -> Line<'static> {
        let text = truncate_chars(
            &format!(
                "{}{} ({}×{})",
                Self::image_label_prefix(),
                image.label,
                image.width,
                image.height
            ),
            width as usize,
        );
        Line::from(Span::styled(text, theme::tool_text()))
    }

    /// Single-line stand-in for terminals without graphics support: no rows
    /// reserved, nothing for the layer sync to anchor. Truncated to the pane
    /// width like the inline label — image rows never wrap.
    fn image_fallback_line(image: &ToolImage, width: u16) -> Line<'static> {
        let text = truncate_chars(
            &format!(
                "{}{} ({}×{}) — terminal has no inline image support",
                Self::image_label_prefix(),
                image.label,
                image.width,
                image.height
            ),
            width as usize,
        );
        Line::from(Span::styled(text, theme::reasoning_text()))
    }

    /// Transcript rows plus a parallel map of "which tool card owns this
    /// line" — used to route mouse clicks back to card toggles.
    fn chat_lines(&self, width: u16) -> (Vec<Line<'static>>, Vec<Option<u64>>) {
        let mut rows: Vec<TranscriptRow> = Vec::new();
        for item in &self.transcript {
            match item {
                TranscriptItem::User(text) => {
                    rows.push(TranscriptRow::plain(Self::message_line(
                        DisplayRole::User,
                        text.clone(),
                    )));
                }
                TranscriptItem::Assistant { content, cancelled } => {
                    let (visible, thinking) = split_thinking(content);
                    if let Some(think) = thinking.filter(|t| !t.trim().is_empty()) {
                        rows.push(TranscriptRow::plain(Line::from(vec![
                            Span::styled(
                                format!(" {} ", glyphs::thinking()),
                                theme::reasoning_label(),
                            ),
                            Span::styled(
                                "THINKING (hidden from answer)".to_string(),
                                theme::reasoning_label(),
                            ),
                        ])));
                        for line in think.lines().take(24) {
                            rows.push(TranscriptRow::thinking(line));
                        }
                        let total = think.lines().count();
                        if total > 24 {
                            rows.push(TranscriptRow::plain(Line::from(Span::styled(
                                format!("   └ … {} more thinking lines", total - 24),
                                theme::reasoning_gutter(),
                            ))));
                        }
                    }
                    if !visible.trim().is_empty() {
                        let mut rendered = markdown::render(&visible);
                        if let Some(first) = rendered.first_mut() {
                            first.line.spans.splice(0..0, pixy_label_spans());
                        }
                        if *cancelled {
                            if let Some(last) = rendered.last_mut() {
                                last.line.spans.push(Span::styled(
                                    format!("  {} cancelled", glyphs::cancelled()),
                                    theme::tool_text(),
                                ));
                            }
                        }
                        rows.extend(rendered.into_iter().map(TranscriptRow::from_rendered));
                        rows.push(TranscriptRow::plain(Line::from("")));
                    } else if *cancelled {
                        rows.push(TranscriptRow::plain(Line::from(Span::styled(
                            format!("  {} cancelled", glyphs::cancelled()),
                            theme::tool_text(),
                        ))));
                    }
                }
                TranscriptItem::Tool(card) => {
                    for line in self.card_lines(card, width) {
                        rows.push(TranscriptRow::owned(line, card.id));
                    }
                    if let Some(image) = &card.image {
                        if self.inline_images {
                            // Label row + the blank rows the terminal's image
                            // layer will occupy. The anchor scan finds this
                            // block by its label prefix (see image_anchors_for).
                            let (_, block_rows) = self.image_cell_rect(image, width);
                            rows.push(TranscriptRow::owned(
                                Self::image_label_line(image, width),
                                card.id,
                            ));
                            for _ in 0..block_rows {
                                rows.push(TranscriptRow::owned(Line::from(""), card.id));
                            }
                        } else {
                            rows.push(TranscriptRow::owned(
                                Self::image_fallback_line(image, width),
                                card.id,
                            ));
                        }
                    }
                }
                TranscriptItem::Error(text) => {
                    rows.push(TranscriptRow::plain(Self::message_line(
                        DisplayRole::Error,
                        text.clone(),
                    )));
                }
                TranscriptItem::System(text) => {
                    rows.push(TranscriptRow::plain(Self::message_line(
                        DisplayRole::System,
                        text.clone(),
                    )));
                }
                TranscriptItem::Note(text) => {
                    rows.push(TranscriptRow::plain(Line::from(Span::styled(
                        text.clone(),
                        theme::tool_text(),
                    ))));
                }
            }
        }
        if let Some(streaming) = &self.streaming {
            // Live tail: re-laid out every frame, never cached.
            let (visible, thinking) = split_thinking(&streaming.text);
            if let Some(think) = thinking.filter(|t| !t.trim().is_empty()) {
                rows.push(TranscriptRow::plain(Line::from(vec![
                    Span::styled(
                        format!(" {} ", glyphs::thinking()),
                        theme::reasoning_label(),
                    ),
                    Span::styled("THINKING (live)".to_string(), theme::reasoning_label()),
                ])));
                let think_lines: Vec<&str> = think.lines().collect();
                let start = think_lines.len().saturating_sub(8);
                if start > 0 {
                    rows.push(TranscriptRow::plain(Line::from(Span::styled(
                        format!("   ┆ … {} earlier thinking lines", start),
                        theme::reasoning_gutter(),
                    ))));
                }
                for line in &think_lines[start..] {
                    rows.push(TranscriptRow::thinking(line));
                }
            }
            if !visible.trim().is_empty() {
                let (prose, tool_body) = split_tool_block(&visible);
                if !prose.trim().is_empty() {
                    let mut rendered = markdown::render_live(&prose);
                    if let Some(first) = rendered.first_mut() {
                        first.line.spans.splice(0..0, pixy_label_spans());
                    }
                    rows.extend(rendered.into_iter().map(TranscriptRow::from_rendered));
                }
                // A tool call streaming in: render the complete card template
                // and fill it live instead of dumping raw JSON (design §4).
                if let Some(body) = tool_body {
                    for line in Self::live_tool_card_lines(&body, width) {
                        rows.push(TranscriptRow::plain(line));
                    }
                }
            }
        }
        // Queued messages stay visible while the agent runs (§6 MUST).
        for text in &self.queue {
            let preview = first_line_preview(text, 48);
            rows.push(TranscriptRow::plain(Line::from(Span::styled(
                format!(
                    " {} {} {preview}",
                    glyphs::queued_msg(),
                    glyphs::user_marker()
                ),
                theme::reasoning_text(),
            ))));
        }
        rows.push(TranscriptRow::plain(Line::from("")));
        Self::wrap_transcript(rows, width)
    }

    /// Wrap every transcript row to the pane width, expanding the owner map
    /// in lock-step so click routing keeps pointing wrapped rows at their
    /// tool card. Rows carry a hanging prefix (thinking gutter, quote bar,
    /// list marker) that wrapped continuation lines repeat, so paragraphs
    /// stay visually attached to their first line. The viewport must never
    /// truncate (design §3): wrapping here keeps renderer, scroll math and
    /// selection mapping in agreement — one wrapped line is one visual row.
    fn wrap_transcript(
        rows: Vec<TranscriptRow>,
        width: u16,
    ) -> (Vec<Line<'static>>, Vec<Option<u64>>) {
        let mut wrapped_lines = Vec::with_capacity(rows.len());
        let mut wrapped_owners = Vec::with_capacity(rows.len());
        for row in rows {
            for wrapped in wrap::wrap_line_hanging(row.line, width, &row.hanging) {
                wrapped_lines.push(wrapped);
                wrapped_owners.push(row.owner);
            }
        }
        (wrapped_lines, wrapped_owners)
    }

    /// Boxed tool-call card (design example): a top border carrying the
    /// `[TOOL: name]` title and a live status, a `▸` arg line, a `✔`/`✗`
    /// result line, and the full output when expanded. Plain `Line`s only,
    /// so the card flows through the same Paragraph viewport as the rest.
    fn card_lines(&self, card: &ToolCard, width: u16) -> Vec<Line<'static>> {
        let width = width.max(16) as usize;
        let box_ = glyphs::tool_box();
        let top = self.card_top_border(card, width);
        let bottom = Self::card_bottom_border(width);

        let mut lines = vec![
            top,
            Self::card_row(&box_, width, Self::card_arg_spans(card, width)),
        ];
        if let Some(result) = Self::card_result_spans(card, width) {
            lines.push(Self::card_row(&box_, width, result));
        }
        if card.status == ToolStatus::Running && !card.output.is_empty() {
            for line in card.output.lines().take(2) {
                lines.push(Self::card_row(
                    &box_,
                    width,
                    vec![Span::styled(
                        truncate_chars(line, width.saturating_sub(4)),
                        theme::tool_text(),
                    )],
                ));
            }
        }
        if !card.expanded {
            if let Some(diff) = &card.diff {
                for line in diff.old.lines().take(6) {
                    lines.push(Self::card_row(
                        &box_,
                        width,
                        vec![Span::styled(
                            format!("−{}", truncate_chars(line, width.saturating_sub(5))),
                            theme::error_text(),
                        )],
                    ));
                }
                for line in diff.new.lines().take(10) {
                    lines.push(Self::card_row(
                        &box_,
                        width,
                        vec![Span::styled(
                            format!("+{}", truncate_chars(line, width.saturating_sub(5))),
                            theme::ok_text(),
                        )],
                    ));
                }
                let total_new = diff.new.lines().count();
                let total_old = diff.old.lines().count();
                if total_new > 10 || total_old > 6 {
                    lines.push(Self::card_row(
                        &box_,
                        width,
                        vec![Span::styled(
                            format!("… diff truncated (old {total_old}, new {total_new}) — `e` expand, `^O` full syntax-highlighted preview"),
                            theme::tool_text(),
                        )],
                    ));
                } else {
                    lines.push(Self::card_row(
                        &box_,
                        width,
                        vec![Span::styled(
                            "`e` expand · `^O` full syntax-highlighted preview".to_string(),
                            theme::tool_text(),
                        )],
                    ));
                }
            } else {
                let hidden = card.output.lines().count();
                if hidden > 6 {
                    lines.push(Self::card_row(
                        &box_,
                        width,
                        vec![Span::styled(
                            format!("… {hidden} output lines total — `e` to expand"),
                            theme::tool_text(),
                        )],
                    ));
                }
            }
            lines.push(bottom);
            return lines;
        }

        for line in card.output.lines().take(60) {
            lines.push(Self::card_row(
                &box_,
                width,
                vec![Span::styled(
                    truncate_chars(line, width.saturating_sub(4)),
                    theme::tool_text(),
                )],
            ));
        }
        if let Some(diff) = &card.diff {
            for line in diff.old.lines().take(20) {
                lines.push(Self::card_row(
                    &box_,
                    width,
                    vec![Span::styled(
                        format!("−{}", truncate_chars(line, width.saturating_sub(5))),
                        theme::error_text(),
                    )],
                ));
            }
            for line in diff.new.lines().take(40) {
                lines.push(Self::card_row(
                    &box_,
                    width,
                    vec![Span::styled(
                        format!("+{}", truncate_chars(line, width.saturating_sub(5))),
                        theme::ok_text(),
                    )],
                ));
            }
            let total_new = diff.new.lines().count();
            let total_old = diff.old.lines().count();
            if total_new > 40 || total_old > 20 {
                lines.push(Self::card_row(
                    &box_,
                    width,
                    vec![Span::styled(
                        format!(
                            "… diff truncated (old {} lines, new {} lines) — `^O` for full preview",
                            total_old, total_new
                        ),
                        theme::tool_text(),
                    )],
                ));
            }
        }
        lines.push(bottom);
        lines
    }

    /// Top border of a card: `┌─ [TOOL: name] ─── <status> ┐`, filled with
    /// the horizontal border char up to exactly `width` columns.
    fn card_top_border(&self, card: &ToolCard, width: usize) -> Line<'static> {
        let title = format!("[TOOL: {}] ", card.tool);
        let status = self.card_status(card);
        Self::boxed_top_border(&title, &status, width)
    }

    /// Bottom border of a card, padded to exactly `width` columns.
    fn card_bottom_border(width: usize) -> Line<'static> {
        let box_ = glyphs::tool_box();
        Line::from(Span::styled(
            format!(
                "{}{}{}",
                box_.bottom_left,
                box_.horizontal.repeat(width.saturating_sub(2)),
                box_.bottom_right
            ),
            theme::chat_border(),
        ))
    }

    /// Shared top-border builder: `┌─ <title> ─── <status> ┐`.
    fn boxed_top_border(title: &str, status: &str, width: usize) -> Line<'static> {
        let box_ = glyphs::tool_box();
        let fill = width.saturating_sub(title.chars().count() + status.chars().count() + 4);
        Line::from(vec![
            Span::styled(
                format!("{}{} ", box_.top_left, box_.horizontal),
                theme::chat_border(),
            ),
            Span::styled(title.to_string(), theme::pixy_label()),
            Span::styled(box_.horizontal.repeat(fill), theme::chat_border()),
            Span::styled(status.to_string(), theme::tool_text()),
            Span::styled(box_.top_right.to_string(), theme::chat_border()),
        ])
    }

    /// Complete card template for a tool call that is still streaming: both
    /// borders are in place from the first token, and the arg row fills with
    /// whatever the partial JSON has revealed so far. Replaces the raw
    /// ```tool block that used to stream into the transcript as plain text.
    fn live_tool_card_lines(body: &str, width: u16) -> Vec<Line<'static>> {
        let width = width.max(16) as usize;
        let live = salvage_live_tool_call(body);
        let box_ = glyphs::tool_box();
        let top = Self::boxed_top_border(
            &format!("[TOOL: {}] ", live.tool),
            &format!("streaming {}", glyphs::running()),
            width,
        );
        let args = Self::card_row(
            &box_,
            width,
            vec![
                Span::styled(format!("{} ", glyphs::user_marker()), theme::pixy_label()),
                Span::styled(
                    truncate_chars(&live.args_preview, width.saturating_sub(6)),
                    theme::body_text(),
                ),
            ],
        );
        let bottom = Self::card_bottom_border(width);
        vec![top, args, bottom]
    }

    /// Status segment of the top border: an animated spinner while running,
    /// otherwise the final glyph + word + elapsed seconds.
    fn card_status(&self, card: &ToolCard) -> String {
        let (glyph, word) = card.status.label();
        let elapsed = card
            .finished
            .unwrap_or_else(Instant::now)
            .duration_since(card.started)
            .as_secs_f32();
        let marker = if card.status == ToolStatus::Running {
            glyphs::spinner(self.born.elapsed().as_millis())
        } else {
            glyph
        };
        format!("{marker} {word} · {elapsed:.1}s ")
    }

    /// `▸ <summary>` content of the card's argument line.
    fn card_arg_spans(card: &ToolCard, width: usize) -> Vec<Span<'static>> {
        vec![
            Span::styled(format!("{} ", glyphs::user_marker()), theme::pixy_label()),
            Span::styled(
                truncate_chars(&card.summary, width.saturating_sub(6)),
                theme::body_text(),
            ),
        ]
    }

    /// `✔ <first output line>` content, once the call has finished.
    fn card_result_spans(card: &ToolCard, width: usize) -> Option<Vec<Span<'static>>> {
        if !matches!(card.status, ToolStatus::Ok | ToolStatus::Err) {
            return None;
        }
        let (glyph, _) = card.status.label();
        let result = card.output.lines().find(|line| !line.trim().is_empty())?;
        let style = if card.status == ToolStatus::Ok {
            theme::ok_text()
        } else {
            theme::error_text()
        };
        Some(vec![
            Span::styled(format!("{glyph} "), style),
            Span::styled(
                truncate_chars(result, width.saturating_sub(6)),
                theme::tool_text(),
            ),
        ])
    }

    /// One card body row: `│ content… │` padded to exactly `width` columns
    /// so both side borders line up.
    fn card_row(
        box_: &glyphs::ToolBox,
        width: usize,
        content: Vec<Span<'static>>,
    ) -> Line<'static> {
        let used: usize = content
            .iter()
            .map(|span| span.content.chars().count())
            .sum();
        let pad = width.saturating_sub(4 + used);
        let mut spans = vec![Span::styled(
            format!("{} ", box_.vertical),
            theme::chat_border(),
        )];
        spans.extend(content);
        spans.push(Span::styled(
            format!("{} {}", " ".repeat(pad), box_.vertical),
            theme::chat_border(),
        ));
        Line::from(spans)
    }

    /// Bottom status bar (§8): model, state, cost, git branch and cwd —
    /// left activity, right chrome, padded to fit.
    ///
    /// When space is tight, drop right-side chrome by priority (M3): cwd goes
    /// first, then branch, then cost — the left activity is never truncated.
    fn status_line(&self, width: u16) -> Line<'static> {
        let mut spans = self.status_activity();
        let left_len: usize = spans.iter().map(Span::width).sum();
        let budget = (width as usize).saturating_sub(left_len);
        let right = self.status_chrome_fitting(budget);
        let right_len: usize = right.iter().map(Span::width).sum();
        let pad = budget.saturating_sub(right_len);
        spans.push(Span::styled(" ".repeat(pad), theme::status_bar()));
        spans.extend(right);
        Line::from(spans)
    }

    /// The status bar's left side as plain text. Rendering path builds spans;
    /// this flattens them for assertions about what the bar actually says.
    #[cfg(test)]
    fn status_activity_text(&self) -> String {
        self.status_activity()
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    /// Left side of the status bar: identity, current activity, queue.
    fn status_activity(&self) -> Vec<Span<'static>> {
        let spin = glyphs::spinner(self.born.elapsed().as_millis());
        // Identity only — the model name lives in the header, not here twice.
        // The heart carries the rose accent; everything else stays quiet.
        let mut spans = vec![
            Span::styled(" pixy ", theme::status_bar()),
            Span::styled(format!(" {} ", glyphs::heart()), theme::status_accent()),
        ];
        if self.compacting {
            // Compaction outranks the state label: while the summarizer runs
            // no tokens stream, so "thinking… 0s" would be a lie the user
            // reads as a hang.
            let elapsed = self
                .compaction_started
                .map_or(0.0, |started| started.elapsed().as_secs_f32());
            spans.push(Span::styled(
                format!(" {spin} compacting context… {elapsed:.0}s "),
                theme::status_bar(),
            ));
            // No early return: the queued-message counter still applies.
        } else {
            match self.state {
                AgentState::Idle => spans.push(Span::styled(" ready ", theme::status_bar())),
                AgentState::Thinking => {
                    let elapsed = self
                        .streaming
                        .as_ref()
                        .map_or(0.0, |s| s.started.elapsed().as_secs_f32());
                    spans.push(Span::styled(
                        format!(" {spin} thinking… {elapsed:.0}s · ~{} tok ", self.tokens),
                        theme::status_bar(),
                    ));
                }
                AgentState::Running => {
                    let tool = self.running_tool().unwrap_or("tool");
                    spans.push(Span::styled(
                        format!(" {spin} running: {tool} "),
                        theme::status_bar(),
                    ));
                }
                AgentState::Cancelled => spans.push(Span::styled(
                    format!(" {} cancelled ", glyphs::cancelled()),
                    theme::status_bar(),
                )),
                AgentState::Errored => spans.push(Span::styled(
                    format!(" {} error ", glyphs::err()),
                    theme::status_bar(),
                )),
            }
        }
        if !self.queue.is_empty() {
            // A held queue says so: after an Esc the session waits for a new
            // message, so the counter must not read as "about to run".
            let state = if self.queue_on_hold {
                "paused"
            } else {
                "queued"
            };
            spans.push(Span::styled(
                format!(" {}{} {state} ", glyphs::queued_msg(), self.queue.len()),
                theme::status_bar(),
            ));
        }
        spans
    }

    /// Context usage percent (0-100), shown in the header bar.
    fn context_percent(&self) -> u8 {
        (self
            .session_tokens
            .saturating_mul(100)
            .div_euclid(self.context_window.max(1)))
        .min(100) as u8
    }

    /// Right-side chrome, dropping lowest-priority fields until it fits.
    /// Priority (kept longest first): cost, branch, cwd.
    fn status_chrome_fitting(&self, budget: usize) -> Vec<Span<'static>> {
        let cost = self.price_per_m.map(|price| {
            let cost = self.session_tokens as f64 / 1_000_000.0 * price;
            Span::styled(format!(" ${cost:.3} "), theme::status_bar())
        });
        let branch = self.git_branch.as_ref().map(|branch| {
            Span::styled(
                format!(" {}{branch} ", glyphs::branch()),
                theme::status_bar(),
            )
        });
        let cwd = Span::styled(
            format!(" {} ", cwd_label(&self.workdir)),
            theme::status_bar(),
        );

        // Try richest to poorest: all, drop cwd, drop cwd+branch, drop all.
        let candidates: [Vec<Option<Span<'static>>>; 4] = [
            vec![cost.clone(), branch.clone(), Some(cwd.clone())],
            vec![cost.clone(), branch.clone(), None],
            vec![cost.clone(), None, None],
            vec![None, None, None],
        ];
        for cand in candidates {
            let spans: Vec<Span<'static>> = cand.into_iter().flatten().collect();
            let width: usize = spans.iter().map(Span::width).sum();
            if width <= budget {
                return spans;
            }
        }
        Vec::new()
    }
}

impl App {
    fn message_line(role: DisplayRole, content: String) -> Line<'static> {
        let (label, label_style, text_style) = match role {
            DisplayRole::User => (
                format!("[USER] {} > ", glyphs::star()),
                theme::user_label(),
                theme::user_text(),
            ),
            DisplayRole::Error => (
                format!("[ERROR] {} > ", glyphs::err()),
                theme::error_text(),
                theme::error_text(),
            ),
            DisplayRole::System => (
                format!("[SYSTEM] {} > ", glyphs::cancelled()),
                theme::error_text(),
                theme::error_text(),
            ),
        };
        Line::from(vec![
            Span::styled(label, label_style),
            Span::styled(content, text_style),
        ])
    }
}

/// Walk one line's spans, calling `emit` once per wrapped row with its
/// `(start, end)` cell offsets on the logical line.
///
/// This is the single source of truth for transcript wrapping: the
/// scroll-height math and the click/selection row map both go through it, so
/// they cannot disagree about where a row ends. Taking a callback instead of
/// returning a Vec lets the per-frame row count avoid allocating.
fn walk_wrapped_rows(line: &Line<'static>, width: usize, mut emit: impl FnMut(usize, usize)) {
    let width = width.max(1);
    let mut row_start = 0usize;
    let mut cell = 0usize;
    for span in &line.spans {
        for ch in span.content.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if ch_width > 0 && (cell - row_start) + ch_width > width {
                emit(row_start, cell);
                row_start = cell;
            }
            cell += ch_width;
        }
    }
    // Every line occupies at least one row, including an empty one.
    emit(row_start, cell.max(row_start));
}

/// Row boundaries of one logical line after wrapping.
fn wrap_line(line: &Line<'static>, width: u16) -> Vec<(usize, usize)> {
    let mut rows = Vec::new();
    walk_wrapped_rows(line, width.max(1) as usize, |start, end| {
        rows.push((start, end))
    });
    rows
}

/// Visual rows a single line occupies after wrapping.
fn visual_rows(line: &Line<'static>, width: u16) -> u16 {
    let mut rows = 0usize;
    walk_wrapped_rows(line, width.max(1) as usize, |_, _| rows += 1);
    u16::try_from(rows).unwrap_or(u16::MAX)
}

/// Total visual rows of a block of lines after word wrapping. Saturating:
/// a long session can pass 65535 rows, and wrapping there would either panic
/// in debug or silently rewind the scrollback in release.
fn visual_line_count(lines: &[Line<'static>], width: u16) -> u16 {
    lines
        .iter()
        .map(|line| visual_rows(line, width))
        .fold(0u16, u16::saturating_add)
}

/// Bounds of the per-frame scroll step while easing: small enough that a
/// single wheel notch still reads as two or three frames of motion, large
/// enough that a long jump settles in a few hundred milliseconds.
const SCROLL_EASE_MIN_STEP: u16 = 2;
const SCROLL_EASE_MAX_STEP: u16 = 8;

/// Move `from` towards `target` by a few rows per frame. The step scales with
/// the distance so a page jump and a one-notch nudge both settle quickly,
/// without either teleporting.
fn ease_scroll(from: u16, target: u16) -> u16 {
    if from == target {
        return target;
    }
    let step = target
        .abs_diff(from)
        .div_ceil(4)
        .clamp(SCROLL_EASE_MIN_STEP, SCROLL_EASE_MAX_STEP);
    if from < target {
        from.saturating_add(step).min(target)
    } else {
        from.saturating_sub(step).max(target)
    }
}

#[cfg(test)]
mod ease_scroll_tests {
    use super::ease_scroll;

    #[test]
    fn easing_moves_towards_the_target_in_both_directions() {
        assert_eq!(ease_scroll(0, 100), 8);
        assert_eq!(ease_scroll(100, 0), 92);
    }

    #[test]
    fn easing_never_overshoots_or_stalls() {
        // A one-row glide has to land, not sit one row short forever.
        assert_eq!(ease_scroll(105, 104), 104);
        assert_eq!(ease_scroll(104, 105), 105);
        assert_eq!(ease_scroll(7, 7), 7);
        // Every step must strictly close the gap, so settling always terminates.
        for from in 0..60u16 {
            for target in 0..60u16 {
                let next = ease_scroll(from, target);
                if from != target {
                    assert!(
                        next.abs_diff(target) < from.abs_diff(target),
                        "from {from} to {target} stalled at {next}"
                    );
                }
            }
        }
    }
}

/// Map every logical transcript line to the wrapped visual rows it occupies.
/// Cell offsets are relative to the logical line, which is what selection
/// ranges and span splitting need.
fn visual_rows_map(lines: &[Line<'static>], width: u16) -> Vec<VisualRow> {
    lines
        .iter()
        .enumerate()
        .flat_map(|(line_idx, line)| {
            wrap_line(line, width)
                .into_iter()
                .map(move |(start, end)| VisualRow {
                    line: line_idx,
                    start,
                    end,
                })
        })
        .collect()
}

/// Convert a visual-cell selection into merged cell ranges on logical lines.
fn selection_ranges(
    lines: &[Line<'static>],
    width: u16,
    selection: TextSelection,
) -> Vec<(usize, usize, usize)> {
    let rows = visual_rows_map(lines, width);
    if rows.is_empty() {
        return Vec::new();
    }
    let (start, end) = selection.ordered();
    let last = (rows.len() - 1) as u16;
    if start.row > last || end.row < start.row {
        return Vec::new();
    }
    let end_row = end.row.min(last);
    let mut ranges = Vec::new();
    for row_idx in start.row..=end_row {
        let row = rows[row_idx as usize];
        let row_len = row.end.saturating_sub(row.start);
        let from = if row_idx == start.row {
            row.start + (start.col as usize).min(row_len)
        } else {
            row.start
        };
        let to = if row_idx == end_row {
            row.start + (end.col as usize).min(row_len)
        } else {
            row.end
        };
        if from < to {
            ranges.push((row.line, from, to));
        }
    }
    ranges.sort_by_key(|&(line, from, _)| (line, from));
    let mut merged: Vec<(usize, usize, usize)> = Vec::new();
    for (line, from, to) in ranges {
        if let Some(prev) = merged.last_mut() {
            if prev.0 == line && from <= prev.2 {
                prev.2 = prev.2.max(to);
                continue;
            }
        }
        merged.push((line, from, to));
    }
    merged
}

/// Plain text covered by a selection, joined across logical lines so the
/// clipboard gets transcript text rather than rendering labels or gutters
/// duplicated at wrap boundaries.
fn selection_text(lines: &[Line<'static>], width: u16, selection: TextSelection) -> String {
    selection_ranges(lines, width, selection)
        .into_iter()
        .map(|(line, from, to)| line_cell_text(&lines[line], from, to))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Full text of a line (spans concatenated) — the transcript's plain view.
fn line_text(line: &Line<'static>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// A row with no visible text — the blank placeholder rows under images.
fn is_blank_line(line: &Line<'static>) -> bool {
    line.spans.iter().all(|span| span.content.is_empty())
}

fn line_cell_text(line: &Line<'static>, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut cell = 0usize;
    for span in &line.spans {
        for ch in span.content.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cell + ch_width.max(1) > from && cell < to {
                out.push(ch);
            }
            cell += ch_width;
        }
    }
    out
}

/// Re-style selected cells without changing line contents, so scroll math
/// and click mapping stay identical to the unselected transcript.
fn apply_selection(
    mut lines: Vec<Line<'static>>,
    width: u16,
    selection: Option<TextSelection>,
) -> Vec<Line<'static>> {
    let Some(selection) = selection else {
        return lines;
    };
    for (line, from, to) in selection_ranges(&lines, width, selection) {
        if let Some(line) = lines.get_mut(line) {
            *line = style_line_range(line, from, to);
        }
    }
    lines
}

fn style_line_range(line: &Line<'static>, from: usize, to: usize) -> Line<'static> {
    let mut out = line.clone();
    let mut spans = Vec::new();
    let mut cell = 0usize;
    for span in &line.spans {
        let mut piece = String::new();
        let mut selected: Option<bool> = None;
        for ch in span.content.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            let is_selected = cell + ch_width.max(1) > from && cell < to;
            if let Some(prev) = selected {
                if prev != is_selected {
                    let style = if prev {
                        theme::selection_text()
                    } else {
                        span.style
                    };
                    spans.push(Span::styled(std::mem::take(&mut piece), style));
                }
            }
            selected = Some(is_selected);
            piece.push(ch);
            cell += ch_width;
        }
        if let Some(is_selected) = selected {
            let style = if is_selected {
                theme::selection_text()
            } else {
                span.style
            };
            spans.push(Span::styled(piece, style));
        }
    }
    out.spans = spans;
    out
}

/// "[Pixy] ♥ > " transcript label spans — rose identity for my messages.
fn pixy_label_spans() -> Vec<Span<'static>> {
    vec![
        Span::styled(format!("[Pixy] {}", glyphs::heart()), theme::pixy_label()),
        Span::styled(" > ", theme::tool_text()),
    ]
}

/// Last two path segments — enough context for the status bar.
fn cwd_label(workdir: &Path) -> String {
    let text = workdir.display().to_string();
    let parts: Vec<&str> = text.split('/').collect();
    parts[parts.len().saturating_sub(2)..].join("/")
}

/// Extract plain text from a message content value (string or multimodal parts).
fn message_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let parts = content.as_array()?;
    let mut out = String::new();
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if !out.is_empty() && !text.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(text);
                }
            }
            Some("image_url") => {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str("[image]");
            }
            _ => {}
        }
    }
    (!out.trim().is_empty()).then_some(out)
}

/// Current git branch of a directory, if it is a repo with a checkout.
fn detect_git_branch(workdir: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(workdir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!branch.is_empty()).then_some(branch)
}

/// Parse a float environment variable, ignoring garbage.
fn env_number(name: &str) -> Option<f64> {
    std::env::var(name).ok()?.parse().ok()
}

/// Split a thinking block off the content. Supports `<thinking>...</thinking>`
/// and `<think>...</think>`. Reasoning is rendered separately (dim/italic) so it
/// is clearly distinguishable from normal assistant output.
fn split_thinking(content: &str) -> (String, Option<String>) {
    let lower = content.to_ascii_lowercase();
    for (open, close) in [("<thinking>", "</thinking>"), ("<think>", "</think>")] {
        let Some(start) = lower.find(open) else {
            continue;
        };
        let after_open = start + open.len();
        let (think, visible) = match lower[after_open..].find(close) {
            Some(rel) => {
                let end = after_open + rel;
                (
                    content[after_open..end].trim().to_string(),
                    format!("{}{}", &content[..start], &content[end + close.len()..]),
                )
            }
            // Unclosed block (streaming): treat remainder as thinking.
            None => (
                content[after_open..].trim().to_string(),
                content[..start].to_string(),
            ),
        };
        return (visible, Some(think));
    }
    (content.to_string(), None)
}

/// Local slash commands shown in the palette (§7).
const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/help", "show the key & command help"),
    ("/clear", "wipe the transcript"),
    ("/model", "open the local model settings dialog"),
    ("/persona", "edit your profile and pixy's persona"),
    ("/plan", "PLAN.md planning mode: on | off | status"),
    ("/sessions", "restore a session for this folder"),
    ("/themes", "open the color theme picker dialog"),
    ("/quit", "leave the harness"),
];

const HELP_TEXT: &str = "commands: /help /clear /model /persona /plan /sessions /themes /quit\n\
model:   /model thinking <off|low|medium|high|extra_high> sets the reasoning level;\n\
         /model style <none|openai|nested|chat_template> sets the request shape the\n\
         endpoint expects. One shape per request - `none` sends no reasoning field,\n\
         which every OpenAI-compatible server accepts.\n\
plan:    /plan on|off toggles planning mode; while on, PLAN.md in the\n\
         workdir is re-read every turn and injected as a plan reminder.\n\
         /plan (or /plan status) shows the current progress\n\
dialogs:  /model opens the local-model form (url, name, thinking, style)\n\
          · /themes opens the theme picker\n\
          /persona opens the two-page profile form (your profile + pixy's persona,\n\
          saved to ~/.pixy/persona.yaml) · /sessions lists saved conversations\n\
          for this folder; Enter resumes the highlighted one\n\
          Enter saves · Esc cancels · arrows/Tab navigate; all show the current values\n\
shortcut: /model list · /model set <name> · /model url <local-url> · /themes <color>\n\
          /sessions list prints the sessions for this folder\n\
          saved to ~/.pixy/models.yaml and ~/.pixy/settings.yaml\n\
editing: Alt+Enter newline · Tab completes /commands and @paths\n\
         Ctrl+W kill word · Ctrl+A/E line start/end · Ctrl+P/N move lines\n\
         Ctrl+U clear · Ctrl+K cancel last queued · Ctrl+R edit last queued\n\
         cards:   click a card to expand/collapse · Ctrl+T toggles the last one\n\
preview: Ctrl+O opens the full write/edit preview (line numbers + syntax\n\
         highlighting) of the latest file change; arrows scroll, Esc closes\n\
sessions: transcripts live in ~/.pixy/sessions/, each tagged with its working_dir";

/// First line of `text`, truncated with an ellipsis past `max` chars.
fn first_line_preview(text: &str, max: usize) -> String {
    let mut chars = text.lines().next().unwrap_or("").chars();
    let preview: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

/// Case-insensitive subsequence match for the palette (§7 fuzzy match).
fn fuzzy_match(query: &str, candidate: &str) -> bool {
    let mut chars = candidate.chars();
    query
        .chars()
        .all(|q| chars.by_ref().any(|c| c == q || c.eq_ignore_ascii_case(&q)))
}

/// Longest common prefix of `items` (byte-wise; good enough for paths).
fn common_prefix(items: &[String]) -> String {
    let first = items.first().map_or("", String::as_str);
    let mut end = first.len();
    for item in items {
        end = end.min(item.len());
    }
    let mut cut = 0;
    while cut < end
        && items
            .iter()
            .all(|item| item.as_bytes()[cut] == first.as_bytes()[cut])
    {
        cut += 1;
    }
    first[..cut].to_string()
}

/// Clipboard helpers tried in order when a path-like line is clicked (§2).
const CLIPBOARD_TOOLS: &[(&str, &[&str])] = &[
    ("wl-copy", &[]),
    ("xclip", &["-selection", "clipboard"]),
    ("xsel", &["--clipboard", "--input"]),
    ("pbcopy", &[]),
];

/// A line qualifies for click-to-copy when it is plausibly a bare path.
fn looks_like_path(text: &str) -> bool {
    let bare = text.starts_with('/')
        || text.starts_with("./")
        || text.starts_with("../")
        || text.starts_with("~/")
        || text == "~";
    bare && !text.contains(' ') && !text.contains('`') && text.len() > 1
}

/// Try the usual clipboard helpers; false when none accepts the text.
fn copy_to_clipboard(text: &str) -> bool {
    CLIPBOARD_TOOLS
        .iter()
        .any(|(program, args)| run_clipboard_tool(program, args, text))
}

/// Feed `text` into one clipboard program's stdin; false unless it succeeds.
fn run_clipboard_tool(program: &str, args: &[&str], text: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let written = child
        .stdin
        .as_mut()
        .map(|stdin| stdin.write_all(text.as_bytes()))
        .unwrap_or(Err(std::io::Error::other("no stdin")));
    match written.and_then(|()| child.wait()) {
        Ok(status) => status.success(),
        Err(_) => false,
    }
}

/// Byte offset of the `idx`-th char of `s`, or the end when past it.
fn char_offset(s: &str, idx: usize) -> usize {
    s.char_indices().nth(idx).map_or(s.len(), |(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};
    use unicode_width::UnicodeWidthStr;

    /// Convenience constructor for tests: vision defaults, no server report.
    impl App {
        fn new(
            model: String,
            base_url: String,
            thinking: crate::models::ThinkingMode,
            workdir: PathBuf,
            home: PathBuf,
            server_context: Option<usize>,
        ) -> Self {
            Self::new_with_vision(
                model,
                base_url,
                thinking,
                crate::models::VisionMode::Auto,
                workdir,
                home,
                server_context,
                false,
            )
        }
    }

    /// An app seeded with a small transcript so the chrome has something to draw.
    fn seeded_app() -> App {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.pixy"),
            None,
        );
        app.transcript
            .push(TranscriptItem::User("hey pixy".to_string()));
        app.transcript.push(TranscriptItem::Assistant {
            content: "hey there, what's up?".to_string(),
            cancelled: false,
        });
        app.transcript.push(TranscriptItem::Tool(ToolCard {
            id: 1,
            tool: "bash".to_string(),
            summary: "cargo test".to_string(),
            status: ToolStatus::Ok,
            output: "test result: ok. 1 passed".to_string(),
            diff: None,
            image: None,
            expanded: false,
            started: Instant::now(),
            finished: Some(Instant::now()),
        }));
        app.session_tokens = 1_000;
        app
    }

    /// The conversation pane and the side panel must never share a cell, at
    /// any terminal size or input length: flush borders read as one pane
    /// painting over the other.
    #[test]
    fn panes_never_overlap_at_any_size_or_input_length() {
        for (w, h) in [
            (200, 50),
            (120, 40),
            (100, 30),
            (84, 24),
            (80, 24),
            (70, 20),
            (60, 16),
            (40, 12),
            (200, 14),
            (200, 10),
        ] {
            for input_len in [0usize, 500, 3000] {
                let area = Rect::new(0, 0, w, h);
                let mut app = seeded_app();
                app.input = "word ".repeat(input_len / 5);
                let layout = pane_layout(area, app.input_pane_height(w));

                if let Some(side) = layout.side {
                    assert!(
                        !layout.chat.intersects(side),
                        "{w}x{h} in={input_len}: chat {:?} overlaps side {:?}",
                        layout.chat,
                        side
                    );
                    assert!(
                        side.x >= layout.chat.right(),
                        "{w}x{h}: side panel {:?} is not right of chat {:?}",
                        side,
                        layout.chat
                    );
                }
                for (name, rect) in [
                    ("header", layout.header),
                    ("chat", layout.chat),
                    ("input", layout.input),
                    ("status", layout.status),
                ] {
                    assert!(
                        area.intersection(rect) == rect,
                        "{w}x{h} in={input_len}: {name} {rect:?} escapes {area:?}"
                    );
                }
                assert!(
                    layout.input.y >= layout.chat.bottom(),
                    "{w}x{h} in={input_len}: input {:?} overlaps chat {:?}",
                    layout.input,
                    layout.chat
                );
            }
        }
    }

    /// The side panel appears only when it has room to show something.
    #[test]
    fn side_panel_appears_and_drops_with_available_space() {
        assert_eq!(side_panel_width(200), 32);
        assert_eq!(side_panel_width(84), 32);
        assert_eq!(side_panel_width(70), 28);
        assert_eq!(side_panel_width(67), 0);

        // Wide and tall: panel present.
        let wide = pane_layout(Rect::new(0, 0, 120, 40), 3);
        assert!(wide.side.is_some(), "120x40 should show the side panel");
        // Too narrow: panel drops and the chat keeps the full width.
        let narrow = pane_layout(Rect::new(0, 0, 60, 40), 3);
        assert!(narrow.side.is_none(), "60x40 should drop the side panel");
        assert_eq!(narrow.chat.width, 60);
        // Too short: same, even when there is width for it.
        let short = pane_layout(Rect::new(0, 0, 120, 9), 3);
        assert!(short.side.is_none(), "120x9 should drop the side panel");
    }

    /// Render `app` into an 80x24 test terminal and return one string per row.
    fn render_rows(app: &mut App) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        let buffer = terminal.current_buffer_mut();
        let area = buffer.area;
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    /// App with one image-carrying tool card, for placeholder/anchor tests.
    fn image_app(w: u32, h: u32) -> App {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::Tool(ToolCard {
            id: 42,
            tool: "view_image".to_string(),
            summary: "x.png".to_string(),
            status: ToolStatus::Ok,
            output: "ok".to_string(),
            diff: None,
            image: Some(Box::new(ToolImage {
                png: vec![0; 8],
                width: w,
                height: h,
                label: "view_image: /tmp/x.png".to_string(),
            })),
            expanded: false,
            started: Instant::now(),
            finished: Some(Instant::now()),
        }));
        app
    }

    /// Inline mode reserves one label row + N blank rows (sized from terminal
    /// cell metrics) per image card, all owned by the card.
    #[test]
    fn image_cards_reserve_label_and_blank_rows_when_inline_enabled() {
        let mut app = image_app(160, 120);
        app.inline_images = true;
        let (lines, owners) = app.chat_lines(60);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        let label_idx = texts
            .iter()
            .position(|t| t.contains("view_image: /tmp/x.png"))
            .expect("label row");
        assert!(texts[label_idx].contains("160×120"));
        let (cell_w, cell_h) = kitty::cell_size();
        let (_, block_rows) = kitty::cell_rect(160, 120, cell_w, cell_h, 60);
        assert!(block_rows >= 1);
        for off in 1..=block_rows {
            assert_eq!(owners[label_idx + off as usize], Some(42));
            assert!(is_blank_line(&lines[label_idx + off as usize]));
        }
    }

    /// Without inline support the card gets one dim label line — no reserved
    /// blank rows, nothing for the layer sync to anchor.
    #[test]
    fn image_fallback_line_when_inline_disabled() {
        let mut app = image_app(160, 120);
        app.inline_images = false;
        let (lines, owners) = app.chat_lines(100);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        let idx = texts
            .iter()
            .position(|t| t.contains("view_image: /tmp/x.png"))
            .expect("fallback line");
        assert!(texts[idx].contains("no inline image support"));
        assert!(texts[idx].contains("160×120"));
        let owned_blanks = owners
            .iter()
            .zip(lines.iter())
            .filter(|(owner, line)| owner.is_some() && is_blank_line(line))
            .count();
        assert_eq!(owned_blanks, 0, "fallback reserves no rows");
    }

    /// A fully visible image block yields one terminal-absolute anchor with
    /// the card id and the reserved block geometry.
    #[test]
    fn anchor_scan_reports_visible_image_block() {
        let mut app = image_app(80, 48);
        app.inline_images = true;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        let anchors = app.image_anchors();
        assert_eq!(anchors.len(), 1);
        assert_eq!(anchors[0].card_id, 42);
        let (cell_w, cell_h) = kitty::cell_size();
        let (cols, rows) = kitty::cell_rect(80, 48, cell_w, cell_h, 50);
        assert_eq!(anchors[0].cols, cols);
        assert_eq!(anchors[0].rows, rows);
        // Chat pane starts below the header; the block sits below the card's
        // own rows, so it can't be on the very first content row.
        assert!(anchors[0].row >= 4);
    }

    /// A partially visible image must keep its width and crop the visible
    /// slice; only a fully off-screen block loses its anchor. Scaling the
    /// destination down here made images shrink while scrolling.
    #[test]
    fn image_anchor_crops_while_partially_visible_and_drops_when_gone() {
        let mut app = image_app(160, 160);
        app.inline_images = true;
        // Filler above and below the card keeps every scroll position reachable
        // instead of letting `chat_scroll` clamp the off-screen cases away.
        let filler = (0..50)
            .map(|i| format!("filler paragraph {i}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        app.transcript.insert(
            0,
            TranscriptItem::Assistant {
                content: filler.clone(),
                cancelled: false,
            },
        );
        app.transcript.push(TranscriptItem::Assistant {
            content: filler,
            cancelled: false,
        });
        app.auto_scroll = false;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        // First render fixes the geometry; locate the block from the same owner
        // map the anchor scan walks.
        let chat_width = app.chat_area.width.saturating_sub(2);
        let (lines, _owners) = app.chat_lines(chat_width);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        let label_idx = texts
            .iter()
            .position(|t| t.contains("view_image: /tmp/x.png"))
            .expect("label row");
        let block_idx = (label_idx + 1) as u16;
        let (cell_w, cell_h) = kitty::cell_size();
        let (cols, block_rows) = kitty::cell_rect(160, 160, cell_w, cell_h, chat_width);
        let inner_height = app.chat_area.height.saturating_sub(2);
        let top = app.chat_area.y + 1;
        assert!(
            block_rows <= inner_height,
            "test needs the block to fit one viewport: {block_rows} > {inner_height}"
        );

        fn rendered_anchor(
            app: &mut App,
            terminal: &mut Terminal<TestBackend>,
        ) -> Option<kitty::ImageAnchor> {
            // Scroll eases towards its target, so render until the glide
            // settles before reading the anchors of this scroll position.
            loop {
                let mut frame = terminal.get_frame();
                app.render(&mut frame);
                if !app.is_animating() {
                    return app.image_anchors().first().copied();
                }
            }
        }

        // Below the viewport at scroll 0: no anchor.
        app.scroll = 0;
        assert!(rendered_anchor(&mut app, &mut terminal).is_none());

        // Top entering from the bottom: the block tracks the scroll and any
        // bottom clipping crops source pixels instead of shrinking the image.
        for delta in [0u16, 1, 2] {
            app.scroll = block_idx.saturating_sub(delta);
            let anchor = rendered_anchor(&mut app, &mut terminal)
                .expect("image should be visible from the bottom edge");
            let expected_rows = block_rows.min(inner_height.saturating_sub(delta));
            assert_eq!(anchor.row, top + delta, "scroll = block - {delta}");
            assert_eq!(anchor.cols, cols, "partial images must not shrink");
            assert_eq!(anchor.rows, expected_rows);
            if expected_rows < block_rows {
                assert_eq!(anchor.crop.y, 0);
                assert!(anchor.crop.h > 0 && anchor.crop.h < 160);
            }
        }

        // Bottom edge: force only the image's first row into the last visible
        // transcript row. It must keep its full width and crop its source, not
        // shrink to a tiny thumbnail.
        let bottom_scroll = block_idx.saturating_sub(inner_height.saturating_sub(1));
        app.scroll = bottom_scroll;
        let anchor = rendered_anchor(&mut app, &mut terminal)
            .expect("image should be visible from the bottom edge");
        assert_eq!(anchor.row, top + inner_height - 1);
        assert_eq!(anchor.cols, cols, "bottom-clipped image must not shrink");
        assert_eq!(anchor.rows, 1);
        assert_eq!(anchor.crop.y, 0);
        assert!(anchor.crop.h > 0 && anchor.crop.h < 160);

        // Top above the viewport: crop the lower slice at the pane's first row
        // instead of pinning (or shrinking) the whole image there.
        for delta in [1u16, block_rows.saturating_sub(1)] {
            if delta == 0 || delta >= block_rows {
                continue;
            }
            app.scroll = block_idx + delta;
            let anchor = rendered_anchor(&mut app, &mut terminal)
                .expect("image should stay visible while any row overlaps");
            assert_eq!(anchor.row, top, "top-clipped image anchors at pane top");
            assert_eq!(anchor.cols, cols, "partial images must not shrink");
            assert_eq!(anchor.rows, block_rows.saturating_sub(delta));
            assert!(
                anchor.crop.y > 0,
                "top-clipped slice starts lower in source"
            );
            assert!(anchor.crop.h > 0 && anchor.crop.h < 160);
        }

        // Fully above it: the layer is deleted, never pinned at the top row.
        let gone = block_idx + block_rows + 1;
        app.scroll = gone;
        assert!(rendered_anchor(&mut app, &mut terminal).is_none());
        assert!(
            app.max_scroll > gone,
            "filler must keep the off-screen positions reachable"
        );

        // Re-entering the viewport re-anchors the full image.
        app.scroll = block_idx;
        let anchor = rendered_anchor(&mut app, &mut terminal).expect("re-entered image");
        assert_eq!(anchor.row, top);
        assert_eq!(anchor.cols, cols);
        assert_eq!(anchor.rows, block_rows);
        assert_eq!(anchor.crop, kitty::ImageCrop::FULL);
    }

    /// With the command palette open over the chat, image anchors are cleared
    /// so layers never float above the overlay.
    #[test]
    fn anchors_hide_while_the_command_palette_is_open() {
        let mut app = image_app(80, 48);
        app.inline_images = true;
        app.input = "/".to_string();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        assert!(app.image_anchors().is_empty());
    }

    /// Thinking paragraphs keep their gutter on every wrapped row: wrapped
    /// continuation lines align under the block text (hanging indent) instead
    /// of drifting to column 0 — the ragged look from the reported screenshot.
    #[test]
    fn thinking_paragraphs_keep_the_gutter_on_wrapped_rows() {
        let mut app = seeded_app();
        app.transcript.clear();
        let think = "Now let me also do a headless logic test — simulate the game logic without THREE? That's harder. But I could at least test the pure logic by stubbing. Maybe a quick smoke test with a fake THREE stub in node to catch runtime errors in reset/step.";
        app.transcript.push(TranscriptItem::Assistant {
            content: format!("<thinking>{think}</thinking>"),
            cancelled: false,
        });
        let (lines, owners) = app.chat_lines(60);
        assert_eq!(lines.len(), owners.len());
        let texts: Vec<String> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        // Row 0 is the THINKING header; every text row below it is guttered.
        // (chat_lines always appends one blank spacer row at the very end.)
        assert!(texts.len() > 2, "paragraph must wrap at width 60");
        let body: Vec<&String> = texts
            .iter()
            .skip(1)
            .filter(|row| !row.trim().is_empty())
            .collect();
        assert!(
            body.iter().all(|row| row.starts_with("   │ ")),
            "rows lost the gutter: {texts:?}"
        );
    }

    /// A tool call that is still streaming renders as a complete card
    /// template — borders + tool name + live arg fill — never raw JSON.
    #[test]
    fn streaming_tool_block_renders_live_card_not_raw_json() {
        let mut app = seeded_app();
        app.streaming = Some(StreamingBuf {
            text: "let me write it ```tool {\"tool\": \"bash\", \"command\": \"ls".to_string(),
            started: Instant::now(),
        });
        let (lines, _) = app.chat_lines(80);
        let text: String = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        let box_ = glyphs::tool_box();
        assert!(
            text.contains("[TOOL: bash]"),
            "live card title missing: {text}"
        );
        assert!(text.contains("streaming"), "streaming status missing");
        assert!(
            text.contains(box_.top_left) && text.contains(box_.bottom_right),
            "card borders missing"
        );
        assert!(
            !text.contains("```tool"),
            "raw tool fence leaked into the transcript"
        );
        assert!(
            text.contains("let me write it"),
            "prose before the tool block lost"
        );
    }

    #[test]
    fn chrome_renders_header_labels_and_tool_card() {
        // The side panel polls the global Tor status; pin it so a parallel
        // Offline Mode test cannot change which connection section is drawn.
        let _guard = crate::tools::internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::tools::internet::set_bootstrap_state("bootstrapped (embedded Arti)", true);
        let joined = render_rows(&mut seeded_app()).join("\n");

        assert!(joined.contains("PIXY v"), "header identity missing");
        // Model/context info moved to the side panel (wide layout).
        assert!(joined.contains("Context"), "side panel context missing");
        assert!(joined.contains("Tor route"), "side panel tor route missing");
        assert!(joined.contains("conversation"), "chat pane title missing");
        assert!(joined.contains("[USER]"), "user label missing");
        assert!(joined.contains("[Pixy]"), "pixy label missing");
        // Label spacing is a visual contract: every role label ends with
        // `glyph > ` so columns line up across roles. Built from the glyph
        // fns so the assertions hold in ascii and unicode modes alike.
        assert!(
            joined.contains(&format!("[USER] {} > ", glyphs::star())),
            "user label spacing off"
        );
        assert!(
            joined.contains(&format!("[Pixy] {} > ", glyphs::heart())),
            "pixy label spacing off"
        );
        assert!(
            joined.contains(&format!("{} PIXY v", glyphs::heart())),
            "header heart spacing off"
        );
        assert!(
            joined.contains(&format!(
                "{} conversation {}",
                glyphs::heart(),
                glyphs::heart()
            )),
            "chat title spacing off"
        );
        assert!(joined.contains("[TOOL: bash]"), "tool card title missing");
        assert!(joined.contains("cargo test"), "tool arg line missing");
        assert!(joined.contains("test result"), "tool result line missing");
        assert!(
            joined.contains("say something"),
            "empty-input placeholder missing"
        );
    }

    /// `/themes` opens the picker; `/themes <name>` stays as a direct shortcut.
    #[test]
    fn themes_command_shortcut_selects_and_persists_theme() {
        let _guard = THEME_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = theme::current_theme();
        theme::set_theme(theme::ThemeName::Cherry);
        let dir = temp_home("themes-shortcut");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            dir.clone(),
            None,
        );

        // No arg: opens the review dialog instead of dumping a list.
        assert!(matches!(
            app.run_command("/themes"),
            Some(InputAction::None)
        ));
        assert!(matches!(
            app.dialog,
            Some(settings_dialog::SettingsDialog::Themes(_))
        ));
        app.dialog = None;

        // Invalid name: error, no change.
        assert!(matches!(
            app.run_command("/themes Bogus"),
            Some(InputAction::None)
        ));
        assert!(app
            .transcript
            .iter()
            .any(|i| matches!(i, TranscriptItem::Error(_))));
        assert_eq!(theme::current_theme(), theme::ThemeName::Cherry);

        // Valid selection: applied + persisted to settings.yaml.
        assert!(matches!(
            app.run_command("/themes Blue"),
            Some(InputAction::None)
        ));
        assert_eq!(theme::current_theme(), theme::ThemeName::Blue);
        let settings = crate::settings::Settings::load(&dir).unwrap();
        assert_eq!(settings.theme.as_deref(), Some("Blue"));

        theme::set_theme(previous);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streamed_message_lands_once_in_transcript() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.pixy"),
            None,
        );
        app.apply_event(UiEvent::Delta("hey there".to_string()));
        app.apply_event(UiEvent::Delta(", what's up?".to_string()));
        app.apply_event(UiEvent::Message {
            content: "hey there, what's up?".to_string(),
        });
        app.apply_event(UiEvent::TurnDone);

        let assistants = app
            .transcript
            .iter()
            .filter(|item| matches!(item, TranscriptItem::Assistant { .. }))
            .count();
        assert_eq!(
            assistants, 1,
            "assistant message landed in the transcript twice"
        );
    }

    /// The status bar must announce a running compaction instead of showing a
    /// frozen "thinking" with no tokens arriving, and clear it when the pass
    /// ends or fails.
    #[test]
    fn compaction_indicator_tracks_the_summarizer_pass() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.pixy"),
            None,
        );
        app.begin_turn();
        let status_before = app.status_activity_text();
        assert!(
            status_before.contains("thinking"),
            "a fresh turn reads as thinking: {status_before}"
        );

        app.apply_event(UiEvent::CompactionStarted);
        let status_during = app.status_activity_text();
        assert!(
            status_during.contains("compacting"),
            "the running summarizer must be visible: {status_during}"
        );
        assert!(
            !status_during.contains("thinking"),
            "compaction outranks the thinking label: {status_during}"
        );

        app.apply_event(UiEvent::Compacted {
            tokens_freed: 4096,
            note: "llm summary".to_string(),
        });
        assert!(
            !app.status_activity_text().contains("compacting"),
            "the indicator clears once the pass is done"
        );
        assert!(
            app.transcript
                .iter()
                .any(|item| matches!(item, TranscriptItem::Note(note) if note.contains("4096"))),
            "the outcome still lands in the transcript"
        );

        // A failed pass clears the indicator too, and says why.
        app.apply_event(UiEvent::CompactionStarted);
        app.apply_event(UiEvent::CompactionFailed("server unreachable".to_string()));
        assert!(!app.status_activity_text().contains("compacting"));
        assert!(
            app.transcript
                .iter()
                .any(|item| matches!(item, TranscriptItem::Note(note) if note.contains("server unreachable"))),
            "a failed summarizer must not be invisible"
        );
    }

    /// A new turn must never inherit the previous turn's compaction flag.
    #[test]
    fn begin_turn_clears_a_stale_compaction_indicator() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.pixy"),
            None,
        );
        app.apply_event(UiEvent::CompactionStarted);
        app.begin_turn();
        assert!(
            !app.status_activity_text().contains("compacting"),
            "begin_turn resets the indicator"
        );
    }

    /// Every terminal outcome clears the indicator. A worker that dies inside
    /// a compaction pass sends no `Compacted`, so the error and cancel paths
    /// have to release the flag or the bar stays pinned on "compacting" forever.
    #[test]
    fn terminal_events_clear_a_stuck_compaction_indicator() {
        for terminal_event in [
            UiEvent::TurnDone,
            UiEvent::Cancelled,
            UiEvent::Error("boom".to_string()),
        ] {
            let mut app = App::new(
                "test-model".to_string(),
                "http://127.0.0.1:8080/v1".to_string(),
                crate::models::ThinkingMode::Off,
                PathBuf::from("/tmp"),
                PathBuf::from("/tmp/.pixy"),
                None,
            );
            app.begin_turn();
            app.apply_event(UiEvent::CompactionStarted);
            app.apply_event(terminal_event);
            assert!(
                !app.status_activity_text().contains("compacting"),
                "a terminal event must release the indicator"
            );
        }
    }

    #[test]
    fn empty_message_adds_no_transcript_entry() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.pixy"),
            None,
        );
        app.apply_event(UiEvent::Message {
            content: "  \n".to_string(),
        });

        let assistants = app
            .transcript
            .iter()
            .filter(|item| matches!(item, TranscriptItem::Assistant { .. }))
            .count();
        assert_eq!(assistants, 0);
    }

    /// Long transcript lines must wrap to the pane width instead of being
    /// truncated (design §3): every returned line fits, the owner map stays
    /// parallel, and no words are lost across the wraps.
    #[test]
    fn long_lines_wrap_to_the_pane_width_without_losing_text() {
        let mut app = seeded_app();
        app.transcript.push(TranscriptItem::Assistant {
            content: "alpha ".repeat(40).trim_end().to_string(),
            cancelled: false,
        });
        let (lines, owners) = app.chat_lines(20);
        assert_eq!(lines.len(), owners.len(), "owners stay parallel to lines");

        let cells_of = |line: &Line| -> usize {
            line.spans
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum()
        };
        assert!(
            lines.iter().all(|line| cells_of(line) <= 20),
            "no wrapped line may exceed the pane width"
        );

        let alpha_lines = lines
            .iter()
            .filter(|line| line.spans.iter().any(|span| span.content.contains("alpha")))
            .count();
        assert!(
            alpha_lines > 1,
            "the long assistant line must wrap across rows"
        );

        let words: Vec<String> = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .flat_map(|span| span.content.split_whitespace().map(str::to_string))
            .collect();
        assert_eq!(
            words.iter().filter(|word| *word == "alpha").count(),
            40,
            "wrapping drops break whitespace, never words"
        );
    }

    /// Wide glyphs (emoji, CJK) occupy two display cells; the wrap estimate
    /// must count cells so scroll math matches what ratatui draws.
    #[test]
    fn visual_rows_counts_display_cells_not_chars() {
        let wide = Line::from("😏😏😏"); // 3 emoji = 6 cells
        assert_eq!(visual_rows(&wide, 5), 2, "6 cells at width 5 need 2 rows");

        let narrow = Line::from("hello");
        assert_eq!(visual_rows(&narrow, 10), 1);

        let empty = Line::from("");
        assert_eq!(visual_rows(&empty, 10), 1, "even an empty line is one row");
    }

    /// The scroll height and the click/selection row map must count the same
    /// number of rows for the same lines, or clicks land on the wrong row
    /// once the transcript wraps.
    #[test]
    fn scroll_height_and_row_map_agree_on_wrapped_lines() {
        let lines = vec![
            Line::from("a short line"),
            Line::from(vec![
                Span::raw("bold "),
                Span::styled("😏😏", Style::default()),
                Span::raw(" trailing emoji"),
            ]),
            Line::from(""),
            Line::from("漢字を二倍の幅で扱う行"),
        ];
        for width in [1u16, 3, 7, 12, 40] {
            let counted: u16 = lines.iter().map(|line| visual_rows(line, width)).sum();
            let mapped = visual_rows_map(&lines, width).len() as u16;
            assert_eq!(
                counted, mapped,
                "width {width}: scroll math and row map disagree"
            );
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn temp_home(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after the epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("pixy-{tag}-{nanos}"));
        std::fs::create_dir_all(&path).expect("create temp pixy home");
        path
    }

    /// A fresh empty workdir, optionally seeded with PLAN.md content.
    fn temp_workdir(tag: &str, plan: Option<&str>) -> PathBuf {
        let dir = temp_home(&format!("{tag}-workdir"));
        if let Some(content) = plan {
            std::fs::write(dir.join(crate::plan::PLAN_FILE), content).expect("write PLAN.md");
        }
        dir
    }

    fn plan_app(tag: &str, plan: Option<&str>) -> App {
        App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            temp_workdir(tag, plan),
            temp_home(tag),
            None,
        )
    }

    #[test]
    fn plan_command_status_without_file_notes_missing_plan() {
        let mut app = plan_app("plan-status-none", None);
        assert!(matches!(app.run_command("/plan"), Some(InputAction::None)));
        match app.transcript.last() {
            Some(TranscriptItem::Note(note)) => {
                assert!(note.contains("no PLAN.md"), "unexpected note: {note}");
            }
            _other => panic!("expected a note, got something else"),
        }
    }

    #[test]
    fn plan_command_status_with_file_shows_progress() {
        let mut app = plan_app(
            "plan-status-file",
            Some("**Objective:** half\n- [x] one\n- [ ] two\n"),
        );
        assert!(matches!(
            app.run_command("/plan status"),
            Some(InputAction::None)
        ));
        match app.transcript.last() {
            Some(TranscriptItem::Note(note)) => {
                assert!(note.contains("[█████░░░░░] 50% (1/2)"), "note: {note}");
                assert!(note.contains("Next step: \"two\""), "note: {note}");
            }
            _other => panic!("expected a note, got something else"),
        }
    }

    #[test]
    fn plan_command_on_off_maps_to_set_plan_mode() {
        let mut app = plan_app("plan-toggle", None);
        assert!(matches!(
            app.run_command("/plan on"),
            Some(InputAction::SetPlanMode(true))
        ));
        assert!(matches!(
            app.run_command("/plan off"),
            Some(InputAction::SetPlanMode(false))
        ));
    }

    #[test]
    fn plan_command_unknown_arg_is_usage_error() {
        let mut app = plan_app("plan-bad-arg", None);
        assert!(matches!(
            app.run_command("/plan bogus"),
            Some(InputAction::None)
        ));
        match app.transcript.last() {
            Some(TranscriptItem::Error(error)) => {
                assert!(error.contains("usage: /plan"), "error: {error}");
            }
            _other => panic!("expected an error, got something else"),
        }
    }

    fn type_command(app: &mut App, command: &str) {
        app.input = command.to_string();
        app.cursor = app.input.len();
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::None
        ));
    }

    /// Esc must end the thinking *locally and immediately*: the live THINKING
    /// block is gone, the spinner is off, and a red system line says the
    /// session stopped — all before the worker confirms anything.
    #[test]
    fn esc_stops_thinking_at_once_and_prints_a_red_stop_line() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("esc-stop"),
            None,
        );
        app.begin_turn();
        app.apply_event(UiEvent::Delta("<thinking>pondering".to_string()));
        assert!(app.streaming.is_some(), "the live thinking block is up");

        assert!(matches!(
            app.handle_key(key(KeyCode::Esc)),
            InputAction::Cancel
        ));

        assert!(
            app.streaming.is_none(),
            "the live thinking block must vanish on Esc"
        );
        assert!(!app.is_busy(), "the spinner must stop on Esc");
        assert!(
            app.transcript.iter().any(|item| matches!(
                item,
                TranscriptItem::System(text) if text.contains("session stopped")
            )),
            "the red stop line must be on the chat"
        );

        // Late worker events must not revive the stopped turn.
        app.apply_event(UiEvent::Delta("late token".to_string()));
        assert!(!app.is_busy(), "a late delta must not restart the spinner");
        // … and the worker's confirmation must not print a second notice.
        app.apply_event(UiEvent::Cancelled);
        assert_eq!(
            app.transcript
                .iter()
                .filter(|item| matches!(item, TranscriptItem::System(_)))
                .count(),
            1,
            "exactly one stop line"
        );
    }

    /// The stop notice must reach the actual screen, not just the transcript:
    /// render into a real buffer and check the text and the red colour land.
    #[test]
    fn the_stop_line_reaches_the_screen_in_red() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("esc-render"),
            None,
        );
        app.begin_turn();
        app.apply_event(UiEvent::Delta("<thinking>pondering".to_string()));
        app.handle_key(key(KeyCode::Esc));

        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        terminal.draw(|frame| app.render(frame)).expect("draw");
        let buffer = terminal.backend().buffer().clone();
        let painted: String = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            painted.contains("session stopped"),
            "the stop notice must be visible on screen"
        );
        assert!(
            !painted.contains("THINKING (live)"),
            "the live thinking block must be gone from the screen"
        );
        // The line carries the error colour somewhere on its row.
        let red = theme::error_text().fg.expect("error style has a colour");
        let row_with_stop = (0..24).find(|row| {
            (0..80).any(|col| {
                buffer[(col, *row)].fg == red && buffer[(col, *row)].symbol().contains('s')
            })
        });
        assert!(
            row_with_stop.is_some(),
            "the stop line must be drawn in the error colour"
        );
    }

    /// A paused session holds its queue: Esc stops the turn *and* the queued
    /// messages, and the next message resumes them in order.
    #[test]
    fn esc_pauses_the_session_and_the_next_message_resumes_the_queue() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("esc-pause"),
            None,
        );
        app.input = "first".to_string();
        app.cursor = app.input.len();
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::Send(text) if text == "first"
        ));
        app.begin_turn();
        // Typed while busy: queued, not sent.
        app.input = "second".to_string();
        app.cursor = app.input.len();
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::None
        ));

        // Esc: the turn is cancelled and the queue is held back.
        assert!(matches!(
            app.handle_key(key(KeyCode::Esc)),
            InputAction::Cancel
        ));
        app.apply_event(UiEvent::Cancelled);
        assert!(!app.is_busy(), "the app must be idle after a cancel");
        assert!(app.queue_is_on_hold(), "the queue must not auto-flush");

        // The next message resumes: the held one goes first, the new one after.
        app.input = "third".to_string();
        app.cursor = app.input.len();
        assert!(
            matches!(
                app.handle_key(key(KeyCode::Enter)),
                InputAction::Send(text) if text == "second"
            ),
            "the held message leads the resumed turn"
        );
        assert_eq!(app.queue, vec!["third".to_string()]);
        assert!(!app.queue_is_on_hold());
    }

    #[test]
    fn model_command_opens_dialog_and_submits_config() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("model-dialog"),
            None,
        );
        type_command(&mut app, "/model");
        assert!(matches!(
            app.dialog,
            Some(settings_dialog::SettingsDialog::Model(_))
        ));

        // Walk every field, then submit on the last one. The count comes from
        // the live dialog, so adding a field cannot desync this test.
        let fields = match &app.dialog {
            Some(settings_dialog::SettingsDialog::Model(dialog)) => dialog.field_count(),
            _ => panic!("/model did not open the model dialog"),
        };
        for _ in 0..fields - 1 {
            assert!(matches!(
                app.handle_key(key(KeyCode::Enter)),
                InputAction::None
            ));
        }
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::SetModel(cfg)
                if cfg.base_url == "http://127.0.0.1:8080/v1"
                    && cfg.model == "test-model"
                    && cfg.thinking == ThinkingMode::Off
                    && cfg.thinking_style == ThinkingStyle::None
        ));
        assert!(app.dialog.is_none());
    }

    #[test]
    fn model_dialog_cancel_keeps_editable_input_out_of_transcript() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("model-cancel"),
            None,
        );
        type_command(&mut app, "/model");
        assert!(matches!(
            app.handle_key(key(KeyCode::Esc)),
            InputAction::None
        ));
        assert!(app.dialog.is_none());
        assert!(app.input.is_empty(), "dialog keys must not leak into input");
    }

    #[test]
    fn persona_command_opens_dialog_and_saves_on_submit() {
        let home = temp_home("persona-save");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            home.clone(),
            None,
        );
        type_command(&mut app, "/persona");
        assert!(matches!(
            app.dialog,
            Some(settings_dialog::SettingsDialog::Persona(_))
        ));

        // Name the user, then Tab across the remaining 12 fields; Enter on
        // the last one submits the whole form.
        for c in "Alex".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        for _ in 0..12 {
            app.handle_key(key(KeyCode::Tab));
        }
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::None
        ));
        assert!(app.dialog.is_none());

        let persona = crate::persona::Persona::load(&home).expect("saved personas");
        assert_eq!(persona.user_name.as_deref(), Some("Alex"));
        assert!(persona.setup_done);
    }

    #[test]
    fn persona_dialog_esc_cancels_without_saving() {
        let home = temp_home("persona-cancel");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            home.clone(),
            None,
        );
        type_command(&mut app, "/persona");
        assert!(matches!(
            app.dialog,
            Some(settings_dialog::SettingsDialog::Persona(_))
        ));
        for c in "Alex".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert!(matches!(
            app.handle_key(key(KeyCode::Esc)),
            InputAction::None
        ));
        assert!(app.dialog.is_none());
        assert!(
            !crate::persona::persona_path(&home).exists(),
            "Esc must not write persona.yaml"
        );
    }

    // Theme is process-global; the lock shared with ui::theme's tests lives
    // there (see `theme::THEME_TEST_LOCK`).
    use crate::ui::theme::THEME_TEST_LOCK;

    #[test]
    fn themes_command_opens_dialog_previews_and_saves() {
        let _guard = THEME_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = theme::current_theme();
        theme::set_theme(theme::ThemeName::Cherry);
        let home = temp_home("themes-save");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            home.clone(),
            None,
        );

        type_command(&mut app, "/themes");
        assert!(matches!(
            app.dialog,
            Some(settings_dialog::SettingsDialog::Themes(_))
        ));

        assert!(matches!(
            app.handle_key(key(KeyCode::Right)),
            InputAction::None
        ));
        assert_eq!(theme::current_theme(), theme::ThemeName::Purple);
        assert!(matches!(
            app.handle_key(key(KeyCode::Right)),
            InputAction::None
        ));
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::None
        ));
        assert!(app.dialog.is_none());

        let settings = crate::settings::Settings::load(&home).expect("saved settings");
        assert_eq!(
            settings.theme.as_deref(),
            Some(theme::ThemeName::Green.label())
        );
        theme::set_theme(previous);
    }

    #[test]
    fn themes_dialog_cancel_restores_original_theme() {
        let _guard = THEME_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = theme::current_theme();
        theme::set_theme(theme::ThemeName::Cherry);
        let home = temp_home("themes-cancel");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            home.clone(),
            None,
        );

        type_command(&mut app, "/themes");
        app.handle_key(key(KeyCode::Right));
        assert_eq!(theme::current_theme(), theme::ThemeName::Purple);
        assert!(matches!(
            app.handle_key(key(KeyCode::Esc)),
            InputAction::None
        ));
        assert_eq!(theme::current_theme(), theme::ThemeName::Cherry);
        assert!(app.dialog.is_none());
        assert!(
            crate::settings::Settings::load(&home)
                .expect("settings load")
                .theme
                .is_none(),
            "cancel must not persist a theme"
        );
        theme::set_theme(previous);
    }

    fn palette_app(tag: &str) -> App {
        App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home(tag),
            None,
        )
    }

    #[test]
    fn slash_palette_enter_runs_highlighted_command() {
        let mut app = palette_app("palette-enter");
        app.input = "/".to_string();
        app.cursor = 1;
        assert_eq!(app.palette_candidates().len(), SLASH_COMMANDS.len());

        // Alphabetized: /clear → /help → /model
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.palette_sel, 2);

        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::None
        ));
        assert!(
            matches!(app.dialog, Some(settings_dialog::SettingsDialog::Model(_))),
            "Enter must run the highlighted command, not send the literal '/'"
        );
        assert!(app.input.is_empty());
        assert_eq!(app.palette_sel, 0);
    }

    #[test]
    fn slash_palette_enter_with_partial_query_runs_the_match() {
        let mut app = palette_app("palette-partial");
        app.input = "/qu".to_string();
        app.cursor = app.input.len();
        assert_eq!(app.palette_candidates()[0].0, "/quit");

        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::Quit
        ));
        assert!(app.input.is_empty());
    }

    #[test]
    fn slash_palette_enter_with_no_match_still_sends_literal_text() {
        let mut app = palette_app("palette-nomatch");
        app.input = "/nope".to_string();
        app.cursor = app.input.len();
        assert!(app.palette_candidates().is_empty());

        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::Send(text) if text == "/nope"
        ));
    }

    #[test]
    fn slash_palette_tab_completes_without_running() {
        let mut app = palette_app("palette-tab");
        app.input = "/".to_string();
        app.cursor = 1;
        // Alphabetized: /clear, /help, /model, /persona, /plan, /quit, /sessions, /themes.
        for _ in 0..7 {
            app.handle_key(key(KeyCode::Down));
        }
        assert_eq!(app.palette_sel, 7); // /themes

        assert!(matches!(
            app.handle_key(key(KeyCode::Tab)),
            InputAction::None
        ));
        assert_eq!(app.input, "/themes");
        assert!(app.dialog.is_none(), "Tab must only complete, not execute");
    }

    fn mouse_app(tag: &str) -> App {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home(tag),
            None,
        );
        app.chat_area = Rect {
            x: 0,
            y: 0,
            width: 60,
            height: 20,
        };
        app.view_scroll = 0;
        app.transcript
            .push(TranscriptItem::User("hello world".to_string()));
        app
    }

    #[test]
    fn mouse_drag_highlights_and_collects_transcript_text() {
        let mut app = mouse_app("mouse-drag");
        // Inner chat starts at (1,1); display cell 11 is just after the label.
        app.handle_mouse_down(12, 1);
        app.handle_mouse_drag(17, 1);
        assert!(app.selection.is_some(), "drag must create a selection");

        let (lines, _) = app.chat_lines(58);
        let decorated = apply_selection(lines.clone(), 58, app.selection);
        assert!(
            line_text(&decorated[0]).contains("hello"),
            "selection must not change line contents"
        );
        assert!(
            decorated[0].spans.iter().any(|span| {
                span.content.as_ref() == "hello" && span.style == theme::selection_text()
            }),
            "selected text must be visibly highlighted"
        );

        app.handle_mouse_up(17, 1);
        let (lines, _) = app.chat_lines(58);
        assert_eq!(
            selection_text(
                &lines,
                58,
                app.selection.expect("selection survives release")
            ),
            "hello"
        );
    }

    #[test]
    fn mouse_drag_backwards_selects_the_same_text() {
        let mut app = mouse_app("mouse-drag-backwards");
        app.handle_mouse_down(17, 1);
        app.handle_mouse_drag(12, 1);
        app.handle_mouse_up(12, 1);

        let (lines, _) = app.chat_lines(58);
        assert_eq!(
            selection_text(&lines, 58, app.selection.expect("backwards drag selects")),
            "hello"
        );
    }

    #[test]
    fn selection_across_wrapped_rows_has_no_duplicate_text() {
        let lines = vec![Line::from("abcdefghij")];
        let selection = TextSelection {
            start: CellPos { row: 0, col: 1 },
            end: CellPos { row: 1, col: 3 },
        };
        assert_eq!(selection_text(&lines, 5, selection), "bcdefgh");
    }

    fn tool_app(tag: &str, id: u64) -> App {
        let mut app = mouse_app(tag);
        app.transcript.clear();
        app.transcript.push(TranscriptItem::Tool(ToolCard {
            id,
            tool: "bash".to_string(),
            summary: "echo hi".to_string(),
            status: ToolStatus::Ok,
            output: "hi".to_string(),
            diff: None,
            image: None,
            expanded: false,
            started: Instant::now(),
            finished: Some(Instant::now()),
        }));
        app
    }

    fn card_expanded(app: &App, id: u64) -> bool {
        app.transcript
            .iter()
            .find_map(|item| match item {
                TranscriptItem::Tool(card) if card.id == id => Some(card.expanded),
                _ => None,
            })
            .expect("tool card exists")
    }

    #[test]
    fn mouse_click_without_drag_still_toggles_tool_cards() {
        let mut app = tool_app("mouse-click", 7);
        app.handle_mouse_down(5, 1);
        app.handle_mouse_up(5, 1);
        assert!(card_expanded(&app, 7));
        assert!(app.selection.is_none(), "a click is not a selection");
    }

    #[test]
    fn mouse_drag_does_not_toggle_tool_cards() {
        let mut app = tool_app("mouse-drag-card", 9);
        app.handle_mouse_down(5, 1);
        app.handle_mouse_drag(20, 1);
        app.handle_mouse_up(20, 1);
        assert!(!card_expanded(&app, 9));
        assert!(app.selection.is_some());
    }

    /// Regression: a bare `e` used to toggle the last card and swallow the
    /// first character of every message starting with "e".
    #[test]
    fn typing_e_into_empty_input_inserts_the_character() {
        let mut app = tool_app("e-key-types", 13);
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.input, "e", "bare e must type, not toggle a card");
        assert!(!card_expanded(&app, 13), "no card may collapse on typing");
    }

    #[test]
    fn ctrl_t_toggles_the_last_tool_card() {
        let mut app = tool_app("ctrl-t-toggle", 15);
        assert!(!card_expanded(&app, 15));
        app.handle_key(ctrl(KeyCode::Char('t')));
        assert!(card_expanded(&app, 15), "Ctrl+T expands the last card");
        app.handle_key(ctrl(KeyCode::Char('t')));
        assert!(!card_expanded(&app, 15), "Ctrl+T toggles it back");
    }

    fn ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    /// App whose transcript ends with a write card carrying a diff.
    fn diff_app(tag: &str) -> App {
        let mut app = tool_app(tag, 11);
        let card = app
            .transcript
            .last_mut()
            .and_then(|item| match item {
                TranscriptItem::Tool(card) => Some(card),
                _ => None,
            })
            .expect("tool_app seeds one tool card");
        card.tool = "write".to_string();
        card.diff = Some(ToolDiff {
            path: "game.py".to_string(),
            old: String::new(),
            new: "def main():\n    print('hi')\n".to_string(),
        });
        app
    }

    #[test]
    fn ctrl_o_opens_full_preview_of_latest_diff_card() {
        let mut app = diff_app("preview-open");
        assert!(matches!(
            app.handle_key(ctrl(KeyCode::Char('o'))),
            InputAction::None
        ));
        let overlay = app.preview.as_ref().expect("overlay opened");
        assert_eq!(overlay.path(), "game.py");
        assert_eq!(overlay.line_count(), 2);
    }

    #[test]
    fn ctrl_o_without_any_diff_is_a_noop() {
        let mut app = tool_app("preview-noop", 12);
        app.handle_key(ctrl(KeyCode::Char('o')));
        assert!(app.preview.is_none());
    }

    #[test]
    fn preview_overlay_owns_keys_and_esc_closes_it() {
        let mut app = diff_app("preview-esc");
        app.handle_key(ctrl(KeyCode::Char('o')));
        // While open, plain chars scroll/no-op — they never reach the input.
        app.handle_key(key(KeyCode::Char('x')));
        assert!(app.input.is_empty());
        app.handle_key(key(KeyCode::Esc));
        assert!(app.preview.is_none());
        // And after closing, typing works again.
        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(app.input, "h");
    }

    #[test]
    fn ctrl_o_again_toggles_nothing_while_overlay_owns_keys() {
        let mut app = diff_app("preview-ctrl-o-close");
        app.handle_key(ctrl(KeyCode::Char('o')));
        assert!(app.preview.is_some());
        // Ctrl+O while open dismisses (layered dismiss), like the dialogs.
        app.handle_key(ctrl(KeyCode::Char('o')));
        assert!(app.preview.is_none());
    }

    #[test]
    fn wheel_scrolls_the_overlay_not_the_transcript() {
        let mut app = diff_app("preview-wheel");
        app.handle_key(ctrl(KeyCode::Char('o')));
        let scroll_before = app.scroll;
        app.handle_wheel(5, false);
        assert_eq!(app.scroll, scroll_before, "transcript must not scroll");
        // Two lines of content: scroll clamps, but the overlay stays open.
        assert!(app.preview.is_some());
    }

    /// A manual scroll glides over several frames instead of teleporting, and
    /// auto-follow never lags behind the streaming tail.
    #[test]
    fn manual_scroll_eases_while_auto_follow_snaps() {
        let mut app = seeded_app();
        app.transcript.clear();
        let many: Vec<String> = (0..40)
            .map(|i| format!("paragraph {i} with enough words to wrap twice over"))
            .collect();
        app.transcript.push(TranscriptItem::Assistant {
            content: many.join("\n\n"),
            cancelled: false,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        let settle = |app: &mut App, terminal: &mut Terminal<TestBackend>| loop {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
            if !app.is_animating() {
                return;
            }
        };
        settle(&mut app, &mut terminal);
        let bottom = app.max_scroll;
        assert!(bottom > 0, "test needs scrollable content");

        // A long jump (a whole screenful) must glide over several frames
        // rather than teleporting, and settle exactly on its target.
        let page = app.chat_area.height.saturating_sub(2);
        app.handle_key(key(KeyCode::PageUp));
        assert!(app.is_animating(), "a page jump must animate");
        let before_one_frame = app.view_scroll;
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        // The glide must be partway there, not finished: a page jump that
        // landed in one frame would not be a glide at all. Measured as the gap
        // still left to close, so it holds whether the page moved up or down.
        let after_one_frame = app.view_scroll;
        let gap_before = before_one_frame.abs_diff(app.scroll_target);
        let gap_left = after_one_frame.abs_diff(app.scroll_target);
        assert!(
            gap_left > 0 && gap_left < gap_before,
            "first frame moves part of the page: {before_one_frame} -> {after_one_frame}, target {}",
            app.scroll_target
        );
        settle(&mut app, &mut terminal);
        assert!(!app.is_animating());
        assert_eq!(app.view_scroll, app.scroll_target);
        assert!(page > 0);

        // One wheel notch up glides to its target too.
        let notch = app.wheel_step();
        let target_before = app.scroll;
        app.handle_wheel(app.chat_area.y + 2, true);
        assert_eq!(app.scroll, target_before.saturating_sub(notch));
        settle(&mut app, &mut terminal);
        assert_eq!(app.view_scroll, target_before.saturating_sub(notch));

        // Auto-follow snaps back to the tail in a single frame.
        app.handle_key(key(KeyCode::End));
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        assert_eq!(app.view_scroll, bottom, "End must land on the tail at once");
        assert!(!app.is_animating());
    }

    /// Paging moves about one screenful, not a fixed three rows.
    #[test]
    fn page_keys_move_about_a_screenful() {
        let mut app = seeded_app();
        app.transcript.clear();
        let many: Vec<String> = (0..80)
            .map(|i| format!("paragraph {i} long enough to wrap over the pane width"))
            .collect();
        app.transcript.push(TranscriptItem::Assistant {
            content: many.join("\n\n"),
            cancelled: false,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        let settle = |app: &mut App, terminal: &mut Terminal<TestBackend>| loop {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
            if !app.is_animating() {
                return;
            }
        };
        settle(&mut app, &mut terminal);
        let page = app.chat_area.height.saturating_sub(2);
        let bottom = app.max_scroll;
        assert!(bottom > page, "test needs more than one screenful");
        // From the tail, one PageUp lands a screenful above the bottom.
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll, bottom.saturating_sub(page), "PageUp pages");
        assert!(!app.auto_scroll);
        // Home jumps to the very top, End back to the tail.
        app.handle_key(key(KeyCode::Home));
        settle(&mut app, &mut terminal);
        assert_eq!(app.view_scroll, 0);
        app.handle_key(key(KeyCode::End));
        assert_eq!(app.view_scroll, bottom);
    }

    fn session_config(home: &Path, workdir: &Path) -> crate::config::Config {
        crate::config::Config {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: "test-model".to_string(),
            thinking: ThinkingMode::Off,
            thinking_style: crate::models::ThinkingStyle::None,
            vision: crate::models::VisionMode::Auto,
            model_supports_images: false,
            vision_probe: None,
            token_profile: Default::default(),
            workdir: workdir.to_path_buf(),
            home: home.to_path_buf(),
            initial_message: None,
            settings: crate::settings::Settings::default(),
            persona: crate::persona::Persona::default(),
            offline: false,
        }
    }

    #[test]
    fn sessions_command_restores_only_the_current_folders_session() {
        let home = temp_home("sessions-picker");
        let here = PathBuf::from("/work/here");
        let elsewhere = PathBuf::from("/work/elsewhere");
        let mut mine = Session::new(&session_config(&home, &here)).unwrap();
        mine.push("user", "hello from this folder").unwrap();
        mine.push("assistant", "hi there").unwrap();
        let mut theirs = Session::new(&session_config(&home, &elsewhere)).unwrap();
        theirs.push("user", "not in this folder").unwrap();

        assert_eq!(Session::list_for_workdir(&home, &here).unwrap().len(), 1);

        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            here,
            home,
            None,
        );
        type_command(&mut app, "/sessions");
        assert!(matches!(
            app.dialog,
            Some(settings_dialog::SettingsDialog::Sessions(_))
        ));
        match app.handle_key(key(KeyCode::Enter)) {
            InputAction::RestoreSession(session) => {
                assert_eq!(session.id(), mine.id());
                assert_eq!(session.workdir(), Path::new("/work/here"));
            }
            _ => panic!("Enter must restore the highlighted session"),
        }
        assert!(app.dialog.is_none());
        let joined = render_rows(&mut app).join("\n");
        assert!(joined.contains("hello from this folder"));
        assert!(joined.contains("hi there"));
        assert!(!joined.contains("not in this folder"));
        assert!(joined.contains("restored"));
    }

    #[test]
    fn sessions_command_without_saved_sessions_explains_the_empty_state() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/work/empty"),
            temp_home("sessions-empty"),
            None,
        );
        type_command(&mut app, "/sessions");
        assert!(app.dialog.is_none());
        assert!(render_rows(&mut app)
            .join("\n")
            .contains("no saved sessions"));
    }

    #[test]
    fn model_change_refreshes_the_context_window_denominator() {
        let mut app = seeded_app();
        app.apply_event(UiEvent::ModelChanged(
            ModelConfig::new("http://127.0.0.1:8080/v1", "small-model", ThinkingMode::Off),
            false,
            65_536,
        ));
        assert_eq!(app.context_window, 65_536);

        app.apply_event(UiEvent::ContextUsage { tokens: 32_768 });
        assert_eq!(app.context_percent(), 50, "percent uses the new window");
    }

    /// The context meter must track the worker's measurement, not the stream.
    ///
    /// Regression guard for the overflow reported in the field: tool results, the system
    /// prompt and the tool schemas never arrive as deltas, so accumulating
    /// streamed text left the meter reading a small fraction of the real
    /// prompt. The header said ~14k while the server saw 142k.
    #[test]
    fn context_meter_follows_worker_usage_not_streamed_deltas() {
        let mut app = seeded_app();
        app.session_tokens = 0;
        app.tokens = 0;

        // A long streamed reply is per-turn output, not prompt growth.
        app.apply_event(UiEvent::Delta("x".repeat(4_000)));
        assert_eq!(app.tokens, 1_000, "spinner estimate still advances");
        assert_eq!(app.session_tokens, 0, "deltas must not drive the meter");

        // The authoritative measurement does.
        app.apply_event(UiEvent::ContextUsage { tokens: 16_384 });
        assert_eq!(app.session_tokens, 16_384);
        assert_eq!(app.context_percent(), 50);

        // Later rounds overwrite rather than accumulate, so a compaction that
        // shrinks the context is reflected instead of being masked.
        app.apply_event(UiEvent::ContextUsage { tokens: 4_096 });
        assert_eq!(app.context_percent(), 12);
    }
}
