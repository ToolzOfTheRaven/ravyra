//! Restoring a saved session into the view.

use ravyra_infrastructure::compaction;
use ravyra_infrastructure::llm::text_without_tool_call;
use ravyra_infrastructure::session::Session;
use ravyra_infrastructure::session::SessionInfo;

use super::App;
use super::model::{AgentState, InputAction, TranscriptItem};
use super::text::message_text;
impl App {
    /// Load the chosen transcript, rebuild the visible transcript from it and
    /// hand the session to the worker so the next turn continues it.
    pub(super) fn restore_session(&mut self, info: &SessionInfo) -> InputAction {
        match Session::load(&info.path) {
            Ok(session) => {
                self.show_session(&session);
                InputAction::RestoreSession(session)
            }
            Err(error) => {
                self.transcript.push(TranscriptItem::Error(format!(
                    "could not restore {}: {error}",
                    info.id
                )));
                InputAction::None
            }
        }
    }

    /// Replace the chat view with the persisted messages of `session`.
    fn show_session(&mut self, session: &Session) {
        self.transcript.clear();
        self.queue.clear();
        self.selection = None;
        self.pending_drag = None;
        self.pending_scrollbar_drag = None;
        self.streaming = None;
        self.scroll = 0;
        self.auto_scroll = true;
        self.state = AgentState::Idle;
        self.compacting = false;
        self.compaction_started = None;
        self.session_tokens = compaction::count_tokens(&session.messages);
        // A restored transcript was never streamed live, so it has no speed.
        self.throughput.reset();

        let mut shown = 0;
        for message in &session.messages {
            let role = message["role"].as_str().unwrap_or("");
            let Some(content) = message_text(message.get("content")) else {
                continue;
            };
            let item = match role {
                "user" if content.starts_with("TOOL_RESULT: ") => continue,
                "user" if content.starts_with(compaction::SUMMARY_PREFIX) => {
                    TranscriptItem::Note("earlier turns compacted into a summary".to_string())
                }
                "user" => super::turn::user_item(&content),
                "assistant" => {
                    let visible = text_without_tool_call(&content);
                    if visible.trim().is_empty() {
                        continue;
                    }
                    TranscriptItem::Assistant {
                        content: visible,
                        cancelled: false,
                        thinking_open: false,
                    }
                }
                _ => continue,
            };
            shown += 1;
            self.transcript.push(item);
        }
        self.transcript.push(TranscriptItem::Note(format!(
            "restored {} ({shown} messages) from {}",
            session.id(),
            session.workdir().display()
        )));
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::App;
    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;
    use ravyra_infrastructure::session::Session;
    use std::path::Path;
    use std::path::PathBuf;

    use ravyra_infrastructure::models::ThinkingMode;

    use crate::tui::app::model::InputAction;
    use crate::tui::dialogs::settings;
    #[test]
    fn sessions_command_restores_only_the_current_folders_session() {
        let home = temp_home("sessions-picker");
        let here = PathBuf::from("/work/here");
        let elsewhere = PathBuf::from("/work/elsewhere");
        let mut mine = Session::new(&session_config(&home, &here)).unwrap();
        mine.push("user", "hello from this folder").unwrap();
        mine.push("assistant", "hi there").unwrap();
        let mut theirs = Session::new(&session_config(&home, &elsewhere)).unwrap();
        theirs.push("user", "not in this folder").unwrap();

        assert_eq!(Session::list_for_workdir(&home, &here).unwrap().len(), 1);

        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            here,
            home,
            None,
        );
        type_command(&mut app, "/sessions");
        assert!(matches!(
            app.dialog,
            Some(settings::SettingsDialog::Sessions(_))
        ));
        match app.handle_key(key(KeyCode::Enter)) {
            InputAction::RestoreSession(session) => {
                assert_eq!(session.id(), mine.id());
                assert_eq!(session.workdir(), Path::new("/work/here"));
            }
            _ => panic!("Enter must restore the highlighted session"),
        }
        assert!(app.dialog.is_none());
        let joined = render_rows(&mut app).join("\n");
        assert!(joined.contains("hello from this folder"));
        assert!(joined.contains("hi there"));
        assert!(!joined.contains("not in this folder"));
        assert!(joined.contains("restored"));
    }

    #[test]
    fn sessions_command_without_saved_sessions_explains_the_empty_state() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/work/empty"),
            temp_home("sessions-empty"),
            None,
        );
        type_command(&mut app, "/sessions");
        assert!(app.dialog.is_none());
        assert!(
            render_rows(&mut app)
                .join("\n")
                .contains("no saved sessions")
        );
    }
}
