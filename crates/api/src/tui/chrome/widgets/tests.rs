use super::*;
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
