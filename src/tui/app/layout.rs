//! Terminal geometry: the five panes and their gutters.

use ratatui::layout::Constraint;
use ratatui::layout::Layout;
use ratatui::layout::Rect;
/// Columns of empty space between the conversation pane and the side panel.
/// Without it the two rounded borders sit flush against each other and share
/// a column, which reads as one pane overriding the other.
const PANE_GUTTER: u16 = 1;

/// Height of the header row and of the status bar.
const HEADER_ROWS: u16 = 3;
const STATUS_ROWS: u16 = 1;

/// Fewest rows the conversation pane is given before the layout stops yielding
/// space to it. Below `HEADER_ROWS + STATUS_ROWS + MIN_CHAT_ROWS` the status
/// bar is the first thing to go, because a clipped status line reads worse than
/// a shorter transcript.
const MIN_CHAT_ROWS: u16 = 3;

/// Vertical/horizontal split of the terminal into header, conversation pane,
/// side panel, input pane and status bar.
///
/// The side panel owns a full-height column on the left; the conversation pane
/// and the input pane stack inside the right column, so the input box lines up
/// exactly with the conversation box above it.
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

/// Whether the side panel gets its own column at this terminal size.
///
/// Below ten body rows the panel cannot show its content, and below 68 columns
/// it would squeeze the conversation into nothing; either way the conversation
/// keeps the whole width.
fn panel_shown(area: Rect) -> bool {
    let body_height = area.height.saturating_sub(HEADER_ROWS + STATUS_ROWS);
    side_panel_width(area.width) > 0 && body_height >= 10
}

/// Columns available to the input pane, which shares the conversation's column.
/// Measuring the input against the full width would under-count its wrapped
/// rows once the panel column is taken away.
pub(super) fn input_width(area: Rect) -> u16 {
    if panel_shown(area) {
        area.width
            .saturating_sub(side_panel_width(area.width) + PANE_GUTTER)
    } else {
        area.width
    }
}

