//! Scroll easing, paging and auto-follow.

use ratatui::layout::Rect;
use ratatui::text::Line;

use super::selection::visual_line_count;
use super::App;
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
        let inner_width = area.width.saturating_sub(2);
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

    use crate::tui::app::testkit::*;
    use crate::tui::app::App;
    use crossterm::event::KeyCode;

    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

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
