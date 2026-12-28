//! Rendering helpers for the TUI: banner, chat viewport, input bar, status bar.

use ratatui::{
    Frame,
    layout::{Alignment, Rect},
    style::Style,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{glyphs, theme};
use ravyra_infrastructure::tools::internet::tor::LiveTorInfo;

/// Cells kept empty between the conversation's text and its border, on each
/// side. Text flush against a rounded border reads as spilling out of the
/// pane; the inset is what makes the box look like a box.
pub const CHAT_INSET: u16 = 1;

/// Columns reserved inside the chat pane for the mouse-usable scrollbar. It
/// lives in the right inset's outer column, just inside the rounded border.
pub const SCROLLBAR_WIDTH: u16 = 1;

/// Width available to the conversation's text: the pane minus its two borders,
/// the inset on both sides, and the scrollbar column.
///
/// Every consumer of the chat's text width MUST go through this — the wrap
/// width, the image anchors and the test harness all have to agree, or the
/// image ends up misaligned with the text beside it.
pub fn chat_inner_width(area: Rect) -> u16 {
    area.width
        .saturating_sub(2 + CHAT_INSET * 2 + SCROLLBAR_WIDTH)
}

/// The rect the conversation's text actually occupies: inside both borders and
/// the inset on each side.
///
/// Pointer mapping MUST use this rather than the pane rect. The border and the
/// inset are cells too, so a column measured from the pane edge lands one cell
/// left of the glyph the user clicked — and a drag then copies the wrong text.
pub fn chat_text_rect(area: Rect) -> Rect {
    Rect {
        x: area.x + 1 + CHAT_INSET,
        y: area.y + 1,
        width: chat_inner_width(area),
        height: area.height.saturating_sub(2),
    }
}

/// The single scrollbar column, vertically spanning the chat's interior.
///
/// Rendering and pointer hit-testing both use this rect, so the column the
/// user grabs is exactly the column drawn.
pub fn chat_scrollbar_rect(area: Rect) -> Rect {
    Rect {
        x: area.right().saturating_sub(1 + SCROLLBAR_WIDTH).max(area.x),
        y: area.y + 1,
        width: SCROLLBAR_WIDTH.min(area.width.saturating_sub(2)),
        height: area.height.saturating_sub(2),
    }
}

/// `(thumb_top, thumb_len)` in rows relative to the scrollbar rect, or `None`
/// when the whole transcript fits and there is nothing to scroll.
///
/// One geometry function serves both rendering and drag hit-testing: the thumb
/// moves under the pointer instead of jumping on grab, and clicking the track
/// places the thumb where the user clicked.
pub fn scrollbar_thumb(
    scroll: u16,
    total_visual: u16,
    view_height: u16,
    track_height: u16,
) -> Option<(u16, u16)> {
    if track_height == 0 || view_height == 0 || total_visual <= view_height {
        return None;
    }
    let max_scroll = total_visual - view_height;
    let track = usize::from(track_height);
    let total = usize::from(total_visual);
    let thumb_len = ((track * usize::from(view_height) + total / 2) / total).clamp(1, track) as u16;
    let travel = track_height - thumb_len;
    let scroll = scroll.min(max_scroll);
    let top = ((usize::from(scroll) * usize::from(travel) + usize::from(max_scroll) / 2)
        / usize::from(max_scroll)) as u16;
    Some((top.min(travel), thumb_len))
}

/// Scroll offset that puts the thumb's top at `thumb_top`. The inverse of
/// [`scrollbar_thumb`], rounded the same way so a drag round-trips cleanly.
pub fn scrollbar_scroll_for_thumb(
    thumb_top: u16,
    total_visual: u16,
    view_height: u16,
    track_height: u16,
) -> u16 {
    let Some((_, thumb_len)) = scrollbar_thumb(0, total_visual, view_height, track_height) else {
        return 0;
    };
    let travel = track_height.saturating_sub(thumb_len);
    if travel == 0 {
        return 0;
    }
    let max_scroll = total_visual.saturating_sub(view_height);
    // `travel` is inclusive: a thumb dragged to the last track row must reach
    // the very bottom of the transcript, not stop one screenful short.
    let top = usize::from(thumb_top.min(travel));
    ((top * usize::from(max_scroll) + usize::from(travel) / 2) / usize::from(travel)) as u16
}

/// Draw the scrollbar's track and thumb in its reserved column.
pub fn draw_chat_scrollbar(
    frame: &mut Frame,
    area: Rect,
    scroll: u16,
    total_visual: u16,
    view_height: u16,
) {
    let rect = chat_scrollbar_rect(area);
    let Some((thumb_top, thumb_len)) =
        scrollbar_thumb(scroll, total_visual, view_height, rect.height)
    else {
        return;
    };
    let rows: Vec<Line<'static>> = (0..rect.height)
        .map(|row| {
            let (symbol, style) = if row >= thumb_top && row < thumb_top + thumb_len {
                (glyphs::scrollbar_thumb(), theme::scrollbar_thumb())
            } else {
                (glyphs::scrollbar_track(), theme::scrollbar_track())
            };
            Line::from(Span::styled(symbol, style))
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), rect);
}

/// What the header bar needs to draw itself (built by the app each frame).
pub struct HeaderInfo<'a> {
    pub workdir: &'a str,
}

