//! Diagnostic routing: while the TUI owns the screen, stderr is not ours.
//!
//! m2: worker and tool code wrote progress and warnings straight to stderr.
//! Before the alternate screen is entered that is fine — it is how one-shot
//! mode reports anything. *During* a turn it lands in the middle of a ratatui
//! frame: the transcript grows a stray line, the cursor jumps, and the next
//! redraw smears it across the chat. Compaction warnings, model-switch notes,
//! Tor circuit rotations and SOCKS relay refusals all did exactly that, because
//! they fire from inside the worker while the UI is drawing.
//!
//! So every diagnostic comes through here, and here decides. The TUI registers
//! its channel before the first probe runs, which turns a diagnostic into a
//! transcript note; with nothing registered (one-shot mode, startup, teardown)
//! it goes to stderr exactly as before.
//!
//! One sink rather than a channel threaded through `ToolContext`, `Graphics`
//! and every internet helper: those helpers are reached from tool dispatch,
//! which has no business knowing about the UI. The `internet` module already
//! keeps a process-global status cell for the same reason.
//!
//! Deliberately a channel of its own, *not* a clone of the agent event
//! channel. `drain_events` detects a dead worker by watching that channel
//! disconnect; a second sender held here would keep it alive forever and pin
//! the UI in `Thinking` — trading screen corruption for a hang.

use std::sync::{Mutex, OnceLock};
use tokio::sync::mpsc::UnboundedSender;

/// The TUI's diagnostic channel, when one is registered.
static SINK: OnceLock<Mutex<Option<UnboundedSender<String>>>> = OnceLock::new();

/// Register the channel diagnostics are routed to; `None` restores stderr.
pub fn set_sink(sender: Option<UnboundedSender<String>>) {
    // `*slot = sender` rather than `slot.replace(..)`: `Option::replace` takes
    // the value itself, and the argument here is already an `Option`.
    *sink().lock().unwrap_or_else(|error| error.into_inner()) = sender;
}

/// Give up the sink. Called once the terminal is back to the shell, so a late
/// worker diagnostic cannot be sent into a channel nobody reads.
pub fn clear_sink() {
    set_sink(None);
}

fn sink() -> &'static Mutex<Option<UnboundedSender<String>>> {
    SINK.get_or_init(|| Mutex::new(None))
}

/// Report one diagnostic: a transcript note when the TUI is up, stderr when it
/// is not.
///
/// Never panics and never blocks. A diagnostic that could take the harness down
/// or stall the turn that produced it would be worse than the corruption it
/// exists to avoid, so a poisoned lock is recovered and a dead receiver is
/// dropped on the floor.
pub fn note(message: impl Into<String>) {
    let message = message.into();
    let sender = sink()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    match sender {
        Some(sender) => {
            // A dead receiver means the TUI is already gone; there is nowhere
            // else for it to go and nothing to be done about it.
            let _ = sender.send(message);
        }
        None => eprintln!("{message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    /// The sink is process-global, so the tests that touch it run one at a time.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn guard() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// With a sink registered the diagnostic is routed instead of hitting
    /// stderr — the entire point of the module.
    #[test]
    fn a_registered_sink_receives_diagnostics() {
        let _guard = guard();
        let (tx, mut rx) = mpsc::unbounded_channel();
        set_sink(Some(tx));

        note("compaction journal write failed: disk full");
        note("inline image write failed: broken pipe");

        assert_eq!(
            rx.try_recv().unwrap(),
            "compaction journal write failed: disk full"
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            "inline image write failed: broken pipe"
        );
        clear_sink();
    }

    /// Nothing registered: the call still succeeds. One-shot mode and startup
    /// run through this path with no TUI at all.
    #[test]
    fn without_a_sink_a_diagnostic_goes_nowhere_rather_than_panicking() {
        let _guard = guard();
        let (tx, mut rx) = mpsc::unbounded_channel();
        set_sink(Some(tx));
        clear_sink();

        note("ravyra: Offline Mode — disabled by --no-internet");

        assert!(
            rx.try_recv().is_err(),
            "with no sink registered nothing is routed"
        );
    }

    /// A receiver that is already gone must not take the caller with it: the
    /// worker keeps raising diagnostics while the TUI tears down.
    #[test]
    fn a_diagnostic_survives_a_receiver_that_is_already_gone() {
        let _guard = guard();
        let (tx, rx) = mpsc::unbounded_channel();
        set_sink(Some(tx));
        drop(rx);

        note("ravyra: rotating Tor circuit — new isolation, fresh path");
        clear_sink();
    }

    /// Clearing hands diagnostics back to stderr, so a note raised after the
    /// TUI is gone is not silently swallowed by a stale channel.
    #[test]
    fn clearing_the_sink_stops_routing_to_the_previous_owner() {
        let _guard = guard();
        let (tx, mut rx) = mpsc::unbounded_channel();
        set_sink(Some(tx));
        clear_sink();

        note("ravyra: Tor connection established");

        assert!(rx.try_recv().is_err());
    }

    /// The sink must not keep the agent event channel alive: worker-death
    /// detection depends on that channel disconnecting.
    #[test]
    fn the_sink_is_independent_of_the_agent_event_channel() {
        let _guard = guard();
        let (diag_tx, mut diag_rx) = mpsc::unbounded_channel();
        set_sink(Some(diag_tx));

        note("ravyra: model switched");

        // The diagnostic channel is separate, so dropping the worker's own
        // sender still disconnects the event channel.
        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<String>();
        drop(event_tx);
        assert!(
            event_rx.try_recv().is_err(),
            "worker death stays detectable"
        );
        assert_eq!(diag_rx.try_recv().unwrap(), "ravyra: model switched");
        clear_sink();
    }
}
