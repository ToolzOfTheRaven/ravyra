//! Kitty graphics: where visible image layers go.

use crate::tui::chrome::glyphs;
use crate::tui::chrome::theme;
use crate::tui::chrome::widgets::{chat_inner_width, truncate_chars, CHAT_INSET};
use crate::tui::render::kitty;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::text::Span;

use super::model::{ToolImage, TranscriptItem};
use super::selection::{is_blank_line, line_text};
use super::App;
impl App {
    /// Cell rect an image's placeholder occupies at the given pane width —
    /// the single source of truth shared by the row reservation (chat_lines)
    /// and the anchor scan, so both always agree.
    pub(super) fn image_cell_rect(&self, image: &ToolImage, width: u16) -> (u16, u16) {
        let (cell_w, cell_h) = kitty::cell_size();
        kitty::cell_rect(image.width, image.height, cell_w, cell_h, width)
    }

    /// Terminal-absolute anchors for every image block intersecting the chat
    /// viewport. An image block is a label row followed by blank rows owned
    /// by the same card; the scan walks the owner map and keeps blank runs
    /// whose preceding row is that card's label. Blocks cut by a viewport
    /// edge get a source-cropped anchor, never a shrunken one, so scrolling
    /// reveals the hidden part of the image at its original scale.
    pub(super) fn image_anchors_for(
        &self,
        lines: &[Line<'static>],
        owners: &[Option<u64>],
        main_area: Rect,
        scroll: u16,
    ) -> Vec<kitty::ImageAnchor> {
        let prefix = Self::image_label_prefix();
        let mut anchors = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let Some(card_id) = owners[i] else {
                i += 1;
                continue;
            };
            if !is_blank_line(&lines[i]) {
                i += 1;
                continue;
            }
            let start = i;
            while i < lines.len() && owners[i] == Some(card_id) && is_blank_line(&lines[i]) {
                i += 1;
            }
            let labelled = start > 0
                && owners[start - 1] == Some(card_id)
                && line_text(&lines[start - 1]).starts_with(&prefix);
            if labelled {
                anchors.extend(self.anchor_for_block(
                    card_id,
                    start,
                    (i - start) as u16,
                    main_area,
                    scroll,
                ));
            }
        }
        anchors
    }

    /// Anchor for one image block when any of its rows are visible. Visibility
    /// is decided in transcript indices *before* any screen row exists: the
    /// bottom edge crops the source height, the top edge advances the source
    /// y offset. The destination keeps the image's full width; only its height
    /// follows the visible rows. Scaling the destination down made images
    /// shrink while scrolling, so the hidden part is selected in source pixels
    /// instead and displayed at the same scale.
    fn anchor_for_block(
        &self,
        card_id: u64,
        line_idx: usize,
        rows: u16,
        main_area: Rect,
        scroll: u16,
    ) -> Option<kitty::ImageAnchor> {
        let image = self.transcript.iter().rev().find_map(|item| match item {
            TranscriptItem::Tool(card) if card.id == card_id => card.image.as_deref(),
            _ => None,
        })?;
        let inner_width = chat_inner_width(main_area);
        let (cols, _) = self.image_cell_rect(image, inner_width);
        let top = main_area.y + 1;
        let inner_height = main_area.height.saturating_sub(2);
        // The viewport shows transcript rows [scroll, scroll + inner_height).
        let viewport_start = scroll as usize;
        let viewport_end = viewport_start + inner_height as usize;
        let block_end = line_idx + rows as usize;
        let visible_start = line_idx.max(viewport_start);
        let visible_end = block_end.min(viewport_end);
        if visible_start >= visible_end {
            return None;
        }
        let skip_rows = (visible_start - line_idx) as u16;
        let visible_rows = (visible_end - visible_start) as u16;
        Some(kitty::ImageAnchor {
            card_id,
            row: top + (visible_start - viewport_start) as u16,
            // Past the border and the inset, so an image sits in the same
            // column the transcript text starts at.
            col: main_area.x + 1 + CHAT_INSET,
            cols,
            rows: visible_rows,
            crop: Self::image_crop(image, rows, skip_rows, visible_rows),
        })
    }

    /// Source-pixel crop matching `skip_rows..skip_rows + visible_rows` of a
    /// placeholder block. `FULL` avoids emitting crop keys for the common case
    /// so a fully visible image is placed exactly as before.
    fn image_crop(
        image: &ToolImage,
        rows: u16,
        skip_rows: u16,
        visible_rows: u16,
    ) -> kitty::ImageCrop {
        let rows = rows.max(1) as u64;
        if skip_rows == 0 && visible_rows as u64 == rows {
            return kitty::ImageCrop::FULL;
        }
        let height = image.height.max(1) as u64;
        let y0 = (height * skip_rows as u64 / rows).min(height - 1);
        let y1 = (height * (skip_rows as u64 + visible_rows as u64) / rows)
            .max(y0 + 1)
            .min(height);
        kitty::ImageCrop {
            x: 0,
            y: y0 as u32,
            w: image.width.max(1),
            h: (y1 - y0) as u32,
        }
    }

