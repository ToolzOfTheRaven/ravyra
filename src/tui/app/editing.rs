//! The input line: cursor, word motion, history.

use super::App;
/// Byte offset of the `idx`-th char of `s`, or the end when past it.
fn char_offset(s: &str, idx: usize) -> usize {
    s.char_indices().nth(idx).map_or(s.len(), |(i, _)| i)
}

impl App {
    pub(super) fn insert_at_cursor(&mut self, text: &str) {
        self.input.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.palette_sel = 0;
        // The palette's per-skill rows mirror the disk: refresh while the
        // palette is open, so a skill installed mid-session shows up on the
        // very next keystroke instead of after a restart.
        if self.palette_active() {
            self.refresh_skill_commands();
        }
    }

    pub(super) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = self.input[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        self.input.remove(prev);
        self.cursor = prev;
        self.palette_sel = 0;
    }

    pub(super) fn delete_forward(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        self.input.remove(self.cursor);
        self.palette_sel = 0;
    }

    pub(super) fn move_cursor(&mut self, dir: i32) {
        if dir < 0 {
            self.cursor = self.input[..self.cursor]
                .char_indices()
                .next_back()
                .map_or(0, |(i, _)| i);
        } else {
            self.cursor = self.input[self.cursor..]
                .char_indices()
                .nth(1)
                .map_or(self.input.len(), |(i, _)| self.cursor + i);
        }
    }

    pub(super) fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let head = &self.input[..self.cursor];
        let cut = head
            .trim_end_matches(|c: char| {
                c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '/'
            })
            .len();
        let cut = if cut == head.len() {
            head.trim_end().len()
        } else {
            cut
        };
        self.input.drain(cut..self.cursor);
        self.cursor = cut;
        self.palette_sel = 0;
    }

    pub(super) fn line_start(&self) -> usize {
        self.input[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    pub(super) fn line_end(&self) -> usize {
        self.input[self.cursor..]
            .find('\n')
            .map_or(self.input.len(), |i| self.cursor + i)
    }

    /// Move the cursor one line up/down, keeping the char column (§7).
    pub(super) fn move_line(&mut self, dir: i32) {
        let start = self.line_start();
        let col = self.input[start..self.cursor].chars().count();
        if dir < 0 {
            if start == 0 {
                return;
            }
            let prev_start = self.input[..start - 1].rfind('\n').map_or(0, |i| i + 1);
            let line = &self.input[prev_start..start - 1];
            self.cursor = prev_start + char_offset(line, col);
        } else {
            let end = self.line_end();
            if end >= self.input.len() {
                return;
            }
            let next_start = end + 1;
            let next_nl = self.input[next_start..]
                .find('\n')
                .map_or(self.input.len(), |i| next_start + i);
            let line = &self.input[next_start..next_nl];
            self.cursor = next_start + char_offset(line, col);
        }
    }

    pub(super) fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let pos = self
            .history_pos
            .take()
            .map_or(self.history.len() - 1, |p| p.saturating_sub(1));
        self.history_pos = Some(pos);
        self.input = self.history[pos].clone();
        self.cursor = self.input.len();
    }

    pub(super) fn history_next(&mut self) {
        let Some(pos) = self.history_pos else {
            return;
        };
        if pos + 1 >= self.history.len() {
            self.history_pos = None;
            self.input.clear();
            self.cursor = 0;
        } else {
            self.history_pos = Some(pos + 1);
            self.input = self.history[pos + 1].clone();
            self.cursor = self.input.len();
        }
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use crate::tui::app::App;
    use crossterm::event::KeyCode;

    /// Regression: a bare `e` used to toggle the last card and swallow the
    /// first character of every message starting with "e".
    #[test]
    fn typing_e_into_empty_input_inserts_the_character() {
        let mut app = tool_app("e-key-types", 13);
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.input, "e", "bare e must type, not toggle a card");
        assert!(!card_expanded(&app, 13), "no card may collapse on typing");
    }

    /// The cursor is a byte offset, so one that lands mid-character panics
    /// every slice downstream. It must stay on a boundary for any mix of
    /// narrow, double-width and multi-byte text.
    fn assert_cursor_on_boundary(app: &App, context: &str) {
        let cursor = app.cursor;
        assert!(
            cursor <= app.input.len(),
            "{context}: cursor {cursor} past the end of input ({} bytes)",
            app.input.len()
        );
        assert!(
            app.input.is_char_boundary(cursor),
            "{context}: cursor {cursor} is mid-character in {:?}",
            app.input
        );
    }

    /// Type, walk and erase through mixed-width text: no stop may leave the
    /// cursor inside a character.
    #[test]
    fn cursor_stays_on_a_char_boundary_through_mixed_text() {
        let mut app = palette_app("cursor-boundary");
        for text in ["a", "ü", "日", "🎉", "日本語", "mixed ü 日 🎉 end"] {
            app.input.clear();
            app.cursor = 0;
            for ch in text.chars() {
                app.handle_key(key(KeyCode::Char(ch)));
            }
            assert_cursor_on_boundary(&app, &format!("after typing {text:?}"));
            assert_eq!(app.input, text, "typing {text:?} did not produce it");

            for _ in 0..text.chars().count() {
                app.handle_key(key(KeyCode::Left));
                assert_cursor_on_boundary(&app, &format!("moving left in {text:?}"));
            }
            for _ in 0..text.chars().count() {
                app.handle_key(key(KeyCode::Right));
                assert_cursor_on_boundary(&app, &format!("moving right in {text:?}"));
            }

            while app.cursor > 0 {
                app.handle_key(key(KeyCode::Backspace));
                assert_cursor_on_boundary(&app, &format!("backspacing {text:?}"));
            }
            assert!(
                app.input.is_empty(),
                "backspacing {text:?} left {:?}",
                app.input
            );
        }
    }

    /// Word deletion cuts at word boundaries, never inside a character.
    #[test]
    fn word_deletion_never_splits_a_character() {
        let mut app = palette_app("word-delete");
        for text in ["café café", "日本語 テキスト", "naïve 日本"] {
            app.input.clear();
            app.cursor = 0;
            for ch in text.chars() {
                app.handle_key(key(KeyCode::Char(ch)));
            }
            for _ in 0..text.chars().count() {
                app.handle_key(key(KeyCode::Backspace));
            }
            assert_cursor_on_boundary(&app, &format!("backspacing {text:?}"));
            assert!(app.input.is_empty(), "{:?} was not fully erased", app.input);
        }
    }

    /// Up/down keeps the column: on a wide-character line the cursor may still
    /// land past the shorter line's end, but never inside a character.
    #[test]
    fn line_motion_stays_on_a_char_boundary() {
        let mut app = palette_app("line-motion");
        app.input = "日本語のテキストです\nshort\nline three".to_string();
        app.cursor = 0;
        for _ in 0..10 {
            app.handle_key(key(KeyCode::Down));
            assert_cursor_on_boundary(&app, "moving down");
            app.handle_key(key(KeyCode::Up));
            assert_cursor_on_boundary(&app, "moving up");
        }
    }
}
