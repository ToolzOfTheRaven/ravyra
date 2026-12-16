//! Rendering helpers for the TUI: banner, chat viewport, input bar, status bar.

use ratatui::{
    layout::{Alignment, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
    Frame,
};

use super::{glyphs, theme};

/// What the header bar needs to draw itself (built by the app each frame).
pub struct HeaderInfo<'a> {
    pub model: &'a str,
    /// Active thinking/reasoning level label (off/low/medium/high/extra high).
    pub thinking: &'a str,
    /// Context usage percent (0-100).
    pub context_pct: u8,
    /// Session token estimate for the context meter.
    pub session_tokens: usize,
    /// Model context window in tokens.
    pub context_window: usize,
    /// Vision mode label (auto/on/off).
    pub vision: &'a str,
}

/// Draw the top header bar (design example): a 3-row rounded frame with the
/// Pixy identity on the left and model + context meter on the right, both on
/// the middle row. ratatui 0.29 has no left/right title slots, so both are
/// drawn as overlay paragraphs inside the frame.
pub fn draw_header(frame: &mut Frame, area: Rect, info: &HeaderInfo) {
    if area.width < 10 || area.height < 3 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::chat_border())
        .style(Style::default().bg(theme::surface()));
    frame.render_widget(block, area);

    let left = Line::from(Span::styled(
        format!(" {} PIXY v{} ", glyphs::heart(), env!("CARGO_PKG_VERSION")),
        theme::pixy_label(),
    ));
    let vision = format!("img {}", info.vision);
    let right = Line::from(Span::styled(
        format!(
            " {} · think {} · {} · ctx {}% · {} / {}k {} ",
            info.model,
            info.thinking,
            vision,
            info.context_pct,
            info.session_tokens,
            info.context_window / 1000,
            glyphs::dot(),
        ),
        theme::tagline(),
    ));
    let middle_row = Rect {
        x: area.x + 2,
        y: area.y + 1,
        width: area.width.saturating_sub(4),
        height: 1,
    };
    frame.render_widget(Paragraph::new(left), middle_row);
    frame.render_widget(
        Paragraph::new(right).alignment(Alignment::Right),
        middle_row,
    );
}

/// Draw the chat history as a scrollable, bordered viewport.
/// `lines` are already styled; `scroll` is how many lines up we have moved.
pub fn draw_chat(frame: &mut Frame, area: Rect, lines: Vec<Line>, scroll: u16) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::chat_border())
        .title(format!(
            " {} conversation {} ",
            glyphs::heart(),
            glyphs::heart()
        ))
        .title_style(theme::pixy_label());
    // Lines arrive pre-wrapped to the pane width from the app, so this wrap
    // is a safety net only — it keeps pathological lines visible instead of
    // silently truncating them.
    let paragraph = Paragraph::new(lines)
        .block(block)
        .scroll((scroll, 0))
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, area);
}

/// What the input pane needs to draw itself (built by the app each frame).
pub struct InputView<'a> {
    pub text: &'a str,
    /// Byte offset of the cursor within `text`.
    pub cursor: usize,
    /// Attachment chips created from bracketed paste (§7).
    pub chips: &'a [String],
    pub queued: usize,
    pub active: bool,
}

/// Draw the input pane: attachment chips, multi-line text with a block
/// cursor, and the queued-message count in the title.
pub fn draw_input(frame: &mut Frame, area: Rect, view: &InputView) {
    let border_style = if view.active {
        theme::pink()
    } else {
        theme::dim()
    };
    let title = if view.queued > 0 {
        format!(
            " {} you {} {} queued ",
            glyphs::star(),
            glyphs::queued_msg(),
            view.queued
        )
    } else {
        format!(" {} you ", glyphs::star())
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_style))
        .title(title)
        .title_style(theme::user_label())
        .style(theme::input_bar());
    let paragraph = Paragraph::new(input_lines(view)).block(block);
    frame.render_widget(paragraph, area);
}

/// Width of the `★ > ` input prompt in characters (same in both glyph modes).
const PROMPT_WIDTH: usize = 4;

/// Dim hint shown in the input line while it is empty.
const EMPTY_HINT: &str = "say something…";

/// The input prompt: user star, arrow, and a space.
fn input_prompt() -> String {
    format!("{} > ", glyphs::star())
}

/// Chips first, then the text lines with the `★ >` prompt on the first line
/// and the block cursor spliced in (design example).
fn input_lines(view: &InputView) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = view
        .chips
        .iter()
        .map(|chip| {
            Line::from(Span::styled(
                format!(
                    " {} pasted {} chars — sent with your message ",
                    glyphs::clip(),
                    chip.chars().count()
                ),
                theme::chip(),
            ))
        })
        .collect();

    let (cursor_line, cursor_col) = locate_cursor(view.text, view.cursor);
    let empty = view.text.is_empty();
    for (i, text_line) in view.text.split('\n').enumerate() {
        let prefix = if i == 0 {
            Span::styled(input_prompt(), theme::user_label())
        } else {
            Span::raw(" ".repeat(PROMPT_WIDTH))
        };
        let mut spans = vec![prefix];
        if i == cursor_line {
            if empty {
                // Empty input: dim hint with the cursor on its first char.
                spans.extend(cursor_spans(
                    EMPTY_HINT,
                    cursor_col,
                    Style::default().fg(theme::dim()),
                ));
            } else {
                spans.extend(cursor_spans(text_line, cursor_col, Style::default()));
            }
        } else {
            spans.push(Span::raw(text_line.to_string()));
        }
        lines.push(Line::from(spans));
    }
    lines
}

