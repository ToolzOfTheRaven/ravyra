//! Building the chat lines the viewport scrolls.

use crate::tui::chrome::glyphs;
use crate::tui::chrome::theme;
use crate::tui::render::markdown;
use crate::tui::render::wrap;
use ratatui::text::Line;
use ratatui::text::Span;
use ravyra_infrastructure::llm::split_tool_block;

use super::App;
use super::cards::CardBox;
use super::model::{DisplayRole, TranscriptItem};
use super::text::{first_line_preview, ravyra_label_spans, split_thinking};

/// A folded thinking box is never shorter than `MIN_THINKING_ROWS` and never
/// taller than `THINKING_ROWS`; Ctrl+O opens one all the way. The floor keeps a
/// one-line thought readable as a box, the ceiling stops a long stream from
/// shoving the answer down the pane on every frame.
const MIN_THINKING_ROWS: usize = 3;
const THINKING_ROWS: usize = 12;
/// Lines of the skill markdown visible while a force-loaded skill card is
/// folded. Ctrl+O opens the whole file.
const SKILL_CARD_ROWS: usize = 3;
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

/// One thinking box: a label carrying the line count, the body (every line
/// when open, the first `THINKING_ROWS` when folded), and a footer saying which
/// way Ctrl+O goes. Each assistant turn keeps its own, so a long session reads
/// as a stack of boxes instead of one that mutates in place.
fn thinking_box_rows(think: &str, open: bool) -> Vec<TranscriptRow> {
    let lines: Vec<&str> = think.lines().collect();
    let hidden = lines.len().saturating_sub(THINKING_ROWS);
    let mut rows = vec![TranscriptRow::plain(Line::from(vec![
        Span::styled(
            format!(" {} ", glyphs::thinking()),
            theme::reasoning_label(),
        ),
        Span::styled(
            format!("THINKING · {} lines", lines.len()),
            theme::reasoning_label(),
        ),
    ]))];
    let body: &[&str] = if open {
        &lines
    } else {
        &lines[..lines.len().min(THINKING_ROWS)]
    };
    for line in body {
        rows.push(TranscriptRow::thinking(line));
    }
    // Below the floor the box still stands: pad the gutter so a one-line
    // thought reads as a box instead of a stray row.
    for _ in body.len()..MIN_THINKING_ROWS {
        rows.push(TranscriptRow::thinking(""));
    }
    let footer = if open {
        Some("   └ Ctrl+O folds".to_string())
    } else if hidden > 0 {
        Some(format!("   └ … {hidden} more lines · Ctrl+O"))
    } else {
        None
    };
    if let Some(footer) = footer {
        rows.push(TranscriptRow::plain(Line::from(Span::styled(
            footer,
            theme::reasoning_gutter(),
        ))));
    }
    rows
}

