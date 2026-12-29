//! The application root: the state the whole TUI reads, plus the module tree
//! that owns every behaviour.
//!
//! `App` lives here rather than in a child module on purpose: Rust privacy is
//! module-scoped, and a child module is a descendant of its parent, so every
//! module below can reach `App`'s fields directly. Splitting the behaviour out
//! costs nothing in encapsulation — and no getter spam.
//!
//! One file per responsibility:
//!
//! - [`cards`] collapsible tool-call cards
//! - [`clipboard`] system clipboard: path detection and the tool fallback chain
//! - [`commands`] local `/commands` that never reach the model
//! - [`editing`] the input line: cursor, word motion, history
//! - [`events`] folding worker events into transcript state
//! - [`git`] working-directory branch detection
//! - [`images`] kitty graphics anchors for visible images
//! - [`input`] key routing: one press in, one `InputAction` out
//! - [`layout`] pane geometry and gutters
//! - [`model`] wire types: worker events, transcript entries, tool cards
//! - [`mouse`] drag-select, click routing, wheel
//! - [`overlay`] modal dialogs and the diff preview
//! - [`palette`] slash-command palette and `@path` completion
//! - [`recall`] journal and memory sizes for the side panel
//! - [`render`] frame composition
//! - [`scroll`] easing, paging, auto-follow
//! - [`selection`] wrapping, row mapping, highlight styling
//! - [`sessions`] restoring a saved session
//! - [`status`] status bar, spinner, context meter
//! - [`text`] small text helpers shared across the view
//! - [`throughput`] live generation rate, in tokens per second
//! - [`transcript`] building the chat lines the viewport scrolls
//! - [`turn`] turn lifecycle, queueing, pause-after-cancel
//!
//! [`testkit`] holds the builders the view tests share.

pub mod cards;
pub mod clipboard;
pub mod commands;
pub mod editing;
pub mod events;
pub mod git;
pub mod images;
pub mod input;
pub mod layout;
pub mod model;
pub mod mouse;
pub mod overlay;
pub mod palette;
pub mod recall;
pub mod render;
pub mod scroll;
pub mod selection;
pub mod sessions;
pub mod state;
pub mod status;
pub mod text;
pub mod throughput;
pub mod transcript;
pub mod turn;

#[cfg(test)]
pub mod testkit;

use std::path::PathBuf;
use std::time::Instant;

use ratatui::layout::Rect;

use crate::tui::chrome::theme;
use crate::tui::dialogs::{preview, settings};
use crate::tui::render::kitty;
use model::StreamingBuf;
pub use model::{AgentState, InputAction, ToolDiff, ToolImage, TranscriptItem, UiEvent};
use ravyra_infrastructure::models::ModelConfig;
use recall::RecallCounts;
use selection::{PendingDrag, PendingScrollbarDrag, TextSelection};
use throughput::Throughput;

pub struct App {
    pub model: String,
    pub base_url: Option<String>,
    pub thinking: Option<String>,
    /// The model configuration the worker last confirmed.
    ///
    /// `/model` starts from this rather than rebuilding one out of the display
    /// fields above: a config reconstructed from `model`/`base_url` alone would
    /// drop the API key and the thinking/vision settings the endpoint needs.
    /// Kept in step by `UiEvent::ModelChanged`, which carries the whole thing.
    model_config: ModelConfig,
    /// Ravyra home dir (`~/.ravyra`), where settings.yaml + models.yaml live.
    home: PathBuf,
    /// Name the user goes by, from `persona.yaml`. Labels the user's messages
    /// and the input prompt, so the transcript reads as a conversation with a
    /// person rather than an anonymous `[USER]` slot.
    user_name: String,
    /// Interactive /model or /themes dialog, when one is open.
    dialog: Option<settings::SettingsDialog>,
    /// Full write/edit preview overlay (Ctrl+D), when one is open.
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
    /// Dynamic palette rows: one `("/skill:<name>", description)` per installed
    /// skill, rebuilt while the palette is open and after `/skills`, so a
    /// mid-session addition appears without a restart (§7).
    skill_commands: Vec<(String, String)>,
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
    /// Cumulative token estimate for the whole session (context meter).
    ///
    /// Worker-authoritative: only `UiEvent::ContextUsage` writes it, because
    /// the system prompt, tool schemas and tool results never stream through
    /// here as deltas. See `stream_weighted` for what moves during a reply.
    session_tokens: usize,
    /// Raw character weight of the reply being streamed, in thousandths of a
    /// token, added on top of `session_tokens` for display only.
    ///
    /// The worker measures the context *before* it asks, and Strata reports
    /// `usage` in the final chunk of the stream — so without this the meter sat
    /// frozen at the pre-request count for the whole generation while the real
    /// window climbed underneath it.
    ///
    /// Kept un-rounded like `Throughput::weighted` on purpose: costing a stream
    /// one delta at a time and rounding each up would inflate a fragmented reply
    /// by hundreds of phantom tokens. Truncation happens once, at display.
    ///
    /// A display overlay, never folded into `session_tokens`, which must stay a
    /// pure measurement (see the guard in events.rs). Cleared whenever the
    /// worker reports an authoritative count, so the two cannot compound.
    stream_weighted: u64,
    /// Working directory shown in the status bar.
    workdir: PathBuf,
    /// Git branch of the workdir, re-read on a throttle.
    ///
    /// Not a turn-start-only value: the branch moves outside the TUI — a rename
    /// in another terminal, a checkout from a script, a tool call made here — and
    /// none of those announce themselves. `git::refresh_git_branch` owns the
    /// cadence, so the bar cannot freeze on a branch that no longer exists.
    git_branch: Option<String>,
    /// When `git_branch` was last read, for the refresh throttle.
    git_branch_checked: Instant,
    /// Journal and memory sizes for the side panel's Recall section.
    ///
    /// Cached and refreshed at turn start, not read per frame: the panel redraws
    /// at ~30 fps while these are two files on disk, and nothing changes them
    /// between turns anyway. A stale count by one turn is the honest trade for
    /// not parsing the journal sixty times a second.
    recall: RecallCounts,
    /// Model context window in tokens: RAVYRA_CONTEXT_WINDOW override, else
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
    /// Left-button press on the conversation scrollbar's track or thumb.
    pending_scrollbar_drag: Option<PendingScrollbarDrag>,
    /// True while a compaction pass is running. Orthogonal to `state`: the
    /// turn is busy either way, but the status bar must distinguish a
    /// summarizer call from a model stream.
    compacting: bool,
    /// When the running compaction started, for its elapsed timer.
    compaction_started: Option<Instant>,
    /// Generation speed of the reply being streamed, for the side panel. Reset
    /// on every turn, observed on every delta.
    throughput: Throughput,
    /// Vision mode (auto/on/off) for the active model.
    vision: ravyra_infrastructure::models::VisionMode,
    /// Whether the active model is known to accept image inputs.
    model_supports_images: bool,
    /// Whether inline image layers are enabled (terminal capability, set by
    /// the TUI at startup). Off renders a text placeholder line only.
    inline_images: bool,
    /// Terminal-absolute anchors for the last frame's visible image blocks;
    /// the event loop syncs kitty layers from this after each draw.
    image_anchors: Vec<kitty::ImageAnchor>,
    /// App-born instant used to phase the status-bar spinner.
    born: Instant,
}