/// Draw the top header bar: Ravyra identity left, workdir/context hint right.
/// Model/context/Tor details live in the side panel.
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

    // Display width, not char count: the identity mark is an emoji and
    // occupies two cells, so `chars().count()` would under-measure the line
    // and let the workdir hint slide underneath it.
    let identity = format!(" {} RAVYRA v{} ", glyphs::mark(), env!("CARGO_PKG_VERSION"));
    let id_width = UnicodeWidthStr::width(identity.as_str()).min(row_width);
    let left = Line::from(Span::styled(identity, theme::ravyra_label()));

    let left_rect = Rect {
        width: id_width as u16,
        ..middle_row
    };
    let right_budget = row_width.saturating_sub(id_width);
    let right_text = truncate_chars(info.workdir, right_budget);

    frame.render_widget(Paragraph::new(left), left_rect);
    if !right_text.is_empty() {
        let right_rect = Rect {
            x: middle_row.x + id_width as u16,
            width: right_budget as u16,
            ..middle_row
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(right_text, theme::tagline())))
                .alignment(Alignment::Right),
            right_rect,
        );
    }
}

/// Info shown in the left side panel (model/context + Tor route).
pub struct SidePanelInfo<'a> {
    pub model: &'a str,
    pub thinking: &'a str,
    pub vision: &'a str,
    pub context_pct: u8,
    pub session_tokens: usize,
    pub context_window: usize,
    /// Generation speed of the current or most recent reply, pre-formatted
    /// (`"42.3 tok/s"`). `None` before anything has streamed: a rate needs two
    /// samples and elapsed time, so there is nothing honest to print yet, and a
    /// placeholder would claim a measurement that was never taken.
    pub tokens_per_sec: Option<&'a str>,
    /// Startup probe found no internet: show Offline Mode instead of Tor.
    pub offline: bool,
    pub tor_bootstrapped: bool,
    pub tor_state: &'a str,
    pub tor_last_action: &'a str,
    pub tor_last_target: &'a str,
    pub tor_last_result: &'a str,
    pub tor_requests: u64,
    /// Circuits thrown away and rebuilt after a network failure this process.
    pub tor_rotations: u64,
    /// Live sample from the shared client, when one exists. Carries the things
    /// the frozen startup string cannot: bootstrap progress, readiness, and the
    /// blockage reason. `None` offline or before the first sample.
    pub tor_live: Option<&'a LiveTorInfo>,
    /// Entries in the journal, counted from the same parser the prompt uses.
    pub journal_entries: usize,
    /// What durable memory holds on disk, split into facts and episodes.
    pub memory: ravyra_infrastructure::memory::Counts,
}

/// `"3 entries"` / `"1 entry"`: a count that reads as prose rather than a bare
/// digit, so the panel never shows `journal: 1` beside `facts: 3` and leaves the
/// reader to work out what the number counts.
fn entries_text(count: usize) -> String {
    if count == 1 {
        "1 entry".to_string()
    } else {
        format!("{count} entries")
    }
}

