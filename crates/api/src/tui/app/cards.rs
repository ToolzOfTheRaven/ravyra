//! Collapsible tool-call cards.

use crate::tui::chrome::glyphs;
use crate::tui::chrome::theme;
use crate::tui::chrome::widgets::truncate_chars;
use ratatui::text::Line;
use ratatui::text::Span;
use ravyra_infrastructure::llm::salvage_live_tool_call;
use std::time::Instant;

use super::App;
use super::model::{ToolCard, ToolStatus};
impl App {
    /// Boxed tool-call card (design example): a top border carrying the
    /// `[TOOL: name]` title and a live status, a `▸` arg line, a `✔`/`✗`
    /// result line, and the full output when expanded. Plain `Line`s only,
    /// so the card flows through the same Paragraph viewport as the rest.
    pub(super) fn card_lines(&self, card: &ToolCard, width: u16) -> Vec<Line<'static>> {
        let width = width.max(16) as usize;
        let box_ = glyphs::tool_box();
        let top = self.card_top_border(card, width);
        let bottom = Self::card_bottom_border(width);

        let mut lines = vec![
            top,
            Self::card_row(&box_, width, Self::card_arg_spans(card, width)),
        ];
        if let Some(result) = Self::card_result_spans(card, width) {
            lines.push(Self::card_row(&box_, width, result));
        }
        if card.status == ToolStatus::Running && !card.output.is_empty() {
            for line in card.output.lines().take(2) {
                lines.push(Self::card_row(
                    &box_,
                    width,
                    vec![Span::styled(
                        truncate_chars(line, width.saturating_sub(4)),
                        theme::tool_text(),
                    )],
                ));
            }
        }
        if !card.expanded {
            if let Some(diff) = &card.diff {
                for line in diff.old.lines().take(6) {
                    lines.push(Self::card_row(
                        &box_,
                        width,
                        vec![Span::styled(
                            format!("−{}", truncate_chars(line, width.saturating_sub(5))),
                            theme::error_text(),
                        )],
                    ));
                }
                for line in diff.new.lines().take(10) {
                    lines.push(Self::card_row(
                        &box_,
                        width,
                        vec![Span::styled(
                            format!("+{}", truncate_chars(line, width.saturating_sub(5))),
                            theme::ok_text(),
                        )],
                    ));
                }
                let total_new = diff.new.lines().count();
                let total_old = diff.old.lines().count();
                if total_new > 10 || total_old > 6 {
                    lines.push(Self::card_row(
                        &box_,
                        width,
                        vec![Span::styled(
                            format!("… diff truncated (old {total_old}, new {total_new}) — `e` expand, `^O` full syntax-highlighted preview"),
                            theme::tool_text(),
                        )],
                    ));
                } else {
                    lines.push(Self::card_row(
                        &box_,
                        width,
                        vec![Span::styled(
                            "`e` expand · `^O` full syntax-highlighted preview".to_string(),
                            theme::tool_text(),
                        )],
                    ));
                }
            } else {
                let hidden = card.output.lines().count();
                if hidden > 6 {
                    lines.push(Self::card_row(
                        &box_,
                        width,
                        vec![Span::styled(
                            format!("… {hidden} output lines total — `e` to expand"),
                            theme::tool_text(),
                        )],
                    ));
                }
            }
            lines.push(bottom);
            return lines;
        }

