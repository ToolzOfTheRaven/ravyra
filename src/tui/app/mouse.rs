//! Pointer and wheel: drag-select, click routing, scrolling.

use crate::tui::chrome::glyphs;
use crate::tui::chrome::widgets;
use ratatui::text::Line;

use super::clipboard::{copy_to_clipboard, looks_like_path};
use super::model::TranscriptItem;
use super::selection::{selection_text, visual_rows_map, CellPos, PendingDrag, TextSelection};
use super::App;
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
        let width = self.chat_area.width.saturating_sub(2).max(1);
        let (lines, _) = self.chat_lines(width);
        let text = selection_text(&lines, width, selection);
        if !text.is_empty() {
            let _ = copy_to_clipboard(&text);
        }
    }

    /// Map a screen point to a virtual transcript cell. With `clamp`, points
    /// outside the viewport snap to the nearest visible cell (drag release).
    fn mouse_cell(&self, x: u16, y: u16, clamp: bool) -> Option<CellPos> {
        let area = self.chat_area;
        if area.width < 3 || area.height < 3 {
            return None;
        }
        let left = area.x + 1;
        let top = area.y + 1;
        let right = area.right() - 1; // exclusive inner edge
        let bottom = area.bottom() - 1;
        if !clamp && (x < left || y < top || x >= right || y >= bottom) {
            return None;
        }
        Some(CellPos {
            row: (y.clamp(top, bottom - 1) - top).saturating_add(self.view_scroll),
            col: x.clamp(left, right - 1) - left,
        })
    }

    /// Route a no-drag click to the tool card or path under the pointer.
    fn handle_click_cell(&mut self, cell: CellPos) {
        let width = self.chat_area.width.saturating_sub(2).max(1);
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

    use crate::tui::app::selection::{
        apply_selection, line_text, selection_text, CellPos, TextSelection,
    };
    use crate::tui::chrome::theme;

    use super::App;

    /// Terminal column the user's message text starts on: the chat border is
    /// one cell, then the `[name] ★ > ` label. Derived so renaming the user
    /// cannot silently break these drags.
    fn user_text_col(app: &App) -> u16 {
        1 + app.user_label_prefix().chars().count() as u16
    }

    #[test]
    fn mouse_drag_highlights_and_collects_transcript_text() {
        let mut app = mouse_app("mouse-drag");
        // Inner chat starts at (1,1); the drag covers "hello" after the label.
        let first = user_text_col(&app);
        app.handle_mouse_down(first, 1);
        app.handle_mouse_drag(first + 5, 1);
        assert!(app.selection.is_some(), "drag must create a selection");

        let (lines, _) = app.chat_lines(58);
        let decorated = apply_selection(lines.clone(), 58, app.selection);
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

        app.handle_mouse_up(first + 5, 1);
        let (lines, _) = app.chat_lines(58);
        assert_eq!(
            selection_text(
                &lines,
                58,
                app.selection.expect("selection survives release")
            ),
            "hello"
        );
    }

    #[test]
    fn mouse_drag_backwards_selects_the_same_text() {
        let mut app = mouse_app("mouse-drag-backwards");
        let first = user_text_col(&app);
        app.handle_mouse_down(first + 5, 1);
        app.handle_mouse_drag(first, 1);
        app.handle_mouse_up(first, 1);

        let (lines, _) = app.chat_lines(58);
        assert_eq!(
            selection_text(&lines, 58, app.selection.expect("backwards drag selects")),
            "hello"
        );
    }

    #[test]
    fn selection_across_wrapped_rows_has_no_duplicate_text() {
        let lines = vec![Line::from("abcdefghij")];
        let selection = TextSelection {
            start: CellPos { row: 0, col: 1 },
            end: CellPos { row: 1, col: 3 },
        };
        assert_eq!(selection_text(&lines, 5, selection), "bcdefgh");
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