/// Draw the right-side info panel: model/context details and connection status
/// (the Tor route, or Offline Mode when the startup probe found no internet).
pub fn draw_side_panel(frame: &mut Frame, area: Rect, info: &SidePanelInfo) {
    if area.width < 16 || area.height < 6 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::chat_border())
        .title(format!(" {} info ", glyphs::gear()))
        .title_style(theme::ravyra_label())
        .style(Style::default().bg(theme::surface()));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let max = inner.height as usize;
    let mut lines = panel_lines(info, inner, false);
    // Too long to show in full: rebuild without the rows that describe the
    // session's surroundings rather than its state. Truncating positionally
    // would cut whatever sits at the bottom, and that is exactly where the
    // diagnostics land once Tor has something to report. A stuck circuit is the
    // one row here that must not be the one that vanishes.
    if lines.len() > max {
        let compact = panel_lines(info, inner, true);
        if compact.len() < lines.len() {
            lines = compact;
        }
    }
    if lines.len() > max {
        lines.truncate(max);
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Build the panel's rows, in the order they read.
///
/// `compact` omits the rows that say what the session's surroundings are: the
/// model's capabilities, the static facts about the Tor route. Every row that
/// answers "is this working right now" stays, because those are the ones worth a
/// scarce line, and dropping the surroundings first is what keeps a diagnostic
/// on screen when the panel runs out of room.
fn panel_lines(info: &SidePanelInfo, inner: Rect, compact: bool) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let label = |s: &str| Span::styled(s.to_string(), theme::tool_text());
    let value = |s: String| Span::styled(s, theme::body_text());
    let dim = |s: String| Span::styled(s, theme::dim());

    lines.push(Line::from(Span::styled("Model", theme::user_label())));
    lines.push(Line::from(vec![
        label("name: "),
        value(truncate_chars(
            info.model,
            inner.width.saturating_sub(6) as usize,
        )),
    ]));
    // Capabilities, not state: the name is what identifies the session, but how
    // it thinks and whether it sees images are fixed for the whole run and can
    // wait for room.
    if !compact {
        lines.push(Line::from(vec![
            label("think: "),
            value(info.thinking.to_string()),
        ]));
        lines.push(Line::from(vec![
            label("image: "),
            value(info.vision.to_string()),
        ]));
    }
    // The one line that answers "is it generating, or is it wedged?". Only
    // drawn once measured, matching the panel's rule for every other line that
    // would otherwise advertise machinery the session has not used. Droppable
    // anyway: it is a rate, and a rate is the least actionable thing on the panel
    // when the room is short.
    if !compact && let Some(rate) = info.tokens_per_sec {
        lines.push(Line::from(vec![label("speed: "), value(rate.to_string())]));
    }
    lines.push(Line::from(""));

    lines.push(Line::from(Span::styled("Context", theme::user_label())));
    lines.push(Line::from(vec![
        label("usage: "),
        value(format!("{}%", info.context_pct)),
    ]));
    lines.push(Line::from(vec![
        label("tokens: "),
        value(format!(
            "{} / {}k",
            info.session_tokens,
            info.context_window / 1000
        )),
    ]));
    let bar_w = inner.width.saturating_sub(2) as usize;
    let filled = ((info.context_pct as usize) * bar_w / 100).min(bar_w);
    let empty = bar_w.saturating_sub(filled);
    lines.push(Line::from(vec![
        Span::styled("█".repeat(filled), theme::ok_text()),
        Span::styled("░".repeat(empty), theme::dim()),
    ]));
    lines.push(Line::from(""));

    // Everything durable, as opposed to the context above, which is everything
    // currently in the window. The two answer different questions and would
    // read as one number twice if they shared a section: context shrinks on
    // compaction, recall only ever grows.
    lines.push(Line::from(Span::styled("Recall", theme::user_label())));
    lines.push(Line::from(vec![
        label("journal: "),
        value(entries_text(info.journal_entries)),
    ]));
    lines.push(Line::from(vec![
        label("facts: "),
        value(entries_text(info.memory.facts)),
    ]));
    lines.push(Line::from(vec![
        label("episodes: "),
        value(entries_text(info.memory.episodes)),
    ]));
    lines.push(Line::from(""));

    if info.offline {
        lines.push(Line::from(Span::styled("Connection", theme::user_label())));
        lines.push(Line::from(vec![
            label("mode: "),
            Span::styled("Offline Mode", theme::error_text()),
        ]));
        lines.push(Line::from(vec![
            label("net: "),
            dim("no internet connection detected".to_string()),
        ]));
        lines.push(Line::from(vec![
            label("tor: "),
            dim("disabled".to_string()),
        ]));
    } else {
        lines.push(Line::from(Span::styled("Tor route", theme::user_label())));
        // The glyph follows live readiness when we have a sample: a client can
        // finish bootstrapping and later lose its directory, so the frozen
        // startup flag alone would overstate the connection.
        let (state_glyph, state_style) = match info.tor_live.map(|live| live.ready) {
            Some(true) => (glyphs::ok(), theme::ok_text()),
            Some(false) => (glyphs::running(), theme::tagline()),
            None if info.tor_bootstrapped => (glyphs::ok(), theme::ok_text()),
            None if info.tor_state.contains("bootstrapping")
                || info.tor_state.contains("progress") =>
            {
                (glyphs::running(), theme::tagline())
            }
            None => (glyphs::queued(), Style::default().fg(theme::dim())),
        };
        lines.push(Line::from(vec![
            label("state: "),
            Span::styled(format!("{state_glyph} "), state_style),
            Span::styled(
                truncate_chars(info.tor_state, inner.width.saturating_sub(9) as usize),
                state_style,
            ),
        ]));
        // Live bootstrap progress — Arti's own weighted estimate, so this is the
        // one line that keeps moving while the connection settles or degrades.
        if let Some(live) = info.tor_live {
            let pct = (live.progress_frac * 100.0).round().clamp(0.0, 100.0) as usize;
            let bar_w = inner.width.saturating_sub(11) as usize;
            let filled = (pct * bar_w / 100).min(bar_w);
            let empty = bar_w.saturating_sub(filled);
            let bar_style = if live.ready {
                theme::ok_text()
            } else {
                theme::tagline()
            };
            lines.push(Line::from(vec![
                label("boot: "),
                Span::styled("█".repeat(filled), bar_style),
                Span::styled("░".repeat(empty), theme::dim()),
                Span::styled(format!(" {pct}%"), theme::body_text()),
            ]));
            // The real diagnostic when Arti is stuck — its own blockage report,
            // not a guess. Only drawn when there is something to report.
            if !live.blocked.is_empty() {
                lines.push(Line::from(vec![
                    label("stuck: "),
                    Span::styled(
                        truncate_chars(&live.blocked, inner.width.saturating_sub(7) as usize),
                        theme::error_text(),
                    ),
                ]));
            }
        }
        // The route's description and its tally: true, useful, and fixed for the
        // whole run. `state`, `boot` and `stuck` above are the rows that say
        // whether the connection is working, so those stay and these go first.
        if !compact {
            lines.push(Line::from(vec![
                label("net: "),
                dim("embedded Arti Tor".to_string()),
            ]));
            lines.push(Line::from(vec![
                label("route: "),
                dim("per-stream circuit".to_string()),
            ]));
            lines.push(Line::from(vec![
                label("reqs: "),
                value(info.tor_requests.to_string()),
            ]));
            // Only worth a line once something actually rotated: a permanent "0"
            // would advertise retry machinery that is simply unused.
            if info.tor_rotations > 0 {
                lines.push(Line::from(vec![
                    label("rotations: "),
                    value(info.tor_rotations.to_string()),
                ]));
            }
        }
        // What the last request did: history, not state. `stuck` above already
        // carries the live failure, so these are the first rows to give up room.
        if !compact && !info.tor_last_action.is_empty() {
            lines.push(Line::from(vec![
                label("last: "),
                value(truncate_chars(
                    info.tor_last_action,
                    inner.width.saturating_sub(6) as usize,
                )),
            ]));
        }
        if !compact && !info.tor_last_target.is_empty() {
            lines.push(Line::from(vec![
                label("target: "),
                dim(truncate_chars(
                    info.tor_last_target,
                    inner.width.saturating_sub(8) as usize,
                )),
            ]));
        }
        if !compact && !info.tor_last_result.is_empty() {
            let rstyle = if info.tor_last_result.starts_with("error") {
                theme::error_text()
            } else {
                theme::ok_text()
            };
            lines.push(Line::from(vec![
                label("result: "),
                Span::styled(
                    truncate_chars(info.tor_last_result, inner.width.saturating_sub(8) as usize),
                    rstyle,
                ),
            ]));
        }
    }

    lines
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
        let bottom = scroll.saturating_add(view_height).min(total_visual);
        format!(
            " {} conversation  {top}-{bottom}/{total_visual} {} ",
            glyphs::mark(),
            glyphs::mark()
        )
    } else {
        format!(" {} conversation {} ", glyphs::mark(), glyphs::mark())
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::chat_border())
        .title(title)
        .title_style(theme::ravyra_label());
    frame.render_widget(&block, area);
    // `Paragraph` composes every line it is handed before it writes the first
    // visible row, so passing the whole transcript makes a frame cost
    // O(scrollback): 20 ms per frame on a long session, against 1 ms for the
    // viewport. When the rows arrive pre-wrapped one-to-one with visual rows —
    // the normal case — the visible window is a plain slice. Anything else
    // falls back to the full render, keeping the `Wrap` safety net correct.
    let (text, offset) = match prewrapped_window(&lines, scroll, total_visual, view_height) {
        Some((from, to)) => (lines[from..to].to_vec(), 0),
        None => (lines, scroll),
    };
    // Lines arrive pre-wrapped to the pane width from the app, so this wrap
    // is a safety net only — it keeps pathological lines visible instead of
    // silently truncating them. The paragraph occupies the text rect directly,
    // so its wrap width matches `chat_inner_width` in every path and can never
    // write into the inset or the scrollbar column.
    let paragraph = Paragraph::new(text)
        .scroll((offset, 0))
        .wrap(Wrap { trim: false });
    frame.render_widget(paragraph, chat_text_rect(area));
    draw_chat_scrollbar(frame, area, scroll, total_visual, view_height);
}

