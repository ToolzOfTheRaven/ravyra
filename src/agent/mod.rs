//! The agent loop: prompt -> model -> tool calls -> results -> repeat.
//!
//! The interactive TUI drives the worker through `WorkerCommand`s; all
//! progress is streamed back as `UiEvent`s. `Cancel` interrupts mid-turn.
//!
//! This module is split by responsibility rather than by size:
//!
//! * [`internet`] — Tor bootstrap and the offline-mode decision
//! * [`one_shot`] — buffered single-message conversation
//! * [`prompt`]  — system message assembly (identity, memory, journal, vision)
//! * [`worker`]  — the interactive worker and its state
//! * [`turn`]    — one turn: streaming, tool dispatch, compaction
//! * [`loop_guard`] — no-progress repetition detection
//! * [`diff`]    — old/new edit previews for the TUI
//! * [`attach`]  — `@path` parsing and image attachment resolution
//! * [`auth`]    — credential status and login-flow reporting (/auth, /login, /logout)
//! * [`doctor`]  — one report over endpoint, local backends and vendor CLI (/doctor)
//! * [`vision`]  — image payloads, MIME sniffing, multimodal messages
//! * [`summarize`] — short human-readable tool result descriptions

pub(crate) mod attach;
pub(crate) mod auth;
pub(crate) mod diff;
pub(crate) mod doctor;
pub(crate) mod internet;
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

use crate::config::Config;
use crate::models::ModelConfig;
use crate::session::Session;
use crate::tools;

pub use prompt::init_session;
pub use worker::{worker, WorkerPorts};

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
    /// Report the active provider's authentication state.
    ///
    /// Cheap and non-blocking: scoville reads the vendor's own credential
    /// sources and reports expiry itself.
    AuthStatus,
    /// Run a provider's login flow.
    ///
    /// This one *blocks* — scoville spawns the vendor CLI and polls its
    /// credential store until the flow completes or the deadline passes. It is
    /// raced against the cancel flag on the worker side, so Esc abandons it.
    ///
    /// `Some(name)` switches to that provider first, so `/login anthropic` is a
    /// single command rather than a model-dialog detour. `None` keeps the
    /// configured provider.
    Login(Option<String>),
    /// Clear the active provider's local credentials.
    Logout,
    /// Report whether the configured endpoint, the well-known local backends and
    /// the vendor CLI are actually reachable.
    ///
    /// The three fail independently and a failed turn names only one of them, so
    /// this probes all three together instead of leaving the other two to be
    /// guessed at.
    Doctor,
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
pub async fn run(config: Config) -> Result<()> {
    let mut ctx = tools::ToolContext::new(config.clone());
    internet::setup_internet(&config, &mut ctx).await;
    match config.initial_message.clone() {
        Some(message) => one_shot::run(config, ctx, message).await,
        None => crate::tui::run_tui(config, ctx).await,
    }
}
