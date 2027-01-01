//! The wire types: what the worker sends, what the transcript stores.

use crate::tui::chrome::glyphs;
use ravyra_infrastructure::models::ModelConfig;
use ravyra_infrastructure::session::Session;
use scoville::types::ModelInfo;
use std::time::Instant;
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
    /// A message the user typed mid-turn, reported by the worker after it has
    /// dealt with it. `woven` means the worker inserted it into the running
    /// conversation at a clean boundary, so the UI's staged copy must leave the
    /// queue instead of being sent again as a new turn. `false` means the turn
    /// ended before a boundary was reached: the copy stays queued and the normal
    /// flush delivers it, so nothing the user typed is ever lost.
    Interjection { content: String, woven: bool },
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
    /// A durable store changed on disk: `remember` stored a fact, or `journal`
    /// appended an entry.
    ///
    /// A signal rather than a payload — it carries no counts, because the UI
    /// recomputes them with `recall::read`. Sending numbers from the worker
    /// would mean two places decide what a "fact" is, and the panel could then
    /// disagree with the prompt it claims to describe. The worker announces the
    /// write it just made; the UI goes and looks.
    RecallChanged,
    /// Active model configuration changed; the bool is the freshly resolved
    /// image-support flag (probe-aware, resolved worker-side).
    ModelChanged(ModelConfig, bool, usize),
    /// The local endpoint's model catalog, fetched on `/models`.
    ///
    /// A dedicated event rather than a transcript note: the list is the picker's
    /// input, and a wrapped column of ids is exactly the kind of thing nobody
    /// can copy out of a transcript by hand. Typed `ModelInfo`s ride along so
    /// the picker can show each model's published limits next to its id.
    ModelList(Vec<ModelInfo>),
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

/// One entry of the append-only transcript.
pub enum TranscriptItem {
    User(String),
    /// A force-loaded skill (`/skill:<name>`): the transcript shows a compact
    /// card — headline plus the first few markdown lines — while the model
    /// still receives the full instructions. `expanded` is Ctrl+O state.
    Skill {
        name: String,
        instructions: String,
        expanded: bool,
    },
    Assistant {
        content: String,
        cancelled: bool,
        /// Whether this message's thinking box is expanded (Ctrl+O).
        thinking_open: bool,
    },
    Tool(ToolCard),
    Error(String),
    /// A harness-level notice printed in the error colour — e.g. the red
    /// "session stopped" line Esc puts on the chat.
    System(String),
    Note(String),
    /// A block of markdown run through the transcript renderer — the `/help`
    /// page. Kept apart from `Note` on purpose: notes are one-line harness
    /// chatter ("copied", "switching model to …"), and sending every one of
    /// those through the parser would restyle the whole transcript to serve a
    /// single page.
    Markdown(String),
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
    /// Inline image for image-attaching tools (view_image, draw view).
    /// Boxed: the PNG payload is heavy and most cards carry no image.
    pub image: Option<Box<ToolImage>>,
    pub expanded: bool,
    pub started: Instant,
    pub finished: Option<Instant>,
}

/// Text streamed so far this turn, with its start time.
pub(super) struct StreamingBuf {
    pub(super) text: String,
    pub(super) started: Instant,
}

/// What a key press should cause in the outer loop.
pub enum InputAction {
    None,
    Send(String),
    /// A message typed *while a turn runs*. The worker takes it on its
    /// interjection channel and weaves it in at the next clean boundary, so the
    /// user stays connected mid-task instead of waiting out the whole turn.
    /// The staged copy stays in the queue: it is the display and the fallback.
    Interject(String),
    SetModel(ModelConfig),
    /// Turn planning mode on/off in the agent worker.
    SetPlanMode(bool),
    ListModels,
    /// Probe the endpoint and the local backends (`/doctor`).
    ///
    /// Forwarded to the worker: these are network probes, and they belong on the
    /// worker task rather than on the thread that draws the interface.
    Doctor,
    /// Swap the agent worker onto a saved session for this workdir.
    RestoreSession(Session),
    /// Install, remove or toggle an MCP server on the live worker.
    Mcp(ravyra_infrastructure::mcp::McpAction),
    /// Drop the conversation: the worker rotates onto a fresh transcript.
    ///
    /// Forwarded rather than handled here, because the message list lives on the
    /// worker. Acting on the TUI alone is exactly the bug this replaces: the view
    /// emptied while the next request still carried the whole history.
    Clear,
    Cancel,
    Quit,
}

impl ToolStatus {
    /// Glyph + word: meaning is never encoded in color alone.
    pub(super) fn label(self) -> (&'static str, &'static str) {
        match self {
            ToolStatus::Queued => (glyphs::queued(), "queued"),
            ToolStatus::Running => (glyphs::running(), "running"),
            ToolStatus::Ok => (glyphs::ok(), "ok"),
            ToolStatus::Err => (glyphs::err(), "error"),
        }
    }
}
