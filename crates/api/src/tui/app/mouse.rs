//! Pointer and wheel: drag-select, click routing, scrolling.

use crate::tui::chrome::glyphs;
use crate::tui::chrome::widgets::{self, chat_inner_width};
use ratatui::text::Line;

use super::App;
use super::clipboard::{copy_to_clipboard, looks_like_path};
use super::model::TranscriptItem;
use super::selection::{CellPos, PendingDrag, TextSelection, selection_text, visual_rows_map};
impl App {
    /// Begin a mouse interaction. A press starts a potential selection; a
    /// press that is released without moving is dispatched as a click.
    pub fn handle_mouse_down(&mut self, x: u16, y: u16) {
        let pill = widgets::follow_pill_rect(self.chat_area);
        if x >= pill.x && x < pill.right() && y >= pill.y && y < pill.bottom() {
            self.auto_scroll = true;
            self.new_output = false;
            self.pending_drag = None;
            return;
        }
        if let Some(cell) = self.mouse_cell(x, y, false) {
            self.selection = None;
            self.pending_drag = Some(PendingDrag {
                start: cell,
                current: cell,
                moved: false,
            });
        }
    }

    /// Extend the selection while the left button is held. Coordinates
    /// outside the viewport are clamped so dragging past an edge still works.
    pub fn handle_mouse_drag(&mut self, x: u16, y: u16) {
        let Some(drag) = self.pending_drag else {
            return;
        };
        let Some(cell) = self.mouse_cell(x, y, true) else {
            return;
        };
        let moved = drag.moved || cell != drag.start;
        self.pending_drag = Some(PendingDrag {
            current: cell,
            moved,
            ..drag
        });
        self.selection = Some(TextSelection {
            start: drag.start,
            end: cell,
        });
    }

    /// Finish a drag: copy the highlighted text. A no-movement press keeps
    /// the old click behavior (tool cards, click-to-copy paths).
    pub fn handle_mouse_up(&mut self, x: u16, y: u16) {
        let Some(drag) = self.pending_drag.take() else {
            return;
        };
        let end = self.mouse_cell(x, y, true).unwrap_or(drag.current);
        if !drag.moved && end == drag.start {
            self.selection = None;
            self.handle_click_cell(drag.start);
            return;
        }
        let selection = TextSelection {
            start: drag.start,
            end,
        };
        self.selection = Some(selection);
        let width = chat_inner_width(self.chat_area);
        let (lines, _) = self.chat_lines(width);
        let text = selection_text(&lines, width, selection);
        if !text.is_empty() {
            let _ = copy_to_clipboard(&text);
        }
    }

    /// Map a screen point to a virtual transcript cell. With `clamp`, points
    /// outside the viewport snap to the nearest visible cell (drag release).
    fn mouse_cell(&self, x: u16, y: u16, clamp: bool) -> Option<CellPos> {
        // Measured against the text box, not the pane: the border and the inset
        // are cells too, so counting from the pane edge put every column one
        // cell left of the glyph the user actually clicked.
        let text = widgets::chat_text_rect(self.chat_area);
        if text.width < 2 || text.height < 2 {
            return None;
        }
        let right = text.right(); // exclusive
        let bottom = text.bottom(); // exclusive
        if !clamp && (x < text.x || y < text.y || x >= right || y >= bottom) {
            return None;
        }
        Some(CellPos {
            row: (y.clamp(text.y, bottom - 1) - text.y).saturating_add(self.view_scroll),
            col: x.clamp(text.x, right - 1) - text.x,
        })
    }

    /// Route a no-drag click to the tool card or path under the pointer.
    fn handle_click_cell(&mut self, cell: CellPos) {
        let width = chat_inner_width(self.chat_area);
        let (lines, owners) = self.chat_lines(width);
        let rows = visual_rows_map(&lines, width);
        let Some(row) = rows.get(cell.row as usize) else {
            return;
        };
        match owners.get(row.line).copied().flatten() {
            Some(id) => self.toggle_card(id),
            None => self.maybe_copy_path(&lines[row.line]),
        }
    }

    /// Wheel routing (§2): over the input pane pages editor history,
    /// anywhere else it scrolls the transcript scrollback.
    pub fn handle_wheel(&mut self, row: u16, up: bool) {
        // An open preview overlay owns the wheel: it scrolls the file view.
        if let Some(mut overlay) = self.preview.take() {
            overlay.scroll_wheel(if up { -1 } else { 1 });
            self.preview = Some(overlay);
            return;
        }
        if row >= self.input_area.y && row < self.input_area.bottom() {
            if up {
                self.history_prev();
            } else {
                self.history_next();
            }
            return;
        }
        if up {
            self.scroll_to(self.scroll.saturating_sub(self.wheel_step()));
            return;
        }
        self.scroll_to(self.scroll.saturating_add(self.wheel_step()));
    }

