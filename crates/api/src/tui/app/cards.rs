//! Boxed transcript cards: one primitive shared by tool calls and skills.
//!
//! Finished tool cards, running cards with streaming output, live streaming
//! tool blocks, and force-loaded skill cards all go through [`CardBox`], so
//! their borders, padding and display-width accounting cannot drift apart.
//! Cards are plain `Line`s that flow through the same Paragraph viewport as
//! the rest of the transcript (design §4).

use crate::tui::chrome::glyphs;
use crate::tui::chrome::theme;
use crate::tui::chrome::widgets::truncate_chars;
use crate::tui::render::{markdown, wrap};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ravyra_infrastructure::llm::salvage_live_tool_call;
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

use super::App;
use super::model::{ToolCard, ToolStatus};

/// Below this width the borders and their padding leave no room for a title or
/// body, so every card clamps up to it.
const MIN_CARD_WIDTH: usize = 16;

/// One boxed card in the transcript: a titled top border with an optional
/// status, padded body rows, and a bottom border. Every card — tool calls in
/// every lifecycle state and force-loaded skills — is built through this one
/// primitive, so their geometry is a single invariant instead of four copies.
pub(super) struct CardBox {
    width: usize,
    box_: glyphs::ToolBox,
    lines: Vec<Line<'static>>,
}

impl CardBox {
    /// Begin a card `width` display cells wide.
    pub(super) fn new(title: &str, status: &str, width: u16) -> Self {
        let width = (width as usize).max(MIN_CARD_WIDTH);
        let box_ = glyphs::tool_box();
        let top = Self::top_border(&box_, title, status, width);
        Self {
            width,
            box_,
            lines: vec![top],
        }
    }

    /// Display cells available for body content inside the borders and their
    /// one-cell padding on each side.
    pub(super) fn content_width(&self) -> usize {
        self.width.saturating_sub(4)
    }

    /// Append one body row, padded to the card's exact width so both side
    /// borders line up on every row.
    pub(super) fn row(&mut self, content: Vec<Span<'static>>) {
        let used: usize = content
            .iter()
            .map(|span| UnicodeWidthStr::width(&*span.content))
            .sum();
        let pad = self.content_width().saturating_sub(used);
        let mut spans = vec![Span::styled(
            format!("{} ", self.box_.vertical),
            theme::chat_border(),
        )];
        spans.extend(content);
        spans.push(Span::styled(
            format!("{} {}", " ".repeat(pad), self.box_.vertical),
            theme::chat_border(),
        ));
        self.lines.push(Line::from(spans));
    }

    /// Append a plain text row, truncated to the card's content width in
    /// display cells (CJK/emoji count as two).
    pub(super) fn text(&mut self, text: &str, style: Style) {
        let text = truncate_chars(text, self.content_width());
        self.row(vec![Span::styled(text, style)]);
    }

    /// Append a rendered markdown row, wrapped inside the card's content width
    /// with its hanging prefix (quote bar, list marker) preserved.
    pub(super) fn rendered(&mut self, rendered: markdown::RenderedLine) {
        let content_width = self.content_width().max(1) as u16;
        for line in wrap::wrap_line_hanging(rendered.line, content_width, &rendered.hanging) {
            self.row(line.spans);
        }
    }

