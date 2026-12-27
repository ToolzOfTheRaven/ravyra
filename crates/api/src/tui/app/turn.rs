//! Turn lifecycle: starting a turn, queueing, pausing after a cancel.

use super::App;
use super::git::detect_git_branch;
use super::model::{AgentState, TranscriptItem};
use super::recall;
/// Map a user message onto its transcript entry: a force-loaded skill's full
/// message becomes a compact `Skill` card, anything else stays a plain user
/// line. One owner for the conversion so the send path, the interjection path
/// and session restore can never disagree about what a skill message looks
/// like in the chat.
pub(super) fn user_item(text: &str) -> TranscriptItem {
    match ravyra_infrastructure::skills::parse_forced_skill(text) {
        Some(skill) => TranscriptItem::Skill {
            name: skill.name,
            instructions: skill.body,
            expanded: false,
        },
        None => TranscriptItem::User(text.to_string()),
    }
}

impl App {
    pub fn push_user(&mut self, text: &str) {
        self.transcript.push(user_item(text));
    }

    /// Mark the start of a turn (called when a message is dispatched).
    pub fn begin_turn(&mut self) {
        self.state = AgentState::Thinking;
        // The panel's tok/s belongs to the reply that just finished, not to the
        // one starting now. Dropping it here means the readout resets instead of
        // reporting last turn's speed as if it were measured this turn.
        self.throughput.reset();
        // Same reasoning for the meter overlay: the new turn's first delta would
        // otherwise stack on the previous reply's leftover weight. The worker
        // sends a fresh authoritative count before it asks, which clears this
        // anyway — resetting here just means the header never shows a figure
        // that belongs to a turn that already ended.
        self.stream_weighted = 0;
        self.compacting = false;
        self.compaction_started = None;
        self.git_branch = detect_git_branch(&self.workdir);
        // Refreshed at the turn boundary as well as on every durable write
        // (`UiEvent::RecallChanged`), so a store changed outside a tool call —
        // a hand-trimmed file, another window — is still picked up even when no
        // event announced it.
        self.recall = recall::read(&self.home);
    }

    /// Remove and return every queued message for delivery to the worker (§6).
    pub fn take_queued(&mut self) -> Vec<String> {
        std::mem::take(&mut self.queue)
    }

    /// Remove one staged copy of `text` the worker has just woven in.
    ///
    /// Exactly one, not every match: typing the same words twice stages two real
    /// messages and the worker reports them one at a time, so removing both
    /// would silently eat the second one.
    pub(super) fn drop_queued(&mut self, text: &str) {
        if let Some(index) = self.queue.iter().position(|queued| queued == text) {
            self.queue.remove(index);
        }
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

    use crate::tui::app::App;
    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;
    use std::path::PathBuf;

    use ravyra_infrastructure::models::ThinkingMode;

    use crate::tui::app::model::{InputAction, TranscriptItem, UiEvent};
    /// A new turn must never inherit the previous turn's compaction flag.
    #[test]
    fn begin_turn_clears_a_stale_compaction_indicator() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ravyra_infrastructure::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.ravyra"),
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
        // Typed while busy: handed to the worker for the next clean boundary,
        // and still staged so it stays visible and survives as the fallback.
        app.input = "second".to_string();
        app.cursor = app.input.len();
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::Interject(text) if text == "second"
        ));
        assert_eq!(
            app.queue,
            vec!["second".to_string()],
            "a mid-turn message stays staged until the worker weaves it in"
        );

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

    /// Every message typed mid-turn reaches the worker, and none is dropped.
    ///
    /// The busy branch used to `mem::take` the queue into a local, push only the
    /// new message into `self.queue` and return — dropping the messages already
    /// staged. Typing twice mid-turn silently lost the first.
    #[test]
    fn every_message_typed_mid_turn_is_offered_to_the_worker() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("mid-turn-no-loss"),
            None,
        );
        app.input = "first".to_string();
        app.cursor = app.input.len();
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::Send(text) if text == "first"
        ));
        app.begin_turn();

        app.input = "wait".to_string();
        app.cursor = app.input.len();
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::Interject(text) if text == "wait"
        ));
        app.input = "actually, use the other branch".to_string();
        app.cursor = app.input.len();
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::Interject(text) if text == "actually, use the other branch"
        ));

        // Oldest first: the queue is the order the worker sees them in.
        assert_eq!(
            app.queue,
            vec![
                "wait".to_string(),
                "actually, use the other branch".to_string()
            ],
            "the earlier interruption must not be dropped"
        );
    }

    /// A woven interjection leaves the queue and lands in the chat, so the user
    /// sees their words take effect mid-turn instead of arriving twice.
    #[test]
    fn a_woven_interjection_leaves_the_queue_and_reaches_the_chat() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("woven-interjection"),
            None,
        );
        app.begin_turn();
        app.input = "use the other branch".to_string();
        app.cursor = app.input.len();
        app.handle_key(key(KeyCode::Enter));

        app.apply_event(UiEvent::Interjection {
            content: "use the other branch".to_string(),
            woven: true,
        });

        assert!(
            app.queue.is_empty(),
            "the staged copy must not be sent a second time"
        );
        assert!(
            app.transcript.iter().any(
                |item| matches!(item, TranscriptItem::User(text) if text == "use the other branch")
            ),
            "the woven message is visible in the chat now"
        );
    }

    /// An interjection the turn never reached stays queued: the normal idle
    /// flush still delivers it, so nothing typed is ever lost.
    #[test]
    fn an_unwoven_interjection_stays_queued_for_the_normal_flush() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("unwoven-interjection"),
            None,
        );
        app.begin_turn();
        app.input = "still there?".to_string();
        app.cursor = app.input.len();
        app.handle_key(key(KeyCode::Enter));

        app.apply_event(UiEvent::Interjection {
            content: "still there?".to_string(),
            woven: false,
        });

        assert_eq!(app.queue, vec!["still there?".to_string()]);
        assert!(
            !app.transcript
                .iter()
                .any(|item| matches!(item, TranscriptItem::User(_))),
            "nothing lands in the chat before the flush delivers it"
        );
    }

    /// A force-loaded skill message becomes a compact `Skill` card in the
    /// transcript; ordinary user text stays a plain `User` line.
    #[test]
    fn push_user_renders_forced_skills_as_skill_cards() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("skill-card"),
            None,
        );
        let message = ravyra_infrastructure::skills::build_force_load_message(
            "godot",
            std::path::Path::new("/tmp/skills/godot"),
            "# Godot\n\nDo the thing.",
            "",
        );
        app.push_user(&message);
        match app.transcript.last().expect("a transcript entry") {
            TranscriptItem::Skill {
                name,
                instructions,
                expanded,
            } => {
                assert_eq!(name, "godot");
                assert!(instructions.contains("# Godot"));
                assert!(!expanded, "a fresh card starts folded");
            }
            other => panic!(
                "expected a Skill card, got {}",
                match other {
                    TranscriptItem::User(_) => "a User line",
                    _ => "another variant",
                }
            ),
        }
        app.push_user("plain text");
        assert!(
            matches!(app.transcript.last(), Some(TranscriptItem::User(_))),
            "ordinary messages stay plain user lines"
        );
    }
}