    /// Rows one wheel notch moves. Derived from the pane height so the same
    /// gesture scrolls a similar fraction of the screen on a laptop and on a
    /// tall window, instead of a fixed three rows everywhere.
    pub(super) fn wheel_step(&self) -> u16 {
        let inner = self.chat_area.height.saturating_sub(2);
        (inner / 8).clamp(2, 6)
    }

    /// Click-to-open (§2): a line that is nothing but a filesystem path gets
    /// copied to the system clipboard — the TUI cannot spawn an editor.
    fn maybe_copy_path(&mut self, line: &Line<'static>) {
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        let text = text.trim();
        if !looks_like_path(text) {
            return;
        }
        if copy_to_clipboard(text) {
            self.transcript
                .push(TranscriptItem::Note(format!("{} {text}", glyphs::copied())));
        } else {
            self.transcript.push(TranscriptItem::Note(format!(
                "{} {text} (no clipboard tool found)",
                glyphs::link()
            )));
        }
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;
    use ratatui::text::Line;

    use crate::tui::app::model::TranscriptItem;
    use crate::tui::app::selection::{
        CellPos, TextSelection, apply_selection, line_text, selection_text,
    };
    use crate::tui::chrome::{theme, widgets};
    use unicode_width::UnicodeWidthStr;

    use super::App;

    /// Width the frame wraps the transcript at. Every drag below measures
    /// against this, so a change to the pane's chrome cannot silently change
    /// what a selection means.
    fn chat_width(app: &App) -> u16 {
        widgets::chat_inner_width(app.chat_area)
    }

    /// Terminal column the user's message text starts on: the chat's text box
    /// (border plus inset), then the `[name] ★ > ` label. Measured in display
    /// cells, not chars — a wide glyph in the label shifts everything after it.
    fn user_text_col(app: &App) -> u16 {
        widgets::chat_text_rect(app.chat_area).x
            + UnicodeWidthStr::width(app.user_label_prefix().as_str()) as u16
    }

    /// Render one frame and return the cells of the first transcript row, as
    /// `(x, symbol)`. Screen coordinates for a drag come from here, never from
    /// the app's own arithmetic: that is what lets a test catch drift between
    /// what is drawn and what a pointer maps back to.
    fn rendered_text_row(
        app: &mut App,
        w: u16,
        h: u16,
    ) -> (ratatui::layout::Rect, Vec<(u16, String)>) {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        let text = widgets::chat_text_rect(app.chat_area);
        let cells = rendered_symbols(terminal.current_buffer_mut(), text.y, text.x, text.right())
            .into_iter()
            .map(|(x, s)| (x, s.to_string()))
            .collect();
        (text, cells)
    }

    #[test]
    fn mouse_drag_highlights_and_collects_transcript_text() {
        let mut app = mouse_app("mouse-drag");
        // The drag covers "hello": the first five cells after the label.
        let first = user_text_col(&app);
        let row = widgets::chat_text_rect(app.chat_area).y;
        app.handle_mouse_down(first, row);
        app.handle_mouse_drag(first + 4, row);
        assert!(app.selection.is_some(), "drag must create a selection");

        let width = chat_width(&app);
        let (lines, _) = app.chat_lines(width);
        let decorated = apply_selection(lines.clone(), width, app.selection);
        assert!(
            line_text(&decorated[0]).contains("hello"),
            "selection must not change line contents"
        );
        assert!(
            decorated[0].spans.iter().any(|span| {
                span.content.as_ref() == "hello" && span.style == theme::selection_text()
            }),
            "selected text must be visibly highlighted"
        );

        // Release on the word's last cell: the drag is inclusive of it.
        app.handle_mouse_up(first + 4, row);
        let (lines, _) = app.chat_lines(width);
        assert_eq!(
            selection_text(
                &lines,
                width,
                app.selection.expect("selection survives release")
            ),
            "hello"
        );
    }

    #[test]
    fn mouse_drag_backwards_selects_the_same_text() {
        let mut app = mouse_app("mouse-drag-backwards");
        let first = user_text_col(&app);
        let row = widgets::chat_text_rect(app.chat_area).y;
        app.handle_mouse_down(first + 4, row);
        app.handle_mouse_drag(first, row);
        app.handle_mouse_up(first, row);

        let width = chat_width(&app);
        let (lines, _) = app.chat_lines(width);
        assert_eq!(
            selection_text(
                &lines,
                width,
                app.selection.expect("backwards drag selects")
            ),
            "hello"
        );
    }

    /// A drag across wrapped rows selects every cell it crosses exactly once:
    /// the end cell is included, and the wrap seam adds no duplicate.
    #[test]
    fn selection_across_wrapped_rows_has_no_duplicate_text() {
        let lines = vec![Line::from("abcdefghij")];
        let selection = TextSelection {
            start: CellPos { row: 0, col: 1 },
            end: CellPos { row: 1, col: 3 },
        };
        assert_eq!(selection_text(&lines, 5, selection), "bcdefghi");
    }

    /// The drag must copy the word actually under the pointer. Screen
    /// coordinates come from the rendered buffer, never from the app's own
    /// arithmetic, so this catches drift between what is drawn and what a
    /// pointer maps back to — the border and the inset are cells too.
    #[test]
    fn drag_copies_the_word_rendered_under_the_pointer() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript
            .push(TranscriptItem::User("hello world".to_string()));
        let (text, cells) = rendered_text_row(&mut app, 60, 20);
        // Find "world" where the terminal actually drew it.
        let found = cells
            .iter()
            .position(|(_, symbol)| symbol == "w")
            .expect("the word must be on screen");
        let (x0, _) = cells[found];
        let x1 = x0 + 4; // the 'd'

        app.handle_mouse_down(x0, text.y);
        app.handle_mouse_drag(x1, text.y);
        app.handle_mouse_up(x1, text.y);

        let width = chat_width(&app);
        let (lines, _) = app.chat_lines(width);
        assert_eq!(
            selection_text(&lines, width, app.selection.expect("drag selects")),
            "world"
        );
    }

