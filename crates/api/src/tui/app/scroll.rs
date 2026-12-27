//! Scroll easing, paging and auto-follow.

use ratatui::layout::Rect;
use ratatui::text::Line;

use crate::tui::chrome::widgets::chat_inner_width;

use super::App;
use super::selection::visual_line_count;
/// Bounds of the per-frame scroll step while easing: small enough that a
/// single wheel notch still reads as two or three frames of motion, large
/// enough that a long jump settles in a few hundred milliseconds.
const SCROLL_EASE_MIN_STEP: u16 = 2;

const SCROLL_EASE_MAX_STEP: u16 = 8;

/// Move `from` towards `target` by a few rows per frame. The step scales with
/// the distance so a page jump and a one-notch nudge both settle quickly,
/// without either teleporting.
fn ease_scroll(from: u16, target: u16) -> u16 {
    if from == target {
        return target;
    }
    let step = target
        .abs_diff(from)
        .div_ceil(4)
        .clamp(SCROLL_EASE_MIN_STEP, SCROLL_EASE_MAX_STEP);
    if from < target {
        from.saturating_add(step).min(target)
    } else {
        from.saturating_sub(step).max(target)
    }
}

#[cfg(test)]
mod ease_scroll_tests {
    use super::ease_scroll;

    #[test]
    fn easing_moves_towards_the_target_in_both_directions() {
        assert_eq!(ease_scroll(0, 100), 8);
        assert_eq!(ease_scroll(100, 0), 92);
    }

    #[test]
    fn easing_never_overshoots_or_stalls() {
        // A one-row glide has to land, not sit one row short forever.
        assert_eq!(ease_scroll(105, 104), 104);
        assert_eq!(ease_scroll(104, 105), 105);
        assert_eq!(ease_scroll(7, 7), 7);
        // Every step must strictly close the gap, so settling always terminates.
        for from in 0..60u16 {
            for target in 0..60u16 {
                let next = ease_scroll(from, target);
                if from != target {
                    assert!(
                        next.abs_diff(target) < from.abs_diff(target),
                        "from {from} to {target} stalled at {next}"
                    );
                }
            }
        }
    }
}

impl App {
    /// Page the transcript by roughly one screenful (`dir` -1 up, +1 down).
    /// Paging is expressed against the *visible* rows so it scales with the
    /// pane instead of moving a fixed three rows on every terminal size.
    pub(super) fn page_scroll(&mut self, dir: i32) {
        let page = self.chat_area.height.saturating_sub(2).max(1);
        let rows = i32::from(page).saturating_mul(dir);
        let target = if rows < 0 {
            self.scroll.saturating_sub(rows.unsigned_abs() as u16)
        } else {
            self.scroll.saturating_add(rows as u16)
        };
        self.scroll_to(target);
    }

    /// Aim the transcript at `target`, clamped to the scrollback. This records
    /// the gesture's intent immediately — `scroll_target` follows the press, so
    /// callers can ask `is_animating` right away instead of after a frame, and
    /// the view glides there from wherever it currently sits.
    pub(super) fn scroll_to(&mut self, target: u16) {
        self.scroll = target.min(self.max_scroll);
        self.scroll_target = self.scroll;
        self.auto_scroll = self.scroll >= self.max_scroll;
        if self.auto_scroll {
            self.new_output = false;
        }
    }

    /// Snap straight to the transcript tail and stay pinned there.
    pub(super) fn snap_to_tail(&mut self) {
        self.scroll = self.max_scroll;
        self.scroll_target = self.max_scroll;
        self.view_scroll = self.max_scroll;
        self.auto_scroll = true;
        self.new_output = false;
    }

    /// True while `view_scroll` is still easing towards its target, so the
    /// event loop keeps drawing frames until the motion settles.
    pub fn is_animating(&self) -> bool {
        self.view_scroll != self.scroll_target
    }

