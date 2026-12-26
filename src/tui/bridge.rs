//! The worker bridge: commands out, events in, and the turn bookkeeping that
//! glues the two together.
//!
//! The TUI and the agent worker talk exclusively through `mpsc` channels
//! (`WorkerCommand` in, `UiEvent` out) — no shared state. This module owns that
//! boundary, plus the two decisions the loop used to make inline: which command
//! a key implies ([`dispatch`], pure) and what starting a turn means
//! ([`start_turn`], previously repeated at both call sites).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc::{self, error::TryRecvError, UnboundedReceiver, UnboundedSender};

use crate::agent::WorkerCommand;
use crate::tui::app::{App, InputAction, UiEvent};
use crate::tui::render::kitty::Graphics;

/// Grace period for the worker to unwind after `Shutdown` + cancel before we
/// abort it. A wedged worker must never freeze the quit path — the terminal
/// gets restored one way or the other.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Note shown when the agent worker task is gone (panic or early exit). The
/// UI must unstick from `Thinking` instead of hanging silently forever.
pub const WORKER_DEAD: &str = "agent worker died unexpectedly — restart ravyra to continue";

/// What one key-derived input implies, decided *without* touching a channel,
/// the app state or the worker. Pure and total: every `InputAction` maps to
/// exactly one outcome, so adding a variant fails the build here instead of
/// silently doing nothing at the call site.
pub enum Dispatch {
    /// Forward the wrapped command to the worker.
    Forward(WorkerCommand),
    /// A message typed mid-turn: hand it to the worker's interjection channel so
    /// the running tool loop can pick it up at its next clean boundary.
    Interject(String),
    /// Interrupt the in-flight turn: cancel flag first, then the command.
    Cancel,
    /// Leave the loop.
    Quit,
    /// Nothing to do — a dialog consumed the key, or the binding is a no-op.
    Ignore,
}

/// Map an input action onto the worker interaction it implies.
///
/// Takes the action by value so no variant needs `Clone` and the caller's
/// ownership stays obvious.
pub fn dispatch(action: InputAction) -> Dispatch {
    match action {
        InputAction::None => Dispatch::Ignore,
        InputAction::Quit => Dispatch::Quit,
        InputAction::Cancel => Dispatch::Cancel,
        InputAction::Send(text) => Dispatch::Forward(WorkerCommand::Message(text)),
        InputAction::Interject(text) => Dispatch::Interject(text),
        InputAction::SetModel(cfg) => Dispatch::Forward(WorkerCommand::SetModel(cfg)),
        InputAction::SetPlanMode(enabled) => Dispatch::Forward(WorkerCommand::SetPlanMode(enabled)),
        InputAction::SetSettings(settings) => {
            Dispatch::Forward(WorkerCommand::SetSettings(settings))
        }
        InputAction::ListModels => Dispatch::Forward(WorkerCommand::ListModels),
        InputAction::Doctor => Dispatch::Forward(WorkerCommand::Doctor),
        InputAction::RestoreSession(session) => {
            Dispatch::Forward(WorkerCommand::RestoreSession(session))
        }
        InputAction::Mcp(action) => Dispatch::Forward(WorkerCommand::Mcp(action)),
    }
}

/// The live worker task plus everything needed to talk to it: the command
/// channel, the shared cancel flag, the join handle and the death flag.
///
/// Bundling them keeps the loop from threading four loose values through every
/// helper, and makes "the worker is dead" a property of one thing rather than a
/// `bool` that can drift out of sync with the channel.
pub struct Worker {
    cmd_tx: UnboundedSender<WorkerCommand>,
    /// Messages typed mid-turn, sent straight to the worker's tool loop.
    interject_tx: UnboundedSender<String>,
    cancel: Arc<AtomicBool>,
    join: tokio::task::JoinHandle<()>,
    dead: bool,
}