    /// Close the card with its bottom border and return every row.
    pub(super) fn finish(mut self) -> Vec<Line<'static>> {
        self.lines.push(Line::from(Span::styled(
            format!(
                "{}{}{}",
                self.box_.bottom_left,
                self.box_.horizontal.repeat(self.width.saturating_sub(2)),
                self.box_.bottom_right
            ),
            theme::chat_border(),
        )));
        self.lines
    }

    /// `┌─ <title> ─── <status> ┐`, filled to exactly `width` display cells.
    /// Both title and status are truncated before filling, so a long skill name
    /// cannot push the top-right corner past the card's right edge.
    fn top_border(
        box_: &glyphs::ToolBox,
        title: &str,
        status: &str,
        width: usize,
    ) -> Line<'static> {
        let left = format!("{}{} ", box_.top_left, box_.horizontal);
        // `left` + title + fill + status + top_right = width.
        let chrome = UnicodeWidthStr::width(&*left) + 1;
        let status = truncate_chars(status, width.saturating_sub(chrome + 2));
        let title_budget = width.saturating_sub(chrome + UnicodeWidthStr::width(status.as_str()));
        let title = truncate_chars(title, title_budget);
        let fill = width
            .saturating_sub(chrome + UnicodeWidthStr::width(title.as_str()))
            .saturating_sub(UnicodeWidthStr::width(status.as_str()));
        Line::from(vec![
            Span::styled(left, theme::chat_border()),
            Span::styled(title, theme::ravyra_label()),
            Span::styled(box_.horizontal.repeat(fill), theme::chat_border()),
            Span::styled(status, theme::tool_text()),
            Span::styled(box_.top_right.to_string(), theme::chat_border()),
        ])
    }
}

impl App {
    /// Boxed tool-call card (design example): a top border carrying the
    /// `[TOOL: name]` title and a live status, a `▸` arg line, a `✔`/`✗`
    /// result line, and the full output when expanded.
    pub(super) fn card_lines(&self, card: &ToolCard, width: u16) -> Vec<Line<'static>> {
        let mut box_ = CardBox::new(
            &format!("[TOOL: {}] ", card.tool),
            &self.card_status(card),
            width,
        );
        let content = box_.content_width();
        box_.row(Self::card_arg_spans(card, content));
        if let Some(result) = Self::card_result_spans(card, content) {
            box_.row(result);
        }
        if card.status == ToolStatus::Running && !card.output.is_empty() {
            for line in card.output.lines().take(2) {
                box_.text(line, theme::tool_text());
            }
        }
        if !card.expanded {
            match &card.diff {
                Some(diff) => {
                    for line in diff.old.lines().take(6) {
                        box_.text(&format!("−{line}"), theme::error_text());
                    }
                    for line in diff.new.lines().take(10) {
                        box_.text(&format!("+{line}"), theme::ok_text());
                    }
                    let total_old = diff.old.lines().count();
                    let total_new = diff.new.lines().count();
                    if total_new > 10 || total_old > 6 {
                        box_.text(
                            &format!(
                                "… diff truncated (old {total_old}, new {total_new}) — `e` expand, `^O` full syntax-highlighted preview"
                            ),
                            theme::tool_text(),
                        );
                    } else {
                        box_.text(
                            "`e` expand · `^O` full syntax-highlighted preview",
                            theme::tool_text(),
                        );
                    }
                }
                None => {
                    let hidden = card.output.lines().count();
                    if hidden > 6 {
                        box_.text(
                            &format!("… {hidden} output lines total — `e` to expand"),
                            theme::tool_text(),
                        );
                    }
                }
            }
            return box_.finish();
        }

