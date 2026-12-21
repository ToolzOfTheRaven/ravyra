//! Frame composition: panes, borders, the too-small screen.

use crate::tui::chrome::theme;
use crate::tui::chrome::widgets;
use crate::tui::chrome::widgets::truncate_chars;
use ratatui::style::Style;
use ratatui::widgets::Block;
use ratatui::Frame;

use super::layout::pane_layout;
use super::model::{ToolStatus, TranscriptItem};
use super::selection::{apply_selection, visual_line_count};
use super::App;
impl App {
    pub fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        frame.render_widget(
            Block::default().style(Style::default().bg(theme::bg())),
            area,
        );

        let layout = pane_layout(area, self.input_pane_height(area.width));

        let workdir_label = truncate_chars(&self.workdir.display().to_string(), 48);
        widgets::draw_header(
            frame,
            layout.header,
            &widgets::HeaderInfo {
                workdir: &workdir_label,
            },
        );
        let main_area = layout.chat;
        self.chat_area = main_area;
        self.input_area = layout.input;
        let chat_width = main_area.width.saturating_sub(2);
        let (lines, owners) = self.chat_lines(chat_width);
        let lines = apply_selection(lines, chat_width, self.selection);
        let scroll = self.chat_scroll(&lines, main_area);
        self.view_scroll = scroll;
        let inner_height = main_area.height.saturating_sub(2);
        let total_visual = visual_line_count(&lines, chat_width);
        if main_area.width < 20 || main_area.height < 3 {
            self.image_anchors = Vec::new();
            let msg = ratatui::widgets::Paragraph::new("terminal too small")
                .style(theme::error_text())
                .block(
                    ratatui::widgets::Block::default()
                        .borders(ratatui::widgets::Borders::ALL)
                        .border_type(ratatui::widgets::BorderType::Rounded)
                        .border_style(theme::chat_border()),
                );
            frame.render_widget(msg, main_area);
        } else {
            self.image_anchors = self.image_anchors_for(&lines, &owners, main_area, scroll);
            widgets::draw_chat(frame, main_area, lines, scroll, total_visual, inner_height);
        }
        if let Some(side) = layout.side {
            let tor = crate::tools::internet::tor_status();
            widgets::draw_side_panel(
                frame,
                side,
                &widgets::SidePanelInfo {
                    model: &self.model,
                    thinking: self.thinking.as_deref().unwrap_or("off"),
                    vision: self.vision.label(),
                    context_pct: self.context_percent(),
                    session_tokens: self.session_tokens,
                    context_window: self.context_window,
                    offline: tor.offline,
                    tor_bootstrapped: tor.bootstrapped,
                    tor_state: &tor.bootstrap_state,
                    tor_last_action: &tor.last_action,
                    tor_last_target: &tor.last_target,
                    tor_last_result: &tor.last_result,
                    tor_requests: tor.requests,
                    tor_rotations: tor.circuit_rotations,
                },
            );
        }
        if !self.auto_scroll && self.new_output {
            widgets::draw_follow_pill(frame, main_area);
        }
        let candidates = self.palette_candidates();
        if !candidates.is_empty() {
            widgets::draw_command_palette(frame, main_area, &candidates, self.palette_sel);
        }
        // Modals and the palette cover the chat: hide image layers instead of
        // floating them above the overlay.
        if !candidates.is_empty() || self.dialog.is_some() || self.preview.is_some() {
            self.image_anchors = Vec::new();
        }
        widgets::draw_input(
            frame,
            layout.input,
            &widgets::InputView {
                text: &self.input,
                cursor: self.cursor,
                chips: &self.attachments,
                queued: self.queue.len(),
                active: !self.is_busy(),
            },
        );
        widgets::draw_status(frame, layout.status, self.status_line(layout.status.width));
        if let Some(dialog) = &mut self.dialog {
            dialog.draw(frame, main_area);
        }
        if let Some(overlay) = &self.preview {
            overlay.draw(frame, main_area);
        }
    }

    /// Height of the input pane: attachment chips, the input's *wrapped* rows
    /// (not its newline count — a long single line wraps to several screen
    /// rows), plus the border. Capped so a runaway paste cannot squeeze the
    /// chat out; `draw_input` scrolls the overflow and marks it.
    pub(super) fn input_pane_height(&self, area_width: u16) -> u16 {
        const MAX_ROWS: u16 = 8;
        let rows = widgets::input_content_rows(&self.input, self.attachments.len(), area_width);
        let rows = rows.max(1).min(MAX_ROWS as usize);
        (rows as u16) + 2
    }

    /// The tool currently running (or queued), for the status bar (§5).
    pub(super) fn running_tool(&self) -> Option<&str> {
        self.transcript.iter().rev().find_map(|item| match item {
            TranscriptItem::Tool(card)
                if card.status == ToolStatus::Running || card.status == ToolStatus::Queued =>
            {
                Some(card.tool.as_str())
            }
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use crate::tui::app::App;
    use crossterm::event::KeyCode;
    use std::path::PathBuf;

    use crate::models::ThinkingMode;

    use crate::tui::app::model::UiEvent;
    use crate::tui::chrome::glyphs;
    use crate::tui::chrome::theme;
    #[test]
    fn chrome_renders_header_labels_and_tool_card() {
        // The side panel polls the global Tor status; pin it so a parallel
        // Offline Mode test cannot change which connection section is drawn.
        let _guard = crate::tools::internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::tools::internet::set_bootstrap_state("bootstrapped (embedded Arti)", true);
        let joined = render_rows(&mut seeded_app()).join("\n");

        assert!(joined.contains("PIXY v"), "header identity missing");
        // Model/context info moved to the side panel (wide layout).
        assert!(joined.contains("Context"), "side panel context missing");
        assert!(joined.contains("Tor route"), "side panel tor route missing");
        assert!(joined.contains("conversation"), "chat pane title missing");
        assert!(joined.contains("[USER]"), "user label missing");
        assert!(joined.contains("[Pixy]"), "pixy label missing");
        // Label spacing is a visual contract: every role label ends with
        // `glyph > ` so columns line up across roles. Built from the glyph
        // fns so the assertions hold in ascii and unicode modes alike.
        assert!(
            joined.contains(&format!("[USER] {} > ", glyphs::star())),
            "user label spacing off"
        );
        assert!(
            joined.contains(&format!("[Pixy] {} > ", glyphs::heart())),
            "pixy label spacing off"
        );
        assert!(
            joined.contains(&format!("{} PIXY v", glyphs::heart())),
            "header heart spacing off"
        );
        assert!(
            joined.contains(&format!(
                "{} conversation {}",
                glyphs::heart(),
                glyphs::heart()
            )),
            "chat title spacing off"
        );
        assert!(joined.contains("[TOOL: bash]"), "tool card title missing");
        assert!(joined.contains("cargo test"), "tool arg line missing");
        assert!(joined.contains("test result"), "tool result line missing");
        assert!(
            joined.contains("say something"),
            "empty-input placeholder missing"
        );
    }

    /// The stop notice must reach the actual screen, not just the transcript:
    /// render into a real buffer and check the text and the red colour land.
    #[test]
    fn the_stop_line_reaches_the_screen_in_red() {
        use ratatui::backend::TestBackend;
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("esc-render"),
            None,
        );
        app.begin_turn();
        app.apply_event(UiEvent::Delta("<thinking>pondering".to_string()));
        app.handle_key(key(KeyCode::Esc));

        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).expect("test terminal");
        terminal.draw(|frame| app.render(frame)).expect("draw");
        let buffer = terminal.backend().buffer().clone();
        let painted: String = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            painted.contains("session stopped"),
            "the stop notice must be visible on screen"
        );
        assert!(
            !painted.contains("THINKING (live)"),
            "the live thinking block must be gone from the screen"
        );
        // The line carries the error colour somewhere on its row.
        let red = theme::error_text().fg.expect("error style has a colour");
        let row_with_stop = (0..24).find(|row| {
            (0..80).any(|col| {
                buffer[(col, *row)].fg == red && buffer[(col, *row)].symbol().contains('s')
            })
        });
        assert!(
            row_with_stop.is_some(),
            "the stop line must be drawn in the error colour"
        );
    }
}