    /// The case that broke: a message long enough to wrap. `chat_lines` does
    /// the wrapping itself, at whatever width it is handed — so a drag that
    /// rebuilds the rows at the wrong width gets a different set of logical
    /// lines than the frame drew, and copies the wrong text.
    #[test]
    fn drag_over_a_wrapped_line_copies_the_rendered_row() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::User(
            "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda".to_string(),
        ));
        let (text, first_row) = rendered_text_row(&mut app, 24, 20);
        let width = chat_width(&app);

        // The message must actually have been wrapped into several rows, or the
        // test proves nothing.
        let (lines, _) = app.chat_lines(width);
        assert!(
            lines.len() > 1,
            "test needs a message that wraps at width {width}, got {} row(s)",
            lines.len()
        );

        // Drag the whole first visual row, using the cells the terminal drew.
        let x0 = first_row.first().map(|(x, _)| *x).unwrap_or(text.x);
        let last_x = first_row.last().map(|(x, _)| *x).unwrap_or(text.x);
        app.handle_mouse_down(x0, text.y);
        app.handle_mouse_drag(last_x, text.y);
        app.handle_mouse_up(last_x, text.y);

        let copied = selection_text(&lines, width, app.selection.expect("drag selects"));
        // The row under the pointer holds the opening words; a drag across it
        // must not reach the words the frame pushed onto the next row.
        assert!(
            copied.contains("alpha"),
            "copied {copied:?} missed the row's first word"
        );
        assert!(
            !copied.contains("lambda"),
            "copied {copied:?} reached past the row under the pointer"
        );
    }

    #[test]
    fn mouse_click_without_drag_still_toggles_tool_cards() {
        let mut app = tool_app("mouse-click", 7);
        app.handle_mouse_down(5, 1);
        app.handle_mouse_up(5, 1);
        assert!(card_expanded(&app, 7));
        assert!(app.selection.is_none(), "a click is not a selection");
    }

    #[test]
    fn mouse_drag_does_not_toggle_tool_cards() {
        let mut app = tool_app("mouse-drag-card", 9);
        app.handle_mouse_down(5, 1);
        app.handle_mouse_drag(20, 1);
        app.handle_mouse_up(20, 1);
        assert!(!card_expanded(&app, 9));
        assert!(app.selection.is_some());
    }

    #[test]
    fn wheel_scrolls_the_overlay_not_the_transcript() {
        let mut app = diff_app("preview-wheel");
        app.handle_key(ctrl(KeyCode::Char('d')));
        let scroll_before = app.scroll;
        app.handle_wheel(5, false);
        assert_eq!(app.scroll, scroll_before, "transcript must not scroll");
        // Two lines of content: scroll clamps, but the overlay stays open.
        assert!(app.preview.is_some());
    }
}
