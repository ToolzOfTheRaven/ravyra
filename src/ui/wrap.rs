//! Span-aware word wrapping for transcript lines.
//!
//! The chat viewport draws plain `Line`s through a `Paragraph` without
//! `.wrap()`, so ratatui would truncate anything wider than the pane. Every
//! transcript line is therefore wrapped *before* drawing: [`wrap_line`] splits
//! an oversized line at word boundaries, hard-splitting at character
//! boundaries when a single word exceeds the width. Span styles and display
//! cells (CJK/emoji count as two) survive the split, and every returned line
//! fits `width` — which keeps the scroll math and selection mapping (one
//! visual row per line) consistent with what is drawn.

use std::mem;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Wrap `line` to at most `width` display cells, returning one or more lines.
///
/// Breaking happens between words; whitespace at a break point is dropped (no
/// trailing spaces), a word wider than `width` is hard-split at character
/// boundaries, and wide characters never straddle the edge. A line that
/// already fits is returned untouched.
pub fn wrap_line(line: Line<'static>, width: u16) -> Vec<Line<'static>> {
    let width = width.max(1) as usize;
    let total: usize = line
        .spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    if total <= width {
        return vec![line];
    }
    let mut layout = Layout::new(width);
    for chunk in chunks_of(&line) {
        if chunk.space {
            layout.feed_space(chunk.text, chunk.style, chunk.cells);
        } else {
            layout.feed_word(chunk.text, chunk.style, chunk.cells);
        }
    }
    layout.finish()
}

/// One layout unit of a line: a run of whitespace (`space == true`) or of
/// non-whitespace, cut wherever the span style changes.
struct Chunk {
    text: String,
    cells: usize,
    style: Style,
    space: bool,
}

/// Flatten a line into word/whitespace chunks, one per style run.
fn chunks_of(line: &Line<'_>) -> Vec<Chunk> {
    let mut chunks: Vec<Chunk> = Vec::new();
    for span in &line.spans {
        let mut text = String::new();
        let mut cells = 0usize;
        let mut space = false;
        for ch in span.content.chars() {
            let is_space = ch.is_whitespace();
            if !text.is_empty() && is_space != space {
                chunks.push(Chunk {
                    text: mem::take(&mut text),
                    cells,
                    style: span.style,
                    space,
                });
                cells = 0;
            }
            space = is_space;
            text.push(ch);
            cells += UnicodeWidthChar::width(ch).unwrap_or(0);
        }
        if !text.is_empty() {
            chunks.push(Chunk {
                text,
                cells,
                style: span.style,
                space,
            });
        }
    }
    chunks
}

/// Incremental layout state. Whitespace and the in-progress word are buffered
/// so a break point is only chosen once the next word is known — words may
/// span several style runs, so they merge for fitting but keep per-run styles.
struct Layout {
    width: usize,
    out: Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    current_cells: usize,
    pending_space: Vec<Span<'static>>,
    pending_space_cells: usize,
    pending_word: Vec<(String, Style)>,
    pending_word_cells: usize,
}

impl Layout {
    fn new(width: usize) -> Self {
        Self {
            width,
            out: Vec::new(),
            current: Vec::new(),
            current_cells: 0,
            pending_space: Vec::new(),
            pending_space_cells: 0,
            pending_word: Vec::new(),
            pending_word_cells: 0,
        }
    }

    /// A style run of the current word — buffered until whitespace or the end
    /// of the line completes it.
    fn feed_word(&mut self, text: String, style: Style, cells: usize) {
        self.pending_word.push((text, style));
        self.pending_word_cells += cells;
    }

    /// Whitespace closes the pending word and is itself buffered: it is
    /// committed only when the next word fits, so breaks never trail spaces.
    fn feed_space(&mut self, text: String, style: Style, cells: usize) {
        self.place_pending_word();
        self.pending_space.push(Span::styled(text, style));
        self.pending_space_cells += cells;
    }

    /// End of the logical line: place the last word and flush. An entirely
    /// blank line stays one empty row.
    fn finish(mut self) -> Vec<Line<'static>> {
        self.place_pending_word();
        if !self.current.is_empty() {
            self.out.push(Line::from(self.current));
        } else if self.out.is_empty() {
            self.out.push(Line::from(""));
        }
        self.out
    }

    /// Commit the buffered word to the current line, breaking first when it
    /// does not fit; a word wider than the pane is split at characters.
    fn place_pending_word(&mut self) {
        if self.pending_word.is_empty() {
            return;
        }
        let pieces = mem::take(&mut self.pending_word);
        let cells = mem::take(&mut self.pending_word_cells);
        if self.current_cells + self.pending_space_cells + cells <= self.width {
            self.current.append(&mut self.pending_space);
            self.current_cells += self.pending_space_cells;
            self.pending_space_cells = 0;
            for (text, style) in pieces {
                self.current.push(Span::styled(text, style));
            }
            self.current_cells += cells;
            return;
        }
        // Break: flush the current line and drop the buffered whitespace.
        if !self.current.is_empty() {
            self.out.push(Line::from(mem::take(&mut self.current)));
            self.current_cells = 0;
        }
        self.pending_space.clear();
        self.pending_space_cells = 0;
        self.place_at_break(pieces);
    }

    /// Place a word on fresh line(s), splitting it at character boundaries
    /// and flushing each full line. Never leaves a line over `width`, except
    /// the degenerate width-1 pane meeting a two-cell character.
    fn place_at_break(&mut self, pieces: Vec<(String, Style)>) {
        for (text, style) in pieces {
            let mut text = text;
            while !text.is_empty() {
                if self.current_cells >= self.width {
                    self.out.push(Line::from(mem::take(&mut self.current)));
                    self.current_cells = 0;
                }
                let room = self.width - self.current_cells;
                let (take, take_cells) = split_by_cells(&text, room);
                let cut = take.len();
                self.current.push(Span::styled(take, style));
                self.current_cells += take_cells;
                text = text[cut..].to_string();
            }
        }
    }
}

