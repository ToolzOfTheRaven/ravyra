//! Span-aware word wrapping for transcript lines.
//!
//! The chat viewport draws plain `Line`s through a `Paragraph` without
//! `.wrap()`, so ratatui would truncate anything wider than the pane. Every
//! transcript line is therefore wrapped *before* drawing: [`wrap_line_hanging`]
//! splits an oversized line at word boundaries, hard-splitting at character
//! boundaries when a single word exceeds the width. Span styles and display
//! cells (CJK/emoji count as two) survive the split, and every returned line
//! fits `width` — which keeps the scroll math and selection mapping (one
//! visual row per line) consistent with what is drawn.
//!
//! It also implements the hanging indent: the line's leading prefix (gutter
//! bar, quote bar, list marker — `line` must already start with it) is
//! repeated at the start of every continuation line, so wrapped text aligns
//! under the paragraph's first line instead of drifting to column 0.

use std::mem;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Wrap `line` to at most `width` display cells with a hanging indent: every
/// continuation line starts with a
/// clone of `prefix`, and all lines (prefix included) fit `width`.
///
/// Breaking happens between words; whitespace at a break point is dropped (no
/// trailing spaces), a word wider than `width` is hard-split at character
/// boundaries, and wide characters never straddle the edge. `line` is expected
/// to already start with `prefix` (the gutter/quote/marker spans it was built
/// with); the prefix is only *repeated* on wrapped continuation lines. A line
/// that already fits is returned untouched.
pub fn wrap_line_hanging(
    line: Line<'static>,
    width: u16,
    prefix: &[Span<'static>],
) -> Vec<Line<'static>> {
    let line = expand_tabs(line);
    let width = width.max(1) as usize;
    let total: usize = line_width(&line);
    if total <= width {
        return vec![line];
    }
    let prefix_cells: usize = prefix.iter().map(|span| cell_width(span)).sum();
    let mut layout = Layout::new(width, prefix.to_vec(), prefix_cells);
    for chunk in chunks_of(&line) {
        if chunk.space {
            layout.feed_space(chunk.text, chunk.style, chunk.cells);
        } else {
            layout.feed_word(chunk.text, chunk.style, chunk.cells);
        }
    }
    layout.finish()
}

fn line_width(line: &Line<'_>) -> usize {
    line.spans.iter().map(|span| cell_width(span)).sum()
}

fn cell_width(span: &Span<'_>) -> usize {
    UnicodeWidthStr::width(span.content.as_ref())
}

/// Columns per tab stop.
const TAB_STOP: usize = 4;

/// Expand tabs to spaces at the next tab stop, before any width is measured.
///
/// A tab has no display width — `UnicodeWidthChar::width` of one is `None`, so
/// every `unwrap_or(0)` in this module scores it as zero cells. Ratatui writes
/// it into a cell and the next character lands on that same cell, overwriting
/// it: `"tab\there"` reached the screen as `"tabhere"`, silently merging two
/// words. Tool output is full of tabs (cargo, ls columns, Makefiles, Go), so
/// this is not an edge case.
fn expand_tabs(line: Line<'static>) -> Line<'static> {
    if !line.spans.iter().any(|span| span.content.contains('\t')) {
        return line;
    }
    let mut column = 0usize;
    let spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|span| {
            if !span.content.contains('\t') {
                column += UnicodeWidthStr::width(span.content.as_ref());
                return span;
            }
            let mut text = String::with_capacity(span.content.len());
            for ch in span.content.chars() {
                if ch == '\t' {
                    let pad = TAB_STOP - (column % TAB_STOP);
                    text.push_str(&" ".repeat(pad));
                    column += pad;
                } else {
                    text.push(ch);
                    column += UnicodeWidthChar::width(ch).unwrap_or(0);
                }
            }
            Span::styled(text, span.style)
        })
        .collect();
    Line::from(spans)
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
    /// Hanging-indent prefix repeated on every continuation line.
    prefix: Vec<Span<'static>>,
    prefix_cells: usize,
}

impl Layout {
    fn new(width: usize, prefix: Vec<Span<'static>>, prefix_cells: usize) -> Self {
        Self {
            width,
            out: Vec::new(),
            current: Vec::new(),
            current_cells: 0,
            pending_space: Vec::new(),
            pending_space_cells: 0,
            pending_word: Vec::new(),
            pending_word_cells: 0,
            prefix,
            prefix_cells,
        }
    }

    /// Flush the current line to the output and start a continuation line
    /// seeded with the hanging prefix. No-op on an empty current line.
    fn push_line(&mut self) {
        if self.current.is_empty() {
            return;
        }
        self.out.push(Line::from(mem::take(&mut self.current)));
        self.current_cells = 0;
        self.current.extend(self.prefix.iter().cloned());
        self.current_cells = self.prefix_cells;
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
        self.push_line();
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
                    self.push_line();
                }
                let room = self.width.saturating_sub(self.current_cells);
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
    use super::*;