/// The four channel ends that connect the loop to the worker task.
///
/// Bundled so `Worker::spawn` stays within a sane argument count, and so the
/// caller cannot accidentally hand the worker the wrong half of a pair.
pub struct Pipes {
    /// Command sender — kept by the bridge.
    cmd_tx: UnboundedSender<WorkerCommand>,
    /// Command receiver — moved into the worker task.
    cmd_rx: UnboundedReceiver<WorkerCommand>,
    /// Event sender — moved into the worker task.
    ev_tx: UnboundedSender<UiEvent>,
    /// Event receiver — returned to the loop.
    ev_rx: UnboundedReceiver<UiEvent>,
    /// Interjection sender — kept by the bridge, so the loop can hand the user's
    /// mid-turn words to a worker that is already busy.
    interject_tx: UnboundedSender<String>,
    /// Interjection receiver — moved into the worker task.
    interject_rx: UnboundedReceiver<String>,
}

impl Pipes {
    /// Build both channel pairs in one go.
    pub fn new() -> Pipes {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let (interject_tx, interject_rx) = mpsc::unbounded_channel();
        Pipes {
            cmd_tx,
            cmd_rx,
            ev_tx,
            ev_rx,
            interject_tx,
            interject_rx,
        }
    }
}

impl Worker {
    /// Spawn the worker task and wrap its ends in the bridge.
    ///
    /// Returns the bridge plus the event receiver the loop drains.
    pub fn spawn(
        client: crate::llm::LlmClient,
        tools: crate::tools::ToolContext,
        session: crate::session::Session,
        context_window: usize,
        pipes: Pipes,
        cancel: Arc<AtomicBool>,
    ) -> (Worker, UnboundedReceiver<UiEvent>) {
        let join = tokio::spawn(crate::agent::worker(
            client,
            tools,
            session,
            context_window,
            crate::agent::WorkerPorts {
                commands: pipes.cmd_rx,
                events: pipes.ev_tx,
                interject: pipes.interject_rx,
            },
            cancel.clone(),
        ));
        (
            Worker {
                cmd_tx: pipes.cmd_tx,
                interject_tx: pipes.interject_tx,
                cancel,
                join,
                dead: false,
            },
            pipes.ev_rx,
        )
    }

    /// Whether the worker task is gone.
    pub fn is_dead(&self) -> bool {
        self.dead
    }

    /// Record a death already reported by [`drain_events`]. The error note is
    /// pushed there, so this only flips the flag.
    pub fn mark_dead(&mut self, dead: bool) {
        self.dead = dead;
    }

    /// Send a command to the worker. A dead channel means the worker task is
    /// gone: instead of swallowing the `SendError` (which would strand the UI in
    /// `Thinking`), flag the worker dead and surface a visible error note.
    pub fn command(&mut self, command: WorkerCommand, app: &mut App) {
        if self.cmd_tx.send(command).is_ok() {
            return;
        }
        self.dead = true;
        app.apply_event(UiEvent::Error(WORKER_DEAD.to_string()));
    }

    /// Hand the worker a message typed mid-turn.
    ///
    /// Unlike [`Worker::command`] this never touches the app state: the TUI has
    /// already staged the text in its queue, and the worker reports back with
    /// `UiEvent::Interjection` once it has woven it in (or released it). A send
    /// failure means the worker is gone, and the staged copy is the fallback
    /// that still gets delivered — so there is nothing to unstick here.
    pub fn interject(&self, text: String) {
        let _ = self.interject_tx.send(text);
    }

    /// Interrupt the in-flight turn.
    ///
    /// The shared flag is set *first*, before the command is queued: the worker
    /// is a single task, so while it awaits a stream or a tool it is not polling
    /// `commands.recv()`. Sending `Cancel` alone therefore left the stream
    /// running until the idle timeout, and `bash`/`write`/`edit` still fired
    /// after the user had pressed Esc. This flag is what the `chat_stream`
    /// cancel watcher and the pre-mutation guard both race, so it must be
    /// visible to them immediately.
    pub fn cancel_turn(&mut self, app: &mut App) {
        self.cancel.store(true, Ordering::Relaxed);
        self.command(WorkerCommand::Cancel, app);
    }

