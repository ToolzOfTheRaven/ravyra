//! Wrapping, row mapping and highlight styling.

use crate::tui::chrome::theme;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;
use unicode_width::UnicodeWidthChar;

/// A cell position in the *virtual* transcript: `row` counts wrapped visual
/// rows from the top of the scrollback; `col` counts display cells within it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CellPos {
    pub(super) row: u16,
    pub(super) col: u16,
}

/// A mouse-selected span, stored as two cell positions so it stays anchored
/// to transcript text while scrolling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TextSelection {
    pub(super) start: CellPos,
    pub(super) end: CellPos,
}

/// State of an in-progress left-button drag. A press that never moves is a
/// click (card toggle / path copy), not a selection.
#[derive(Clone, Copy, Debug)]
pub(super) struct PendingDrag {
    pub(super) start: CellPos,
    pub(super) current: CellPos,
    pub(super) moved: bool,
}

/// State of an in-progress left-button drag on the conversation scrollbar.
/// `grab_offset` is the row inside the thumb where the pointer went down, so
/// the thumb moves with the pointer instead of snapping its top to the cursor.
///
/// The measured geometry rides along for the duration of the gesture: deriving
/// it per pointer event rebuilds the whole transcript at pointer rate, and a
/// drag cannot change the transcript's own height. `bar` is the scrollbar's
/// rect at measurement time, so a resize mid-drag is still detected.
#[derive(Clone, Copy, Debug)]
pub(super) struct PendingScrollbarDrag {
    pub(super) grab_offset: u16,
    pub(super) bar: Rect,
    pub(super) total_visual: u16,
    pub(super) view_height: u16,
}

/// One wrapped visual row, mapped back to its logical transcript line and
/// the inclusive cell range it covers there.
#[derive(Clone, Copy, Debug)]
pub(super) struct VisualRow {
    pub(super) line: usize,
    pub(super) start: usize,
    pub(super) end: usize,
}

/// Walk one line's spans, calling `emit` once per wrapped row with its
/// `(start, end)` cell offsets on the logical line.
///
/// This is the single source of truth for transcript wrapping: the
/// scroll-height math and the click/selection row map both go through it, so
/// they cannot disagree about where a row ends. Taking a callback instead of
/// returning a Vec lets the per-frame row count avoid allocating.
fn walk_wrapped_rows(line: &Line<'static>, width: usize, mut emit: impl FnMut(usize, usize)) {
    let width = width.max(1);
    let mut row_start = 0usize;
    let mut cell = 0usize;
    for span in &line.spans {
        for ch in span.content.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if ch_width > 0 && (cell - row_start) + ch_width > width {
                emit(row_start, cell);
                row_start = cell;
            }
            cell += ch_width;
        }
    }
    // Every line occupies at least one row, including an empty one.
    emit(row_start, cell.max(row_start));
}

/// Row boundaries of one logical line after wrapping.
fn wrap_line(line: &Line<'static>, width: u16) -> Vec<(usize, usize)> {
    let mut rows = Vec::new();
    walk_wrapped_rows(line, width.max(1) as usize, |start, end| {
        rows.push((start, end))
    });
    rows
}

/// Visual rows a single line occupies after wrapping.
fn visual_rows(line: &Line<'static>, width: u16) -> u16 {
    let mut rows = 0usize;
    walk_wrapped_rows(line, width.max(1) as usize, |_, _| rows += 1);
    u16::try_from(rows).unwrap_or(u16::MAX)
}