    /// Prefix marking an image block's label row. The anchor scan uses it to
    /// tell image blocks apart from incidental blank rows inside cards.
    fn image_label_prefix() -> String {
        format!("  {} ", glyphs::image())
    }

    /// One-line label above an inline image: glyph + tool label + dimensions.
    /// Truncated to the pane width so it never wraps — a block is always
    /// exactly one label row + N blank rows.
    pub(super) fn image_label_line(image: &ToolImage, width: u16) -> Line<'static> {
        let text = truncate_chars(
            &format!(
                "{}{} ({}×{})",
                Self::image_label_prefix(),
                image.label,
                image.width,
                image.height
            ),
            width as usize,
        );
        Line::from(Span::styled(text, theme::tool_text()))
    }

    /// Single-line stand-in for terminals without graphics support: no rows
    /// reserved, nothing for the layer sync to anchor. Truncated to the pane
    /// width like the inline label — image rows never wrap.
    pub(super) fn image_fallback_line(image: &ToolImage, width: u16) -> Line<'static> {
        let text = truncate_chars(
            &format!(
                "{}{} ({}×{}) — terminal has no inline image support",
                Self::image_label_prefix(),
                image.label,
                image.width,
                image.height
            ),
            width as usize,
        );
        Line::from(Span::styled(text, theme::reasoning_text()))
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use crate::tui::app::App;

    use crate::tui::app::model::TranscriptItem;
    use crate::tui::app::selection::{is_blank_line, line_text};
    use crate::tui::render::kitty;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    /// Inline mode reserves one label row + N blank rows (sized from terminal
    /// cell metrics) per image card, all owned by the card.
    #[test]
    fn image_cards_reserve_label_and_blank_rows_when_inline_enabled() {
        let mut app = image_app(160, 120);
        app.inline_images = true;
        let (lines, owners) = app.chat_lines(60);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        let label_idx = texts
            .iter()
            .position(|t| t.contains("view_image: /tmp/x.png"))
            .expect("label row");
        assert!(texts[label_idx].contains("160×120"));
        let (cell_w, cell_h) = kitty::cell_size();
        let (_, block_rows) = kitty::cell_rect(160, 120, cell_w, cell_h, 60);
        assert!(block_rows >= 1);
        for off in 1..=block_rows {
            assert_eq!(owners[label_idx + off as usize], Some(42));
            assert!(is_blank_line(&lines[label_idx + off as usize]));
        }
    }

    /// Without inline support the card gets one dim label line — no reserved
    /// blank rows, nothing for the layer sync to anchor.
    #[test]
    fn image_fallback_line_when_inline_disabled() {
        let mut app = image_app(160, 120);
        app.inline_images = false;
        let (lines, owners) = app.chat_lines(100);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        let idx = texts
            .iter()
            .position(|t| t.contains("view_image: /tmp/x.png"))
            .expect("fallback line");
        assert!(texts[idx].contains("no inline image support"));
        assert!(texts[idx].contains("160×120"));
        let owned_blanks = owners
            .iter()
            .zip(lines.iter())
            .filter(|(owner, line)| owner.is_some() && is_blank_line(line))
            .count();
        assert_eq!(owned_blanks, 0, "fallback reserves no rows");
    }

    /// A fully visible image block yields one terminal-absolute anchor with
    /// the card id and the reserved block geometry.
    #[test]
    fn anchor_scan_reports_visible_image_block() {
        let mut app = image_app(80, 48);
        app.inline_images = true;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        let anchors = app.image_anchors();
        assert_eq!(anchors.len(), 1);
        assert_eq!(anchors[0].card_id, 42);
        let (cell_w, cell_h) = kitty::cell_size();
        let (cols, rows) = kitty::cell_rect(80, 48, cell_w, cell_h, 50);
        assert_eq!(anchors[0].cols, cols);
        assert_eq!(anchors[0].rows, rows);
        // Chat pane starts below the header; the block sits below the card's
        // own rows, so it can't be on the very first content row.
        assert!(anchors[0].row >= 4);
    }

    /// A partially visible image must keep its width and crop the visible
    /// slice; only a fully off-screen block loses its anchor. Scaling the
    /// destination down here made images shrink while scrolling.
    #[test]
    fn image_anchor_crops_while_partially_visible_and_drops_when_gone() {
        let mut app = image_app(160, 160);
        app.inline_images = true;
        // Filler above and below the card keeps every scroll position reachable
        // instead of letting `chat_scroll` clamp the off-screen cases away.
        let filler = (0..50)
            .map(|i| format!("filler paragraph {i}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        app.transcript.insert(
            0,
            TranscriptItem::Assistant {
                content: filler.clone(),
                cancelled: false,
                thinking_open: false,
            },
        );
        app.transcript.push(TranscriptItem::Assistant {
            content: filler,
            cancelled: false,
            thinking_open: false,
        });
        app.auto_scroll = false;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        // First render fixes the geometry; locate the block from the same owner
        // map the anchor scan walks.
        let chat_width = app.chat_area.width.saturating_sub(2);
        let (lines, _owners) = app.chat_lines(chat_width);
        let texts: Vec<String> = lines.iter().map(line_text).collect();
        let label_idx = texts
            .iter()
            .position(|t| t.contains("view_image: /tmp/x.png"))
            .expect("label row");
        let block_idx = (label_idx + 1) as u16;
        let (cell_w, cell_h) = kitty::cell_size();
        let (cols, block_rows) = kitty::cell_rect(160, 160, cell_w, cell_h, chat_width);
        let inner_height = app.chat_area.height.saturating_sub(2);
        let top = app.chat_area.y + 1;
        assert!(
            block_rows <= inner_height,
            "test needs the block to fit one viewport: {block_rows} > {inner_height}"
        );

        fn rendered_anchor(
            app: &mut App,
            terminal: &mut Terminal<TestBackend>,
        ) -> Option<kitty::ImageAnchor> {
            // Scroll eases towards its target, so render until the glide
            // settles before reading the anchors of this scroll position.
            loop {
                let mut frame = terminal.get_frame();
                app.render(&mut frame);
                if !app.is_animating() {
                    return app.image_anchors().first().copied();
                }
            }
        }

        // Below the viewport at scroll 0: no anchor.
        app.scroll = 0;
        assert!(rendered_anchor(&mut app, &mut terminal).is_none());

        // Top entering from the bottom: the block tracks the scroll and any
        // bottom clipping crops source pixels instead of shrinking the image.
        for delta in [0u16, 1, 2] {
            app.scroll = block_idx.saturating_sub(delta);
            let anchor = rendered_anchor(&mut app, &mut terminal)
                .expect("image should be visible from the bottom edge");
            let expected_rows = block_rows.min(inner_height.saturating_sub(delta));
            assert_eq!(anchor.row, top + delta, "scroll = block - {delta}");
            assert_eq!(anchor.cols, cols, "partial images must not shrink");
            assert_eq!(anchor.rows, expected_rows);
            if expected_rows < block_rows {
                assert_eq!(anchor.crop.y, 0);
                assert!(anchor.crop.h > 0 && anchor.crop.h < 160);
            }
        }

        // Bottom edge: force only the image's first row into the last visible
        // transcript row. It must keep its full width and crop its source, not
        // shrink to a tiny thumbnail.
        let bottom_scroll = block_idx.saturating_sub(inner_height.saturating_sub(1));
        app.scroll = bottom_scroll;
        let anchor = rendered_anchor(&mut app, &mut terminal)
            .expect("image should be visible from the bottom edge");
        assert_eq!(anchor.row, top + inner_height - 1);
        assert_eq!(anchor.cols, cols, "bottom-clipped image must not shrink");
        assert_eq!(anchor.rows, 1);
        assert_eq!(anchor.crop.y, 0);
        assert!(anchor.crop.h > 0 && anchor.crop.h < 160);

        // Top above the viewport: crop the lower slice at the pane's first row
        // instead of pinning (or shrinking) the whole image there.
        for delta in [1u16, block_rows.saturating_sub(1)] {
            if delta == 0 || delta >= block_rows {
                continue;
            }
            app.scroll = block_idx + delta;
            let anchor = rendered_anchor(&mut app, &mut terminal)
                .expect("image should stay visible while any row overlaps");
            assert_eq!(anchor.row, top, "top-clipped image anchors at pane top");
            assert_eq!(anchor.cols, cols, "partial images must not shrink");
            assert_eq!(anchor.rows, block_rows.saturating_sub(delta));
            assert!(
                anchor.crop.y > 0,
                "top-clipped slice starts lower in source"
            );
            assert!(anchor.crop.h > 0 && anchor.crop.h < 160);
        }

        // Fully above it: the layer is deleted, never pinned at the top row.
        let gone = block_idx + block_rows + 1;
        app.scroll = gone;
        assert!(rendered_anchor(&mut app, &mut terminal).is_none());
        assert!(
            app.max_scroll > gone,
            "filler must keep the off-screen positions reachable"
        );

        // Re-entering the viewport re-anchors the full image.
        app.scroll = block_idx;
        let anchor = rendered_anchor(&mut app, &mut terminal).expect("re-entered image");
        assert_eq!(anchor.row, top);
        assert_eq!(anchor.cols, cols);
        assert_eq!(anchor.rows, block_rows);
        assert_eq!(anchor.crop, kitty::ImageCrop::FULL);
    }

    /// With the command palette open over the chat, image anchors are cleared
    /// so layers never float above the overlay.
    #[test]
    fn anchors_hide_while_the_command_palette_is_open() {
        let mut app = image_app(80, 48);
        app.inline_images = true;
        app.input = "/".to_string();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        assert!(app.image_anchors().is_empty());
    }
}
