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

/// Meta fields for the right side of the header, in *drop order*: the last
/// entry is sacrificed first when the terminal gets narrow. `ctx%` and the
/// token count are the most useful things in a header; the vision mode label
/// is the least, so it goes first.
fn meta_fields(info: &HeaderInfo) -> Vec<String> {
    vec![
        info.model.to_string(),
        format!("ctx {}%", info.context_pct),
        format!("{} / {}k", info.session_tokens, info.context_window / 1000),
        format!("think {}", info.thinking),
        format!("img {}", info.vision),
    ]
}

/// Join `fields` with `glyphs::dot()` separators, dropping fields from the end
/// (lowest priority first) until the result fits in `budget` characters.
/// Returns the rendered line, which is empty if even the first field cannot
/// fit. The separator comes from the glyph set so ASCII terminals get `|`.
fn fit_meta(fields: &[String], budget: usize) -> String {
    let sep = glyphs::dot();
    let mut take = fields.len();
    loop {
        if take == 0 {
            return String::new();
        }
        let candidate = fields[..take].join(sep);
        if candidate.chars().count() <= budget {
            return candidate;
        }
        take -= 1;
    }
}

/// Draw the top header bar (design example): a 3-row rounded frame with the
/// Pixy identity on the left and model + context meter on the right, both on
/// the middle row. ratatui 0.29 has no left/right title slots, so both are
/// drawn as overlay paragraphs inside the frame.
///
/// The two lines are laid out into *separate* measured rects and the meta line
/// drops fields by priority until it fits, so a narrow terminal degrades the
/// metadata instead of overwriting the identity mid-string.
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

    let middle_row = Rect {
        x: area.x + 2,
        y: area.y + 1,
        width: area.width.saturating_sub(4),
        height: 1,
    };
    let row_width = usize::from(middle_row.width);

    let identity = format!(" {} PIXY v{} ", glyphs::heart(), env!("CARGO_PKG_VERSION"));
    let id_width = identity.chars().count().min(row_width);
    let left = Line::from(Span::styled(identity, theme::pixy_label()));

    // Identity gets its full width first; the meta line only uses what is
    // genuinely left over. Below that the header collapses to identity alone
    // rather than colliding.
    let left_rect = Rect {
        width: id_width as u16,
        ..middle_row
    };
    let meta_budget = row_width.saturating_sub(id_width);

    let fields = meta_fields(info);
    let meta = fit_meta(&fields, meta_budget);

    frame.render_widget(Paragraph::new(left), left_rect);
    if !meta.is_empty() {
        let right_rect = Rect {
            x: middle_row.x + id_width as u16,
            width: meta_budget as u16,
            ..middle_row
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(meta, theme::tagline())))
                .alignment(Alignment::Right),
            right_rect,
        );
    }
}