/// Logical row range covering the visible window, or `None` when rows are not
/// one-to-one with visual rows and the full transcript must be rendered.
///
/// `visual_line_count` is already the source of truth for scroll math; comparing
/// it with the row count tells us whether any logical line wrapped, without
/// re-wrapping the transcript to find out.
fn prewrapped_window(
    lines: &[Line],
    scroll: u16,
    total_visual: u16,
    view_height: u16,
) -> Option<(usize, usize)> {
    let rows = u16::try_from(lines.len()).ok()?;
    if rows != total_visual {
        return None;
    }
    let from = usize::from(scroll).min(lines.len());
    let to = from
        .saturating_add(usize::from(view_height))
        .min(lines.len());
    Some((from, to))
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
    /// Name the user goes by, shown in the pane title instead of "you".
    pub user_name: &'a str,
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
            " {} {} {} {} queued ",
            glyphs::star(),
            view.user_name,
            glyphs::queued_msg(),
            view.queued
        )
    } else {
        format!(" {} {} ", glyphs::star(), view.user_name)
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

        let segments = wrap_segments(&line_chars, content_width);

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
    (lines, cursor_visual_row)
}

/// Break one line into `(start_char, end_char_excl)` segments that each fit
/// `content_width` *display cells* (CJK and emoji take two, so counting chars
/// would run past the border). Prefers breaking at whitespace, and hard-breaks
/// a word wider than the segment so no text is dropped.
///
/// Single source of truth for input wrapping: `draw_input` builds its rows with
/// this and the app measures the pane height with it, so the two can never
/// disagree about how many rows the input needs.
fn wrap_segments(line_chars: &[char], content_width: usize) -> Vec<(usize, usize)> {
    let content_width = content_width.max(1);
    let total_chars = line_chars.len();
    let mut segments: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0usize;
    loop {
        // Largest char index whose cumulative width still fits the segment.
        let mut end = pos;
        let mut used = 0usize;
        while end < total_chars {
            let ch_width = UnicodeWidthChar::width(line_chars[end]).unwrap_or(0);
            if used + ch_width > content_width {
                break;
            }
            used += ch_width;
            end += 1;
        }
        // A single char wider than the segment: take it anyway so no text is
        // lost, just clipped by the pane.
        if end == pos {
            end = (pos + 1).min(total_chars);
        }
        // Prefer the last space in [pos, end) unless this is the final segment.
        let actual_end = if end < total_chars {
            let mut break_at = end;
            for j in (pos..end).rev() {
                if line_chars[j] == ' ' {
                    break_at = j + 1; // include the space
                    break;
                }
            }
            if break_at == pos { end } else { break_at }
        } else {
            end
        };
        segments.push((pos, actual_end));
        if actual_end >= total_chars {
            break;
        }
        pos = actual_end;
    }
    if segments.is_empty() {
        segments.push((0, 0));
    }
    segments
}

