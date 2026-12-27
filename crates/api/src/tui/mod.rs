//! Terminal lifecycle + event loop for the interactive TUI.
//!
//! Owns the alternate screen / raw mode lifecycle, mouse + bracketed-paste
//! capture, resize handling, and a dirty-flag render loop throttled to ~30 fps.
//!
//! The module is split by job, not by line count:
//!
//! - [`terminal`]   alternate screen, raw mode, capture, panic hook
//! - [`onboarding`] first-run persona gate
//! - [`startup`]    server probes, session seeding, worker spawn
//! - [`bridge`]     worker commands, event/diagnostic drains, turn bookkeeping
//! - [`event_loop`] the render loop itself

pub mod app;
pub mod chrome;
pub mod dialogs;
pub mod render;

mod bridge;
mod event_loop;
mod onboarding;
mod startup;
mod terminal;

use std::time::Duration;

use anyhow::Result;
use tokio::sync::mpsc;

use crate::tui::render::kitty::Graphics;
use ravyra_infrastructure::config::Config;
use ravyra_infrastructure::notify;
use ravyra_infrastructure::tools::ToolContext;

/// How long to wait for terminal events before re-checking state. Shared by the
/// render loop and the first-run gate: both are event-driven polls on the same
/// clock, and a differing value would only make one of them jitter.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Enter the alternate screen, run the TUI, restore the terminal.
pub async fn run_tui(config: Config, tools: ToolContext) -> Result<()> {
    terminal::install_panic_hook();
    let mut terminal = terminal::setup()?;
    let mut config = config;
    onboarding::ensure_user_profile(&mut terminal, &mut config)?;
    let mut graphics = Graphics::new();
    // m2: the diagnostic channel is built here rather than inside the loop,
    // because the startup probes already need somewhere to put a note.
    // `warn_if_vision_unknown` and the internet-offline message both fire
    // before the worker exists, and both used to write straight to stderr —
    // into the alternate screen, mid-frame.
    let (diag_tx, diag_rx) = mpsc::unbounded_channel();
    notify::set_sink(Some(diag_tx));
    let result = event_loop::run(&mut terminal, config, tools, &mut graphics, diag_rx).await;
    // Tear down image layers before leaving the alternate screen; a panic
    // mid-loop is covered by the panic hook's terminal restore.
    graphics.cleanup();
    terminal::restore();
    // m2: the screen belongs to the shell again, so diagnostics go back to
    // stderr. Left registered, a late worker note would be sent into a channel
    // nobody reads and vanish.
    notify::clear_sink();
    result
}
