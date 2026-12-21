//! Building the chat lines the viewport scrolls.

use crate::llm::split_tool_block;
use crate::tui::chrome::glyphs;
use crate::tui::chrome::theme;
use crate::tui::render::markdown;
use crate::tui::render::wrap;
use ratatui::text::Line;
use ratatui::text::Span;

use super::model::{DisplayRole, TranscriptItem};
use super::text::{first_line_preview, pixy_label_spans, split_thinking};
use super::App;

/// The live thinking box is a fixed 12 rows, padded with empty gutter rows
/// while the model has not thought that much yet. A box that grows with every
/// token shoves the answer down the pane on each frame — that is the flicker.
/// The overflow count lives in the label so no row appears or vanishes.
const LIVE_THINKING_ROWS: usize = 12;
/// One logical transcript row before wrapping: the line to draw, the styled
/// prefix that wrapped continuation lines repeat (hanging indent — thinking
/// gutter, quote bar, list marker), and the tool card that owns the row for
/// click routing. Replaces parallel lines/owners vectors so the three never
/// drift apart.
struct TranscriptRow {
    pub(super) line: Line<'static>,
    pub(super) hanging: Vec<Span<'static>>,
    pub(super) owner: Option<u64>,
}

impl TranscriptRow {
    /// A plain row: no hanging prefix, no card owner.
    fn plain(line: Line<'static>) -> Self {
        Self {
            line,
            hanging: Vec::new(),
            owner: None,
        }
    }

    /// A row owned by a tool card (click routing).
    fn owned(line: Line<'static>, owner: u64) -> Self {
        Self {
            line,
            hanging: Vec::new(),
            owner: Some(owner),
        }
    }

    /// One thinking line: gutter bar on the first row, repeated as the
    /// hanging prefix so wrapped continuations stay attached to the block.
    fn thinking(line: &str) -> Self {
        let gutter = Span::styled("   │ ".to_string(), theme::reasoning_gutter());
        Self {
            line: Line::from(vec![
                gutter.clone(),
                Span::styled(line.to_string(), theme::reasoning_text()),
            ]),
            hanging: vec![gutter],
            owner: None,
        }
    }

    /// A markdown-rendered line with its reported hanging prefix.
    fn from_rendered(rendered: markdown::RenderedLine) -> Self {
        Self {
            line: rendered.line,
            hanging: rendered.hanging,
            owner: None,
        }
    }
}