/// Split `text` after as many whole characters as fit into `width` cells;
/// returns the taken prefix and its cell width. The first character is always
/// taken, so the caller always makes progress.
fn split_by_cells(text: &str, width: usize) -> (String, usize) {
    let mut piece = String::new();
    let mut cells = 0usize;
    for ch in text.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if !piece.is_empty() && cells + ch_width > width {
            break;
        }
        piece.push(ch);
        cells += ch_width;
    }
    (piece, cells)
}

#[cfg(test)]
mod tests {
    use ratatui::prelude::Stylize;

    use super::*;

    fn text_of(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn texts(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(text_of).collect()
    }

    fn cells_of(lines: &[Line<'static>]) -> Vec<usize> {
        lines
            .iter()
            .map(|line| UnicodeWidthStr::width(text_of(line).as_str()))
            .collect()
    }

    #[test]
    fn short_lines_pass_through_untouched() {
        let line = Line::from(vec![Span::raw("hi"), Span::raw(" there")]);
        let wrapped = wrap_line(line, 20);
        assert_eq!(texts(&wrapped), vec!["hi there"]);
    }

    #[test]
    fn words_break_at_whitespace_not_mid_word() {
        let wrapped = wrap_line(Line::from("the quick brown fox"), 10);
        assert_eq!(texts(&wrapped), vec!["the quick", "brown fox"]);
    }

    #[test]
    fn words_wider_than_the_pane_hard_split() {
        let wrapped = wrap_line(Line::from("abcdefgh"), 3);
        assert_eq!(texts(&wrapped), vec!["abc", "def", "gh"]);
    }

    #[test]
    fn wide_chars_never_straddle_the_edge() {
        let wrapped = wrap_line(Line::from("漢abc漢"), 5);
        assert_eq!(texts(&wrapped), vec!["漢abc", "漢"]);
        assert!(cells_of(&wrapped).iter().all(|cells| *cells <= 5));
    }

    #[test]
    fn a_word_spanning_two_styles_is_not_broken_between_them() {
        let red = Style::new().red();
        let line = Line::from(vec![
            Span::styled("foo".to_string(), red),
            Span::styled("bar".to_string(), Style::new()),
        ]);
        // Fits: one unbroken word, both styles kept.
        let wrapped = wrap_line(line.clone(), 20);
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].spans.len(), 2);
        // Must break: the split falls between the style runs, styles intact.
        let wrapped = wrap_line(line, 3);
        assert_eq!(texts(&wrapped), vec!["foo", "bar"]);
        assert_eq!(wrapped[0].spans[0].style, red);
        assert_eq!(wrapped[1].spans[0].style, Style::new());
    }

    #[test]
    fn blank_and_whitespace_only_lines_stay_one_row() {
        assert_eq!(wrap_line(Line::from(""), 5).len(), 1);
        let wrapped = wrap_line(Line::from("        "), 5);
        assert_eq!(texts(&wrapped), vec![""]);
    }

    #[test]
    fn leading_indent_survives_on_the_first_row() {
        let wrapped = wrap_line(Line::from("    indented code line"), 12);
        assert_eq!(texts(&wrapped), vec!["    indented", "code line"]);
    }

    #[test]
    fn no_wrapped_line_exceeds_the_pane_width_or_trails_spaces() {
        let wrapped = wrap_line(Line::from("word ".repeat(40)), 13);
        assert!(cells_of(&wrapped).iter().all(|cells| *cells <= 13));
        assert!(wrapped.iter().all(|line| !text_of(line).ends_with(' ')));
    }

    #[test]
    fn a_two_cell_char_at_width_one_overflows_but_terminates() {
        let wrapped = wrap_line(Line::from("漢"), 1);
        assert_eq!(texts(&wrapped), vec!["漢"]);
    }
}
