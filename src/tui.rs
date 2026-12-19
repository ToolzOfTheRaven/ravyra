//! Terminal lifecycle + event loop for the interactive TUI.
//!
//! Owns the alternate screen / raw mode lifecycle, mouse + bracketed-paste
//! capture, resize handling, and a dirty-flag render loop throttled to ~30 fps.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::{execute, terminal};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc::{self, error::TryRecvError};

use crate::agent::{self, WorkerCommand};
use crate::compaction;
use crate::config::Config;
use crate::llm::LlmClient;
use crate::settings::Settings;
use crate::tools::ToolContext;
use crate::ui::app::{App, InputAction, UiEvent};
use crate::ui::kitty::Graphics;
use crate::ui::persona::{self, PersonaForm, PersonaFormAction};

/// Target frame interval: ~30 fps is plenty for streaming text. Scrolling
/// eases over a few frames, so this also caps the smooth-scroll rate.
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
/// How long to wait for terminal events before re-checking dirty state.
const POLL_INTERVAL: Duration = Duration::from_millis(5);
/// Grace period for the worker to unwind after `Shutdown` + cancel before we
/// abort it. A wedged worker must never freeze the quit path — the terminal
/// gets restored one way or the other.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// Note shown when the agent worker task is gone (panic or early exit). The
/// UI must unstick from `Thinking` instead of hanging silently forever.
const WORKER_DEAD: &str = "agent worker died unexpectedly — restart pixy to continue";

/// Enter the alternate screen, run the TUI, restore the terminal.
pub async fn run_tui(config: Config, tools: ToolContext) -> Result<()> {
    install_panic_hook();
    let mut terminal = setup_terminal()?;
    let mut config = config;
    ensure_user_profile(&mut terminal, &mut config)?;
    let mut graphics = Graphics::new();
    let result = event_loop(&mut terminal, config, tools, &mut graphics).await;
    // Tear down image layers before leaving the alternate screen; a panic
    // mid-loop is covered by the panic hook's terminal restore.
    graphics.cleanup();
    restore_terminal();
    result
}

/// The concrete terminal type used by the TUI (one alias keeps signatures sane).
type Screen = ratatui::Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>;

/// First-run gate: pop the two-page persona form whenever the user name
/// or Pixy's own persona profile is missing, persist the completed profile
/// to `settings.yaml`, and adopt it into the config. Skipping (Esc) leaves
/// settings untouched, so the form reappears next start.
fn ensure_user_profile(terminal: &mut Screen, config: &mut Config) -> Result<()> {
    let stored = Settings::load(&config.home).context("loading user settings")?;
    config.settings = stored.clone();
    if stored.user_name.is_some() && stored.pixy_setup_done {
        return Ok(());
    }
    let mut form = PersonaForm::new(&stored);
    loop {
        terminal
            .draw(|frame| persona::draw(frame, frame.area(), &form))
            .context("drawing the persona form")?;
        if !event::poll(POLL_INTERVAL).context("polling terminal events")? {
            continue;
        }
        let Event::Key(key) = event::read().context("reading terminal events")? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match form.handle_key(key.code) {
            PersonaFormAction::Continue => {}
            PersonaFormAction::Skipped => return Ok(()),
            PersonaFormAction::Submitted(settings) => {
                settings
                    .save(&config.home)
                    .context("saving user settings")?;
                config.settings = *settings;
                return Ok(());
            }
        }
    }
}

/// Alternate screen + raw mode + mouse capture (SGR 1006 via crossterm)
/// + bracketed paste, in that order.
fn setup_terminal() -> Result<Terminal<CrosstermBackend<std::io::Stdout>>> {
    let mut stdout = std::io::stdout();
    execute!(
        stdout,
        terminal::EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )
    .context("entering alternate screen and enabling mouse/paste capture")?;
    terminal::enable_raw_mode().context("enabling raw mode")?;
    let mut terminal =
        Terminal::new(CrosstermBackend::new(stdout)).context("creating terminal backend")?;
    terminal.clear().context("clearing screen")?;
    Ok(terminal)
}

/// Leave the alternate screen and drop raw mode + capture. Never panics.
fn restore_terminal() {
    let _ = execute!(
        std::io::stdout(),
        terminal::LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = terminal::disable_raw_mode();
}

/// Restore the terminal even if the app panics, then report the panic.
fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));
}