/// Draw the chat history as a scrollable, bordered viewport.
/// `lines` are already styled; `scroll` is how many lines up we have moved.
/// `total_visual` and `view_height` are used to render a scroll position indicator.
pub fn draw_chat(
    frame: &mut Frame,
    area: Rect,
    lines: Vec<Line>,
    scroll: u16,
    total_visual: u16,
    view_height: u16,
) {
    let title = if total_visual > view_height && view_height > 0 {
        let top = scroll.saturating_add(1);
        let bottom = (scroll + view_height).min(total_visual);
        format!(
            " {} conversation  {top}-{bottom}/{total_visual} {} ",
            glyphs::heart(),
            glyphs::heart()
        )
    } else {
        format!(" {} conversation {} ", glyphs::heart(), glyphs::heart())
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::chat_border())
        .title(title)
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
///
/// The text is pre-wrapped to the pane width so the cursor never moves off
/// screen horizontally (M1). When the wrapped content is taller than the pane,
/// we scroll to keep the cursor row visible and show a `↑N more` marker.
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

    let inner_width = area.width.saturating_sub(2) as usize;
    let inner_height = area.height.saturating_sub(2) as usize;
    let (mut lines, cursor_row) = input_lines_wrapped(view, inner_width.max(1));
    let total = lines.len();
    let max_start = total.saturating_sub(inner_height.max(1));
    let start = cursor_row
        .saturating_sub(inner_height.saturating_sub(1))
        .min(max_start);
    if start > 0 && !lines.is_empty() {
        lines[start] = Line::from(Span::styled(
            format!("  ↑ {start} more"),
            theme::reasoning_gutter(),
        ));
    }
    if start + inner_height < total && inner_height > 0 {
        let hidden = total.saturating_sub(start + inner_height);
        if let Some(last) = lines.get_mut(start + inner_height - 1) {
            *last = Line::from(Span::styled(
                format!("  ↓ {hidden} more"),
                theme::reasoning_gutter(),
            ));
        }
    }

    let paragraph = Paragraph::new(lines).block(block).scroll((start as u16, 0));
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

/// Build input lines and return (lines, cursor_visual_row).
///
/// Wraps long lines to `width` so the cursor never goes off-screen (M1).
/// The cursor's visual row is tracked across wrapped segments.
fn input_lines_wrapped(view: &InputView, width: usize) -> (Vec<Line<'static>>, usize) {
    let width = width.max(4);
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
    let mut cursor_visual_row = lines.len();

    for (i, text_line) in view.text.split('\n').enumerate() {
        let prefix_width = PROMPT_WIDTH; // same for first/continuation
        let content_width = width.saturating_sub(prefix_width).max(1);
        let is_cursor_line = i == cursor_line;
        let line_chars: Vec<char> = if empty && is_cursor_line {
            EMPTY_HINT.chars().collect()
        } else {
            text_line.chars().collect()
        };
        let plain = if empty && is_cursor_line {
            Style::default().fg(theme::dim())
        } else {
            Style::default()
        };

        // Break the line into wrapped segments of `content_width` chars.
        let mut segments: Vec<(usize, usize)> = Vec::new(); // (start_char, end_char_excl)
        let mut pos = 0usize;
        let total_chars = line_chars.len();
        loop {
            let end = (pos + content_width).min(total_chars);
            // If this is not the last possible segment, try to break at whitespace.
            let actual_end = if end < total_chars {
                // find last space in [pos, end)
                let mut break_at = end;
                for j in (pos..end).rev() {
                    if line_chars[j] == ' ' {
                        break_at = j + 1; // include the space
                        break;
                    }
                }
                if break_at == pos {
                    end
                } else {
                    break_at
                }
            } else {
                end
            };
            segments.push((pos, actual_end));
            if actual_end >= total_chars {
                break;
            }
            pos = actual_end;
            if pos >= total_chars {
                break;
            }
        }
        if segments.is_empty() {
            segments.push((0, 0));
        }

        // Determine which segment holds the cursor.
        let mut cursor_seg = segments.len().saturating_sub(1);
        let mut cursor_col_in_seg = 0usize;
        if is_cursor_line {
            for (si, (s, e)) in segments.iter().enumerate() {
                if cursor_col >= *s
                    && (cursor_col < *e || (si == segments.len() - 1 && cursor_col <= *e))
                {
                    cursor_seg = si;
                    cursor_col_in_seg = cursor_col.saturating_sub(*s);
                    break;
                }
            }
            // clamp cursor col within segment
            let seg_len = segments[cursor_seg]
                .1
                .saturating_sub(segments[cursor_seg].0);
            if cursor_col_in_seg > seg_len {
                cursor_col_in_seg = seg_len;
            }
        }

        let base_row = lines.len();
        for (si, (s, e)) in segments.iter().enumerate() {
            let prefix = if i == 0 && si == 0 {
                Span::styled(input_prompt(), theme::user_label())
            } else {
                Span::raw(" ".repeat(PROMPT_WIDTH))
            };
            let mut spans = vec![prefix];
            let seg_text: String = line_chars[*s..*e].iter().collect();
            if is_cursor_line && si == cursor_seg {
                spans.extend(cursor_spans(&seg_text, cursor_col_in_seg, plain));
                cursor_visual_row = base_row + si;
            } else {
                spans.push(Span::styled(seg_text, plain));
            }
            lines.push(Line::from(spans));
        }
        // If cursor was at very end (past last char) and landed on a boundary, ensure row is right.
        if is_cursor_line {
            cursor_visual_row = base_row + cursor_seg;
        }
    }
    if view.text.is_empty() {
        // cursor was placed in the single empty-line segment above; cursor_visual_row already set
    }

    (lines, cursor_visual_row)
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
///
/// Descriptions truncate with `…` at the measured width (no hard cuts), and
/// when there are more candidates than rows the window scrolls so the
/// selected entry stays visible, with the position shown in the title (M5).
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
    let inner_width = usize::from(width).saturating_sub(2);
    let visible = usize::from(height.saturating_sub(2)).max(1);
    let start = window_start(selected, candidates.len(), visible);
    let end = (start + visible).min(candidates.len());
    let position = if candidates.len() > visible {
        format!(" {}–{} of {} ", start + 1, end, candidates.len())
    } else {
        String::new()
    };
    let block = Block::default()
        .title(format!(
            " / commands{position}— Tab completes, {}/{} selects, Enter runs ",
            glyphs::up(),
            glyphs::down(),
        ))
        .title_style(theme::pixy_label())
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::chat_border())
        .style(Style::default().bg(theme::bg()));
    let rows: Vec<Line> = candidates[start..end]
        .iter()
        .enumerate()
        .map(|(offset, (name, desc))| {
            let i = start + offset;
            let style = if i == selected {
                theme::palette_selected()
            } else {
                theme::body_text()
            };
            // Row layout: " {name}  {desc}" inside the two border columns.
            let desc_budget = inner_width.saturating_sub(1 + name.chars().count() + 2);
            Line::from(vec![
                Span::styled(format!(" {name}"), style),
                Span::styled(
                    format!("  {}", truncate_chars(desc, desc_budget)),
                    theme::chip(),
                ),
            ])
        })
        .collect();
    frame.render_widget(Clear, palette);
    frame.render_widget(Paragraph::new(rows).block(block), palette);
}