        for line in card.output.lines().take(60) {
            box_.text(line, theme::tool_text());
        }
        if let Some(diff) = &card.diff {
            for line in diff.old.lines().take(20) {
                box_.text(&format!("−{line}"), theme::error_text());
            }
            for line in diff.new.lines().take(40) {
                box_.text(&format!("+{line}"), theme::ok_text());
            }
            let total_new = diff.new.lines().count();
            let total_old = diff.old.lines().count();
            if total_new > 40 || total_old > 20 {
                box_.text(
                    &format!(
                        "… diff truncated (old {total_old} lines, new {total_new} lines) — `^O` for full preview"
                    ),
                    theme::tool_text(),
                );
            }
        }
        box_.finish()
    }

    /// Complete card template for a tool call that is still streaming: both
    /// borders are in place from the first token, and the arg row fills with
    /// whatever the partial JSON has revealed so far. Replaces the raw
    /// ```tool block that used to stream into the transcript as plain text.
    pub(super) fn live_tool_card_lines(body: &str, width: u16) -> Vec<Line<'static>> {
        let live = salvage_live_tool_call(body);
        let mut box_ = CardBox::new(
            &format!("[TOOL: {}] ", live.tool),
            &format!("streaming {}", glyphs::running()),
            width,
        );
        let content = box_.content_width();
        box_.row(vec![
            Span::styled(format!("{} ", glyphs::user_marker()), theme::ravyra_label()),
            Span::styled(
                truncate_chars(&live.args_preview, content.saturating_sub(2)),
                theme::body_text(),
            ),
        ]);
        box_.finish()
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
                truncate_chars(&card.summary, width.saturating_sub(2)),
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
                truncate_chars(result, width.saturating_sub(2)),
                theme::tool_text(),
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::model::ToolDiff;
    use crate::tui::app::testkit::*;
    use unicode_width::UnicodeWidthStr;

    fn line_text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn sample_card(status: ToolStatus, expanded: bool) -> ToolCard {
        ToolCard {
            id: 1,
            tool: "edit".to_string(),
            summary: "update src/main.rs".to_string(),
            status,
            output: "first line\nsecond line".to_string(),
            diff: Some(ToolDiff {
                path: "src/main.rs".to_string(),
                old: "old one\nold two".to_string(),
                new: "new one\nnew two".to_string(),
            }),
            image: None,
            expanded,
            started: Instant::now(),
            finished: (status != ToolStatus::Running && status != ToolStatus::Queued)
                .then(Instant::now),
        }
    }

    /// Every card variant — finished, running, expanded, live streaming and
    /// skill — shares the same border geometry at every width.
    #[test]
    fn every_card_state_shares_one_box_geometry() {
        let app = seeded_app();
        for width in [16u16, 24, 40, 80] {
            let mut skill = CardBox::new("Skill: godot loaded", "", width);
            skill.text("preview", theme::tool_text());
            let variants: Vec<Vec<Line<'static>>> = vec![
                app.card_lines(&sample_card(ToolStatus::Ok, false), width),
                app.card_lines(&sample_card(ToolStatus::Ok, true), width),
                app.card_lines(&sample_card(ToolStatus::Err, false), width),
                app.card_lines(&sample_card(ToolStatus::Running, false), width),
                app.card_lines(&sample_card(ToolStatus::Queued, false), width),
                App::live_tool_card_lines("{\"tool\": \"bash\"", width),
                skill.finish(),
            ];
            let box_ = glyphs::tool_box();
            for lines in variants {
                assert!(lines.len() >= 3, "card at width {width} lost its borders");
                let top = line_text(&lines[0]);
                let bottom = line_text(lines.last().unwrap());
                assert!(
                    top.starts_with(box_.top_left) && top.ends_with(box_.top_right),
                    "top border missing at width {width}: {top}"
                );
                assert!(
                    bottom.starts_with(box_.bottom_left) && bottom.ends_with(box_.bottom_right),
                    "bottom border missing at width {width}: {bottom}"
                );
                for line in &lines {
                    assert_eq!(
                        UnicodeWidthStr::width(line_text(line).as_str()),
                        width as usize,
                        "card row is wider or narrower than its box at width {width}: {}",
                        line_text(line)
                    );
                }
            }
        }
    }

    /// Wide characters in a title must not push the top-right corner out of
    /// alignment: border math uses display cells, not `chars().count()`.
    #[test]
    fn wide_glyphs_in_card_titles_keep_borders_aligned() {
        for title in ["Skill: 漢字 loaded", "[TOOL: 🖼️ ] ", &"x".repeat(60)] {
            let lines = CardBox::new(title, "✓ ok · 0.1s ", 24).finish();
            for line in &lines {
                assert_eq!(
                    UnicodeWidthStr::width(line_text(line).as_str()),
                    24,
                    "card row drifted: {}",
                    line_text(line)
                );
            }
        }
    }
}