/// Main loop: draw on demand (dirty flag, ~30 fps), drain agent events,
/// handle keyboard / paste / resize events.
async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    config: Config,
    mut tools: ToolContext,
    graphics: &mut Graphics,
) -> Result<()> {
    let client = LlmClient::new(config.clone());

    // Ask the server for its real context window, then resolve the effective
    // window once (env override → server → fallback) and share it between
    // the agent worker and the UI usage bar.
    let server_context = client.fetch_context_window().await;
    let context_window = compaction::resolve_context_window(server_context);

    // Resolve image/vision capability through the single rule in models.rs:
    // explicit On/Off wins without a probe; Auto probes /models once and the
    // result is stored so a later model switch can invalidate it.
    //
    // This MUST complete before the session is seeded AND before the worker
    // takes the ToolContext: the system message carries the tool schemas and
    // `view_image` is only advertised when the model is image-capable, and
    // `ToolContext` owns its own Config clone (dispatch checks image_support
    // on it). Seeding first — or leaving the context on its stale clone —
    // keeps the whole TUI run vision-blind no matter what the probe says.
    let mut config = config;
    let vision_probe = if matches!(config.vision, crate::models::VisionMode::Auto) {
        client.fetch_model_supports_images().await
    } else {
        None
    };
    crate::models::warn_if_vision_unknown(config.vision, vision_probe);
    config.vision_probe = vision_probe;
    config.model_supports_images =
        crate::models::resolve_image_support(config.vision, vision_probe);
    tools.config.vision_probe = vision_probe;
    tools.config.model_supports_images = config.model_supports_images;

    let session = agent::init_session(&config)?;

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    // The TUI owns the cancel flag so quit can interrupt a stuck stream from
    // outside (the `chat_stream` cancel watcher wakes on it) before the
    // bounded join below.
    let cancel = Arc::new(AtomicBool::new(false));
    let worker = tokio::spawn(agent::worker(
        client,
        tools,
        session,
        context_window,
        cmd_rx,
        ev_tx,
        cancel.clone(),
    ));

    let mut worker_dead = false;
    let mut app = App::new_with_vision(
        config.model.clone(),
        config.base_url.clone(),
        config.thinking,
        config.vision,
        config.workdir.clone(),
        config.home.clone(),
        server_context,
        config.model_supports_images,
    );
    app.set_inline_images(graphics.enabled());
    let mut dirty = true;
    let mut last_frame = Instant::now();
    let mut should_quit = false;

    while !should_quit {
        if !worker_dead {
            let (applied, dead) = drain_events(&mut ev_rx, &mut app, graphics);
            worker_dead = dead;
            if applied {
                dirty = true;
            }
        }

        // Deliver queued messages once the agent goes idle (§6 queue flush).
        // A dead worker never flushes: the queue stays intact for a restart.
        // A paused session (after Esc) never flushes either: it resumes with
        // the next message the user sends.
        if !worker_dead && !app.is_busy() && !app.queue_is_on_hold() {
            let queued = app.take_queued();
            if !queued.is_empty() {
                for text in queued {
                    app.push_user(&text);
                    app.begin_turn();
                    send_command(
                        &cmd_tx,
                        WorkerCommand::Message(text),
                        &mut app,
                        &mut worker_dead,
                    );
                }
                dirty = true;
            }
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
                    match app.handle_key(key) {
                        InputAction::Send(text) => {
                            app.push_user(&text);
                            app.begin_turn();
                            send_command(
                                &cmd_tx,
                                WorkerCommand::Message(text),
                                &mut app,
                                &mut worker_dead,
                            );
                        }
                        InputAction::SetModel(cfg) => {
                            send_command(
                                &cmd_tx,
                                WorkerCommand::SetModel(cfg),
                                &mut app,
                                &mut worker_dead,
                            );
                        }
                        InputAction::SetPlanMode(enabled) => {
                            send_command(
                                &cmd_tx,
                                WorkerCommand::SetPlanMode(enabled),
                                &mut app,
                                &mut worker_dead,
                            );
                        }
                        InputAction::ListModels => {
                            send_command(
                                &cmd_tx,
                                WorkerCommand::ListModels,
                                &mut app,
                                &mut worker_dead,
                            );
                        }
                        InputAction::RestoreSession(session) => {
                            send_command(
                                &cmd_tx,
                                WorkerCommand::RestoreSession(session),
                                &mut app,
                                &mut worker_dead,
                            );
                        }
                        InputAction::Cancel => {
                            send_command(
                                &cmd_tx,
                                WorkerCommand::Cancel,
                                &mut app,
                                &mut worker_dead,
                            );
                        }
                        InputAction::Quit => should_quit = true,
                        InputAction::None => {}
                    }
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
                    dirty = true;
                }
                // Resize: ratatui re-reads the size on the next draw.
                Ok(Event::Resize(_, _)) => dirty = true,
                Ok(Event::FocusGained) | Ok(Event::FocusLost) => {}
                Ok(_) => {}
                Err(error) => {
                    shutdown_worker(&cancel, &cmd_tx, worker).await;
                    return Err(error).context("reading terminal events");
                }
            }
        }
    }

    shutdown_worker(&cancel, &cmd_tx, worker).await;
    Ok(())
}