/// Split `area` into the five panes. `input_height` is the measured input pane
/// height; the conversation pane takes whatever vertical space is left.
pub(super) fn pane_layout(area: Rect, input_height: u16) -> PaneLayout {
    let chunks = Layout::vertical([
        Constraint::Length(HEADER_ROWS),
        Constraint::Min(MIN_CHAT_ROWS),
        Constraint::Length(STATUS_ROWS),
    ])
    .split(area);

    let body = chunks[1];
    if !panel_shown(area) {
        let rows = Layout::vertical([
            Constraint::Min(MIN_CHAT_ROWS),
            Constraint::Length(input_height),
        ])
        .split(body);
        return PaneLayout {
            header: chunks[0],
            chat: rows[0],
            side: None,
            input: rows[1],
            status: chunks[2],
        };
    }

    let cols = Layout::horizontal([
        Constraint::Length(side_panel_width(area.width)),
        Constraint::Length(PANE_GUTTER),
        Constraint::Min(32),
    ])
    .split(body);
    let rows = Layout::vertical([
        Constraint::Min(MIN_CHAT_ROWS),
        Constraint::Length(input_height),
    ])
    .split(cols[2]);
    PaneLayout {
        header: chunks[0],
        chat: rows[0],
        side: Some(cols[0]),
        input: rows[1],
        status: chunks[2],
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use ratatui::layout::Rect;

    use crate::tui::app::layout::{
        input_width, pane_layout, side_panel_width, HEADER_ROWS, MIN_CHAT_ROWS, STATUS_ROWS,
    };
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
                let layout = pane_layout(area, app.input_pane_height(input_width(area)));

                if let Some(side) = layout.side {
                    assert!(
                        !layout.chat.intersects(side),
                        "{w}x{h} in={input_len}: chat {:?} overlaps side {:?}",
                        layout.chat,
                        side
                    );
                    assert!(
                        side.right() <= layout.chat.x,
                        "{w}x{h}: side panel {:?} is not left of chat {:?}",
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

    /// The input box lines up with the conversation box above it, and the side
    /// panel runs the whole body height: it is the reason the input pane is
    /// narrower than the terminal.
    #[test]
    fn input_aligns_with_chat_and_panel_spans_the_body() {
        for (w, h) in [(120, 40), (100, 30), (84, 24), (70, 20)] {
            let area = Rect::new(0, 0, w, h);
            let app = seeded_app();
            let layout = pane_layout(area, app.input_pane_height(input_width(area)));
            let side = layout.side.expect("panel shown at this size");

            assert_eq!(
                layout.input.x, layout.chat.x,
                "{w}x{h}: input {:?} is not under chat {:?}",
                layout.input, layout.chat
            );
            assert_eq!(
                layout.input.width, layout.chat.width,
                "{w}x{h}: input {:?} is not as wide as chat {:?}",
                layout.input, layout.chat
            );
            assert_eq!(
                side.height,
                layout.chat.height + layout.input.height,
                "{w}x{h}: panel {:?} does not span chat + input",
                side
            );
            assert_eq!(
                side.y, layout.chat.y,
                "{w}x{h}: panel {:?} does not start with the chat",
                side
            );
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

    /// The panes tile the terminal exactly: every row is claimed once, none
    /// twice, and the status bar is all-or-nothing.
    ///
    /// Written after a false alarm. Reading a probe dump I took a cramped
    /// height for a pane drawn outside the terminal; the layout was right.
    /// `Layout` feeds its constraints in order and clamps, so on a short
    /// terminal the status bar simply drops to zero rows and the conversation
    /// keeps the space. Nothing asserted that, though — so a future constraint
    /// edit could introduce a gap or a double-claimed row and stay green.
    #[test]
    fn panes_tile_the_terminal_exactly() {
        for h in 1u16..=30 {
            for w in [40u16, 68, 84, 120, 200] {
                for input_len in [0usize, 500, 3000] {
                    let area = Rect::new(0, 0, w, h);
                    let mut app = seeded_app();
                    app.input = "word ".repeat(input_len / 5);
                    let layout = pane_layout(area, app.input_pane_height(input_width(area)));
                    let where_ = format!("{w}x{h} in={input_len}");

                    let covered = u32::from(layout.header.height)
                        + u32::from(layout.chat.height)
                        + u32::from(layout.input.height)
                        + u32::from(layout.status.height);
                    assert_eq!(
                        covered,
                        u32::from(h),
                        "{where_}: panes cover {covered} of {h} rows — a gap means a row no \
                         pane paints, an overshoot a row claimed twice"
                    );

                    // The status bar either owns its row or none of it: a
                    // partial bar would clip the status line mid-glyph.
                    assert!(
                        layout.status.height == 0 || layout.status.height == STATUS_ROWS,
                        "{where_}: status bar is {} rows, expected 0 or {}",
                        layout.status.height,
                        STATUS_ROWS
                    );
                    if layout.status.height > 0 {
                        assert_eq!(
                            layout.status.bottom(),
                            area.bottom(),
                            "{where_}: status bar does not sit on the last row"
                        );
                    }

                    // Rows stack without overlap: chat above input above status.
                    assert!(
                        layout.input.y >= layout.chat.bottom(),
                        "{where_}: input {:?} starts inside chat {:?}",
                        layout.input,
                        layout.chat
                    );
                    if layout.status.height > 0 {
                        assert!(
                            layout.input.y >= layout.status.bottom()
                                || layout.input.bottom() <= layout.status.y,
                            "{where_}: input {:?} overlaps status {:?}",
                            layout.input,
                            layout.status
                        );
                    }

                    // The load-bearing half: tiling alone is satisfied by any
                    // partition, so it does not say the status bar still owns
                    // its row. The bar is present exactly when the terminal has
                    // room for the header, a minimum conversation and the bar.
                    // Dropping `Length(STATUS_ROWS)` from the split leaves the
                    // rows still summing to `h` — the freed row is absorbed into
                    // the conversation — so only this catches it.
                    let room_for_bar = h >= HEADER_ROWS + STATUS_ROWS + MIN_CHAT_ROWS;
                    assert_eq!(
                        layout.status.height,
                        if room_for_bar { STATUS_ROWS } else { 0 },
                        "{where_}: status bar owns {} rows, expected {}",
                        layout.status.height,
                        if room_for_bar { STATUS_ROWS } else { 0 }
                    );
                }
            }
        }
    }
}
