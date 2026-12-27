//! Key routing: one key press in, one `InputAction` out.

use crate::tui::chrome::glyphs;
use crate::tui::dialogs::preview;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;

use super::App;
use super::model::{AgentState, InputAction, TranscriptItem};
impl App {
    /// Translate a key press into an input action and UI state change.
    pub fn handle_key(&mut self, key: KeyEvent) -> InputAction {
        // An open preview overlay owns every key (layered Esc: dismiss it
        // before dialogs, streams or the input line).
        if self.preview.is_some() {
            return self.handle_preview_key(key);
        }
        // An open settings dialog owns every key (layered Esc: dismiss it
        // before cancelling the stream or clearing the input).
        if self.dialog.is_some() {
            return self.handle_dialog_key(key);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.handle_control_key(key);
        }
        match key.code {
            KeyCode::Esc => self.handle_esc(),
            KeyCode::Char(c) => {
                self.insert_at_cursor(&c.to_string());
                InputAction::None
            }
            KeyCode::Backspace => {
                self.backspace();
                InputAction::None
            }
            KeyCode::Delete => {
                self.delete_forward();
                InputAction::None
            }
            // Alt+Enter inserts a newline; plain Enter sends (§7).
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
                self.insert_at_cursor("\n");
                InputAction::None
            }
            KeyCode::Enter => self.handle_enter(),
            KeyCode::Tab => {
                self.complete_token();
                InputAction::None
            }
            KeyCode::Left => {
                self.move_cursor(-1);
                InputAction::None
            }
            KeyCode::Right => {
                self.move_cursor(1);
                InputAction::None
            }
            KeyCode::Up => {
                if self.palette_active() {
                    self.palette_move(-1);
                } else {
                    self.history_prev();
                }
                InputAction::None
            }
            KeyCode::Down => {
                if self.palette_active() {
                    self.palette_move(1);
                } else {
                    self.history_next();
                }
                InputAction::None
            }
            KeyCode::PageUp => {
                self.page_scroll(-1);
                InputAction::None
            }
            KeyCode::PageDown => {
                self.page_scroll(1);
                InputAction::None
            }
            KeyCode::Home => {
                self.scroll_to(0);
                InputAction::None
            }
            KeyCode::End => {
                self.snap_to_tail();
                InputAction::None
            }
            _ => InputAction::None,
        }
    }

    /// Route a key to the open preview overlay. Esc / Ctrl+C / Ctrl+O close
    /// it; everything else scrolls or is ignored (the overlay owns all keys).
    fn handle_preview_key(&mut self, key: KeyEvent) -> InputAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc
            || (ctrl && matches!(key.code, KeyCode::Char('c' | 'C' | 'o' | 'O')))
        {
            self.preview = None;
            return InputAction::None;
        }
        if let Some(mut overlay) = self.preview.take() {
            match overlay.handle_key(key.code) {
                preview::PreviewAction::Continue => {
                    self.preview = Some(overlay);
                }
                preview::PreviewAction::Closed => self.preview = None,
            }
        }
        InputAction::None
    }

    /// Open the full preview of the most recent tool card that carries a
    /// write/edit diff (Ctrl+D). No-op when there is nothing to preview.
    fn open_preview(&mut self) {
        let target = self.transcript.iter().rev().find_map(|item| match item {
            TranscriptItem::Tool(card) if card.diff.is_some() => Some(card),
            _ => None,
        });
        let Some(card) = target else { return };
        let diff = card.diff.clone().expect("checked above");
        let tool = card.tool.clone();
        self.preview = Some(preview::PreviewOverlay::new(&tool, &diff));
    }

    fn handle_control_key(&mut self, key: KeyEvent) -> InputAction {
        match key.code {
            KeyCode::Char('c') => InputAction::Quit,
            // Open or fold the nearest expandable block from the transcript
            // bottom: the last skill card first, else the newest thinking box.
            KeyCode::Char('o') | KeyCode::Char('O') => {
                self.toggle_nearest_expandable();
                InputAction::None
            }
            // Full write/edit preview overlay for the latest diff card (§4).
            // Was Ctrl+O; that key is the thinking box now.
            KeyCode::Char('d') | KeyCode::Char('D') => {
                self.open_preview();
                InputAction::None
            }
            // Keyboard path for the card toggle (click also toggles, §2).
            // Was a bare `e` on an empty input line, which swallowed the
            // first character of every message starting with "e".
            KeyCode::Char('t') | KeyCode::Char('T') => {
                self.toggle_last_card();
                InputAction::None
            }
            // Cancel the last queued message (design notes §6).
            KeyCode::Char('k') => {
                self.queue.pop();
                InputAction::None
            }
            // Recall the last queued message into the input for editing (§6).
            KeyCode::Char('r') => {
                self.recall_queued();
                InputAction::None
            }
            KeyCode::Char('u') => {
                self.input.clear();
                self.attachments.clear();
                self.cursor = 0;
                InputAction::None
            }
            KeyCode::Char('w') => {
                self.delete_word_back();
                InputAction::None
            }
            // Emacs-style line motion (§7 "may offer vi/emacs editing").
            KeyCode::Char('a') => {
                self.cursor = self.line_start();
                InputAction::None
            }
            KeyCode::Char('e') => {
                self.cursor = self.line_end();
                InputAction::None
            }
            KeyCode::Char('p') => {
                self.move_line(-1);
                InputAction::None
            }
            KeyCode::Char('n') => {
                self.move_line(1);
                InputAction::None
            }
            _ => InputAction::None,
        }
    }

    /// Layered Esc: cancel stream > clear input.
    fn handle_esc(&mut self) -> InputAction {
        if self.is_busy() {
            self.stop_now();
            return InputAction::Cancel;
        }
        if !self.input.is_empty() || !self.attachments.is_empty() {
            self.input.clear();
            self.attachments.clear();
            self.cursor = 0;
        }
        InputAction::None
    }

    /// Stop the turn locally, the instant Esc is pressed.
    ///
    /// The worker needs a round-trip to notice the cancel flag (and a running
    /// command even longer); the UI must not keep the spinner and the live
    /// THINKING block up until then. So the thinking buffer is dropped here,
    /// the state goes to `Cancelled`, and the red stop line lands on the chat —
    /// all before the `Cancel` command is even sent.
    fn stop_now(&mut self) {
        self.cancel_pending = true;
        // Drop the live thinking/reply tail: it is no longer being produced.
        self.flush_streaming(true);
        self.streaming = None;
        self.compacting = false;
        self.compaction_started = None;
        self.state = AgentState::Cancelled;
        self.transcript.push(TranscriptItem::System(format!(
            "{} session stopped — press Enter with a new message to continue",
            glyphs::cancelled()
        )));
        self.auto_scroll = true;
    }

    fn handle_enter(&mut self) -> InputAction {
        let mut text = self.input.trim().to_string();
        // With the palette open, ↑/↓ only moves the highlight — the input may
        // still be just "/". Enter must run the highlighted command, not that
        // partial text. Tab keeps its old behavior (complete without running).
        if self.palette_active() {
            // The per-skill rows mirror the disk: refresh first so Enter runs
            // against what is installed right now, even when the input got
            // here through a path that skips the insert-time refresh (history
            // recall, paste).
            self.refresh_skill_commands();
            let candidates = self.palette_candidates();
            if !candidates.is_empty() {
                let sel = self.palette_sel.min(candidates.len() - 1);
                text = candidates[sel].0.clone();
                self.input = text.clone();
                self.cursor = self.input.len();
            }
        }
        // `/skill:<name> [args]` expands into the skill's instructions
        // *before* the normal send path, so queueing, interjection, busy-state
        // and history all treat it like any other message. A bad name is a
        // transcript error with the installed list, never a send.
        if text.starts_with("/skill:") {
            match self.expand_skill_invocation(&text) {
                Ok(expanded) => text = expanded,
                Err(error) => {
                    self.transcript.push(TranscriptItem::Error(error));
                    self.reset_input();
                    return InputAction::None;
                }
            }
        }

        if text.starts_with('/')
            && let Some(action) = self.run_command(&text)
        {
            self.reset_input();
            return action;
        }
        if text.is_empty() && self.attachments.is_empty() {
            return InputAction::None;
        }
        let sent = self.compose_message(&text);
        self.reset_input();
        // A new message lifts the stop: the session resumes, it is not paused.
        self.cancel_pending = false;
        self.history.push(text);
        self.history_pos = None;
        self.auto_scroll = true;
        // A paused session resumes here: the messages held back by the last
        // cancel go out ahead of the new one, so nothing typed is ever dropped.
        let mut held = std::mem::take(&mut self.queue);
        self.queue_on_hold = false;
        if self.is_busy() {
            // Typed while the agent runs: hand it to the worker on the
            // interjection channel *and* keep the staged copy for display and
            // as the fallback if the turn ends before a boundary. `held` goes
            // back in front of the new message — the queue is oldest-first.
            // Dropping it here used to lose every message typed before this one.
            held.push(sent.clone());
            self.queue = held;
            return InputAction::Interject(sent);
        }
        held.push(sent);
        // The oldest held message starts the turn; the rest stay queued and
        // flush once the worker goes idle.
        let first = held.remove(0);
        self.queue = held;
        InputAction::Send(first)
    }

    /// Pull the last queued message back into the input so it can be edited (§6).
    fn recall_queued(&mut self) {
        if let Some(text) = self.queue.pop() {
            self.input = text;
            self.cursor = self.input.len();
            self.auto_scroll = true;
        }
    }

    /// Clear input, attachments, cursor and palette selection.
    fn reset_input(&mut self) {
        self.input.clear();
        self.attachments.clear();
        self.cursor = 0;
        self.palette_sel = 0;
    }

    /// Final message text: typed input plus any paste attachments (§7).
    fn compose_message(&self, text: &str) -> String {
        if self.attachments.is_empty() {
            return text.to_string();
        }
        let mut full = String::from(text);
        full.push_str("\n\n[pasted attachments]\n");
        for attachment in &self.attachments {
            full.push_str(attachment);
            full.push('\n');
        }
        full
    }

    /// Handle a bracketed paste: big pastes become attachment chips (§7),
    /// small ones insert at the cursor.
    pub fn handle_paste(&mut self, text: &str) {
        const CHIP_MIN_CHARS: usize = 300;
        const CHIP_MAX_LINES: usize = 3;
        if text.chars().count() > CHIP_MIN_CHARS || text.lines().count() > CHIP_MAX_LINES {
            self.attachments.push(text.to_string());
            self.palette_sel = 0;
        } else {
            self.insert_at_cursor(text);
        }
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
    #[test]
    fn empty_message_adds_no_transcript_entry() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ravyra_infrastructure::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.ravyra"),
            None,
        );
        app.apply_event(UiEvent::Message {
            content: "  \n".to_string(),
        });

        let assistants = app
            .transcript
            .iter()
            .filter(|item| matches!(item, TranscriptItem::Assistant { .. }))
            .count();
        assert_eq!(assistants, 0);
    }

    /// Esc must end the thinking *locally and immediately*: the live THINKING
    /// block is gone, the spinner is off, and a red system line says the
    /// session stopped — all before the worker confirms anything.
    #[test]
    fn esc_stops_thinking_at_once_and_prints_a_red_stop_line() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("esc-stop"),
            None,
        );
        app.begin_turn();
        app.apply_event(UiEvent::Delta("<thinking>pondering".to_string()));
        assert!(app.streaming.is_some(), "the live thinking block is up");

        assert!(matches!(
            app.handle_key(key(KeyCode::Esc)),
            InputAction::Cancel
        ));

        assert!(
            app.streaming.is_none(),
            "the live thinking block must vanish on Esc"
        );
        assert!(!app.is_busy(), "the spinner must stop on Esc");
        assert!(
            app.transcript.iter().any(|item| matches!(
                item,
                TranscriptItem::System(text) if text.contains("session stopped")
            )),
            "the red stop line must be on the chat"
        );

        // Late worker events must not revive the stopped turn.
        app.apply_event(UiEvent::Delta("late token".to_string()));
        assert!(!app.is_busy(), "a late delta must not restart the spinner");
        // … and the worker's confirmation must not print a second notice.
        app.apply_event(UiEvent::Cancelled);
        assert_eq!(
            app.transcript
                .iter()
                .filter(|item| matches!(item, TranscriptItem::System(_)))
                .count(),
            1,
            "exactly one stop line"
        );
    }

    #[test]
    fn ctrl_t_toggles_the_last_tool_card() {
        let mut app = tool_app("ctrl-t-toggle", 15);
        assert!(!card_expanded(&app, 15));
        app.handle_key(ctrl(KeyCode::Char('t')));
        assert!(card_expanded(&app, 15), "Ctrl+T expands the last card");
        app.handle_key(ctrl(KeyCode::Char('t')));
        assert!(!card_expanded(&app, 15), "Ctrl+T toggles it back");
    }

    #[test]
    fn ctrl_d_opens_full_preview_of_latest_diff_card() {
        let mut app = diff_app("preview-open");
        assert!(matches!(
            app.handle_key(ctrl(KeyCode::Char('d'))),
            InputAction::None
        ));
        let overlay = app.preview.as_ref().expect("overlay opened");
        assert_eq!(overlay.path(), "game.py");
        assert_eq!(overlay.line_count(), 2);
    }

    #[test]
    fn ctrl_d_without_any_diff_is_a_noop() {
        let mut app = tool_app("preview-noop", 12);
        app.handle_key(ctrl(KeyCode::Char('d')));
        assert!(app.preview.is_none());
    }

    /// Ctrl+O is the thinking box now, so it must not open the diff preview.
    #[test]
    fn ctrl_o_no_longer_opens_the_diff_preview() {
        let mut app = diff_app("preview-key-moved");
        app.handle_key(ctrl(KeyCode::Char('o')));
        assert!(app.preview.is_none(), "Ctrl+O still claims the preview");
    }

    #[test]
    fn preview_overlay_owns_keys_and_esc_closes_it() {
        let mut app = diff_app("preview-esc");
        app.handle_key(ctrl(KeyCode::Char('d')));
        // While open, plain chars scroll/no-op — they never reach the input.
        app.handle_key(key(KeyCode::Char('x')));
        assert!(app.input.is_empty());
        app.handle_key(key(KeyCode::Esc));
        assert!(app.preview.is_none());
        // And after closing, typing works again.
        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(app.input, "h");
    }

    #[test]
    fn ctrl_o_dismisses_while_the_overlay_owns_keys() {
        let mut app = diff_app("preview-ctrl-o-close");
        app.handle_key(ctrl(KeyCode::Char('d')));
        assert!(app.preview.is_some());
        // Ctrl+O while open dismisses (layered dismiss), like the dialogs —
        // it does not toggle a thinking box underneath the overlay.
        app.handle_key(ctrl(KeyCode::Char('o')));
        assert!(app.preview.is_none());
    }

    /// Ctrl+O acts on the nearest expandable block from the bottom: the
    /// newest thinking box wins while it is last, a Skill card pushed
    /// after it takes over, and each toggle leaves the other untouched.
    #[test]
    fn ctrl_o_follows_the_nearest_expandable_block() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::Skill {
            name: "godot".to_string(),
            instructions: "do the thing".to_string(),
            expanded: false,
        });
        app.transcript.push(TranscriptItem::Assistant {
            content: "<thinking>hmm</thinking>answer".to_string(),
            cancelled: false,
            thinking_open: false,
        });

        // Newest block is the thinking box: it toggles, the card does not.
        app.handle_key(ctrl(KeyCode::Char('o')));
        assert!(
            matches!(
                &app.transcript[1],
                TranscriptItem::Assistant {
                    thinking_open: true,
                    ..
                }
            ),
            "the newest thinking box must open"
        );
        assert!(
            matches!(
                &app.transcript[0],
                TranscriptItem::Skill {
                    expanded: false,
                    ..
                }
            ),
            "the older skill card must not move"
        );

        // A skill card pushed after it becomes the nearest expandable.
        app.transcript.push(TranscriptItem::Skill {
            name: "pixy".to_string(),
            instructions: "more lines".to_string(),
            expanded: false,
        });
        app.handle_key(ctrl(KeyCode::Char('o')));
        assert!(
            matches!(
                &app.transcript[2],
                TranscriptItem::Skill { expanded: true, .. }
            ),
            "the newer skill card must open"
        );
        assert!(
            matches!(
                &app.transcript[1],
                TranscriptItem::Assistant {
                    thinking_open: true,
                    ..
                }
            ),
            "the thinking box keeps its state untouched"
        );
    }
}
