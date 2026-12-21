//! Terminal geometry: the five panes and their gutters.

use ratatui::layout::Constraint;
use ratatui::layout::Layout;
use ratatui::layout::Rect;
/// Columns of empty space between the conversation pane and the side panel.
/// Without it the two rounded borders sit flush against each other and share
/// a column, which reads as one pane overriding the other.
const PANE_GUTTER: u16 = 1;

/// Vertical/horizontal split of the terminal into header, conversation pane,
/// side panel, input pane and status bar.
///
/// The conversation pane and the side panel are kept disjoint *and* separated
/// by `PANE_GUTTER`: flush against each other their rounded borders share a
/// column, which reads as one box overriding the other.
pub(super) struct PaneLayout {
    pub(super) header: Rect,
    pub(super) chat: Rect,
    pub(super) side: Option<Rect>,
    pub(super) input: Rect,
    pub(super) status: Rect,
}

/// Width of the side panel for a terminal that is `width` columns wide.
/// `0` drops the panel entirely so the conversation keeps the full width.
fn side_panel_width(width: u16) -> u16 {
    if width >= 84 {
        32
    } else if width >= 68 {
        28
    } else {
        0
    }
}

/// Split `area` into the five panes. `input_height` is the measured input pane
/// height; the conversation pane takes whatever vertical space is left.
pub(super) fn pane_layout(area: Rect, input_height: u16) -> PaneLayout {
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(3),
        Constraint::Length(input_height),
        Constraint::Length(1),
    ])
    .split(area);

    let side_width = side_panel_width(chunks[1].width);
    // Below ten rows the panel cannot show its content; the conversation keeps
    // the whole width instead of squeezing both panes into nothing.
    if side_width == 0 || chunks[1].height < 10 {
        return PaneLayout {
            header: chunks[0],
            chat: chunks[1],
            side: None,
            input: chunks[2],
            status: chunks[3],
        };
    }

    let cols = Layout::horizontal([
        Constraint::Min(32),
        Constraint::Length(PANE_GUTTER),
        Constraint::Length(side_width),
    ])
    .split(chunks[1]);
    PaneLayout {
        header: chunks[0],
        chat: cols[0],
        side: Some(cols[2]),
        input: chunks[2],
        status: chunks[3],
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use ratatui::layout::Rect;

    use crate::tui::app::layout::{pane_layout, side_panel_width};
    /// The conversation pane and the side panel must never share a cell, at
    /// any terminal size or input length: flush borders read as one pane
    /// painting over the other.
    #[test]
    fn panes_never_overlap_at_any_size_or_input_length() {
        for (w, h) in [
            (200, 50),
            (120, 40),
            (100, 30),
            (84, 24),
            (80, 24),
            (70, 20),
            (60, 16),
            (40, 12),
            (200, 14),
            (200, 10),
        ] {
            for input_len in [0usize, 500, 3000] {
                let area = Rect::new(0, 0, w, h);
                let mut app = seeded_app();
                app.input = "word ".repeat(input_len / 5);
                let layout = pane_layout(area, app.input_pane_height(w));

                if let Some(side) = layout.side {
                    assert!(
                        !layout.chat.intersects(side),
                        "{w}x{h} in={input_len}: chat {:?} overlaps side {:?}",
                        layout.chat,
                        side
                    );
                    assert!(
                        side.x >= layout.chat.right(),
                        "{w}x{h}: side panel {:?} is not right of chat {:?}",
                        side,
                        layout.chat
                    );
                }
                for (name, rect) in [
                    ("header", layout.header),
                    ("chat", layout.chat),
                    ("input", layout.input),
                    ("status", layout.status),
                ] {
                    assert!(
                        area.intersection(rect) == rect,
                        "{w}x{h} in={input_len}: {name} {rect:?} escapes {area:?}"
                    );
                }
                assert!(
                    layout.input.y >= layout.chat.bottom(),
                    "{w}x{h} in={input_len}: input {:?} overlaps chat {:?}",
                    layout.input,
                    layout.chat
                );
            }
        }
    }

    /// The side panel appears only when it has room to show something.
    #[test]
    fn side_panel_appears_and_drops_with_available_space() {
        assert_eq!(side_panel_width(200), 32);
        assert_eq!(side_panel_width(84), 32);
        assert_eq!(side_panel_width(70), 28);
        assert_eq!(side_panel_width(67), 0);

        // Wide and tall: panel present.
        let wide = pane_layout(Rect::new(0, 0, 120, 40), 3);
        assert!(wide.side.is_some(), "120x40 should show the side panel");
        // Too narrow: panel drops and the chat keeps the full width.
        let narrow = pane_layout(Rect::new(0, 0, 60, 40), 3);
        assert!(narrow.side.is_none(), "60x40 should drop the side panel");
        assert_eq!(narrow.chat.width, 60);
        // Too short: same, even when there is width for it.
        let short = pane_layout(Rect::new(0, 0, 120, 9), 3);
        assert!(short.side.is_none(), "120x9 should drop the side panel");
    }
}
