//! Full-file preview overlay for write/edit tool calls (Ctrl+O, design §4).
//!
//! Tool cards only show a bounded −/+ preview of a mutation; this modal shows
//! the complete edited/newly-written text with a line-number gutter and
//! syntect highlighting (language derived from the file extension), the way
//! pi-agent expands a tool call. Pure state machine + `draw`, mirroring
//! `settings_dialog.rs` so the event loop stays thin.

use crossterm::event::KeyCode;
use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
    Frame,
};
use unicode_width::UnicodeWidthStr;

use super::{markdown, theme};
use crate::ui::app::ToolDiff;

/// How many lines a PgUp/PgDn press moves.
const DEFAULT_PAGE: usize = 20;

/// What the surrounding event loop should do after a key press.
#[derive(Debug, PartialEq)]
pub enum PreviewAction {
    /// Keep the overlay open.
    Continue,
    /// The user dismissed the overlay.
    Closed,
}

/// A scrollable, syntax-highlighted view of one tool card's diff content.
#[derive(Debug)]
pub struct PreviewOverlay {
    /// Tool name (`write`/`edit`), shown in the title.
    tool: String,
    /// Path of the mutated file, shown in the title.
    path: String,
    /// Highlighted content lines (one per source line, never wrapped).
    lines: Vec<Line<'static>>,
    /// Index of the first visible line.
    top: usize,
}

impl PreviewOverlay {
    /// Build the overlay from a finished tool card's diff.
    pub fn new(tool: &str, diff: &ToolDiff) -> Self {
        let lang = language_for_path(&diff.path);
        let lines = markdown::code_lines(&lang, &diff.new);
        Self {
            tool: tool.to_string(),
            path: diff.path.clone(),
            lines,
            top: 0,
        }
    }

    /// Apply one key press. The overlay owns every key while open (Esc /
    /// Ctrl+O close it, matching the layered-dismiss contract).
    pub fn handle_key(&mut self, code: KeyCode) -> PreviewAction {
        match code {
            KeyCode::Esc => PreviewAction::Closed,
            KeyCode::Up => {
                self.scroll_by(-1);
                PreviewAction::Continue
            }
            KeyCode::Down => {
                self.scroll_by(1);
                PreviewAction::Continue
            }
            KeyCode::PageUp => {
                self.scroll_by(-(DEFAULT_PAGE as isize));
                PreviewAction::Continue
            }
            KeyCode::PageDown => {
                self.scroll_by(DEFAULT_PAGE as isize);
                PreviewAction::Continue
            }
            KeyCode::Home => {
                self.top = 0;
                PreviewAction::Continue
            }
            KeyCode::End => {
                self.top = self.max_top();
                PreviewAction::Continue
            }
            _ => PreviewAction::Continue,
        }
    }

    /// Mouse-wheel scrolling: `delta` lines (negative = up).
    pub fn scroll_wheel(&mut self, delta: isize) {
        self.scroll_by(delta);
    }

    // Test-only inspection hooks (the bin build has no other consumer).
    /// Path of the previewed file (title + language source).
    #[cfg(test)]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Number of content lines in the preview.
    #[cfg(test)]
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Index of the first visible line (scroll position).
    #[cfg(test)]
    pub fn top(&self) -> usize {
        self.top
    }

    /// Move the viewport, clamped to `[0, max_top]`.
    fn scroll_by(&mut self, delta: isize) {
        let target = self.top as isize + delta;
        self.top = target.clamp(0, self.max_top() as isize) as usize;
    }

    /// Largest valid top offset for the current content.
    fn max_top(&self) -> usize {
        self.lines.len().saturating_sub(1)
    }

    /// Draw the modal centered over `area` (the chat pane).
    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        if area.width < 12 || area.height < 6 {
            return;
        }
        let gutter_width = gutter_width(self.lines.len());
        let visible = area.height.saturating_sub(4) as usize;
        let start = self.top.min(self.lines.len().saturating_sub(1));
        let end = (start + visible).min(self.lines.len());
        let content_width = area.width.saturating_sub(gutter_width as u16 + 2);

        let mut rows: Vec<Line<'static>> = Vec::with_capacity(end - start);
        for (i, line) in self.lines.iter().enumerate().skip(start).take(end - start) {
            let number = Span::styled(
                format!("{:>width$} │ ", i + 1, width = gutter_width),
                theme::reasoning_gutter(),
            );
            let mut spans = vec![number];
            spans.extend(truncate_spans(line.clone(), content_width as usize));
            rows.push(Line::from(spans));
        }