    /// Plain wrap (no hanging prefix) — the prefix-less call shape.
    fn wrap(line: Line<'static>, width: u16) -> Vec<Line<'static>> {
        wrap_line_hanging(line, width, &[])
    }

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
        let wrapped = wrap(line, 20);
        assert_eq!(texts(&wrapped), vec!["hi there"]);
    }

    #[test]
    fn words_break_at_whitespace_not_mid_word() {
        let wrapped = wrap(Line::from("the quick brown fox"), 10);
        assert_eq!(texts(&wrapped), vec!["the quick", "brown fox"]);
    }

    #[test]
    fn words_wider_than_the_pane_hard_split() {
        let wrapped = wrap(Line::from("abcdefgh"), 3);
        assert_eq!(texts(&wrapped), vec!["abc", "def", "gh"]);
    }

    #[test]
    fn wide_chars_never_straddle_the_edge() {
        let wrapped = wrap(Line::from("漢abc漢"), 5);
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
        let wrapped = wrap(line.clone(), 20);
        assert_eq!(wrapped.len(), 1);
        assert_eq!(wrapped[0].spans.len(), 2);
        // Must break: the split falls between the style runs, styles intact.
        let wrapped = wrap(line, 3);
        assert_eq!(texts(&wrapped), vec!["foo", "bar"]);
        assert_eq!(wrapped[0].spans[0].style, red);
        assert_eq!(wrapped[1].spans[0].style, Style::new());
    }

    #[test]
    fn blank_and_whitespace_only_lines_stay_one_row() {
        assert_eq!(wrap(Line::from(""), 5).len(), 1);
        let wrapped = wrap(Line::from("        "), 5);
        assert_eq!(texts(&wrapped), vec![""]);
    }

    #[test]
    fn leading_indent_survives_on_the_first_row() {
        let wrapped = wrap(Line::from("    indented code line"), 12);
        assert_eq!(texts(&wrapped), vec!["    indented", "code line"]);
    }

    #[test]
    fn no_wrapped_line_exceeds_the_pane_width_or_trails_spaces() {
        let wrapped = wrap(Line::from("word ".repeat(40)), 13);
        assert!(cells_of(&wrapped).iter().all(|cells| *cells <= 13));
        assert!(wrapped.iter().all(|line| !text_of(line).ends_with(' ')));
    }

    #[test]
    fn a_two_cell_char_at_width_one_overflows_but_terminates() {
        let wrapped = wrap(Line::from("漢"), 1);
        assert_eq!(texts(&wrapped), vec!["漢"]);
    }

    fn gutter() -> Vec<Span<'static>> {
        vec![Span::raw("   │ ")]
    }

    #[test]
    fn hanging_indent_repeats_the_prefix_on_continuation_lines() {
        let line = Line::from(vec![
            Span::raw("   │ "),
            Span::raw("Now let me also do a headless logic test that wraps around"),
        ]);
        let wrapped = wrap_line_hanging(line, 24, &gutter());
        assert!(wrapped.len() > 1);
        // First line keeps the caller's spans; continuations repeat the prefix.
        for rendered in &wrapped {
            assert!(text_of(rendered).starts_with("   │ "));
        }
        // No line exceeds the pane, and continuation text aligns under text.
        assert!(cells_of(&wrapped).iter().all(|cells| *cells <= 24));
        assert_eq!(texts(&wrapped)[1], "   │ a headless logic");
    }

    #[test]
    fn hanging_indent_keeps_the_prefix_style() {
        let style = Style::new().blue();
        let line = Line::from(vec![
            Span::styled("   │ ".to_string(), style),
            Span::raw("word1 word2 word3"),
        ]);
        let prefix = vec![Span::styled("   │ ".to_string(), style)];
        let wrapped = wrap_line_hanging(line, 10, &prefix);
        assert!(wrapped.len() > 1);
        for rendered in &wrapped {
            assert_eq!(rendered.spans[0].style, style);
        }
    }

    #[test]
    fn hanging_indent_passes_through_lines_that_already_fit() {
        let line = Line::from(vec![Span::raw("   │ "), Span::raw("short")]);
        let wrapped = wrap_line_hanging(line.clone(), 40, &gutter());
        assert_eq!(wrapped, vec![line]);
    }

    #[test]
    fn hanging_indent_with_a_prefix_wider_than_the_terminates() {
        let line = Line::from(vec![Span::raw("      │ "), Span::raw("word")]);
        let wrapped = wrap_line_hanging(line, 3, &gutter());
        assert!(cells_of(&wrapped).iter().all(|cells| *cells <= 6));
    }
}