    /// Compute the chat viewport's scroll offset and refresh `max_scroll`.
    /// Auto-follow pins to the bottom in one step (streaming output must never
    /// lag behind the transcript tail); a manual scroll eases towards its
    /// target so a wheel flick or a page jump glides instead of teleporting.
    pub(super) fn chat_scroll(&mut self, lines: &[Line<'static>], area: Rect) -> u16 {
        // The same width the frame wraps at: a scrollback measured at any other
        // width has a different row count, so `view_scroll` — and every row the
        // pointer maps to — drifts away from what is on screen.
        let inner_width = chat_inner_width(area);
        let inner_height = area.height.saturating_sub(2);
        let visual_rows = visual_line_count(lines, inner_width);
        self.max_scroll = visual_rows.saturating_sub(inner_height);
        // Keep the authoritative offset clamped: after a resize (or a card
        // collapse) it can sit past the end, which made the next wheel-down
        // jump instead of continuing the scroll.
        self.scroll = self.scroll.min(self.max_scroll);
        if self.auto_scroll {
            // Follow snaps: while streaming, the target grows every frame, so
            // easing here would leave the view permanently behind the tail.
            // The authoritative offset has to track the tail too, or the next
            // manual gesture would page from a stale 0 instead of the bottom.
            self.scroll = self.max_scroll;
            self.scroll_target = self.max_scroll;
            return self.max_scroll;
        }
        // A user gesture eases over a few frames instead of teleporting.
        // `scroll_to` records the target at press time so a gesture is already
        // animating before its first frame; reconciling again here keeps direct
        // offset writes (resize, card collapse, tests) driving the view too.
        self.scroll_target = self.scroll;
        ease_scroll(self.view_scroll, self.scroll_target)
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::App;
    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use crate::tui::app::model::TranscriptItem;
    /// A manual scroll glides over several frames instead of teleporting, and
    /// auto-follow never lags behind the streaming tail.
    #[test]
    fn manual_scroll_eases_while_auto_follow_snaps() {
        let mut app = seeded_app();
        app.transcript.clear();
        let many: Vec<String> = (0..40)
            .map(|i| format!("paragraph {i} with enough words to wrap twice over"))
            .collect();
        app.transcript.push(TranscriptItem::Assistant {
            content: many.join("\n\n"),
            cancelled: false,
            thinking_open: false,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        let settle = |app: &mut App, terminal: &mut Terminal<TestBackend>| loop {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
            if !app.is_animating() {
                return;
            }
        };
        settle(&mut app, &mut terminal);
        let bottom = app.max_scroll;
        assert!(bottom > 0, "test needs scrollable content");

        // A long jump (a whole screenful) must glide over several frames
        // rather than teleporting, and settle exactly on its target.
        let page = app.chat_area.height.saturating_sub(2);
        app.handle_key(key(KeyCode::PageUp));
        assert!(app.is_animating(), "a page jump must animate");
        let before_one_frame = app.view_scroll;
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        // The glide must be partway there, not finished: a page jump that
        // landed in one frame would not be a glide at all. Measured as the gap
        // still left to close, so it holds whether the page moved up or down.
        let after_one_frame = app.view_scroll;
        let gap_before = before_one_frame.abs_diff(app.scroll_target);
        let gap_left = after_one_frame.abs_diff(app.scroll_target);
        assert!(
            gap_left > 0 && gap_left < gap_before,
            "first frame moves part of the page: {before_one_frame} -> {after_one_frame}, target {}",
            app.scroll_target
        );
        settle(&mut app, &mut terminal);
        assert!(!app.is_animating());
        assert_eq!(app.view_scroll, app.scroll_target);
        assert!(page > 0);

        // One wheel notch up glides to its target too.
        let notch = app.wheel_step();
        let target_before = app.scroll;
        app.handle_wheel(app.chat_area.y + 2, true);
        assert_eq!(app.scroll, target_before.saturating_sub(notch));
        settle(&mut app, &mut terminal);
        assert_eq!(app.view_scroll, target_before.saturating_sub(notch));

        // Auto-follow snaps back to the tail in a single frame.
        app.handle_key(key(KeyCode::End));
        {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        assert_eq!(app.view_scroll, bottom, "End must land on the tail at once");
        assert!(!app.is_animating());
    }

    /// Paging moves about one screenful, not a fixed three rows.
    #[test]
    fn page_keys_move_about_a_screenful() {
        let mut app = seeded_app();
        app.transcript.clear();
        let many: Vec<String> = (0..80)
            .map(|i| format!("paragraph {i} long enough to wrap over the pane width"))
            .collect();
        app.transcript.push(TranscriptItem::Assistant {
            content: many.join("\n\n"),
            cancelled: false,
            thinking_open: false,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        let settle = |app: &mut App, terminal: &mut Terminal<TestBackend>| loop {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
            if !app.is_animating() {
                return;
            }
        };
        settle(&mut app, &mut terminal);
        let page = app.chat_area.height.saturating_sub(2);
        let bottom = app.max_scroll;
        assert!(bottom > page, "test needs more than one screenful");
        // From the tail, one PageUp lands a screenful above the bottom.
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.scroll, bottom.saturating_sub(page), "PageUp pages");
        assert!(!app.auto_scroll);
        // Home jumps to the very top, End back to the tail.
        app.handle_key(key(KeyCode::Home));
        settle(&mut app, &mut terminal);
        assert_eq!(app.view_scroll, 0);
        app.handle_key(key(KeyCode::End));
        assert_eq!(app.view_scroll, bottom);
    }
}

/// A live terminal resizes without asking: shrinking while scrolled up must
/// leave the offset valid, and every frame must still render.
#[cfg(test)]
mod resize_tests {
    use crate::tui::app::App;
    use crate::tui::app::model::TranscriptItem;
    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// A transcript long enough to scroll, settled at the bottom.
    fn scrollable_app() -> App {
        let mut app = seeded_app();
        app.transcript.clear();
        for i in 0..80 {
            app.transcript.push(TranscriptItem::Assistant {
                content: format!("paragraph {i} long enough to wrap over the pane width"),
                cancelled: false,
                thinking_open: false,
            });
        }
        app
    }

    /// Draw a few frames at `w`x`h`, letting any easing settle.
    fn settle_at(app: &mut App, w: u16, h: u16) {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        for _ in 0..50 {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
            if !app.is_animating() {
                return;
            }
        }
    }

    /// Shrinking the terminal while scrolled up must keep the offset inside the
    /// scrollback, and must not strand the view above content that now fits.
    #[test]
    fn shrinking_while_scrolled_up_keeps_the_offset_valid() {
        let mut app = scrollable_app();
        settle_at(&mut app, 80, 40);
        app.handle_key(key(KeyCode::PageUp));
        settle_at(&mut app, 80, 40);
        assert!(app.max_scroll > 0, "test needs scrollable content");
        let scrolled_up = app.scroll;

        for (w, h) in [(80u16, 20), (80, 12), (60, 10), (40, 8), (20, 5)] {
            settle_at(&mut app, w, h);
            assert!(
                app.scroll <= app.max_scroll,
                "{w}x{h}: scroll {} is past the end ({})",
                app.scroll,
                app.max_scroll
            );
            assert!(
                app.view_scroll <= app.max_scroll,
                "{w}x{h}: view_scroll {} is past the end ({})",
                app.view_scroll,
                app.max_scroll
            );
        }
        assert!(scrolled_up > 0, "the app should have scrolled up first");
    }

    /// Growing back must not leave the view stranded: the offset stays valid
    /// and the session can still be paged to the tail.
    #[test]
    fn growing_back_leaves_the_view_able_to_reach_the_tail() {
        let mut app = scrollable_app();
        settle_at(&mut app, 40, 12);
        app.handle_key(key(KeyCode::PageUp));
        settle_at(&mut app, 40, 12);

        settle_at(&mut app, 160, 50);
        assert!(
            app.scroll <= app.max_scroll,
            "after growing: scroll {} past end {}",
            app.scroll,
            app.max_scroll
        );
        // End must still reach the tail after a resize.
        app.handle_key(key(KeyCode::End));
        settle_at(&mut app, 160, 50);
        assert_eq!(app.view_scroll, app.max_scroll, "End must reach the tail");
        assert!(app.auto_scroll, "reaching the tail re-enables auto-follow");
    }

    /// A resize to a degenerate size must not corrupt the scroll state: every
    /// frame renders, and recovering to a normal size leaves a valid offset.
    #[test]
    fn a_degenerate_resize_does_not_corrupt_the_scroll_state() {
        let mut app = scrollable_app();
        settle_at(&mut app, 80, 24);
        app.handle_key(key(KeyCode::PageUp));
        settle_at(&mut app, 80, 24);

        for (w, h) in [(1u16, 1), (1, 60), (200, 1), (5, 3), (80, 24)] {
            let rows = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
                let mut frame = terminal.get_frame();
                app.render(&mut frame);
            }));
            assert!(rows.is_ok(), "render panicked while resizing to {w}x{h}");
        }
        settle_at(&mut app, 80, 24);
        assert!(
            app.scroll <= app.max_scroll,
            "after recovering: scroll {} past end {}",
            app.scroll,
            app.max_scroll
        );
    }
}

/// The everyday case: the user scrolls up to read something while the model
/// keeps streaming. The view must stay where they put it, and the pill must
/// say new output is waiting.
#[cfg(test)]
mod streaming_while_scrolled_up {
    use crate::tui::app::App;
    use crate::tui::app::model::{TranscriptItem, UiEvent};
    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;

    fn long_transcript_app() -> App {
        let mut app = seeded_app();
        app.transcript.clear();
        for i in 0..60 {
            app.transcript.push(TranscriptItem::Assistant {
                content: format!("paragraph {i} long enough to wrap over the pane width"),
                cancelled: false,
                thinking_open: false,
            });
        }
        app
    }

    /// Streaming output while scrolled up must not yank the view to the tail.
    /// Losing your place mid-read is the single most annoying thing a chat TUI
    /// can do, and the pill is the promise that it will not.
    #[test]
    fn streaming_output_does_not_steal_the_view_from_a_reader() {
        let mut app = long_transcript_app();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        for _ in 0..50 {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
            if !app.is_animating() {
                break;
            }
        }
        app.begin_turn();
        // Scroll up to read something.
        app.handle_key(key(KeyCode::PageUp));
        for _ in 0..50 {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
            if !app.is_animating() {
                break;
            }
        }
        assert!(
            !app.auto_scroll,
            "a manual scroll-up must turn auto-follow off"
        );
        let held = app.view_scroll;

        // Output keeps arriving.
        for i in 0..20 {
            app.apply_event(UiEvent::Delta(format!("streamed chunk {i} ")));
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
        }
        assert_eq!(
            app.view_scroll, held,
            "streaming moved the view out from under the reader"
        );
        assert!(
            app.new_output,
            "the follow pill must announce output arriving above"
        );

        // Scrolling back to the tail re-enables following.
        app.handle_key(key(KeyCode::End));
        for _ in 0..50 {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
            if !app.is_animating() {
                break;
            }
        }
        assert_eq!(app.view_scroll, app.max_scroll, "End must reach the tail");
        assert!(app.auto_scroll, "reaching the tail resumes auto-follow");
        assert!(!app.new_output, "the pill clears once caught up");
    }

    /// Auto-follow while streaming must pin to the tail every frame: a reader
    /// who never scrolled up must never see the view fall behind.
    #[test]
    fn auto_follow_never_falls_behind_the_streaming_tail() {
        let mut app = long_transcript_app();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        for _ in 0..50 {
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
            if !app.is_animating() {
                break;
            }
        }
        app.begin_turn();
        for i in 0..30 {
            app.apply_event(UiEvent::Delta(format!("chunk {i} ")));
            let mut frame = terminal.get_frame();
            app.render(&mut frame);
            assert_eq!(
                app.view_scroll, app.max_scroll,
                "auto-follow fell behind after chunk {i}"
            );
        }
    }
}