impl App {
    /// Transcript rows plus a parallel map of "which tool card owns this
    /// line" — used to route mouse clicks back to card toggles.
    pub(super) fn chat_lines(&self, width: u16) -> (Vec<Line<'static>>, Vec<Option<u64>>) {
        let mut rows: Vec<TranscriptRow> = Vec::new();
        for item in &self.transcript {
            match item {
                TranscriptItem::User(text) => {
                    rows.push(TranscriptRow::plain(
                        self.message_line(DisplayRole::User, text.clone()),
                    ));
                }
                TranscriptItem::Assistant { content, cancelled } => {
                    let (visible, thinking) = split_thinking(content);
                    if let Some(think) = thinking.filter(|t| !t.trim().is_empty()) {
                        rows.push(TranscriptRow::plain(Line::from(vec![
                            Span::styled(
                                format!(" {} ", glyphs::thinking()),
                                theme::reasoning_label(),
                            ),
                            Span::styled(
                                "THINKING (hidden from answer)".to_string(),
                                theme::reasoning_label(),
                            ),
                        ])));
                        for line in think.lines().take(24) {
                            rows.push(TranscriptRow::thinking(line));
                        }
                        let total = think.lines().count();
                        if total > 24 {
                            rows.push(TranscriptRow::plain(Line::from(Span::styled(
                                format!("   └ … {} more thinking lines", total - 24),
                                theme::reasoning_gutter(),
                            ))));
                        }
                    }
                    if !visible.trim().is_empty() {
                        let mut rendered = markdown::render(&visible);
                        if let Some(first) = rendered.first_mut() {
                            first.line.spans.splice(0..0, pixy_label_spans());
                        }
                        if *cancelled {
                            if let Some(last) = rendered.last_mut() {
                                last.line.spans.push(Span::styled(
                                    format!("  {} cancelled", glyphs::cancelled()),
                                    theme::tool_text(),
                                ));
                            }
                        }
                        rows.extend(rendered.into_iter().map(TranscriptRow::from_rendered));
                        rows.push(TranscriptRow::plain(Line::from("")));
                    } else if *cancelled {
                        rows.push(TranscriptRow::plain(Line::from(Span::styled(
                            format!("  {} cancelled", glyphs::cancelled()),
                            theme::tool_text(),
                        ))));
                    }
                }
                TranscriptItem::Tool(card) => {
                    for line in self.card_lines(card, width) {
                        rows.push(TranscriptRow::owned(line, card.id));
                    }
                    if let Some(image) = &card.image {
                        if self.inline_images {
                            // Label row + the blank rows the terminal's image
                            // layer will occupy. The anchor scan finds this
                            // block by its label prefix (see image_anchors_for).
                            let (_, block_rows) = self.image_cell_rect(image, width);
                            rows.push(TranscriptRow::owned(
                                Self::image_label_line(image, width),
                                card.id,
                            ));
                            for _ in 0..block_rows {
                                rows.push(TranscriptRow::owned(Line::from(""), card.id));
                            }
                        } else {
                            rows.push(TranscriptRow::owned(
                                Self::image_fallback_line(image, width),
                                card.id,
                            ));
                        }
                    }
                }
                TranscriptItem::Error(text) => {
                    rows.push(TranscriptRow::plain(
                        self.message_line(DisplayRole::Error, text.clone()),
                    ));
                }
                TranscriptItem::System(text) => {
                    rows.push(TranscriptRow::plain(
                        self.message_line(DisplayRole::System, text.clone()),
                    ));
                }
                TranscriptItem::Note(text) => {
                    rows.push(TranscriptRow::plain(Line::from(Span::styled(
                        text.clone(),
                        theme::tool_text(),
                    ))));
                }
            }
        }
        if let Some(streaming) = &self.streaming {
            // Live tail: re-laid out every frame, never cached.
            let (visible, thinking) = split_thinking(&streaming.text);
            if let Some(think) = thinking.filter(|t| !t.trim().is_empty()) {
                let think_lines: Vec<&str> = think.lines().collect();
                let tail = &think_lines[think_lines.len().saturating_sub(LIVE_THINKING_ROWS)..];
                let hidden = think_lines.len() - tail.len();
                let label = if hidden > 0 {
                    format!("THINKING (live) · {} earlier lines", hidden)
                } else {
                    "THINKING (live)".to_string()
                };
                rows.push(TranscriptRow::plain(Line::from(vec![
                    Span::styled(
                        format!(" {} ", glyphs::thinking()),
                        theme::reasoning_label(),
                    ),
                    Span::styled(label, theme::reasoning_label()),
                ])));
                for line in tail {
                    rows.push(TranscriptRow::thinking(line));
                }
                for _ in tail.len()..LIVE_THINKING_ROWS {
                    rows.push(TranscriptRow::thinking(""));
                }
            }
            if !visible.trim().is_empty() {
                let (prose, tool_body) = split_tool_block(&visible);
                if !prose.trim().is_empty() {
                    let mut rendered = markdown::render_live(&prose);
                    if let Some(first) = rendered.first_mut() {
                        first.line.spans.splice(0..0, pixy_label_spans());
                    }
                    rows.extend(rendered.into_iter().map(TranscriptRow::from_rendered));
                }
                // A tool call streaming in: render the complete card template
                // and fill it live instead of dumping raw JSON (design §4).
                if let Some(body) = tool_body {
                    for line in Self::live_tool_card_lines(&body, width) {
                        rows.push(TranscriptRow::plain(line));
                    }
                }
            }
        }
        // Queued messages stay visible while the agent runs (§6 MUST).
        for text in &self.queue {
            let preview = first_line_preview(text, 48);
            rows.push(TranscriptRow::plain(Line::from(Span::styled(
                format!(
                    " {} {} {preview}",
                    glyphs::queued_msg(),
                    glyphs::user_marker()
                ),
                theme::reasoning_text(),
            ))));
        }
        rows.push(TranscriptRow::plain(Line::from("")));
        Self::wrap_transcript(rows, width)
    }

    /// Wrap every transcript row to the pane width, expanding the owner map
    /// in lock-step so click routing keeps pointing wrapped rows at their
    /// tool card. Rows carry a hanging prefix (thinking gutter, quote bar,
    /// list marker) that wrapped continuation lines repeat, so paragraphs
    /// stay visually attached to their first line. The viewport must never
    /// truncate (design §3): wrapping here keeps renderer, scroll math and
    /// selection mapping in agreement — one wrapped line is one visual row.
    fn wrap_transcript(
        rows: Vec<TranscriptRow>,
        width: u16,
    ) -> (Vec<Line<'static>>, Vec<Option<u64>>) {
        let mut wrapped_lines = Vec::with_capacity(rows.len());
        let mut wrapped_owners = Vec::with_capacity(rows.len());
        for row in rows {
            for wrapped in wrap::wrap_line_hanging(row.line, width, &row.hanging) {
                wrapped_lines.push(wrapped);
                wrapped_owners.push(row.owner);
            }
        }
        (wrapped_lines, wrapped_owners)
    }

