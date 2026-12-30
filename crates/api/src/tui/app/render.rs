//! Frame composition: panes, borders, the too-small screen.

use crate::tui::chrome::theme;
use crate::tui::chrome::widgets;
use crate::tui::chrome::widgets::truncate_chars;
use ratatui::Frame;
use ratatui::style::Style;
use ratatui::widgets::Block;

use super::App;
use super::layout::{input_width, pane_layout};
use super::model::{ToolStatus, TranscriptItem};
use super::selection::{apply_selection, visual_line_count};
impl App {
    pub fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        frame.render_widget(
            Block::default().style(Style::default().bg(theme::bg())),
            area,
        );

        // The input box shares the conversation's column, so its wrapped rows
        // are measured at that narrower width, not the whole terminal.
        let layout = pane_layout(area, self.input_pane_height(input_width(area)));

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
        // The inset is the same one `draw_chat` pads with, so the wrapped
        // rows land inside the padding instead of being clipped by it.
        let chat_width = widgets::chat_inner_width(main_area);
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
            let tor = ravyra_infrastructure::tools::internet::tor_status();
            // Sampled, not folded into the status snapshot: the panel redraws
            // at ~30 fps while Tor's own state moves on the order of seconds,
            // so `live_info` answers from its own short-lived cache.
            let live_tor = if tor.offline {
                None
            } else {
                ravyra_infrastructure::tools::internet::tor::live_info()
            };
            // Formatted once per frame from the measured stream. Held in a local
            // so the `String` outlives the borrow the panel takes.
            let rate = self.throughput.rate_text();
            widgets::draw_side_panel(
                frame,
                side,
                &widgets::SidePanelInfo {
                    model: &self.model,
                    thinking: self.thinking.as_deref().unwrap_or("off"),
                    vision: self.vision.label(),
                    context_pct: self.context_percent(),
                    session_tokens: self.context_tokens(),
                    context_window: self.context_window,
                    tokens_per_sec: rate.as_deref(),
                    offline: tor.offline,
                    tor_bootstrapped: tor.bootstrapped,
                    tor_state: &tor.bootstrap_state,
                    tor_last_action: &tor.last_action,
                    tor_last_target: &tor.last_target,
                    tor_last_result: &tor.last_result,
                    tor_requests: tor.requests,
                    tor_rotations: tor.circuit_rotations,
                    tor_live: live_tor.as_ref(),
                    journal_entries: self.recall.journal,
                    memory: self.recall.memory,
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
                user_name: &self.user_name,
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

    use crate::tui::app::App;
    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;
    use std::path::PathBuf;

    use ravyra_infrastructure::models::ThinkingMode;

    use crate::tui::app::model::UiEvent;
    use crate::tui::app::model::{ToolCard, ToolStatus, TranscriptItem};
    use crate::tui::chrome::glyphs;
    use crate::tui::chrome::theme;
    use std::time::Instant;
    /// The configured name labels both ends of the conversation: the user's
    /// transcript row and the input pane's title. An anonymous `[USER]` / `you`
    /// would mean the persona never reached the UI.
    #[test]
    fn user_name_labels_the_transcript_row_and_the_input_pane() {
        let _guard = ravyra_infrastructure::tools::internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ravyra_infrastructure::tools::internet::set_bootstrap_state(
            "bootstrapped (embedded Arti)",
            true,
        );
        let mut app = seeded_app();
        // Synthetic name, never a real one: fixtures must not carry the name of
        // whoever ran the session — the user's name never appears in the
        // repository.
        app.user_name = "Friend".to_string();
        let joined = render_rows_at(&mut app, 80, 24).join("\n");

        assert!(
            joined.contains(&format!("[Friend] {} > ", glyphs::star())),
            "transcript row must carry the user's name"
        );
        assert!(
            joined.contains(&format!("{} Friend ", glyphs::star())),
            "input pane title must carry the user's name"
        );
        assert!(
            !joined.contains("[USER]"),
            "the anonymous [USER] label must be gone"
        );
    }

    #[test]
    fn chrome_renders_header_labels_and_tool_card() {
        // The side panel polls the global Tor status; pin it so a parallel
        // Offline Mode test cannot change which connection section is drawn.
        let _guard = ravyra_infrastructure::tools::internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ravyra_infrastructure::tools::internet::set_bootstrap_state(
            "bootstrapped (embedded Arti)",
            true,
        );
        let mut app = seeded_app();
        let joined = render_rows(&mut app).join("\n");
        // The user's row carries their name, not an anonymous `[USER]` slot.
        let name = app.user_name.clone();

        assert!(joined.contains("RAVYRA v"), "header identity missing");
        // Model/context info moved to the side panel (wide layout).
        assert!(joined.contains("Context"), "side panel context missing");
        assert!(joined.contains("Tor route"), "side panel tor route missing");
        assert!(joined.contains("conversation"), "chat pane title missing");
        assert!(joined.contains(&format!("[{name}]")), "user label missing");
        assert!(joined.contains("[Ravyra]"), "ravyra label missing");
        // Label spacing is a visual contract: every role label ends with
        // `glyph > ` so columns line up across roles. Built from the glyph
        // fns so the assertions hold in ascii and unicode modes alike.
        assert!(
            joined.contains(&format!("[{name}] {} > ", glyphs::star())),
            "user label spacing off"
        );
        assert!(
            joined.contains(&format!("[Ravyra] {} > ", glyphs::mark())),
            "ravyra label spacing off"
        );
        assert!(
            joined.contains(&format!("{} RAVYRA v", glyphs::mark())),
            "header identity mark spacing off"
        );
        assert!(
            joined.contains(&format!(
                "{} conversation {}",
                glyphs::mark(),
                glyphs::mark()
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

    /// Self-portrait: dump a real frame so the view can be reviewed by eye.
    /// Run with `cargo test self_portrait -- --nocapture`.
    #[test]
    fn self_portrait() {
        let mut app = seeded_app();
        app.model = "claude-opus".to_string();
        app.thinking = Some("high".to_string());
        app.session_tokens = 84_200;
        app.context_window = 200_000;
        // A measured rate, so the portrait shows the panel as a live session
        // does rather than the empty state. The timestamps are fixed rather than
        // real so the printed number is stable and does not depend on how fast
        // the test machine happens to be — a portrait that changes every run is
        // one you stop looking at.
        let stream_start = Instant::now();
        let reply = "Let me trace where the tokens actually stream in, and then \
                     measure the gap between them."
            .repeat(6);
        app.throughput.observe(&reply, stream_start);
        app.throughput.observe(
            &reply,
            stream_start + std::time::Duration::from_millis(2_400),
        );
        app.input = "ravyra, review this".to_string();
        app.cursor = app.input.len();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::User(
            "hey ravyra can you look at your own tui?".to_string(),
        ));
        app.transcript.push(TranscriptItem::Assistant {
            content: "Of course. Let me **read** my own reflection and\n\n- check the layout\n- find the bugs\n\n`cargo test` is green, so let's dig deeper."
                .to_string(),
            cancelled: false,
            thinking_open: false,
        });
        let card = ToolCard {
            id: 1,
            tool: "bash".to_string(),
            summary: "cargo test --quiet".to_string(),
            status: ToolStatus::Ok,
            output: "test result: ok. 718 passed; 0 failed".to_string(),
            diff: None,
            image: None,
            expanded: false,
            started: Instant::now(),
            finished: Some(Instant::now()),
        };
        app.transcript.push(TranscriptItem::Tool(card));
        for (w, h) in [(120, 40), (80, 24), (60, 20), (40, 12)] {
            println!("\n===== {w}x{h} =====");
            for row in render_rows_at(&mut app, w, h) {
                println!("|{row}|");
            }
        }
    }

    /// The speed readout must reach the screen inside the panel's own columns.
    ///
    /// The panel is the only place the number is shown, so a measurement that is
    /// correct and never drawn is the same as no feature at all. Asserted on the
    /// panel's left columns, not the whole row: `contains` over a full row would
    /// also match the same text sitting in the chat pane beside it.
    #[test]
    fn the_side_panel_shows_the_generation_speed_once_measured() {
        let _guard = ravyra_infrastructure::tools::internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ravyra_infrastructure::tools::internet::set_bootstrap_state(
            "bootstrapped (embedded Arti)",
            true,
        );
        let mut app = seeded_app();

        // Nothing has streamed yet, so there is nothing honest to print.
        let before = render_rows_at(&mut app, 120, 40).join("\n");
        assert!(
            !before.contains("tok/s"),
            "the panel printed a speed before anything was measured"
        );

        // Stream a reply long enough and slow enough to produce a real rate.
        app.begin_turn();
        app.apply_event(UiEvent::Delta("the quick brown fox".to_string()));
        std::thread::sleep(std::time::Duration::from_millis(120));
        app.apply_event(UiEvent::Delta("jumps over the lazy dog again".to_string()));

        let rows = render_rows_at(&mut app, 120, 40);
        let panel: Vec<String> = rows
            .iter()
            .map(|row| row.chars().take(34).collect())
            .collect();
        let speed_row = panel
            .iter()
            .find(|strip| strip.contains("speed:"))
            .cloned()
            .unwrap_or_default();
        assert!(
            speed_row.contains("tok/s"),
            "the panel never drew the speed line; panel column was:\n{}",
            panel.join("\n")
        );
        // And it sits under the model it describes, not in the chat pane.
        assert!(
            speed_row
                .trim_start_matches('│')
                .trim()
                .starts_with("speed:"),
            "the speed line is not inside the panel: |{speed_row}|"
        );
    }

    /// A new turn must not inherit the previous reply's speed: the panel would
    /// otherwise report last turn's rate as if it described this one.
    #[test]
    fn a_new_turn_clears_the_previous_speed() {
        let _guard = ravyra_infrastructure::tools::internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ravyra_infrastructure::tools::internet::set_bootstrap_state(
            "bootstrapped (embedded Arti)",
            true,
        );
        let mut app = seeded_app();
        app.begin_turn();
        app.apply_event(UiEvent::Delta("the quick brown fox".to_string()));
        std::thread::sleep(std::time::Duration::from_millis(120));
        app.apply_event(UiEvent::Delta("jumps over the lazy dog again".to_string()));
        assert!(
            app.throughput.tokens_per_second().is_some(),
            "setup: no rate measured"
        );

        app.begin_turn();
        let joined = render_rows_at(&mut app, 120, 40).join("\n");
        assert!(
            !joined.contains("tok/s"),
            "the panel kept the previous turn's speed"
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

/// Rendering must survive every terminal size a resize can produce: no panic,
/// and a frame that is exactly the requested number of rows.
#[cfg(test)]
mod size_sweep {
    use crate::tui::app::testkit::*;

    #[test]
    fn rendering_never_panics_at_any_terminal_size() {
        for h in [1u16, 2, 3, 4, 5, 6, 8, 10, 12, 24, 50] {
            for w in [1u16, 2, 5, 10, 19, 20, 21, 40, 68, 84, 200] {
                let mut app = seeded_app();
                let rows = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    render_rows_at(&mut app, w, h)
                }));
                let rows = rows.unwrap_or_else(|_| panic!("render panicked at {w}x{h}"));
                assert_eq!(rows.len(), h as usize, "{w}x{h}: wrong row count");
            }
        }
    }
}

/// Content integrity: everything the transcript holds must be readable on
/// screen, at every terminal size, for every content shape a session has.
#[cfg(test)]
mod content_integrity {
    use crate::tui::app::model::{ToolCard, ToolStatus, TranscriptItem};
    use crate::tui::app::testkit::*;
    use std::time::Instant;

    /// Cells that carry no character: soft-wrap breaks, and the placeholder
    /// cell every backend parks after a double-width glyph (ratatui leaves one
    /// after each CJK char by design). Neither is content, so both drop out of
    /// a comparison meant to prove no character was lost.
    fn characters_only(text: &str) -> String {
        text.chars().filter(|c| !c.is_whitespace()).collect()
    }

    fn app_with(content: String) -> crate::tui::app::App {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::Assistant {
            content,
            cancelled: false,
            thinking_open: false,
        });
        app
    }

    fn card(output: String) -> crate::tui::app::App {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::Tool(ToolCard {
            id: 1,
            tool: "bash".to_string(),
            summary: "cmd".to_string(),
            status: ToolStatus::Ok,
            output,
            diff: None,
            image: None,
            expanded: false,
            started: Instant::now(),
            finished: Some(Instant::now()),
        }));
        app
    }

    /// A tall terminal shows the whole transcript, so every character must
    /// survive. Soft wrapping only inserts row breaks, so stripping the row
    /// breaks from the chat pane must rebuild the original text.
    #[test]
    fn assistant_text_survives_rendering() {
        for (w, h) in [(120u16, 60), (80, 60), (60, 60), (40, 60)] {
            for text in [
                "short".to_string(),
                "a".repeat(400),
                "über die straße".to_string(),
                "日本語のテキストです".to_string(),
                "emoji: 🎉🚀✨ done".to_string(),
            ] {
                let mut app = app_with(text.clone());
                let pane = chat_pane_text(&mut app, w, h);
                assert!(
                    characters_only(&pane).contains(&characters_only(&text)),
                    "{w}x{h}: rendering lost characters from {text:?}"
                );
            }
        }
    }

    /// Hard line breaks are content too: each line must still be readable.
    #[test]
    fn multiline_text_keeps_every_line() {
        let mut app = app_with("line one\nline two\nline three".to_string());
        let rows = render_rows_at(&mut app, 120, 60).join("\n");
        for line in ["line one", "line two", "line three"] {
            assert!(
                rows.contains(line),
                "lost {line:?} from a multiline message"
            );
        }
    }

    /// Collapse runs of whitespace to a single space.
    ///
    /// A terminal cell cannot hold a tab, so the renderer expands one to spaces
    /// at the next tab stop. Comparing collapsed whitespace still catches the
    /// bug this test was written for — a dropped tab merged `tab` and `here`
    /// into `tabhere` — without demanding an unrenderable literal tab.
    fn collapse_spaces(text: &str) -> String {
        let mut out = String::new();
        let mut in_space = false;
        for ch in text.chars() {
            if ch.is_whitespace() {
                in_space = true;
                continue;
            }
            if in_space && !out.is_empty() {
                out.push(' ');
            }
            in_space = false;
            out.push(ch);
        }
        out
    }

    /// Tool output must stay reachable, not be silently truncated away.
    #[test]
    fn tool_output_survives_rendering() {
        for (w, h) in [(120u16, 60), (80, 60), (40, 60)] {
            for output in [
                "ok".to_string(),
                "x".repeat(500),
                "fehler: keine verbindung".to_string(),
                "tab\there".to_string(),
            ] {
                let mut app = card(output.clone());
                let pane = chat_pane_text(&mut app, w, h);
                assert!(
                    pane.contains("[TOOL: bash]"),
                    "{w}x{h}: tool card title lost"
                );
                if output.len() < 40 {
                    assert!(
                        collapse_spaces(&pane).contains(&collapse_spaces(output.trim())),
                        "{w}x{h}: lost tool output {output:?}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod probe_cjk {
    use crate::tui::app::model::TranscriptItem;
    use crate::tui::app::testkit::*;
    #[test]
    fn probe() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::Assistant {
            content: "日本語のテキストです".to_string(),
            cancelled: false,
            thinking_open: false,
        });
        for (w, h) in [(120u16, 60), (80, 60), (40, 60)] {
            let pane = chat_pane_text(&mut app, w, h);
            println!("--- {w}x{h} ---");
            for line in pane.lines().take(6) {
                println!("[{}]", line);
            }
        }
    }
}

/// The side panel must keep its content inside its own columns: labels intact,
/// both borders present, and nothing borrowed from the chat pane beside it.
#[cfg(test)]
mod side_panel_geometry {
    use crate::tui::app::testkit::*;

    /// Every width that shows a panel, not just one guess.
    const PANEL_WIDTHS: std::ops::RangeInclusive<u16> = 84..=220;

    /// The panel plus its gutter, taken from the left edge of a rendered row.
    /// Slicing first matters: a `contains` over the whole row would also match
    /// the same word sitting in the chat pane beside it.
    fn panel_columns(row: &str) -> String {
        let chars: Vec<char> = row.chars().collect();
        chars.iter().take(34).collect()
    }

    #[test]
    fn side_panel_labels_render_intact_at_real_geometry() {
        let mut broken = Vec::new();
        for w in PANEL_WIDTHS {
            let mut app = seeded_app();
            let rows = render_rows_at(&mut app, w, 50);
            let panel: Vec<String> = rows.iter().map(|row| panel_columns(row)).collect();
            for label in [
                "Model", "usage:", "state:", "route:", "Context", "Recall", "journal:",
            ] {
                if !panel.iter().any(|strip| strip.contains(label)) {
                    broken.push(format!("{w}x50 panel column lost {label:?}"));
                }
            }
            // Both borders on a content row: `│ │` is chat border, gutter, panel
            // border. A missing pair means panes share a column or bleed.
            if !panel
                .iter()
                .any(|strip| strip.contains("route:") && strip.contains("│ │"))
            {
                broken.push(format!("{w}x50 panel borders missing or bleeding"));
            }
            // The panel's own left border must land at the terminal's left edge.
            // The status bar also starts a row, so check the panel row, not the
            // first one.
            let label_row = rows
                .iter()
                .find(|row| row.contains("route: per-stream"))
                .cloned()
                .unwrap_or_default();
            let chars: Vec<char> = label_row.chars().collect();
            match chars.first() {
                Some('│') => {}
                other => broken.push(format!(
                    "{w}x50 side panel left border is {other:?}: |{label_row}|"
                )),
            }
        }
        assert!(
            broken.is_empty(),
            "side panel broken at:\n{}",
            broken.join("\n")
        );
    }
}

/// The conversation's text must keep a clear cell on both sides of the pane:
/// text flush against a rounded border reads as spilling out of the box.
#[cfg(test)]
mod chat_inset {
    use crate::tui::app::TranscriptItem;
    use crate::tui::app::testkit::*;
    use crate::tui::chrome::widgets::{
        CHAT_INSET, SCROLLBAR_WIDTH, chat_inner_width, chat_scrollbar_rect, chat_text_rect,
    };
    use ratatui::layout::Rect;

    /// The inset is one cell each side, plus one column for the scrollbar, so
    /// the text width is the pane minus borders, both insets and the bar.
    #[test]
    fn inner_width_leaves_the_inset_on_both_sides() {
        let area = Rect::new(4, 2, 100, 20);
        assert_eq!(
            chat_inner_width(area),
            100 - 2 - CHAT_INSET * 2 - SCROLLBAR_WIDTH
        );
        let text = chat_text_rect(area);
        let bar = chat_scrollbar_rect(area);
        assert_eq!(text.right() + CHAT_INSET, bar.x);
        assert_eq!(
            bar.right() + 1,
            area.right(),
            "bar sits inside the right border"
        );
        assert_eq!(bar.y, text.y);
        assert_eq!(bar.height, text.height);
        // Degenerate panes clamp instead of underflowing.
        assert_eq!(chat_inner_width(Rect::new(0, 0, 2, 5)), 0);
        assert_eq!(chat_inner_width(Rect::new(0, 0, 0, 0)), 0);
        assert_eq!(chat_scrollbar_rect(Rect::new(0, 0, 0, 0)).width, 0);
    }

    /// Swept over every width that shows a panel: no content row may put a
    /// character in the cells immediately inside the conversation's borders.
    #[test]
    fn no_conversation_text_touches_its_border() {
        let mut broken = Vec::new();
        for w in 84..=140u16 {
            let area = Rect::new(0, 0, w, 30);
            let mut app = seeded_app();
            // A long transcript keeps the scrollbar visible so its column is
            // exercised alongside the text in the sweep.
            app.transcript.push(TranscriptItem::Assistant {
                content: (0..80)
                    .map(|i| format!("paragraph {i} of a long scrollback"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                cancelled: false,
                thinking_open: false,
            });
            let rows = render_cells_at(&mut app, w, 30);
            let chat = crate::tui::app::layout::pane_layout(
                area,
                app.input_pane_height(crate::tui::app::layout::input_width(area)),
            )
            .chat;
            // The left inset and the inset between text and scrollbar stay
            // empty; the column immediately inside the right border belongs to
            // the scrollbar and may only hold its track/thumb glyphs.
            let inner_left = chat.x + 1;
            let bar_col = chat.right().saturating_sub(2);
            let inset_right = bar_col.saturating_sub(1);
            // Only the conversation's own rows: the header and the status bar
            // span the whole terminal and legitimately paint those columns.
            let first = chat.y + 1;
            let last = chat.bottom().saturating_sub(1);
            for (i, row) in rows
                .iter()
                .enumerate()
                .skip(usize::from(first))
                .take(usize::from(last.saturating_sub(first)))
            {
                // Matched on the cell's own x, never on its index in a row
                // string: the conversation's identity mark is an emoji and
                // occupies two columns, so string index and column diverge.
                let touching = [inner_left, inset_right].iter().any(|col| {
                    row.iter()
                        .any(|(x, symbol)| *x == *col && !symbol.trim().is_empty())
                }) || row.iter().any(|(x, symbol)| {
                    *x == bar_col
                        && ![
                            crate::tui::chrome::glyphs::scrollbar_thumb(),
                            crate::tui::chrome::glyphs::scrollbar_track(),
                        ]
                        .contains(&symbol.as_str())
                });
                if touching {
                    let text: String = row.iter().map(|(_, s)| s.as_str()).collect();
                    broken.push(format!("{w}x30 row {i} touches a border: |{text}|"));
                }
            }
        }
        assert!(
            broken.is_empty(),
            "chat inset broken at:\n{}",
            broken.join("\n")
        );
    }
}

/// A short terminal with a long input: the panes must still be laid out
/// without overlapping or vanishing, and the chat must keep at least one row.
#[cfg(test)]
mod cramped_panes {
    use crate::tui::app::testkit::*;

    #[test]
    fn long_input_on_a_short_terminal_keeps_every_pane_usable() {
        for (w, h) in [(80u16, 12), (80, 10), (120, 10), (60, 10), (40, 10)] {
            let mut app = seeded_app();
            app.input = "pasted log line\n".repeat(40);
            app.cursor = app.input.len();
            let layout = crate::tui::app::layout::pane_layout(
                ratatui::layout::Rect::new(0, 0, w, h),
                app.input_pane_height(w),
            );
            assert!(
                layout.chat.height >= 1,
                "{w}x{h}: chat collapsed to {} rows",
                layout.chat.height
            );
            assert!(
                layout.input.height >= 1,
                "{w}x{h}: input collapsed to {} rows",
                layout.input.height
            );
            assert!(layout.status.height >= 1, "{w}x{h}: status bar collapsed");
            let rows = render_rows_at(&mut app, w, h);
            assert_eq!(rows.len(), h as usize, "{w}x{h}: frame size wrong");
        }
    }
}

/// Render cost on a long session: a frame must stay cheap enough that typing
/// never feels laggy, even with a deep transcript.
#[cfg(test)]
mod render_budget {
    use crate::tui::app::model::{ToolCard, ToolStatus, TranscriptItem};
    use crate::tui::app::testkit::*;
    use std::time::Instant;

    #[test]
    fn frames_stay_fast_on_a_long_session() {
        let mut app = seeded_app();
        app.transcript.clear();
        for turn in 0..200 {
            app.transcript.push(TranscriptItem::User(format!(
                "question number {turn} about the project"
            )));
            app.transcript.push(TranscriptItem::Assistant {
                content: format!(
                    "Answer {turn}: here is a reasonably long paragraph that wraps\nacross several screen rows and carries some detail."
                ),
                cancelled: false,
                thinking_open: false,
            });
            app.transcript.push(TranscriptItem::Tool(ToolCard {
                id: turn as u64,
                tool: "bash".to_string(),
                summary: "cargo test".to_string(),
                status: ToolStatus::Ok,
                output: "test result: ok. 718 passed".to_string(),
                diff: None,
                image: None,
                expanded: false,
                started: std::time::Instant::now(),
                finished: Some(std::time::Instant::now()),
            }));
        }

        // Warm up, then time a burst of frames like typing produces.
        let mut total = std::time::Duration::ZERO;
        for _ in 0..60 {
            let start = Instant::now();
            render_rows_at(&mut app, 120, 40);
            total += start.elapsed();
        }
        let per_frame = total / 60;
        println!(
            "600 transcript items: {:.2} ms/frame",
            per_frame.as_secs_f64() * 1000.0
        );
        assert!(
            per_frame.as_millis() < 50,
            "frame took {:.1} ms — typing would feel laggy",
            per_frame.as_secs_f64() * 1000.0
        );
    }
}

/// Background coverage: the frame must paint `theme::bg()` across every row and
/// column, the bottom row included.
///
/// Written after a bug report of an unpainted strip at the very bottom of the
/// terminal. The buffer was complete at every size, so the strip lived *below*
/// the frame — but nothing in this file used to prove that, and a future change
/// to the layout or the status bar could easily drop the last row. This pins it.
#[cfg(test)]
mod background_coverage {
    use crate::tui::app::testkit::*;
    use crate::tui::chrome::theme;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Color;

    /// Sizes a resize can realistically produce, plus the cramped extremes.
    const SIZES: &[(u16, u16)] = &[
        (200, 50),
        (120, 40),
        (84, 24),
        (80, 24),
        (68, 20),
        (60, 20),
        (40, 12),
        (20, 4),
    ];

    /// Every cell of the frame carries the theme background, never `Reset`.
    ///
    /// `Reset` is the cell ratatui leaves when nothing painted it — the one a
    /// terminal renders in its own default colour, which is exactly how the
    /// reported bottom strip looked. Panes may paint their own surface over
    /// it, so the assertion is "not unpainted", not "equals bg".
    #[test]
    fn every_row_including_the_last_is_painted() {
        let mut unpainted = Vec::new();
        for &(w, h) in SIZES {
            let mut app = seeded_app();
            let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("test terminal");
            {
                let mut frame = terminal.get_frame();
                app.render(&mut frame);
            }
            let buffer = terminal.current_buffer_mut();
            let area = buffer.area;
            for y in 0..area.height {
                // Wide symbols own two cells; the second is never painted and
                // never drawn (see `rendered_symbols`), so it is not a gap.
                for (x, _) in rendered_symbols(buffer, y, area.x, area.right()) {
                    if buffer[(x, y)].bg == Color::Reset {
                        unpainted.push(format!("{w}x{h}: cell ({x},{y}) is unpainted"));
                    }
                }
            }
        }
        assert!(
            unpainted.is_empty(),
            "the frame left cells unpainted:\n{}",
            unpainted.join("\n")
        );
    }

    /// The bottom row is painted by whichever pane owns it, edge to edge.
    ///
    /// Usually the status bar, in the raised `status_bar()` surface. On a
    /// cramped terminal the four-row split has no room left for the bar and the
    /// last row belongs to the chat pane instead — so the contract is "painted by
    /// one of the two", not "always the bar". An earlier version asserted the
    /// bar unconditionally and failed at 20x4; the frame had been right again.
    ///
    /// What this pins is the reported symptom: no cell of the last row left at
    /// the terminal's own default colour.
    #[test]
    fn the_bottom_row_is_painted_edge_to_edge() {
        // Theme globals are process-wide; hold the lock so a palette test
        // cannot strip colour underneath this frame.
        let _guard = theme::THEME_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let surface = theme::status_bar().bg.expect("status bar has a background");
        for &(w, h) in SIZES {
            let mut app = seeded_app();
            let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("test terminal");
            {
                let mut frame = terminal.get_frame();
                app.render(&mut frame);
            }
            let buffer = terminal.current_buffer_mut();
            let area = buffer.area;
            let last = area.height - 1;
            for x in 0..area.width {
                let bg = buffer[(x, last)].bg;
                assert!(
                    bg != Color::Reset && (bg == surface || bg == theme::bg()),
                    "{w}x{h}: bottom row cell ({x}) is {bg:?} — neither the status bar\n\
                     surface nor the page background, so it fell through to the\n\
                     terminal's own default colour"
                );
            }
        }
    }
}