/// First row of a `visible`-row window that keeps `selected` in view.
fn window_start(selected: usize, len: usize, visible: usize) -> usize {
    selected
        .saturating_sub(visible.saturating_sub(1))
        .min(len.saturating_sub(visible))
}

/// Truncate `text` to at most `width` chars, marking the cut with `…`.
pub fn truncate_chars(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let cut: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// Draw the bottom status bar from a pre-built line (app owns the content).
pub fn draw_status(frame: &mut Frame, area: Rect, status: Line) {
    let bar = ratatui::widgets::Paragraph::new(status).style(theme::status_bar());
    frame.render_widget(bar, area);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn info(model: &'static str) -> HeaderInfo<'static> {
        HeaderInfo {
            model,
            thinking: "medium",
            context_pct: 42,
            session_tokens: 12345,
            context_window: 200000,
            vision: "auto",
        }
    }

    /// H1: the meta line must never exceed its budget, or it overwrites the
    /// identity on narrow terminals.
    #[test]
    fn meta_never_exceeds_its_budget() {
        let fields = meta_fields(&info("claude-sonnet-4.5"));
        for budget in 0..200usize {
            let meta = fit_meta(&fields, budget);
            assert!(
                meta.chars().count() <= budget,
                "budget {budget}: got {} chars: {meta:?}",
                meta.chars().count()
            );
        }
    }

    /// With room for everything, all five fields render.
    #[test]
    fn meta_keeps_everything_when_it_fits() {
        let fields = meta_fields(&info("claude-sonnet-4.5"));
        let wide = usize::MAX;
        let meta = fit_meta(&fields, wide);
        for field in &fields {
            assert!(meta.contains(field), "{meta:?} is missing {field:?}");
        }
    }

    /// Degradation order: `img` goes first, `ctx%` survives longest.
    #[test]
    fn meta_drops_lowest_priority_fields_first() {
        let fields = meta_fields(&info("m"));
        let sep = glyphs::dot();

        // Just enough for model + ctx% but not the rest.
        let two = fields[..2].join(sep);
        let budget = two.chars().count();
        let meta = fit_meta(&fields, budget);
        assert_eq!(meta, two);
        assert!(!meta.contains("img"), "img should be dropped first");

        // A tight budget keeps only the model name.
        let just_model = fit_meta(&fields, 1);
        assert_eq!(just_model, "m");
    }

    /// The separator must come from the active glyph set, not a hardcoded `·`,
    /// so ASCII terminals don't get a tofu box in the header.
    #[test]
    fn meta_separator_follows_the_glyph_mode() {
        let fields = meta_fields(&info("m"));
        let meta = fit_meta(&fields, usize::MAX);
        let sep = glyphs::dot();
        assert!(meta.contains(sep), "expected {sep:?} in {meta:?}");
        assert!(sep.chars().count() >= 1);
    }

    /// A zero budget renders nothing rather than panicking or clipping.
    #[test]
    fn meta_with_zero_budget_is_empty() {
        let fields = meta_fields(&info("m"));
        assert!(fit_meta(&fields, 0).is_empty());
    }

    /// M5: the palette window must always keep the selected row inside it.
    #[test]
    fn palette_window_keeps_selection_visible() {
        for len in 3..25usize {
            for visible in 1..10usize {
                for selected in 0..len {
                    let start = window_start(selected, len, visible);
                    assert!(start + visible.min(len) > selected);
                    assert!(start <= selected);
                    assert!(start <= len.saturating_sub(visible.min(len)));
                }
            }
        }
    }

    /// M5: truncation marks the cut with an ellipsis and never exceeds width.
    #[test]
    fn palette_descriptions_truncate_with_ellipsis() {
        let long = "PLAN.md planning mode: on | off | status";
        let cut = truncate_chars(long, 10);
        assert_eq!(cut.chars().count(), 10);
        assert!(cut.ends_with('…'));
        assert_eq!(truncate_chars("short", 10), "short");
    }

    /// The identity line is what must survive; assert its real width so the
    /// layout math in `draw_header` stays honest about narrow terminals.
    #[test]
    fn identity_line_is_measured() {
        let identity = format!(" {} PIXY v{} ", glyphs::heart(), env!("CARGO_PKG_VERSION"));
        let width = identity.chars().count();
        // 80-col terminal -> 76-col inner row -> identity plus ~59 for meta.
        let row = 76usize;
        assert!(width < row);
        assert!(row.saturating_sub(width) > 0);
        // At the 10-col minimum the meta line has no room and is dropped.
        let tiny_row = 6usize;
        assert!(tiny_row.saturating_sub(width) == 0);
    }
}