    /// Ask the worker to stop, then join it with a bounded grace period.
    ///
    /// The cancel flag is set first so an in-flight stream breaks out
    /// immediately; the timeout + abort is the backstop for anything that
    /// ignores cancel (a long tool call, a blocked filesystem op). Without this
    /// bound, a wedged worker freezes the quit path and `restore()` never runs.
    pub async fn shutdown(mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
        if tokio::time::timeout(SHUTDOWN_GRACE, &mut self.join)
            .await
            .is_err()
        {
            self.join.abort();
            let _ = self.join.await; // reap the aborted task
        }
    }
}

/// Show a user message in the transcript and hand it to the worker.
///
/// One function, because the order matters and it was written twice: the
/// transcript must show the message before the worker starts streaming its
/// reply, or the reply lands above the message that caused it.
pub fn start_turn(text: String, worker: &mut Worker, app: &mut App) {
    app.push_user(&text);
    app.begin_turn();
    worker.command(WorkerCommand::Message(text), app);
}

/// Forward every pending agent event into the app state, caching image
/// payloads for the graphics layer on the way through.
///
/// Returns `(applied, worker_dead)`: `applied` means at least one event
/// changed state (frame becomes dirty); `worker_dead` means the event channel
/// was dropped with no live sender — the worker task is gone, the app gets an
/// error note so it can never strand in `Thinking` forever.
pub fn drain_events(
    rx: &mut UnboundedReceiver<UiEvent>,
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

/// Forward every pending diagnostic into the transcript as a note.
///
/// Returns whether anything arrived. m2: this is the only path a worker
/// diagnostic takes to the screen — stderr would write into the middle of a
/// ratatui frame.
///
/// Drained unconditionally, worker alive or not: a note raised by a tool that
/// outlived the worker still belongs in the transcript, and dropping it here
/// would lose the one message that explains why the turn stopped.
pub fn drain_diagnostics(rx: &mut UnboundedReceiver<String>, app: &mut App) -> bool {
    let mut applied = false;
    while let Ok(message) = rx.try_recv() {
        app.apply_event(UiEvent::Note(message));
        applied = true;
    }
    applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ThinkingMode, VisionMode};
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    /// Minimal app for event-plumbing tests: no server, no transcript.
    fn test_app() -> App {
        App::new_with_vision(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            VisionMode::Off,
            PathBuf::from("."),
            PathBuf::from("."),
            "friend".to_string(),
            None,
            false,
        )
    }

    /// A worker bridge with both peer ends open, plus the command receiver the
    /// test inspects. The join handle is a no-op task: these tests never await
    /// a worker, they only exercise the channel plumbing.
    fn test_worker() -> (Worker, UnboundedReceiver<WorkerCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (interject_tx, _interject_rx) = mpsc::unbounded_channel();
        let worker = Worker {
            cmd_tx,
            interject_tx,
            cancel: Arc::new(AtomicBool::new(false)),
            join: tokio::spawn(async {}),
            dead: false,
        };
        (worker, cmd_rx)
    }

    /// A bridge whose command receiver is already dropped, so the next send
    /// fails exactly as it would when the worker task has exited.
    fn dead_worker() -> Worker {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        drop(cmd_rx);
        let (interject_tx, _interject_rx) = mpsc::unbounded_channel();
        Worker {
            cmd_tx,
            interject_tx,
            cancel: Arc::new(AtomicBool::new(false)),
            join: tokio::spawn(async {}),
            dead: false,
        }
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

    /// B2: Esc must set the shared cancel flag itself. The worker only drains
    /// `commands` between turns, so the queued `Cancel` alone cannot stop an
    /// in-flight stream or a tool that is already running.
    #[tokio::test]
    async fn cancel_sets_shared_flag_and_queues_command() {
        let (mut worker, mut rx) = test_worker();
        let mut app = test_app();
        app.begin_turn();

        worker.cancel_turn(&mut app);

        assert!(
            worker.cancel.load(Ordering::Relaxed),
            "Esc must raise the flag the stream watcher and pre-mutation guard race"
        );
        assert!(!worker.dead, "a live worker is not dead");
        // The command is queued for when the worker reaches its loop.
        assert!(matches!(rx.try_recv(), Ok(WorkerCommand::Cancel)));
    }

    /// A cancel on a dead worker still raises the flag and reports death.
    #[tokio::test]
    async fn cancel_on_dead_worker_flags_death_and_sets_flag() {
        let mut worker = dead_worker();
        let mut app = test_app();

        worker.cancel_turn(&mut app);

        assert!(worker.cancel.load(Ordering::Relaxed));
        assert!(worker.dead);
    }

    #[tokio::test]
    async fn command_flags_worker_when_channel_is_dead() {
        let mut worker = dead_worker();
        let mut app = test_app();
        worker.command(WorkerCommand::Cancel, &mut app);
        assert!(worker.dead, "a failed send must flag the worker dead");
        assert!(!app.is_busy(), "the error note unsticks the app");
    }

    #[tokio::test]
    async fn command_succeeds_while_worker_alive() {
        let (mut worker, mut rx) = test_worker();
        let mut app = test_app();
        worker.command(WorkerCommand::ListModels, &mut app);
        assert!(!worker.dead);
        assert!(matches!(rx.try_recv(), Ok(WorkerCommand::ListModels)));
    }

    /// Every `InputAction` must map to an outcome. If a variant is added to
    /// `InputAction` without a case here, the build fails in `dispatch` — this
    /// test only pins the mapping that already exists.
    #[test]
    fn dispatch_maps_every_action() {
        assert!(matches!(dispatch(InputAction::None), Dispatch::Ignore));
        assert!(matches!(dispatch(InputAction::Quit), Dispatch::Quit));
        assert!(matches!(dispatch(InputAction::Cancel), Dispatch::Cancel));
        assert!(matches!(
            dispatch(InputAction::ListModels),
            Dispatch::Forward(WorkerCommand::ListModels)
        ));
        assert!(matches!(
            dispatch(InputAction::SetPlanMode(true)),
            Dispatch::Forward(WorkerCommand::SetPlanMode(true))
        ));
        assert!(matches!(
            dispatch(InputAction::SetSettings(crate::settings::Settings {
                refusal_dampening: true,
                ..Default::default()
            })),
            Dispatch::Forward(WorkerCommand::SetSettings(_))
        ));
        assert!(matches!(
            dispatch(InputAction::Send("hi".to_string())),
            Dispatch::Forward(WorkerCommand::Message(text)) if text == "hi"
        ));
        // Mid-turn words must NOT become a WorkerCommand: that channel is only
        // drained between turns, which is the deafness this fix removes.
        assert!(matches!(
            dispatch(InputAction::Interject("wait".to_string())),
            Dispatch::Interject(text) if text == "wait"
        ));
        assert!(matches!(
            dispatch(InputAction::Doctor),
            Dispatch::Forward(WorkerCommand::Doctor)
        ));
        assert!(matches!(
            dispatch(InputAction::Mcp(crate::mcp::McpAction::List)),
            Dispatch::Forward(WorkerCommand::Mcp(crate::mcp::McpAction::List))
        ));
    }

    /// `start_turn` must show the message in the transcript *and* hand it to the
    /// worker. The order was duplicated at two call sites before this existed.
    #[tokio::test]
    async fn start_turn_shows_message_and_commands_worker() {
        let (mut worker, mut rx) = test_worker();
        let mut app = test_app();

        start_turn("hello".to_string(), &mut worker, &mut app);

        assert!(app.is_busy(), "a started turn puts the app in a busy state");
        assert!(matches!(rx.try_recv(), Ok(WorkerCommand::Message(text)) if text == "hello"));
    }

    /// `Worker::interject` reaches the interjection channel and leaves the
    /// command channel untouched — the worker's outer loop stays asleep, so the
    /// message is picked up inside the running turn instead of after it.
    #[tokio::test]
    async fn interject_reaches_the_interjection_channel_not_the_command_one() {
        let (mut worker, mut commands) = test_worker();
        let (interject_tx, mut interject_rx) = mpsc::unbounded_channel();
        worker.interject_tx = interject_tx;

        worker.interject("actually, use the other branch".to_string());

        assert!(
            matches!(
                interject_rx.try_recv(),
                Ok(text) if text == "actually, use the other branch"
            ),
            "the mid-turn message never reached the worker's interjection inbox"
        );
        assert!(
            commands.try_recv().is_err(),
            "a mid-turn message must not go down the between-turns command channel"
        );
    }
}