impl App {
    /// Transcript rows plus a parallel map of "which tool card owns this
    /// line" — used to route mouse clicks back to card toggles.
    pub(super) fn chat_lines(&self, width: u16) -> (Vec<Line<'static>>, Vec<Option<u64>>) {
        let mut rows: Vec<TranscriptRow> = Vec::new();
        for item in &self.transcript {
            match item {
                TranscriptItem::User(text) => {
                    rows.extend(self.labeled_markdown_rows(DisplayRole::User, text));
                }
                TranscriptItem::Skill {
                    name,
                    instructions,
                    expanded,
                } => {
                    rows.extend(Self::skill_card_rows(name, instructions, *expanded, width));
                }
                TranscriptItem::Assistant {
                    content,
                    cancelled,
                    thinking_open,
                } => {
                    let (visible, thinking) = split_thinking(content);
                    if let Some(think) = thinking.filter(|t| !t.trim().is_empty()) {
                        rows.extend(thinking_box_rows(&think, *thinking_open));
                    }
                    if !visible.trim().is_empty() {
                        let mut rendered = markdown::render(&visible);
                        if let Some(first) = rendered.first_mut() {
                            first.line.spans.splice(0..0, ravyra_label_spans());
                        }
                        if *cancelled && let Some(last) = rendered.last_mut() {
                            last.line.spans.push(Span::styled(
                                format!("  {} cancelled", glyphs::cancelled()),
                                theme::tool_text(),
                            ));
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
                    rows.extend(self.labeled_markdown_rows(DisplayRole::Error, text));
                }
                TranscriptItem::System(text) => {
                    rows.extend(self.labeled_markdown_rows(DisplayRole::System, text));
                }
                TranscriptItem::Note(text) => {
                    // Notes are markdown too, just dimmed: inline code, links
                    // and emphasis stay legible without shouting over replies.
                    let rendered = markdown::render_with_base(text, theme::tool_text());
                    rows.extend(rendered.into_iter().map(TranscriptRow::from_rendered));
                }
                TranscriptItem::Markdown(text) => {
                    // The help page: headings, tables and inline code earn
                    // their theme styles here instead of arriving as one flat
                    // string. The renderer caches on the text, so a page that
                    // is opened twice costs one parse.
                    let rendered = markdown::render(text);
                    rows.extend(rendered.into_iter().map(TranscriptRow::from_rendered));
                    rows.push(TranscriptRow::plain(Line::from("")));
                }
            }
        }
        if let Some(streaming) = &self.streaming {
            // Live tail: re-laid out every frame, never cached.
            let (visible, thinking) = split_thinking(&streaming.text);
            if let Some(think) = thinking.filter(|t| !t.trim().is_empty()) {
                let think_lines: Vec<&str> = think.lines().collect();
                let height = think_lines.len().clamp(MIN_THINKING_ROWS, THINKING_ROWS);
                let tail = &think_lines[think_lines.len().saturating_sub(height)..];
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
                for _ in tail.len()..height {
                    rows.push(TranscriptRow::thinking(""));
                }
            }
            if !visible.trim().is_empty() {
                let (prose, tool_body) = split_tool_block(&visible);
                if !prose.trim().is_empty() {
                    let mut rendered = markdown::render_live(&prose);
                    if let Some(first) = rendered.first_mut() {
                        first.line.spans.splice(0..0, ravyra_label_spans());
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
        // Queued messages stay visible while the agent runs (§6 MUST). Their
        // one-line preview goes through markdown like every other info row.
        for text in &self.queue {
            let preview = first_line_preview(text, 48);
            let mut rendered = markdown::render_with_base(&preview, theme::reasoning_text());
            if let Some(first) = rendered.first_mut() {
                first.line.spans.splice(
                    0..0,
                    [Span::styled(
                        format!(" {} {} ", glyphs::queued_msg(), glyphs::user_marker()),
                        theme::reasoning_text(),
                    )],
                );
            }
            rows.extend(rendered.into_iter().map(TranscriptRow::from_rendered));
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

    /// Rows of a force-loaded skill card: a titled top border, the first
    /// `SKILL_CARD_ROWS` markdown content lines (or all of them while
    /// expanded), a fold/expand hint footer, and the bottom border. The
    /// full instructions still reach the model unchanged — display-only.
    fn skill_card_rows(
        name: &str,
        instructions: &str,
        expanded: bool,
        width: u16,
    ) -> Vec<TranscriptRow> {
        let mut box_ = CardBox::new(&format!("Skill: {} loaded", name), "", width);
        // Blank separator lines between paragraphs are not content: they
        // neither count toward the preview lines nor the hidden hint.
        let content: Vec<markdown::RenderedLine> = markdown::render(instructions)
            .into_iter()
            .filter(|line| {
                !line
                    .line
                    .spans
                    .iter()
                    .all(|span| span.content.trim().is_empty())
            })
            .collect();
        let hidden = content.len().saturating_sub(SKILL_CARD_ROWS);
        let body: &[markdown::RenderedLine] = if expanded {
            &content
        } else {
            &content[..content.len().min(SKILL_CARD_ROWS)]
        };
        for rendered in body.iter().cloned() {
            box_.rendered(rendered);
        }
        if expanded {
            box_.text("Ctrl+O folds", theme::tool_text());
        } else if hidden > 0 {
            box_.text(
                &format!("… {} more lines — Ctrl+O expands", hidden),
                theme::tool_text(),
            );
        }
        box_.finish()
            .into_iter()
            .map(TranscriptRow::plain)
            .collect()
    }

    /// Labelled info rows (user turn, errors, system notices) built through
    /// the markdown renderer with a role-specific base style. The label keeps
    /// its own style on the first line; headings, lists, inline code and links
    /// inside the message get their theme styles like assistant replies.
    fn labeled_markdown_rows(&self, role: DisplayRole, content: &str) -> Vec<TranscriptRow> {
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
        let mut rendered = markdown::render_with_base(content, text_style);
        if rendered.is_empty() {
            return vec![TranscriptRow::plain(Line::from(Span::styled(
                label,
                label_style,
            )))];
        }
        rendered[0]
            .line
            .spans
            .splice(0..0, [Span::styled(label, label_style)]);
        rendered
            .into_iter()
            .map(TranscriptRow::from_rendered)
            .collect()
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use std::time::Instant;

    use crate::tui::chrome::glyphs;

    use super::{MIN_THINKING_ROWS, THINKING_ROWS};
    use crate::tui::app::App;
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
            thinking_open: false,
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

    /// The live box stays between its floor and its ceiling: three rows for a
    /// short thought, twelve for a long one, never more. Growing without bound
    /// would shove the answer down the pane every frame.
    #[test]
    fn the_live_thinking_box_stays_between_floor_and_ceiling() {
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

        for count in [1usize, 2, 5, THINKING_ROWS, THINKING_ROWS + 8] {
            let texts = row_texts(count);
            let label = texts
                .iter()
                .position(|row| row.contains("THINKING (live)"))
                .expect("live thinking label missing");
            let body: Vec<&String> = texts
                .iter()
                .skip(label + 1)
                .take(THINKING_ROWS)
                .filter(|row| row.starts_with("   │ "))
                .collect();
            assert_eq!(
                body.len(),
                count.clamp(MIN_THINKING_ROWS, THINKING_ROWS),
                "{count} thinking lines: box is outside {MIN_THINKING_ROWS}..={THINKING_ROWS}"
            );
        }
    }

    /// Every turn keeps its own thinking box, folded to `THINKING_ROWS` until
    /// it is opened — and opening one must not open its neighbours.
    #[test]
    fn each_turn_keeps_its_own_expandable_thinking_box() {
        let mut app = seeded_app();
        for turn in 1..=2 {
            app.transcript.push(TranscriptItem::Assistant {
                content: format!(
                    "<thinking>{}</thinking>answer {turn}",
                    "step.\n".repeat(THINKING_ROWS + 8)
                ),
                cancelled: false,
                thinking_open: false,
            });
        }
        let transcript_text = |app: &crate::tui::app::App| {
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
                .join("\n")
        };

        let folded = transcript_text(&app);
        assert_eq!(
            folded.matches("THINKING ·").count(),
            2,
            "one box per thinking turn, not one shared box"
        );
        assert!(
            folded.contains("more lines · Ctrl+O"),
            "a folded box must offer the key that opens it: {folded}"
        );

        app.toggle_nearest_expandable();
        let opened = transcript_text(&app);
        assert_eq!(
            opened.matches("Ctrl+O folds").count(),
            1,
            "Ctrl+O opened every box instead of the newest one"
        );
        assert_eq!(
            opened.matches("more lines · Ctrl+O").count(),
            1,
            "the older box must stay folded while the newest one opens"
        );
        assert!(opened.contains("answer 2"), "the answer text was lost");
    }

    /// The folded skill card shows the headline, the first markdown body
    /// lines and the expand hint — never the tail; Ctrl+O opens the whole
    /// file and the footer offers to fold it back.
    #[test]
    fn skill_card_folds_to_a_preview_and_opens_with_ctrl_o() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::Skill {
            name: "godot".to_string(),
            instructions: "line one\n\nline two\n\nline three\n\nline four".to_string(),
            expanded: false,
        });
        let text = |app: &App| {
            let (lines, _) = app.chat_lines(80);
            lines
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let folded = text(&app);
        assert!(
            folded.contains("Skill: godot loaded"),
            "the card needs its headline: {folded}"
        );
        assert!(folded.contains("line three"), "the preview body is missing");
        assert!(
            !folded.contains("line four"),
            "the folded card must hide the tail: {folded}"
        );
        assert!(
            folded.contains("Ctrl+O expands"),
            "the folded card must offer the key: {folded}"
        );

        app.handle_key(ctrl(crossterm::event::KeyCode::Char('o')));
        let opened = text(&app);
        assert!(
            opened.contains("line four"),
            "Ctrl+O must open the whole skill: {opened}"
        );
        assert!(
            opened.contains("Ctrl+O folds"),
            "the expanded card must offer to fold back: {opened}"
        );
        assert!(
            !opened.contains("more lines"),
            "nothing is hidden while expanded: {opened}"
        );
    }

    /// Every info row in the conversation — user turns, errors, system
    /// notices, notes and queued messages — goes through the markdown renderer,
    /// so inline code and headings are styled instead of arriving as flat text.
    #[test]
    fn all_info_rows_are_markdown_formatted() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::User(
            "please check `src/main.rs`".to_string(),
        ));
        app.transcript
            .push(TranscriptItem::Error("**failed**: `bash`".to_string()));
        app.transcript
            .push(TranscriptItem::System("### notice".to_string()));
        app.transcript
            .push(TranscriptItem::Note("see `docs` for help".to_string()));
        app.queue.push("`queued` message".to_string());

        let (lines, _) = app.chat_lines(80);
        let texts: Vec<String> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        let joined = texts.join("\n");
        // Labels stay on their own role's first line.
        assert!(joined.contains(&format!("{}please check", app.user_label_prefix())));
        assert!(joined.contains("[ERROR]"));
        assert!(joined.contains("[SYSTEM]"));
        assert!(joined.contains("notice"));
        assert!(joined.contains("queued message"));
        // Backticks are consumed by CommonMark and rendered as inline code,
        // not left as literal markdown syntax in a plain span.
        assert!(!joined.contains('`'), "raw markdown leaked: {joined}");
        let inline_code = crate::tui::chrome::theme::inline_code();
        let code_spans: Vec<&str> = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .filter(|span| span.style == inline_code)
            .map(|span| span.content.as_ref())
            .collect();
        for expected in ["src/main.rs", "bash", "docs", "queued"] {
            assert!(
                code_spans.contains(&expected),
                "info text `{expected}` was not styled as inline code: {code_spans:?}"
            );
        }
        let heading_style =
            crate::tui::chrome::theme::heading(pulldown_cmark::HeadingLevel::H3 as u8);
        assert!(
            lines
                .iter()
                .flatten()
                .any(|span| span.style == heading_style),
            "system notice heading was not styled as a heading"
        );
    }

    /// Skill cards use the same box primitive as tool cards: every body row
    /// (including wrapped markdown with wide glyphs) has the same display width
    /// as its borders.
    #[test]
    fn skill_card_body_rows_align_with_its_borders() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::Skill {
            name: "godot".to_string(),
            instructions: "# 漢字 heading\n\n- item **one**\n- item `two`\n\nlast line".to_string(),
            expanded: true,
        });
        let (lines, _) = app.chat_lines(40);
        let width = |line: &ratatui::text::Line<'static>| -> usize {
            line.spans
                .iter()
                .map(|span| unicode_width::UnicodeWidthStr::width(&*span.content))
                .sum()
        };
        let box_ = glyphs::tool_box();
        // Drop the trailing blank spacer appended by chat_lines.
        let card = &lines[..lines.len().saturating_sub(1)];
        assert!(card.len() > 4, "skill card has no body: {card:?}");
        assert!(
            width(&card[0]) == 40,
            "top border width {}",
            width(&card[0])
        );
        assert!(
            width(card.last().unwrap()) == 40,
            "bottom border width {}",
            width(card.last().unwrap())
        );
        for (i, line) in card.iter().enumerate() {
            assert_eq!(
                width(line),
                40,
                "row {i} drifted from its borders: {line:?}"
            );
        }
        let text = card
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains(box_.top_left) && text.contains(box_.bottom_right));
    }
}