/// Rows the input pane needs for `text` plus `chips` attachment lines at
/// `area_width`. Mirrors `draw_input`'s width derivation exactly — same border
/// subtraction, same prompt, same `split('\n')` (a trailing newline is a real
/// empty row) — so the layout never under-provisions and clips the cursor.
pub fn input_content_rows(text: &str, chips: usize, area_width: u16) -> usize {
    let inner_width = usize::from(area_width.saturating_sub(2));
    let width = inner_width.max(4);
    let content_width = width.saturating_sub(PROMPT_WIDTH).max(1);
    let text_rows: usize = text
        .split('\n')
        .map(|line| {
            let chars: Vec<char> = line.chars().collect();
            wrap_segments(&chars, content_width).len()
        })
        .sum();
    text_rows + chips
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
    candidates: &[(String, String)],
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
        .title_style(theme::ravyra_label())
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

/// Truncate `text` to at most `width` *display cells*, marking the cut with
/// `…`. Measured in cells rather than chars: CJK and emoji occupy two cells,
/// so a char-counted cut would overflow the box it is padded into.
pub fn truncate_chars(text: &str, width: usize) -> String {
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    let marker = "…";
    let mut cut = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_width > width.saturating_sub(1) {
            break;
        }
        cut.push(ch);
        used += ch_width;
    }
    format!("{cut}{marker}")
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
    // Stop before the scrollbar column so an active follow pill never paints
    // over the track the user is about to grab.
    Rect {
        x: area.right().saturating_sub(WIDTH + 1 + SCROLLBAR_WIDTH),
        y: area.bottom().saturating_sub(2),
        width: WIDTH.min(area.width.saturating_sub(2 + SCROLLBAR_WIDTH)),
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
    use ratatui::widgets::Widget;

    /// `draw_chat` must show the same rows whether it slices the transcript or
    /// renders all of it. The slice is the fast path, so an off-by-one in the
    /// window would show up here as a blank or shifted pane.
    #[test]
    fn sliced_chat_matches_the_full_render() {
        let lines: Vec<Line> = (0..400).map(|i| Line::from(format!("row {i}"))).collect();
        let area = Rect::new(0, 0, 30, 10);
        let view_height = area.height.saturating_sub(2);

        for scroll in [0u16, 1, 195, 390, 399, 500] {
            let mut fast =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(area.width, area.height))
                    .expect("backend");
            fast.draw(|f| {
                draw_chat(
                    f,
                    area,
                    lines.clone(),
                    scroll,
                    lines.len() as u16,
                    view_height,
                )
            })
            .expect("draw");

            let mut slow =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(area.width, area.height))
                    .expect("backend");
            slow.draw(|f| {
                // The reference must carry the same geometry as `draw_chat`:
                // full-pane border plus the text rect that reserves the inset
                // and the scrollbar column. A differing inset would only ever
                // show up as a one-cell shift on every row.
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .title(" x ");
                block.render(area, f.buffer_mut());
                Paragraph::new(lines.clone())
                    .scroll((scroll, 0))
                    .wrap(Wrap { trim: false })
                    .render(chat_text_rect(area), f.buffer_mut());
                draw_chat_scrollbar(f, area, scroll, lines.len() as u16, view_height);
            })
            .expect("draw");

            assert_eq!(
                inner_rows(&fast, area),
                inner_rows(&slow, area),
                "scroll {scroll}: sliced chat pane differs from the full render"
            );
        }
    }

    /// Content rows inside the border, ignoring the block title: the slice must
    /// not change what the conversation shows, only how it is drawn.
    fn inner_rows(
        terminal: &ratatui::Terminal<ratatui::backend::TestBackend>,
        area: Rect,
    ) -> Vec<String> {
        let buf = terminal.backend().buffer().clone();
        let top = area.y + 1;
        let height = area.height.saturating_sub(2);
        (top..top + height)
            .map(|row| {
                (area.x..area.right())
                    .map(|col| buf[(col, row)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    /// A wrapped line makes rows and visual rows disagree, so the window cannot
    /// be sliced and the full render has to stay in charge.
    #[test]
    fn wrapped_rows_fall_back_to_the_full_render() {
        assert!(prewrapped_window(&[], 0, 0, 8).is_some());
        assert!(prewrapped_window(&[Line::from("a")], 0, 1, 8).is_some());
        assert!(
            prewrapped_window(&[Line::from("a")], 0, 3, 8).is_none(),
            "one logical row spanning three visual rows must not be sliced"
        );
        let lines = vec![Line::from("a"), Line::from("b")];
        assert_eq!(prewrapped_window(&lines, 0, 2, 8), Some((0, 2)));
        assert_eq!(prewrapped_window(&lines, 1, 2, 8), Some((1, 2)));
    }

    /// The thumb geometry and its inverse must agree across pane sizes and
    /// positions: dragging the thumb to either end reaches the start or the
    /// exact tail of the scrollback, and a round trip lands within one row.
    #[test]
    fn scrollbar_thumb_and_inverse_round_trip() {
        assert_eq!(
            scrollbar_thumb(0, 10, 10, 10),
            None,
            "fitting content has no bar"
        );
        for (total, view, track) in [(100u16, 10, 10), (400, 8, 12), (21, 20, 20), (1000, 5, 4)] {
            let max = total - view;
            for scroll in [0, max / 4, max / 2, max] {
                let (top, len) = scrollbar_thumb(scroll, total, view, track)
                    .expect("scrollable transcript has a thumb");
                assert!(len >= 1 && len <= track);
                assert!(top + len <= track);
                let back = scrollbar_scroll_for_thumb(top, total, view, track);
                let (back_top, _) = scrollbar_thumb(back, total, view, track)
                    .expect("inverse scroll stays scrollable");
                assert_eq!(
                    back_top, top,
                    "total {total} view {view} track {track}: thumb top {top} did not round-trip"
                );
                // On a short bar each track row covers several transcript rows,
                // so the offset can only be recovered to that resolution.
                let step = max.div_ceil(track.saturating_sub(len).max(1)) + 1;
                assert!(
                    back.abs_diff(scroll) <= step,
                    "total {total} view {view} track {track}: scroll {scroll} -> top {top} -> {back}"
                );
            }
            assert_eq!(scrollbar_scroll_for_thumb(0, total, view, track), 0);
            assert_eq!(
                scrollbar_scroll_for_thumb(track, total, view, track),
                max,
                "dragging past the last track row must reach the tail"
            );
        }
    }

    /// The bar occupies one column just inside the right border, separated
    /// from the text by the right inset, and disappears when nothing scrolls.
    #[test]
    fn scrollbar_lives_in_its_reserved_column() {
        let area = Rect::new(0, 0, 40, 10);
        let bar = chat_scrollbar_rect(area);
        assert_eq!(bar.width, 1);
        assert_eq!(bar.x, area.right() - 2);
        assert_eq!(bar.height, area.height - 2);
        assert_eq!(chat_text_rect(area).right() + CHAT_INSET, bar.x);

        for (total, expect_bar) in [(5u16, false), (50, true)] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(area.width, area.height))
                    .expect("backend");
            terminal
                .draw(|f| draw_chat_scrollbar(f, area, 0, total, bar.height))
                .expect("draw");
            let buf = terminal.backend().buffer();
            let glyphs = (bar.y..bar.bottom())
                .map(|y| buf[(bar.x, y)].symbol())
                .collect::<Vec<_>>();
            if expect_bar {
                assert!(
                    glyphs.contains(&glyphs::scrollbar_thumb())
                        && glyphs.contains(&glyphs::scrollbar_track()),
                    "a scrollable chat must draw both track and thumb"
                );
            } else {
                assert!(
                    glyphs.iter().all(|g| *g == " "),
                    "fitting content must leave the bar column empty"
                );
            }
        }
    }

    /// The pane height the app measures must cover every row `draw_input`
    /// produces, or the cursor scrolls out of a too-short box.
    #[test]
    fn measured_input_height_covers_every_rendered_row() {
        let cases: Vec<(String, usize)> = vec![
            (String::new(), 0),
            ("hello".into(), 0),
            ("line one\nline two".into(), 0),
            // A trailing newline is a real empty row in `split('\n')`.
            ("ends with newline\n".into(), 0),
            // Wide glyphs take two cells each, so they wrap earlier.
            ("😏".repeat(10), 0),
            ("漢字を二倍の幅で扱う行のテキストです".into(), 0),
            ("a very long unbroken word ".repeat(4), 0),
            ("text".into(), 3),
        ];
        for (text, chips) in cases {
            for area_width in [20u16, 40, 80, 120] {
                let inner_width = usize::from(area_width.saturating_sub(2)).max(4);
                let (_, cursor_row) = input_lines_wrapped(
                    &InputView {
                        text: text.as_str(),
                        cursor: text.len(),
                        chips: &vec!["chip".to_string(); chips],
                        queued: 0,
                        active: true,
                        user_name: ravyra_infrastructure::persona::DEFAULT_USER_NAME,
                    },
                    inner_width,
                );
                let rows = input_content_rows(text.as_str(), chips, area_width);
                assert!(
                    rows > cursor_row,
                    "width {area_width} text {text:?}: measured {rows} rows but cursor sits on {}",
                    cursor_row + 1
                );
            }
        }
    }

    #[test]
    fn header_info_holds_workdir() {
        let info = HeaderInfo {
            workdir: "/tmp/project",
        };
        assert_eq!(info.workdir, "/tmp/project");
    }

    fn sample_info(offline: bool) -> SidePanelInfo<'static> {
        SidePanelInfo {
            model: "m",
            thinking: "off",
            vision: "auto",
            context_pct: 10,
            session_tokens: 100,
            context_window: 1000,
            tokens_per_sec: None,
            offline,
            tor_bootstrapped: false,
            tor_state: "not started",
            tor_last_action: "",
            tor_last_target: "",
            tor_last_result: "",
            tor_requests: 0,
            tor_rotations: 0,
            tor_live: None,
            journal_entries: 0,
            memory: ravyra_infrastructure::memory::Counts::default(),
        }
    }

    fn side_panel_text(info: &SidePanelInfo) -> String {
        use ratatui::{Terminal, backend::TestBackend};
        // Tall enough for the panel's whole line list, borders included. These
        // tests assert on Tor and Recall content, so a height that clipped the
        // bottom would pass by testing nothing. Real geometry clips sooner and
        // always has: the panel renders every line it is given and lets ratatui
        // cut what does not fit.
        let mut terminal = Terminal::new(TestBackend::new(40, 30)).expect("test backend");
        terminal
            .draw(|frame| draw_side_panel(frame, frame.area(), info))
            .expect("draw side panel");
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    }

    #[test]
    fn side_panel_info_has_tor_fields() {
        let info = sample_info(false);
        assert_eq!(info.tor_state, "not started");
    }

    /// The Recall section reports what is stored, not what the prompt injected:
    /// a capped loader would make the figure mean "at least N", and get less
    /// true as the file grew.
    #[test]
    fn side_panel_shows_journal_and_memory_counts() {
        let mut info = sample_info(false);
        info.journal_entries = 3;
        info.memory = ravyra_infrastructure::memory::Counts {
            facts: 2,
            episodes: 1,
        };
        let text = side_panel_text(&info);
        assert!(text.contains("Recall"), "missing Recall header: {text}");
        assert!(text.contains("journal: 3 entries"), "{text}");
        assert!(text.contains("facts: 2 entries"), "{text}");
        // Singular: "1 entries" would read as a bug in the readout itself.
        assert!(text.contains("episodes: 1 entry"), "{text}");
    }

    /// Recall belongs under Context and above the connection block. The order is
    /// what makes it read as a section of the panel rather than a stray line.
    #[test]
    fn recall_section_sits_between_context_and_connection() {
        let mut info = sample_info(false);
        info.journal_entries = 1;
        let text = side_panel_text(&info);
        let context = text.find("Context").expect("Context header");
        let recall = text.find("Recall").expect("Recall header");
        let tor = text.find("Tor route").expect("Tor header");
        assert!(
            context < recall && recall < tor,
            "expected Context < Recall < Tor route: {text}"
        );
    }

    /// Render the panel into an area of exactly `width` x `height` and return the
    /// text. The panel's own rect decides how much fits, so the area is passed
    /// directly rather than inferred from a terminal size.
    fn panel_at(info: &SidePanelInfo, width: u16, height: u16) -> String {
        use ratatui::{Terminal, backend::TestBackend};
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test backend");
        terminal
            .draw(|frame| draw_side_panel(frame, frame.area(), info))
            .expect("draw side panel");
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    }

    /// The busiest panel there is: every optional row present.
    fn crowded_info<'a>(live: &'a LiveTorInfo) -> SidePanelInfo<'a> {
        let mut info: SidePanelInfo<'a> = sample_info(false);
        info.tokens_per_sec = Some("42.3 tok/s");
        info.tor_live = Some(live);
        info.tor_rotations = 2;
        info.tor_last_action = "fetch";
        info.tor_last_target = "https://example.org/page";
        info.tor_last_result = "error: timeout";
        info.journal_entries = 3;
        info.memory = ravyra_infrastructure::memory::Counts {
            facts: 3,
            episodes: 0,
        };
        info
    }

    /// The panel truncated positionally, so the rows lost first were the ones at
    /// the bottom. Once Arti reports a blockage the diagnostic *is* at the bottom:
    /// on an 80x24 terminal the panel's rect is 20 rows, leaving 18 inner rows
    /// against a 27-line list, so the one line explaining why the network was dead
    /// was the line that disappeared.
    #[test]
    fn a_stuck_circuit_survives_when_the_panel_is_out_of_room() {
        let live = LiveTorInfo {
            progress_frac: 0.3,
            ready: false,
            blocked: "no directory mirrors reachable".to_string(),
        };
        let info = crowded_info(&live);
        let text = panel_at(&info, 80, 20);
        assert!(
            text.contains("stuck:"),
            "blockage report was dropped: {text}"
        );
        assert!(
            text.contains("boot:"),
            "bootstrap progress was dropped: {text}"
        );
        assert!(text.contains("state:"), "tor state was dropped: {text}");
        assert!(
            text.contains("Recall"),
            "recall section was dropped: {text}"
        );
        // The surroundings are what give up their rows instead.
        assert!(
            !text.contains("per-stream circuit"),
            "a static row outlived the diagnostic: {text}"
        );
        assert!(
            !text.contains("think:"),
            "capabilities survived over state: {text}"
        );
    }

    /// Compaction is a fallback for a short panel, not a permanent reduced mode:
    /// with room to spare every row comes back, diagnostics included.
    #[test]
    fn a_panel_with_room_shows_every_row() {
        let live = LiveTorInfo {
            progress_frac: 0.3,
            ready: false,
            blocked: String::new(),
        };
        let info = crowded_info(&live);
        let text = panel_at(&info, 80, 40);
        for label in [
            "think:",
            "image:",
            "speed:",
            "Recall",
            "state:",
            "net:",
            "route:",
            "reqs:",
            "rotations:",
            "last:",
            "target:",
            "result:",
        ] {
            assert!(text.contains(label), "tall panel lost {label:?}: {text}");
        }
    }

    #[test]
    fn side_panel_shows_tor_route_when_online() {
        let text = side_panel_text(&sample_info(false));
        assert!(text.contains("Tor route"), "missing Tor route: {text}");
        assert!(
            text.contains("embedded Arti Tor"),
            "missing Tor net: {text}"
        );
        assert!(
            !text.contains("Offline Mode"),
            "offline label leaked: {text}"
        );
    }

    /// The old panel admitted it had nothing to say about the exit node.
    /// That line is gone, and nothing may reintroduce a placeholder claim.
    #[test]
    fn side_panel_never_admits_the_tor_api_exposes_nothing() {
        let text = side_panel_text(&sample_info(false));
        assert!(
            !text.contains("not exposed by API"),
            "the placeholder exit line is still drawn: {text}"
        );
        assert!(!text.contains("exit:"), "an exit line came back: {text}");
    }

    /// Live progress is the one line that keeps moving, so it must be drawn
    /// with a real percentage whenever a sample exists.
    #[test]
    fn side_panel_shows_live_bootstrap_progress() {
        let live = LiveTorInfo {
            progress_frac: 0.42,
            ready: false,
            blocked: String::new(),
        };
        let mut info = sample_info(false);
        info.tor_live = Some(&live);
        let text = side_panel_text(&info);
        assert!(text.contains("boot:"), "missing boot bar: {text}");
        assert!(text.contains("42%"), "missing bootstrap percentage: {text}");
        // A half-bootstrapped client has no blockage to report.
        assert!(
            !text.contains("stuck:"),
            "blockage line invented while nothing is stuck: {text}"
        );
    }

    /// Arti's blockage report is the real diagnostic. It must appear when
    /// present and stay absent when the client is healthy.
    #[test]
    fn side_panel_shows_the_blockage_reason_only_when_arti_is_stuck() {
        let healthy = LiveTorInfo {
            progress_frac: 1.0,
            ready: true,
            blocked: String::new(),
        };
        let mut info = sample_info(false);
        info.tor_live = Some(&healthy);
        let text = side_panel_text(&info);
        assert!(text.contains("100%"), "missing full progress: {text}");
        assert!(
            !text.contains("stuck:"),
            "healthy client shows a blockage: {text}"
        );

        let stuck = LiveTorInfo {
            progress_frac: 0.3,
            ready: false,
            blocked: "We seem to be offline — no connection".to_string(),
        };
        let mut info = sample_info(false);
        info.tor_live = Some(&stuck);
        let text = side_panel_text(&info);
        assert!(text.contains("stuck:"), "missing blockage line: {text}");
        assert!(
            text.contains("offline"),
            "blockage reason truncated away: {text}"
        );
    }

    /// Without a sample (offline, or before the first one) the panel falls back
    /// to the frozen startup string and must not draw an empty progress bar.
    #[test]
    fn side_panel_without_a_live_sample_draws_no_progress_bar() {
        let text = side_panel_text(&sample_info(false));
        assert!(
            !text.contains("boot:"),
            "progress bar drawn with no sample: {text}"
        );
    }

    /// The progress bar is sized from the panel width, so a narrow panel must
    /// still keep the label, the bar and the percentage inside its own columns
    /// rather than pushing past the right border.
    #[test]
    fn live_progress_bar_fits_every_panel_width_without_overflowing() {
        let live = LiveTorInfo {
            progress_frac: 0.63,
            ready: true,
            blocked: "We seem to be offline — no connection".to_string(),
        };
        let mut broken = Vec::new();
        for width in 20u16..=60 {
            let mut info = sample_info(false);
            info.tor_live = Some(&live);
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24))
                    .expect("test backend");
            terminal
                .draw(|frame| draw_side_panel(frame, frame.area(), &info))
                .expect("draw");
            let buffer = terminal.backend().buffer().clone();
            for row in 0..24 {
                let mut text = String::new();
                for col in 0..width {
                    text.push_str(buffer[(col, row)].symbol());
                }
                // Every row must end on the panel's border — a straight edge on
                // content rows, a rounded corner on the title and base rows.
                let last = text.chars().last();
                if !matches!(last, Some('│') | Some('╮') | Some('╯')) {
                    broken.push(format!("{width}x24 row {row} lost its border: |{text}|"));
                }
                // And no row may exceed the terminal width.
                if text.chars().count() > width as usize {
                    broken.push(format!("{width}x24 row {row} overflows: |{text}|"));
                }
            }
        }
        assert!(
            broken.is_empty(),
            "progress bar overflows:\n{}",
            broken.join("\n")
        );
    }

    #[test]
    fn side_panel_hides_rotations_until_a_circuit_was_actually_rotated() {
        // A permanent "rotations: 0" would advertise retry machinery the
        // session never used, so the line must stay absent until it matters.
        let text = side_panel_text(&sample_info(false));
        assert!(
            !text.contains("rotations"),
            "rotation line leaked at zero: {text}"
        );

        let mut rotated = sample_info(false);
        rotated.tor_rotations = 2;
        let text = side_panel_text(&rotated);
        assert!(text.contains("rotations"), "missing rotation line: {text}");
        assert!(text.contains('2'), "missing rotation count: {text}");
    }

    #[test]
    fn side_panel_shows_offline_mode_instead_of_tor_details() {
        let mut info = sample_info(true);
        info.tor_last_action = "fetch";
        info.tor_requests = 3;
        let text = side_panel_text(&info);
        assert!(
            text.contains("Offline Mode"),
            "missing offline label: {text}"
        );
        assert!(
            text.contains("Connection"),
            "missing connection section: {text}"
        );
        assert!(!text.contains("Tor route"), "Tor section leaked: {text}");
        assert!(
            !text.contains("embedded Arti Tor"),
            "Tor net leaked: {text}"
        );
        assert!(
            !text.contains("fetch"),
            "stale request stats leaked: {text}"
        );
    }
}