    /// Label prefix on a user row: `[name] ★ > `. One source of truth, so the
    /// tests that address cells by column can derive the offset instead of
    /// hardcoding a width that silently drifts with the name.
    pub(super) fn user_label_prefix(&self) -> String {
        format!("[{}] {} > ", self.user_name, glyphs::star())
    }

    fn message_line(&self, role: DisplayRole, content: String) -> Line<'static> {
        let (label, label_style, text_style) = match role {
            // The user's own name, not an anonymous `[USER]` slot: the
            // transcript is a conversation with a person.
            DisplayRole::User => (
                self.user_label_prefix(),
                theme::user_label(),
                theme::user_text(),
            ),
            DisplayRole::Error => (
                format!("[ERROR] {} > ", glyphs::err()),
                theme::error_text(),
                theme::error_text(),
            ),
            DisplayRole::System => (
                format!("[SYSTEM] {} > ", glyphs::cancelled()),
                theme::error_text(),
                theme::error_text(),
            ),
        };
        Line::from(vec![
            Span::styled(label, label_style),
            Span::styled(content, text_style),
        ])
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use std::time::Instant;

    use crate::tui::chrome::glyphs;

    use super::LIVE_THINKING_ROWS;
    use crate::tui::app::model::{StreamingBuf, TranscriptItem};
    /// Thinking paragraphs keep their gutter on every wrapped row: wrapped
    /// continuation lines align under the block text (hanging indent) instead
    /// of drifting to column 0 — the ragged look from the reported screenshot.
    #[test]
    fn thinking_paragraphs_keep_the_gutter_on_wrapped_rows() {
        let mut app = seeded_app();
        app.transcript.clear();
        let think = "Now let me also do a headless logic test — simulate the game logic without THREE? That's harder. But I could at least test the pure logic by stubbing. Maybe a quick smoke test with a fake THREE stub in node to catch runtime errors in reset/step.";
        app.transcript.push(TranscriptItem::Assistant {
            content: format!("<thinking>{think}</thinking>"),
            cancelled: false,
        });
        let (lines, owners) = app.chat_lines(60);
        assert_eq!(lines.len(), owners.len());
        let texts: Vec<String> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        // Row 0 is the THINKING header; every text row below it is guttered.
        // (chat_lines always appends one blank spacer row at the very end.)
        assert!(texts.len() > 2, "paragraph must wrap at width 60");
        let body: Vec<&String> = texts
            .iter()
            .skip(1)
            .filter(|row| !row.trim().is_empty())
            .collect();
        assert!(
            body.iter().all(|row| row.starts_with("   │ ")),
            "rows lost the gutter: {texts:?}"
        );
    }

    /// A tool call that is still streaming renders as a complete card
    /// template — borders + tool name + live arg fill — never raw JSON.
    #[test]
    fn streaming_tool_block_renders_live_card_not_raw_json() {
        let mut app = seeded_app();
        app.streaming = Some(StreamingBuf {
            text: "let me write it ```tool {\"tool\": \"bash\", \"command\": \"ls".to_string(),
            started: Instant::now(),
        });
        let (lines, _) = app.chat_lines(80);
        let text: String = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");

        let box_ = glyphs::tool_box();
        assert!(
            text.contains("[TOOL: bash]"),
            "live card title missing: {text}"
        );
        assert!(text.contains("streaming"), "streaming status missing");
        assert!(
            text.contains(box_.top_left) && text.contains(box_.bottom_right),
            "card borders missing"
        );
        assert!(
            !text.contains("```tool"),
            "raw tool fence leaked into the transcript"
        );
        assert!(
            text.contains("let me write it"),
            "prose before the tool block lost"
        );
    }

    /// The live thinking box is a constant 13 rows — label plus 12 body rows —
    /// whether the model has thought one line or forty. A box that grows per
    /// token shoves the answer down the pane every frame; that is the flicker.
    #[test]
    fn the_live_thinking_box_never_changes_height() {
        let row_texts = |think_lines: usize| {
            let mut app = seeded_app();
            app.streaming = Some(StreamingBuf {
                text: format!("<thinking>{}</thinking>", "step.\n".repeat(think_lines)),
                started: Instant::now(),
            });
            let (lines, _) = app.chat_lines(60);
            lines
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };

        for count in [1usize, 5, LIVE_THINKING_ROWS, LIVE_THINKING_ROWS + 8] {
            let texts = row_texts(count);
            let label = texts
                .iter()
                .position(|row| row.contains("THINKING (live)"))
                .expect("live thinking label missing");
            let body: Vec<&String> = texts
                .iter()
                .skip(label + 1)
                .take(LIVE_THINKING_ROWS)
                .filter(|row| row.starts_with("   │ "))
                .collect();
            assert_eq!(
                body.len(),
                LIVE_THINKING_ROWS,
                "{count} thinking lines: box is not a fixed {LIVE_THINKING_ROWS} rows"
            );
        }
    }
}
