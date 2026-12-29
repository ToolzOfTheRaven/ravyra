//! The render loop: draw on demand, drain agent events, route terminal input.
//!
//! One iteration = drain → maybe flush the queue → maybe draw → poll input.
//! The frame clock is a dirty flag, not a timer: nothing draws unless state
//! changed, except while a turn runs (spinner) or a scroll is easing.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use tokio::sync::mpsc;

use crate::agent::WorkerCommand;
use crate::tui::app::{App, InputAction};
use crate::tui::render::kitty::Graphics;
use ravyra_infrastructure::config::Config;
use ravyra_infrastructure::tools::ToolContext;

use super::POLL_INTERVAL;
use super::bridge::{self, Worker, start_turn};
use super::startup::{Runtime, boot};
use super::terminal::Screen;

/// Target frame interval: ~30 fps is plenty for streaming text. Scrolling
/// eases over a few frames, so this also caps the smooth-scroll rate.
const FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// Run the loop until the user quits or a terminal read fails.
pub async fn run(
    terminal: &mut Screen,
    config: Config,
    tools: ToolContext,
    graphics: &mut Graphics,
    mut diag_rx: mpsc::UnboundedReceiver<String>,
) -> Result<()> {
    let Runtime {
        mut worker,
        mut events,
        mut app,
        ..
    } = boot(config, tools, graphics.enabled()).await?;
    let mut dirty = true;
    let mut last_frame = Instant::now();
    let mut should_quit = false;

    while !should_quit {
        if !worker.is_dead() {
            // m2: diagnostics first, so a note raised by the code that just ran
            // appears above the events it produced rather than after them.
            if bridge::drain_diagnostics(&mut diag_rx, &mut app) {
                dirty = true;
            }
            let (applied, dead) = bridge::drain_events(&mut events, &mut app, graphics);
            worker.mark_dead(dead);
            if applied {
                dirty = true;
            }
        }

        // Deliver queued messages once the agent goes idle (§6 queue flush).
        // A dead worker never flushes: the queue stays intact for a restart.
        // A paused session (after Esc) never flushes either: it resumes with
        // the next message the user sends.
        if !worker.is_dead() && !app.is_busy() && !app.queue_is_on_hold() {
            let queued = app.take_queued();
            if !queued.is_empty() {
                for text in queued {
                    start_turn(text, &mut worker, &mut app);
                }
                dirty = true;
            }
        }

        // The branch moves outside the TUI without announcing itself: a rename in
        // another terminal, a checkout from a script, a tool call made here. The
        // throttle inside keeps this to one `git` spawn per second at most.
        if app.refresh_git_branch() {
            dirty = true;
        }

        if dirty && last_frame.elapsed() >= FRAME_INTERVAL {
            terminal.draw(|frame| app.render(frame))?;
            // Sync terminal image layers to this frame's anchors (place /
            // re-place / delete). No-op when the terminal lacks support.
            graphics.sync(app.image_anchors());
            dirty = false;
            last_frame = Instant::now();
        }

        // A scroll is still easing towards its target: keep the frame dirty so
        // the glide finishes instead of freezing one step short.
        if app.is_animating() {
            dirty = true;
        }

        // While a turn runs, redraw on the frame clock even with no agent
        // events. The status bar's spinner and elapsed timers are derived from
        // `Instant`, so a silent phase (a long tool call, a compaction
        // summarizer round-trip) would otherwise freeze the spinner and pin the
        // timer — exactly when the user needs to see that it is alive.
        if app.is_busy() {
            dirty = true;
        }

        if event::poll(POLL_INTERVAL).context("polling terminal events")? {
            match event::read() {
                Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                    should_quit = handle_key(app.handle_key(key), &mut worker, &mut app);
                    dirty = true;
                }
                Ok(Event::Paste(text)) => {
                    app.handle_paste(&text);
                    dirty = true;
                }
                Ok(Event::Mouse(mouse)) => {
                    // Shift keeps the terminal's native text selection alive
                    // (§2): such events are never consumed as clicks/wheels.
                    if !mouse.modifiers.contains(KeyModifiers::SHIFT) {
                        handle_mouse(mouse, &mut app);
                    }
                    dirty = true;
                }
                // Resize: ratatui re-reads the size on the next draw.
                Ok(Event::Resize(_, _)) => dirty = true,
                Ok(Event::FocusGained) | Ok(Event::FocusLost) => {}
                Ok(_) => {}
                Err(error) => {
                    worker.shutdown().await;
                    return Err(error).context("reading terminal events");
                }
            }
        }
    }

    worker.shutdown().await;
    Ok(())
}

/// Apply one key-derived input action. Returns whether the loop should quit.
///
/// The five near-identical `send_command` arms this replaces are now a single
/// `Forward` case; the decision of *which* command lives in [`bridge::dispatch`],
/// which is pure and exhaustively tested.
fn handle_key(action: InputAction, worker: &mut Worker, app: &mut App) -> bool {
    match bridge::dispatch(action) {
        // A typed message is a turn: the transcript must show it before the
        // worker starts streaming the reply, or the reply lands above the
        // message that caused it.
        bridge::Dispatch::Forward(WorkerCommand::Message(text)) => {
            start_turn(text, worker, app);
        }
        // Typed mid-turn: straight to the tool loop, not the command channel.
        // The staged copy stays in the queue until the worker confirms it.
        bridge::Dispatch::Interject(text) => worker.interject(text),
        bridge::Dispatch::Forward(command) => worker.command(command, app),
        bridge::Dispatch::Cancel => worker.cancel_turn(app),
        bridge::Dispatch::Quit => return true,
        bridge::Dispatch::Ignore => {}
    }
    false
}

/// Route a mouse event. Shift-modified events are filtered by the caller so the
/// terminal's native text selection stays alive.
fn handle_mouse(mouse: crossterm::event::MouseEvent, app: &mut App) {
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            app.handle_mouse_down(mouse.column, mouse.row);
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            app.handle_mouse_drag(mouse.column, mouse.row);
        }
        MouseEventKind::Up(MouseButton::Left) => {
            app.handle_mouse_up(mouse.column, mouse.row);
        }
        MouseEventKind::ScrollUp => app.handle_wheel(mouse.row, true),
        MouseEventKind::ScrollDown => app.handle_wheel(mouse.row, false),
        _ => {}
    }
}