/// (line index, char column) of the byte cursor within `text`.
fn locate_cursor(text: &str, cursor: usize) -> (usize, usize) {
    let head = &text[..cursor.min(text.len())];
    let line = head.matches('\n').count();
    let col = head
        .rsplit_once('\n')
        .map_or(head.chars().count(), |(_, tail)| tail.chars().count());
    (line, col)
}

/// Spans for one input line with the char under the cursor shown inverted.
/// `plain` styles the non-cursor part — dim for the placeholder hint.
fn cursor_spans(line: &str, col: usize, plain: Style) -> Vec<Span<'static>> {
    let chars: Vec<char> = line.chars().collect();
    let mut spans = Vec::new();
    if col > 0 {
        spans.push(Span::styled(chars[..col].iter().collect::<String>(), plain));
    }
    let marker = chars.get(col).copied().unwrap_or('█');
    spans.push(Span::styled(marker.to_string(), theme::cursor()));
    if col < chars.len() {
        spans.push(Span::styled(
            chars[col + 1..].iter().collect::<String>(),
            plain,
        ));
    }
    spans
}

/// Slash-command palette (§7): fuzzy candidates for the current `/query`,
/// drawn as an overlay pinned to the bottom of the chat area.
pub fn draw_command_palette(
    frame: &mut Frame,
    area: Rect,
    candidates: &[(&str, &str)],
    selected: usize,
) {
    if candidates.is_empty() || area.height < 3 {
        return;
    }
    let height = (candidates.len() as u16 + 2).min(area.height);
    let width = 44.min(area.width);
    let palette = Rect {
        x: area.x,
        y: area.bottom().saturating_sub(height),
        width,
        height,
    };
    let block = Block::default()
        .title(format!(
            " / commands — Tab completes, {}/{} selects, Enter runs ",
            glyphs::up(),
            glyphs::down()
        ))
        .title_style(theme::pixy_label())
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::chat_border())
        .style(Style::default().bg(theme::bg()));
    let rows: Vec<Line> = candidates
        .iter()
        .enumerate()
        .map(|(i, (name, desc))| {
            let style = if i == selected {
                theme::palette_selected()
            } else {
                theme::body_text()
            };
            Line::from(vec![
                Span::styled(format!(" {name}"), style),
                Span::styled(format!("  {desc}"), theme::chip()),
            ])
        })
        .collect();
    frame.render_widget(Clear, palette);
    frame.render_widget(Paragraph::new(rows).block(block), palette);
}

/// Draw the bottom status bar from a pre-built line (app owns the content).
pub fn draw_status(frame: &mut Frame, area: Rect, status: Line) {
    frame.render_widget(ratatui::widgets::Paragraph::new(status), area);
}

/// Inline approval modal for a side-effectful tool call (design notes §4).
/// Centered over the chat area; the keys (y/a/n/Esc) are handled by the app.
pub fn draw_approval_modal(frame: &mut Frame, area: Rect, tool: &str, summary: &str) {
    let height = 6u16.min(area.height);
    let width = area.width.clamp(46, 62).min(area.width);
    let modal = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };

    let summary: String = summary
        .chars()
        .take(width.saturating_sub(14) as usize)
        .collect();
    let block = Block::default()
        .title(Span::styled(
            format!(
                " {} {} pixy wants to run a tool {} ",
                glyphs::heart(),
                glyphs::gear(),
                glyphs::heart()
            ),
            theme::modal_title(),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::modal_border())
        .style(Style::default().bg(theme::bg()));
    let text = vec![
        Line::from(vec![
            Span::styled(" tool: ", theme::tool_text()),
            Span::styled(tool.to_string(), theme::pixy_label()),
        ]),
        Line::from(vec![
            Span::styled(" args: ", theme::tool_text()),
            Span::styled(summary, theme::user_text()),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(" [y] ", theme::ok_text()),
            Span::styled("yes   ", theme::body_text()),
            Span::styled(" [a] ", theme::warn_text()),
            Span::styled("always   ", theme::body_text()),
            Span::styled(" [n/Esc] ", theme::error_text()),
            Span::styled("no", theme::body_text()),
        ]),
    ];
    frame.render_widget(Clear, modal);
    frame.render_widget(Paragraph::new(text).block(block), modal);
}

/// Bottom-right rect of the "↓ new output" follow pill inside the chat area.
/// Pure function of the area so render and click routing agree.
pub fn follow_pill_rect(area: Rect) -> Rect {
    const WIDTH: u16 = 15;
    Rect {
        x: area.right().saturating_sub(WIDTH + 1),
        y: area.bottom().saturating_sub(2),
        width: WIDTH.min(area.width.saturating_sub(2)),
        height: 1,
    }
}

/// Draw the follow pill: new output arrived while the user scrolled up (§5).
pub fn draw_follow_pill(frame: &mut Frame, area: Rect) {
    let rect = follow_pill_rect(area);
    if rect.width < 6 || rect.height < 1 {
        return;
    }
    frame.render_widget(Clear, rect);
    let pill = Paragraph::new(Line::from(Span::styled(
        format!(" {} new output ", glyphs::pill()),
        theme::pill(),
    )))
    .alignment(ratatui::layout::Alignment::Center);
    frame.render_widget(pill, rect);
}