        let help = Span::styled(
            " ↑/↓ scroll · PgUp/PgDn page · Home/End jump · Esc close ",
            theme::reasoning_text(),
        );
        let block = Block::default()
            .title(Span::styled(
                format!(" {} · {} ", self.tool, self.path),
                theme::modal_title(),
            ))
            .title_bottom(help)
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme::modal_border());

        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(rows).block(block).wrap(Wrap { trim: false }),
            area,
        );
    }
}

/// Syntax token for a file path: its extension, or empty for plain text.
fn language_for_path(path: &str) -> String {
    std::path::Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_string()
}

/// Width of the line-number gutter for `count` lines (`"  42 │ "`-style).
fn gutter_width(count: usize) -> usize {
    count.to_string().len().max(2) + 3
}

/// Cut a styled line to `width` display cells so the gutter never drifts
/// (Paragraph wrapping is disabled for code; overlong lines must truncate).
fn truncate_spans(line: Line<'static>, width: usize) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut used = 0;
    for span in line.spans {
        let span_width = UnicodeWidthStr::width(span.content.as_ref());
        if used + span_width <= width {
            out.push(span);
            used += span_width;
        } else {
            let keep = width.saturating_sub(used);
            if keep > 0 {
                let mut taken = String::new();
                for ch in span.content.chars() {
                    let ch_width = UnicodeWidthStr::width(ch.encode_utf8(&mut [0; 4]));
                    if taken.width() + ch_width > keep {
                        break;
                    }
                    taken.push(ch);
                }
                if !taken.is_empty() {
                    out.push(Span::styled(taken, span.style));
                }
            }
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Modifier;

    fn diff(path: &str, new: &str) -> ToolDiff {
        ToolDiff {
            path: path.to_string(),
            old: String::new(),
            new: new.to_string(),
        }
    }

    #[test]
    fn overlay_takes_full_content_and_path() {
        let overlay = PreviewOverlay::new("write", &diff("game.py", "a\nb\nc\n"));
        assert_eq!(overlay.lines.len(), 3);
        assert_eq!(overlay.path, "game.py");
        assert_eq!(overlay.top, 0);
    }

    #[test]
    fn language_comes_from_extension() {
        assert_eq!(language_for_path("src/main.rs"), "rs");
        assert_eq!(language_for_path("notes"), "");
        assert_eq!(language_for_path("dir.d/file"), "");
        assert_eq!(language_for_path("a/b/game.js"), "js");
    }

    #[test]
    fn esc_closes_and_arrows_scroll() {
        let mut overlay = PreviewOverlay::new("edit", &diff("a.txt", "1\n2\n3\n4\n5"));
        assert_eq!(overlay.handle_key(KeyCode::Down), PreviewAction::Continue);
        assert_eq!(overlay.top, 1);
        assert_eq!(overlay.handle_key(KeyCode::Up), PreviewAction::Continue);
        assert_eq!(overlay.top, 0);
        assert_eq!(overlay.handle_key(KeyCode::Esc), PreviewAction::Closed);
    }

    #[test]
    fn scrolling_clamps_at_both_ends() {
        let mut overlay = PreviewOverlay::new("write", &diff("a.txt", "1\n2\n3"));
        overlay.scroll_wheel(-5);
        assert_eq!(overlay.top, 0);
        overlay.handle_key(KeyCode::End);
        assert_eq!(overlay.top, 2);
        overlay.handle_key(KeyCode::Down);
        assert_eq!(overlay.top, 2);
        overlay.handle_key(KeyCode::Home);
        assert_eq!(overlay.top, 0);
    }

    #[test]
    fn span_truncation_respects_width() {
        let line = Line::from(vec![Span::raw("hello world")]);
        let cut = truncate_spans(line, 5);
        let text: String = cut.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "hello");
    }

    #[test]
    fn gutter_width_grows_with_line_count() {
        assert_eq!(gutter_width(9), 5);
        assert_eq!(gutter_width(120), 6);
    }

    #[test]
    fn bold_spans_survive_truncation() {
        let line = Line::from(vec![Span::styled(
            "abcdef",
            theme::body_text().add_modifier(Modifier::BOLD),
        )]);
        let cut = truncate_spans(line, 3);
        assert_eq!(cut.len(), 1);
        assert_eq!(cut[0].content, "abc");
    }
}