/// Total visual rows of a block of lines after word wrapping. Saturating:
/// a long session can pass 65535 rows, and wrapping there would either panic
/// in debug or silently rewind the scrollback in release.
pub(super) fn visual_line_count(lines: &[Line<'static>], width: u16) -> u16 {
    lines
        .iter()
        .map(|line| visual_rows(line, width))
        .fold(0u16, u16::saturating_add)
}

/// Map every logical transcript line to the wrapped visual rows it occupies.
/// Cell offsets are relative to the logical line, which is what selection
/// ranges and span splitting need.
pub(super) fn visual_rows_map(lines: &[Line<'static>], width: u16) -> Vec<VisualRow> {
    lines
        .iter()
        .enumerate()
        .flat_map(|(line_idx, line)| {
            wrap_line(line, width)
                .into_iter()
                .map(move |(start, end)| VisualRow {
                    line: line_idx,
                    start,
                    end,
                })
        })
        .collect()
}

/// Convert a visual-cell selection into merged cell ranges on logical lines.
fn selection_ranges(
    lines: &[Line<'static>],
    width: u16,
    selection: TextSelection,
) -> Vec<(usize, usize, usize)> {
    let rows = visual_rows_map(lines, width);
    if rows.is_empty() {
        return Vec::new();
    }
    let (start, end) = selection.ordered();
    let last = (rows.len() - 1) as u16;
    if start.row > last || end.row < start.row {
        return Vec::new();
    }
    let end_row = end.row.min(last);
    let mut ranges = Vec::new();
    for row_idx in start.row..=end_row {
        let row = rows[row_idx as usize];
        let row_len = row.end.saturating_sub(row.start);
        let from = if row_idx == start.row {
            row.start + (start.col as usize).min(row_len)
        } else {
            row.start
        };
        let to = if row_idx == end_row {
            // Inclusive of the cell under the pointer: releasing on the last
            // character of a word must copy it, the way every terminal does.
            row.start + ((end.col as usize) + 1).min(row_len)
        } else {
            row.end
        };
        if from < to {
            ranges.push((row.line, from, to));
        }
    }
    ranges.sort_by_key(|&(line, from, _)| (line, from));
    let mut merged: Vec<(usize, usize, usize)> = Vec::new();
    for (line, from, to) in ranges {
        if let Some(prev) = merged.last_mut()
            && prev.0 == line
            && from <= prev.2
        {
            prev.2 = prev.2.max(to);
            continue;
        }
        merged.push((line, from, to));
    }
    merged
}

/// Plain text covered by a selection, joined across logical lines so the
/// clipboard gets transcript text rather than rendering labels or gutters
/// duplicated at wrap boundaries.
pub(super) fn selection_text(
    lines: &[Line<'static>],
    width: u16,
    selection: TextSelection,
) -> String {
    selection_ranges(lines, width, selection)
        .into_iter()
        .map(|(line, from, to)| line_cell_text(&lines[line], from, to))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Full text of a line (spans concatenated) — the transcript's plain view.
pub(super) fn line_text(line: &Line<'static>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// A row with no visible text — the blank placeholder rows under images.
pub(super) fn is_blank_line(line: &Line<'static>) -> bool {
    line.spans.iter().all(|span| span.content.is_empty())
}

fn line_cell_text(line: &Line<'static>, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut cell = 0usize;
    for span in &line.spans {
        for ch in span.content.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cell + ch_width.max(1) > from && cell < to {
                out.push(ch);
            }
            cell += ch_width;
        }
    }
    out
}

/// Re-style selected cells without changing line contents, so scroll math
/// and click mapping stay identical to the unselected transcript.
pub(super) fn apply_selection(
    mut lines: Vec<Line<'static>>,
    width: u16,
    selection: Option<TextSelection>,
) -> Vec<Line<'static>> {
    let Some(selection) = selection else {
        return lines;
    };
    for (line, from, to) in selection_ranges(&lines, width, selection) {
        if let Some(line) = lines.get_mut(line) {
            *line = style_line_range(line, from, to);
        }
    }
    lines
}

fn style_line_range(line: &Line<'static>, from: usize, to: usize) -> Line<'static> {
    let mut out = line.clone();
    let mut spans = Vec::new();
    let mut cell = 0usize;
    for span in &line.spans {
        let mut piece = String::new();
        let mut selected: Option<bool> = None;
        for ch in span.content.chars() {
            let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            let is_selected = cell + ch_width.max(1) > from && cell < to;
            if let Some(prev) = selected
                && prev != is_selected
            {
                let style = if prev {
                    theme::selection_text()
                } else {
                    span.style
                };
                spans.push(Span::styled(std::mem::take(&mut piece), style));
            }
            selected = Some(is_selected);
            piece.push(ch);
            cell += ch_width;
        }
        if let Some(is_selected) = selected {
            let style = if is_selected {
                theme::selection_text()
            } else {
                span.style
            };
            spans.push(Span::styled(piece, style));
        }
    }
    out.spans = spans;
    out
}

impl CellPos {
    pub(super) fn key(self) -> (u16, u16) {
        (self.row, self.col)
    }
}

impl TextSelection {
    fn ordered(self) -> (CellPos, CellPos) {
        if self.start.key() <= self.end.key() {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::tui::app::testkit::*;
    use ratatui::style::Style;
    use ratatui::text::Line;
    use ratatui::text::Span;

    use unicode_width::UnicodeWidthStr;

    use crate::tui::app::model::TranscriptItem;
    use crate::tui::app::selection::visual_rows_map;
    /// Long transcript lines must wrap to the pane width instead of being
    /// truncated (design §3): every returned line fits, the owner map stays
    /// parallel, and no words are lost across the wraps.
    #[test]
    fn long_lines_wrap_to_the_pane_width_without_losing_text() {
        let mut app = seeded_app();
        app.transcript.push(TranscriptItem::Assistant {
            content: "alpha ".repeat(40).trim_end().to_string(),
            cancelled: false,
            thinking_open: false,
        });
        let (lines, owners) = app.chat_lines(20);
        assert_eq!(lines.len(), owners.len(), "owners stay parallel to lines");

        let cells_of = |line: &Line| -> usize {
            line.spans
                .iter()
                .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
                .sum()
        };
        assert!(
            lines.iter().all(|line| cells_of(line) <= 20),
            "no wrapped line may exceed the pane width"
        );

        let alpha_lines = lines
            .iter()
            .filter(|line| line.spans.iter().any(|span| span.content.contains("alpha")))
            .count();
        assert!(
            alpha_lines > 1,
            "the long assistant line must wrap across rows"
        );

        let words: Vec<String> = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .flat_map(|span| span.content.split_whitespace().map(str::to_string))
            .collect();
        assert_eq!(
            words.iter().filter(|word| *word == "alpha").count(),
            40,
            "wrapping drops break whitespace, never words"
        );
    }

    /// Wide glyphs (emoji, CJK) occupy two display cells; the wrap estimate
    /// must count cells so scroll math matches what ratatui draws.
    #[test]
    fn visual_rows_counts_display_cells_not_chars() {
        let wide = Line::from("😏😏😏"); // 3 emoji = 6 cells
        assert_eq!(visual_rows(&wide, 5), 2, "6 cells at width 5 need 2 rows");

        let narrow = Line::from("hello");
        assert_eq!(visual_rows(&narrow, 10), 1);

        let empty = Line::from("");
        assert_eq!(visual_rows(&empty, 10), 1, "even an empty line is one row");
    }

    /// The scroll height and the click/selection row map must count the same
    /// number of rows for the same lines, or clicks land on the wrong row
    /// once the transcript wraps.
    #[test]
    fn scroll_height_and_row_map_agree_on_wrapped_lines() {
        let lines = vec![
            Line::from("a short line"),
            Line::from(vec![
                Span::raw("bold "),
                Span::styled("😏😏", Style::default()),
                Span::raw(" trailing emoji"),
            ]),
            Line::from(""),
            Line::from("漢字を二倍の幅で扱う行"),
        ];
        for width in [1u16, 3, 7, 12, 40] {
            let counted: u16 = lines.iter().map(|line| visual_rows(line, width)).sum();
            let mapped = visual_rows_map(&lines, width).len() as u16;
            assert_eq!(
                counted, mapped,
                "width {width}: scroll math and row map disagree"
            );
        }
    }
}
