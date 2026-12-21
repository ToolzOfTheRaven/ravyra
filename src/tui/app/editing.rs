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
}