        for line in card.output.lines().take(60) {
            lines.push(Self::card_row(
                &box_,
                width,
                vec![Span::styled(
                    truncate_chars(line, width.saturating_sub(4)),
                    theme::tool_text(),
                )],
            ));
        }
        if let Some(diff) = &card.diff {
            for line in diff.old.lines().take(20) {
                lines.push(Self::card_row(
                    &box_,
                    width,
                    vec![Span::styled(
                        format!("−{}", truncate_chars(line, width.saturating_sub(5))),
                        theme::error_text(),
                    )],
                ));
            }
            for line in diff.new.lines().take(40) {
                lines.push(Self::card_row(
                    &box_,
                    width,
                    vec![Span::styled(
                        format!("+{}", truncate_chars(line, width.saturating_sub(5))),
                        theme::ok_text(),
                    )],
                ));
            }
            let total_new = diff.new.lines().count();
            let total_old = diff.old.lines().count();
            if total_new > 40 || total_old > 20 {
                lines.push(Self::card_row(
                    &box_,
                    width,
                    vec![Span::styled(
                        format!(
                            "… diff truncated (old {} lines, new {} lines) — `^O` for full preview",
                            total_old, total_new
                        ),
                        theme::tool_text(),
                    )],
                ));
            }
        }
        lines.push(bottom);
        lines
    }

    /// Top border of a card: `┌─ [TOOL: name] ─── <status> ┐`, filled with
    /// the horizontal border char up to exactly `width` columns.
    fn card_top_border(&self, card: &ToolCard, width: usize) -> Line<'static> {
        let title = format!("[TOOL: {}] ", card.tool);
        let status = self.card_status(card);
        Self::boxed_top_border(&title, &status, width)
    }

    /// Bottom border of a card, padded to exactly `width` columns.
    pub(super) fn card_bottom_border(width: usize) -> Line<'static> {
        let box_ = glyphs::tool_box();
        Line::from(Span::styled(
            format!(
                "{}{}{}",
                box_.bottom_left,
                box_.horizontal.repeat(width.saturating_sub(2)),
                box_.bottom_right
            ),
            theme::chat_border(),
        ))
    }

    /// Shared top-border builder: `┌─ <title> ─── <status> ┐`.
    pub(super) fn boxed_top_border(title: &str, status: &str, width: usize) -> Line<'static> {
        let box_ = glyphs::tool_box();
        let fill = width.saturating_sub(title.chars().count() + status.chars().count() + 4);
        Line::from(vec![
            Span::styled(
                format!("{}{} ", box_.top_left, box_.horizontal),
                theme::chat_border(),
            ),
            Span::styled(title.to_string(), theme::ravyra_label()),
            Span::styled(box_.horizontal.repeat(fill), theme::chat_border()),
            Span::styled(status.to_string(), theme::tool_text()),
            Span::styled(box_.top_right.to_string(), theme::chat_border()),
        ])
    }

    /// Complete card template for a tool call that is still streaming: both
    /// borders are in place from the first token, and the arg row fills with
    /// whatever the partial JSON has revealed so far. Replaces the raw
    /// ```tool block that used to stream into the transcript as plain text.
    pub(super) fn live_tool_card_lines(body: &str, width: u16) -> Vec<Line<'static>> {
        let width = width.max(16) as usize;
        let live = salvage_live_tool_call(body);
        let box_ = glyphs::tool_box();
        let top = Self::boxed_top_border(
            &format!("[TOOL: {}] ", live.tool),
            &format!("streaming {}", glyphs::running()),
            width,
        );
        let args = Self::card_row(
            &box_,
            width,
            vec![
                Span::styled(format!("{} ", glyphs::user_marker()), theme::ravyra_label()),
                Span::styled(
                    truncate_chars(&live.args_preview, width.saturating_sub(6)),
                    theme::body_text(),
                ),
            ],
        );
        let bottom = Self::card_bottom_border(width);
        vec![top, args, bottom]
    }

    /// Status segment of the top border: an animated spinner while running,
    /// otherwise the final glyph + word + elapsed seconds.
    fn card_status(&self, card: &ToolCard) -> String {
        let (glyph, word) = card.status.label();
        let elapsed = card
            .finished
            .unwrap_or_else(Instant::now)
            .duration_since(card.started)
            .as_secs_f32();
        let marker = if card.status == ToolStatus::Running {
            glyphs::spinner(self.born.elapsed().as_millis())
        } else {
            glyph
        };
        format!("{marker} {word} · {elapsed:.1}s ")
    }

    /// `▸ <summary>` content of the card's argument line.
    fn card_arg_spans(card: &ToolCard, width: usize) -> Vec<Span<'static>> {
        vec![
            Span::styled(format!("{} ", glyphs::user_marker()), theme::ravyra_label()),
            Span::styled(
                truncate_chars(&card.summary, width.saturating_sub(6)),
                theme::body_text(),
            ),
        ]
    }

    /// `✔ <first output line>` content, once the call has finished.
    fn card_result_spans(card: &ToolCard, width: usize) -> Option<Vec<Span<'static>>> {
        if !matches!(card.status, ToolStatus::Ok | ToolStatus::Err) {
            return None;
        }
        let (glyph, _) = card.status.label();
        let result = card.output.lines().find(|line| !line.trim().is_empty())?;
        let style = if card.status == ToolStatus::Ok {
            theme::ok_text()
        } else {
            theme::error_text()
        };
        Some(vec![
            Span::styled(format!("{glyph} "), style),
            Span::styled(
                truncate_chars(result, width.saturating_sub(6)),
                theme::tool_text(),
            ),
        ])
    }

    /// One card body row: `│ content… │` padded to exactly `width` columns
    /// so both side borders line up.
    pub(super) fn card_row(
        box_: &glyphs::ToolBox,
        width: usize,
        content: Vec<Span<'static>>,
    ) -> Line<'static> {
        let used: usize = content
            .iter()
            .map(|span| span.content.chars().count())
            .sum();
        let pad = width.saturating_sub(4 + used);
        let mut spans = vec![Span::styled(
            format!("{} ", box_.vertical),
            theme::chat_border(),
        )];
        spans.extend(content);
        spans.push(Span::styled(
            format!("{} {}", " ".repeat(pad), box_.vertical),
            theme::chat_border(),
        ));
        Line::from(spans)
    }
}
