//! Turn lifecycle: starting a turn, queueing, pausing after a cancel.

use super::git::detect_git_branch;
use super::model::{AgentState, TranscriptItem};
use super::App;
impl App {
    pub fn push_user(&mut self, text: &str) {
        self.transcript.push(TranscriptItem::User(text.to_string()));
    }

    /// Mark the start of a turn (called when a message is dispatched).
    pub fn begin_turn(&mut self) {
        self.state = AgentState::Thinking;
        self.tokens = 0;
        // The panel's tok/s belongs to the reply that just finished, not to the
        // one starting now. Dropping it here means the readout resets instead of
        // reporting last turn's speed as if it were measured this turn.
        self.throughput.reset();
        self.compacting = false;
        self.compaction_started = None;
        self.git_branch = detect_git_branch(&self.workdir);
    }

    /// Remove and return every queued message for delivery to the worker (§6).
    pub fn take_queued(&mut self) -> Vec<String> {
        std::mem::take(&mut self.queue)
    }

    /// Hold the queued messages until the user sends a new one.
    ///
    /// After an Esc the session is *paused*, not rescheduled: flushing the
    /// queue would start a turn the user just interrupted. The messages stay
    /// visible (status bar counter, transcript) and resume with the next
    /// message the user sends.
    pub(super) fn hold_queue_after_cancel(&mut self) {
        if !self.queue.is_empty() {
            self.queue_on_hold = true;
        }
    }

    /// True while a cancel left queued messages waiting for a new message.
    pub fn queue_is_on_hold(&self) -> bool {
        self.queue_on_hold
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use crate::tui::app::App;
    use crossterm::event::KeyCode;
    use std::path::PathBuf;

    use crate::models::ThinkingMode;

    use crate::tui::app::model::{InputAction, UiEvent};
    /// A new turn must never inherit the previous turn's compaction flag.
    #[test]
    fn begin_turn_clears_a_stale_compaction_indicator() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.pixy"),
            None,
        );
        app.apply_event(UiEvent::CompactionStarted);
        app.begin_turn();
        assert!(
            !app.status_activity_text().contains("compacting"),
            "begin_turn resets the indicator"
        );
    }

    /// A paused session holds its queue: Esc stops the turn *and* the queued
    /// messages, and the next message resumes them in order.
    #[test]
    fn esc_pauses_the_session_and_the_next_message_resumes_the_queue() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("esc-pause"),
            None,
        );
        app.input = "first".to_string();
        app.cursor = app.input.len();
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::Send(text) if text == "first"
        ));
        app.begin_turn();
        // Typed while busy: queued, not sent.
        app.input = "second".to_string();
        app.cursor = app.input.len();
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::None
        ));

        // Esc: the turn is cancelled and the queue is held back.
        assert!(matches!(
            app.handle_key(key(KeyCode::Esc)),
            InputAction::Cancel
        ));
        app.apply_event(UiEvent::Cancelled);
        assert!(!app.is_busy(), "the app must be idle after a cancel");
        assert!(app.queue_is_on_hold(), "the queue must not auto-flush");

        // The next message resumes: the held one goes first, the new one after.
        app.input = "third".to_string();
        app.cursor = app.input.len();
        assert!(
            matches!(
                app.handle_key(key(KeyCode::Enter)),
                InputAction::Send(text) if text == "second"
            ),
            "the held message leads the resumed turn"
        );
        assert_eq!(app.queue, vec!["third".to_string()]);
        assert!(!app.queue_is_on_hold());
    }
}
