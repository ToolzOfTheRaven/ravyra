//! Terminal lifecycle + event loop for the interactive TUI.
//!
//! Owns the alternate screen / raw mode lifecycle, mouse + bracketed-paste
//! capture, resize handling, and a dirty-flag render loop throttled to ~30 fps.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::{execute, terminal};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc;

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
    let worker = tokio::spawn(agent::worker(
        client,
        tools,
        session,
        context_window,
        cmd_rx,
        ev_tx,
    ));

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
        if drain_events(&mut ev_rx, &mut app, graphics) {
            dirty = true;
        }

        // Deliver queued messages once the agent goes idle (§6 queue flush).
        if !app.is_busy() {
            let queued = app.take_queued();
            if !queued.is_empty() {
                for text in queued {
                    app.push_user(&text);
                    app.begin_turn();
                    let _ = cmd_tx.send(WorkerCommand::Message(text));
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

        if event::poll(POLL_INTERVAL).context("polling terminal events")? {
            match event::read() {
                Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                    match app.handle_key(key) {
                        InputAction::Send(text) => {
                            app.push_user(&text);
                            app.begin_turn();
                            let _ = cmd_tx.send(WorkerCommand::Message(text));
                        }
                        InputAction::SetModel(cfg) => {
                            let _ = cmd_tx.send(WorkerCommand::SetModel(cfg));
                        }
                        InputAction::SetPlanMode(enabled) => {
                            let _ = cmd_tx.send(WorkerCommand::SetPlanMode(enabled));
                        }
                        InputAction::ListModels => {
                            let _ = cmd_tx.send(WorkerCommand::ListModels);
                        }
                        InputAction::RestoreSession(session) => {
                            let _ = cmd_tx.send(WorkerCommand::RestoreSession(session));
                        }
                        InputAction::Cancel => {
                            let _ = cmd_tx.send(WorkerCommand::Cancel);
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
                    let _ = cmd_tx.send(WorkerCommand::Shutdown);
                    let _ = worker.await;
                    return Err(error).context("reading terminal events");
                }
            }
        }
    }

    let _ = cmd_tx.send(WorkerCommand::Shutdown);
    let _ = worker.await;
    Ok(())
}

/// Forward every pending agent event into the app state, caching image
/// payloads for the graphics layer on the way through.
/// Returns true if at least one event was applied (frame becomes dirty).
fn drain_events(
    rx: &mut mpsc::UnboundedReceiver<UiEvent>,
    app: &mut App,
    graphics: &mut Graphics,
) -> bool {
    let mut applied = false;
    while let Ok(event) = rx.try_recv() {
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
    applied
}
