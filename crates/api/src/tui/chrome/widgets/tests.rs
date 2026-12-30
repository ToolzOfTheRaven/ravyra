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
            let (back_top, _) =
                scrollbar_thumb(back, total, view, track).expect("inverse scroll stays scrollable");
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

fn side_panel_text(info: &SidePanelInfo) -> String {
    use ratatui::{Terminal, backend::TestBackend};
    // Tall enough for the panel's whole line list, borders included: a height
    // that clipped the bottom would pass by testing nothing.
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

/// Render the panel into an area of exactly `width` x `height`. The panel's own
/// rect decides how much fits, so the area is passed directly.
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

fn sample_info() -> SidePanelInfo<'static> {
    SidePanelInfo {
        model: "m",
        thinking: "off",
        vision: "auto",
        context_pct: 10,
        session_tokens: 100,
        context_window: 1000,
        tokens_per_sec: None,
        journal_entries: 0,
        memory: ravyra_infrastructure::memory::Counts::default(),
    }
}

/// The Recall section reports what is stored, not what the prompt injected:
/// a capped loader would make the figure mean "at least N".
#[test]
fn side_panel_shows_journal_and_memory_counts() {
    let mut info = sample_info();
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

/// The panel has no connection section any more: no row may reintroduce one
/// or claim a route that does not exist.
#[test]
fn side_panel_draws_no_connection_section() {
    let text = side_panel_text(&sample_info());
    assert!(!text.contains("Tor"), "a route line came back: {text}");
    assert!(!text.contains("Offline Mode"), "offline label came back: {text}");
    assert!(!text.contains("exit:"), "an exit line came back: {text}");
}

/// A tall panel shows every row it is given; a short one drops the
/// surroundings rather than the state.
#[test]
fn a_panel_with_room_shows_every_row() {
    let mut info = sample_info();
    info.tokens_per_sec = Some("42.3 tok/s");
    info.journal_entries = 3;
    let text = panel_at(&info, 80, 40);
    for label in ["Model", "think:", "image:", "speed:", "usage:", "Context", "Recall"] {
        assert!(text.contains(label), "tall panel lost {label:?}: {text}");
    }
}

/// The panel must stay inside its own columns at every width, ending each
/// content row on its right border rather than pushing past it.
#[test]
fn side_panel_fits_every_width_without_overflowing() {
    let mut broken = Vec::new();
    for width in 20u16..=60 {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24))
                .expect("test backend");
        terminal
            .draw(|frame| draw_side_panel(frame, frame.area(), &sample_info()))
            .expect("draw");
        let buffer = terminal.backend().buffer().clone();
        for row in 0..24 {
            let text: String = (0..width).map(|col| buffer[(col, row)].symbol()).collect();
            if !matches!(text.chars().last(), Some('│') | Some('╮') | Some('╯')) {
                broken.push(format!("{width}x24 row {row} lost its border: |{text}|"));
            }
            if text.chars().count() > width as usize {
                broken.push(format!("{width}x24 row {row} overflows: |{text}|"));
            }
        }
    }
    assert!(
        broken.is_empty(),
        "panel overflows:\n{}",
        broken.join("\n")
    );
}

/// Dump the panel so it can be reviewed by eye.
#[test]
fn portrait() {
    let mut info = sample_info();
    info.model = "claude-opus-4.5";
    info.thinking = "high";
    info.context_pct = 42;
    info.session_tokens = 84_200;
    info.context_window = 200_000;
    info.tokens_per_sec = Some("42.3 tok/s");
    info.journal_entries = 14;
    info.memory = ravyra_infrastructure::memory::Counts {
        facts: 6,
        episodes: 3,
    };
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(38, 24)).expect("backend");
    terminal
        .draw(|f| draw_side_panel(f, f.area(), &info))
        .expect("draw");
    let buf = terminal.backend().buffer().clone();
    for row in 0..24 {
        let line: String = (0..38).map(|col| buf[(col, row)].symbol()).collect();
        println!("|{line}|");
    }
}
