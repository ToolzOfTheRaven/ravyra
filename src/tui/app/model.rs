//! The wire types: what the worker sends, what the transcript stores.

use crate::models::ModelConfig;
use crate::session::Session;
use crate::tui::chrome::glyphs;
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
    /// Per-token cost state after a model call. The worker prices every call
    /// through scoville's catalog (`estimate_cost`); the UI cannot derive any
    /// of this itself, because pricing never streams through the transcript.
    /// `last_turn_usd` is the most recent call's cost, `None` when that call
    /// went unpriced; the counts say how many calls are missing from the
    /// session total.
    CostUpdate {
        session_usd: f64,
        last_turn_usd: Option<f64>,
        priced_calls: usize,
        unpriced_calls: usize,
    },
    /// Active model configuration changed; the bool is the freshly resolved
    /// image-support flag (probe-aware, resolved worker-side).
    ModelChanged(ModelConfig, bool, usize),
    /// A device-code sign-in is waiting on the user: open the URL and type the
    /// code. Raised instead of a plain note because the code is the one thing in
    /// a login flow a human must transcribe by hand, and a wrapped transcript
    /// line is exactly where it gets mangled.
    DeviceCode {
        message: String,
        verification_url: String,
        user_code: Option<String>,
    },
    /// The active provider's model catalog, fetched on `/models`.
    ///
    /// A dedicated event rather than a transcript note: the list is the picker's
    /// input, and a wrapped column of ids is exactly the kind of thing nobody
    /// can copy out of a transcript by hand.
    ModelList(Vec<String>),
    /// A note to show in the transcript.
    Note(String),
    /// An error occurred.
    Error(String),
}

/// Per-token cost state reported by the worker's session ledger. The worker
/// prices every call through scoville's catalog; the UI only stores and draws
/// what arrives here, because pricing never streams through the transcript.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CostSnapshot {
    /// Total USD over every priced call this session.
    pub session_usd: f64,
    /// USD cost of the most recent call; `None` when that call went unpriced
    /// or no call has happened yet.
    pub last_turn_usd: Option<f64>,
    /// Calls that produced a number.
    pub priced_calls: usize,
    /// Calls the catalog could not price — missing from `session_usd`.
    pub unpriced_calls: usize,
}

impl CostSnapshot {
    /// Pre-formatted value for the sidebar's `cost:` line, or `None` when the
    /// ledger has nothing honest to show: no calls yet at all. An unpriced-only
    /// ledger reports its count instead of a number — a `$0.000000` there would
    /// read as "free", which the catalog never claimed.
    pub fn cost_text(&self) -> Option<String> {
        if self.priced_calls == 0 {
            return match self.unpriced_calls {
                0 => None,
                n => Some(format!("unpriced ({n} calls)")),
            };
        }
        let mut text = format!("${:.6}", self.session_usd);
        if let Some(last) = self.last_turn_usd {
            text.push_str(&format!(" · ${:.6} last", last));
        }
        if self.unpriced_calls > 0 {
            text.push_str(&format!(" · {} unpriced", self.unpriced_calls));
        }
        Some(text)
    }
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
    /// Report the active provider's authentication state (`/auth`).
    AuthStatus,
    /// Run a provider's login flow (`/login [provider]`).
    ///
    /// Forwarded to the worker because the flow blocks on a vendor CLI and a
    /// credential poll; the TUI thread must stay responsive while it runs.
    ///
    /// `Some(name)` names the provider to sign in to, so the worker switches to
    /// it before authenticating: `/login anthropic` is one command instead of a
    /// trip through the model dialog. `None` means "the provider already
    /// configured", which keeps the bare `/login` behaving as before.
    Login(Option<String>),
    /// Clear the active provider's credentials (`/logout`).
    Logout,
    /// Probe the endpoint, the local backends and the vendor CLI (`/doctor`).
    ///
    /// Forwarded to the worker: these are network probes, and they belong on the
    /// worker task rather than on the thread that draws the interface.
    Doctor,
    /// Swap the agent worker onto a saved session for this workdir.
    RestoreSession(Session),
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

#[cfg(test)]
mod tests {
    use super::CostSnapshot;

    /// A fresh session has spent nothing and made no calls: the panel must
    /// stay silent rather than print `$0.000000`, which reads as "free" —
    /// the one measurement the catalog never claimed.
    #[test]
    fn zero_ledger_has_nothing_to_say() {
        let cost = CostSnapshot::default();
        assert_eq!(
            cost.cost_text(),
            None,
            "a fresh session must not show a cost line"
        );
    }

    #[test]
    fn unpriced_only_reports_the_count_not_a_fake_zero() {
        let cost = CostSnapshot {
            unpriced_calls: 2,
            ..CostSnapshot::default()
        };
        assert_eq!(cost.cost_text().as_deref(), Some("unpriced (2 calls)"));
    }

    #[test]
    fn priced_session_shows_total_and_last_turn() {
        let cost = CostSnapshot {
            session_usd: 0.0421,
            last_turn_usd: Some(0.001234),
            priced_calls: 3,
            unpriced_calls: 0,
        };
        assert_eq!(
            cost.cost_text().as_deref(),
            Some("$0.042100 · $0.001234 last")
        );
    }

    /// The session total never hides the calls it could not price: the count
    /// rides along so "$0.50" is never mistaken for the whole bill.
    #[test]
    fn unpriced_calls_are_named_beside_the_total() {
        let cost = CostSnapshot {
            session_usd: 0.5,
            last_turn_usd: None,
            priced_calls: 1,
            unpriced_calls: 4,
        };
        assert_eq!(cost.cost_text().as_deref(), Some("$0.500000 · 4 unpriced"));
    }
}