#[cfg(test)]
mod portrait_tor_panel {
    use super::*;
    /// Dump the live Tor panel so it can be reviewed by eye.
    #[test]
    fn portrait() {
        let live = LiveTorInfo {
            progress_frac: 0.87,
            ready: true,
            blocked: String::new(),
        };
        let info = SidePanelInfo {
            model: "claude-opus-4.5",
            thinking: "high",
            vision: "auto",
            context_pct: 42,
            session_tokens: 84_200,
            context_window: 200_000,
            // Drawn so the portrait dump shows the line as it really reads.
            tokens_per_sec: Some("42.3 tok/s"),
            offline: false,
            tor_bootstrapped: true,
            tor_state: "bootstrapped (embedded Arti)",
            tor_last_action: "fetch",
            tor_last_target: "https://example.org/page",
            tor_last_result: "ok",
            tor_requests: 7,
            tor_rotations: 2,
            tor_live: Some(&live),
            // Realistic rather than zeroed: this dump is reviewed by eye, and a
            // Recall section of all zeros would not show how it really reads.
            journal_entries: 14,
            memory: ravyra_infrastructure::memory::Counts {
                facts: 6,
                episodes: 3,
            },
        };
        println!("\n===== ready =====");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(38, 24)).expect("backend");
        terminal
            .draw(|f| draw_side_panel(f, f.area(), &info))
            .expect("draw");
        let buf = terminal.backend().buffer().clone();
        for row in 0..24 {
            let mut line = String::new();
            for col in 0..38 {
                line.push_str(buf[(col, row)].symbol());
            }
            println!("|{line}|");
        }

        let stuck = LiveTorInfo {
            progress_frac: 0.31,
            ready: false,
            blocked: "We seem to be offline — no connection".to_string(),
        };
        let mut info2 = SidePanelInfo { ..info };
        info2.tor_live = Some(&stuck);
        info2.tor_state = "bootstrapping (downloading consensus)…";
        println!("\n===== stuck =====");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(38, 24)).expect("backend");
        terminal
            .draw(|f| draw_side_panel(f, f.area(), &info2))
            .expect("draw");
        let buf = terminal.backend().buffer().clone();
        for row in 0..24 {
            let mut line = String::new();
            for col in 0..38 {
                line.push_str(buf[(col, row)].symbol());
            }
            println!("|{line}|");
        }
    }
}