/// Ask the worker to stop, then join it with a bounded grace period.
///
/// The cancel flag is set first so an in-flight stream breaks out immediately
/// (the `chat_stream` cancel watcher wakes on it); the timeout + abort is the
/// backstop for anything that ignores cancel (a long tool call, a blocked
/// filesystem op). Without this bound, a wedged worker freezes the quit path
/// and `restore_terminal()` never runs.
async fn shutdown_worker(
    cancel: &AtomicBool,
    cmd_tx: &mpsc::UnboundedSender<WorkerCommand>,
    mut worker: tokio::task::JoinHandle<()>,
) {
    cancel.store(true, Ordering::Relaxed);
    let _ = cmd_tx.send(WorkerCommand::Shutdown);
    if tokio::time::timeout(SHUTDOWN_GRACE, &mut worker)
        .await
        .is_err()
    {
        worker.abort();
        let _ = worker.await; // reap the aborted task
    }
}

/// Forward every pending agent event into the app state, caching image
/// payloads for the graphics layer on the way through.
///
/// Returns `(applied, worker_dead)`: `applied` means at least one event
/// changed state (frame becomes dirty); `worker_dead` means the event channel
/// was dropped with no live sender — the worker task is gone, the app gets an
/// error note so it can never strand in `Thinking` forever.
fn drain_events(
    rx: &mut mpsc::UnboundedReceiver<UiEvent>,
    app: &mut App,
    graphics: &mut Graphics,
) -> (bool, bool) {
    let mut applied = false;
    let mut dead = false;
    loop {
        match rx.try_recv() {
            Ok(event) => {
                if let UiEvent::ToolOutput {
                    id,
                    image: Some(image),
                    ..
                } = &event
                {
                    graphics.register(*id, image.png.clone());
                }
                app.apply_event(event);
                applied = true;
            }
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                dead = true;
                break;
            }
        }
    }
    if dead {
        app.apply_event(UiEvent::Error(WORKER_DEAD.to_string()));
        applied = true;
    }
    (applied, dead)
}

/// Send a command to the worker. A dead channel means the worker task is
/// gone: instead of swallowing the `SendError` (which would strand the UI in
/// `Thinking`), flag the worker dead and surface a visible error note.
fn send_command(
    cmd_tx: &mpsc::UnboundedSender<WorkerCommand>,
    command: WorkerCommand,
    app: &mut App,
    worker_dead: &mut bool,
) {
    if cmd_tx.send(command).is_ok() {
        return;
    }
    *worker_dead = true;
    app.apply_event(UiEvent::Error(WORKER_DEAD.to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Minimal app for event-plumbing tests: no server, no transcript.
    fn test_app() -> App {
        App::new_with_vision(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            crate::models::VisionMode::Off,
            PathBuf::from("."),
            PathBuf::from("."),
            None,
            false,
        )
    }

    #[test]
    fn drain_events_noop_when_empty() {
        let (_tx, mut rx) = mpsc::unbounded_channel();
        let mut app = test_app();
        let mut graphics = Graphics::new();
        assert_eq!(
            drain_events(&mut rx, &mut app, &mut graphics),
            (false, false)
        );
    }

    #[test]
    fn drain_events_unsticks_app_when_worker_dies() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = test_app();
        let mut graphics = Graphics::new();
        app.begin_turn();
        assert!(app.is_busy(), "begin_turn must put the app in a busy state");
        drop(tx); // the worker task is gone
        let (applied, dead) = drain_events(&mut rx, &mut app, &mut graphics);
        assert!(applied && dead, "death must surface as applied + dead");
        assert!(
            !app.is_busy(),
            "the error note must unstick the app from Thinking"
        );
    }

    #[test]
    fn send_command_flags_worker_when_channel_is_dead() {
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        let mut app = test_app();
        let mut dead = false;
        send_command(&tx, WorkerCommand::Cancel, &mut app, &mut dead);
        assert!(dead, "a failed send must flag the worker dead");
        assert!(!app.is_busy(), "the error note unsticks the app");
    }

    #[test]
    fn send_command_succeeds_while_worker_alive() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut app = test_app();
        let mut dead = false;
        send_command(&tx, WorkerCommand::Cancel, &mut app, &mut dead);
        assert!(!dead);
        drop(rx);
    }
}
