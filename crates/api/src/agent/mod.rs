//! The agent loop: prompt -> model -> tool calls -> results -> repeat.
//!
//! The interactive TUI drives the worker through `WorkerCommand`s; all
//! progress is streamed back as `UiEvent`s. `Cancel` interrupts mid-turn.
//!
//! This module is split by responsibility rather than by size:
//!
//! * [`one_shot`] — buffered single-message conversation
//! * [`prompt`]  — system message assembly (identity, memory, journal, vision)
//! * [`worker`]  — the interactive worker and its state
//! * [`turn`]    — one turn: streaming, tool dispatch, compaction
//! * [`loop_guard`] — no-progress repetition detection
//! * [`diff`]    — old/new edit previews for the TUI
//! * [`attach`]  — `@path` parsing and image attachment resolution
//! * [`doctor`]  — one report over endpoint and local backends (/doctor)
//! * [`vision`]  — image payloads, MIME sniffing, multimodal messages
//! * [`summarize`] — short human-readable tool result descriptions

pub(crate) mod attach;
pub(crate) mod diff;
pub(crate) mod doctor;
pub(crate) mod loop_guard;
pub(crate) mod one_shot;
pub(crate) mod prompt;
pub(crate) mod summarize;

#[cfg(test)]
pub(crate) mod testutil;
pub(crate) mod turn;
pub(crate) mod vision;
pub(crate) mod worker;

use anyhow::Result;

use ravyra_infrastructure::config::Config;
use ravyra_infrastructure::models::ModelConfig;
use ravyra_infrastructure::session::Session;
use ravyra_infrastructure::tools;

pub use prompt::init_session;
pub use worker::{WorkerPorts, worker};

/// Commands the TUI sends to the background agent worker.
pub enum WorkerCommand {
    /// Start a user turn. The TUI queues messages that arrive while a turn
    /// runs and flushes them once the worker goes idle; queued messages
    /// survive turn errors because the UI state machine owns the queue.
    Message(String),
    /// Apply and persist a new local model configuration.
    ///
    /// A message typed *mid-turn* is deliberately not a variant here: this
    /// channel is drained only by the outer command loop, which is asleep for
    /// the entire turn. That is the deafness — so interjections travel on their
    /// own channel ([`WorkerPorts::interject`]) and are polled at clean
    /// boundaries inside the tool loop instead.
    SetModel(ModelConfig),
    /// Turn planning mode on or off for this worker lifetime.
    SetPlanMode(bool),
    /// Replace the live session with a saved transcript for this workdir.
    RestoreSession(Session),
    /// Fetch available models from the configured local inference server.
    ListModels,
    /// Report whether the configured endpoint and the well-known local
    /// backends are actually reachable.
    ///
    /// The two fail independently and a failed turn names only one of them, so
    /// this probes both together instead of leaving one to be guessed at.
    Doctor,
    /// Install, remove or toggle an MCP server (`/mcp`).
    Mcp(ravyra_infrastructure::mcp::McpAction),
    /// Drop the conversation and start the context over (`/clear`).
    ///
    /// The worker rotates onto a fresh transcript seeded with the system prompt
    /// only, so the next request carries nothing the user did not say again. The
    /// transcript being left behind stays on disk and restorable from
    /// `/sessions` — clearing context is not deleting history.
    Clear,
    /// Interrupt the running turn; partial output is kept.
    Cancel,
    /// Stop the worker and exit.
    Shutdown,
}

/// Run one conversation: single message (one-shot) or interactive TUI.
///
/// Startup establishes the shared Tor client, but never at the cost of the
/// whole harness: `--no-internet` skips it, no reachability means Offline
/// Mode, and a Tor bootstrap failure also degrades to Offline Mode. Only the
/// `internet` tool is unavailable in those cases — file editing and local-model
/// chat keep working.
pub async fn run(mut config: Config) -> Result<()> {
    // Skills are discovered once per run, like the MCP load below: warnings
    // are noted and a broken skills folder degrades to an empty catalog,
    // never a failed launch.
    config.skills = ravyra_infrastructure::skills::discover(&config.home);
    for warning in &config.skills.warnings {
        ravyra_infrastructure::notify::note(warning.clone());
    }
    let mut ctx = tools::ToolContext::new(config.clone());
    // MCP servers start in parallel with the rest of startup; a malformed
    // config or a broken server degrades to a note, never a failed launch.
    match ravyra_infrastructure::mcp::McpConfig::load(&config.home) {
        Ok(mcp_config) => {
            let manager = ravyra_infrastructure::mcp::McpManager::start_all(mcp_config).await;
            for warning in manager.warnings() {
                ravyra_infrastructure::notify::note(warning.clone());
            }
            ctx.mcp = manager;
        }
        Err(error) => {
            ravyra_infrastructure::notify::note(format!("could not load MCP config: {error}"))
        }
    }
    match config.initial_message.clone() {
        Some(message) => one_shot::run(config, ctx, message).await,
        None => crate::tui::run_tui(config, ctx).await,
    }
}
