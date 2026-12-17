//! Shared single-line text field for the modal dialogs.
//!
//! `ModelDialog` and `OnboardingForm` both need an editable string with a
//! character-accurate cursor. The cursor logic used to exist only in the model
//! dialog, which left onboarding append-only: you could not fix a typo in the
//! middle of your name and could not position the cursor in the 80-char
//! `interests` field at all. This module is the one implementation both use.
//!
//! The cursor is a *character* index, not a byte offset. `String::insert` and
//! `String::remove` need bytes, so every mutation goes through
//! [`char_byte_offset`] — otherwise a multi-byte character (é, ♥, an emoji)
//! would panic or split mid-codepoint.

/// Byte offset of the `idx`-th character in `s`, or the end when past it.
fn char_byte_offset(s: &str, idx: usize) -> usize {
    s.char_indices().nth(idx).map_or(s.len(), |(i, _)| i)
}

/// One editable string with a character cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextField {
    buffer: String,
    /// Character index of the cursor, `0..=chars().count()`.
    cursor: usize,
    max_len: usize,
    /// Restrict input to 0-9 (the age field).
    digits_only: bool,
}

impl TextField {
    /// New field restricted to digits when `digits_only`.
    pub fn with_digits(value: &str, max_len: usize, digits_only: bool) -> Self {
        let mut buffer = value.chars().take(max_len).collect::<String>();
        if digits_only {
            buffer.retain(|c| c.is_ascii_digit());
        }
        let cursor = buffer.chars().count();
        Self {
            buffer,
            cursor,
            max_len,
            digits_only,
        }
    }

    /// Current contents.
    pub fn value(&self) -> &str {
        &self.buffer
    }

    /// Trimmed contents — what most forms actually store.
    pub fn trimmed(&self) -> &str {
        self.buffer.trim()
    }

    /// Cursor position as a character index.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Insert `c` at the cursor. Returns false when the field refuses it
    /// (digits-only, or already at `max_len`).
    pub fn insert(&mut self, c: char) -> bool {
        if self.digits_only && !c.is_ascii_digit() {
            return false;
        }
        if self.buffer.chars().count() >= self.max_len {
            return false;
        }
        let idx = char_byte_offset(&self.buffer, self.cursor);
        self.buffer.insert(idx, c);
        self.cursor += 1;
        true
    }

    /// Delete the character before the cursor; false if already at the start.
    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let idx = char_byte_offset(&self.buffer, self.cursor - 1);
        self.buffer.remove(idx);
        self.cursor -= 1;
        true
    }

    /// Delete the character under the cursor; false if already at the end.
    pub fn delete(&mut self) -> bool {
        let idx = char_byte_offset(&self.buffer, self.cursor);
        if idx >= self.buffer.len() {
            return false;
        }
        self.buffer.remove(idx);
        true
    }

    /// Move the cursor by `delta` characters, clamped to both ends.
    pub fn move_cursor(&mut self, delta: isize) {
        let len = self.buffer.chars().count() as isize;
        self.cursor = (self.cursor as isize + delta).clamp(0, len) as usize;
    }

    /// Jump to the start (`Home`) or the end (`End`) of the field.
    pub fn set_cursor(&mut self, target: usize) {
        self.cursor = target.min(self.buffer.chars().count());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserts_at_the_cursor_not_the_end() {
        let mut f = TextField::with_digits("ac", 10, false);
        f.move_cursor(-1); // between a and c
        assert!(f.insert('b'));
        assert_eq!(f.value(), "abc");
        assert_eq!(f.cursor(), 2);
    }

    /// `with_digits` places the cursor at the end, so move it first.
    #[test]
    fn backspace_removes_before_the_cursor() {
        let mut f = TextField::with_digits("abc", 10, false);
        f.set_cursor(2); // before 'c'
        assert!(f.backspace());
        assert_eq!(f.value(), "ac");
        assert_eq!(f.cursor(), 1);
    }

    #[test]
    fn delete_removes_under_the_cursor() {
        let mut f = TextField::with_digits("abc", 10, false);
        f.set_cursor(0);
        assert!(f.delete());
        assert_eq!(f.value(), "bc");
    }

    #[test]
    fn backspace_at_start_and_delete_at_end_are_noops() {
        let mut f = TextField::with_digits("ab", 10, false);
        f.set_cursor(0);
        assert!(!f.backspace());
        assert_eq!(f.value(), "ab");
        f.set_cursor(usize::MAX);
        assert!(!f.delete());
        assert_eq!(f.value(), "ab");
    }

    #[test]
    fn home_and_end_move_the_cursor() {
        let mut f = TextField::with_digits("hello", 10, false);
        f.set_cursor(0);
        assert_eq!(f.cursor(), 0);
        f.set_cursor(usize::MAX);
        assert_eq!(f.cursor(), 5);
        // Past the end clamps rather than overflowing.
        f.set_cursor(999);
        assert_eq!(f.cursor(), 5);
    }

    #[test]
    fn digits_only_rejects_letters() {
        let mut f = TextField::with_digits("", 3, true);
        assert!(f.insert('3'));
        assert!(!f.insert('a'));
        assert_eq!(f.value(), "3");
    }

    #[test]
    fn max_len_is_enforced() {
        let mut f = TextField::with_digits("", 3, false);
        for c in "abcdef".chars() {
            f.insert(c);
        }
        assert_eq!(f.value(), "abc");
    }

    /// The reason the cursor is a char index: multi-byte input must not panic
    /// or split a codepoint.
    #[test]
    fn multibyte_characters_survive_editing() {
        let mut f = TextField::with_digits("héllo", 20, false);
        f.set_cursor(0);
        assert!(f.insert('♥'));
        assert_eq!(f.value(), "♥héllo");
        // Backspace over the heart removes exactly one char, not one byte.
        assert!(f.backspace());
        assert_eq!(f.value(), "héllo");
        // Deleting the accented char keeps the rest intact.
        f.set_cursor(1);
        assert!(f.delete());
        assert_eq!(f.value(), "hllo");
        // Cursor arithmetic stays in characters even with multibyte content.
        let mut g = TextField::with_digits("äöü", 20, false);
        g.set_cursor(0);
        g.move_cursor(2);
        assert_eq!(g.cursor(), 2);
        assert!(g.insert('x'));
        assert_eq!(g.value(), "äöxü");
    }

    #[test]
    fn trimmed_works_on_whitespace() {
        let f = TextField::with_digits("   ", 10, false);
        assert_eq!(f.trimmed(), "");
        let g = TextField::with_digits(" Alex ", 10, false);
        assert_eq!(g.trimmed(), "Alex");
    }
}
