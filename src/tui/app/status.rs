//! Status bar: activity, spinner, context meter.

use crate::tui::chrome::glyphs;
use crate::tui::chrome::theme;
use ratatui::text::Line;
use ratatui::text::Span;

use super::model::AgentState;
use super::App;
impl App {
    /// Bottom status bar (§8): model, state, git branch —
    /// left activity, right chrome, padded to fit.
    ///
    /// When space is tight the right-side chrome drops — the left activity is
    /// never truncated.
    pub(super) fn status_line(&self, width: u16) -> Line<'static> {
        let mut spans = self.status_activity();
        let left_len: usize = spans.iter().map(Span::width).sum();
        let budget = (width as usize).saturating_sub(left_len);
        let right = self.status_chrome_fitting(budget);
        let right_len: usize = right.iter().map(Span::width).sum();
        let pad = budget.saturating_sub(right_len);
        spans.push(Span::styled(" ".repeat(pad), theme::status_bar()));
        spans.extend(right);
        Line::from(spans)
    }

    /// The status bar's left side as plain text. Rendering path builds spans;
    /// this flattens them for assertions about what the bar actually says.
    #[cfg(test)]
    pub(super) fn status_activity_text(&self) -> String {
        self.status_activity()
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    /// Left side of the status bar: identity, current activity, queue.
    fn status_activity(&self) -> Vec<Span<'static>> {
        let spin = glyphs::spinner(self.born.elapsed().as_millis());
        // Identity only — the model name lives in the header, not here twice.
        // The theme symbol carries the accent; everything else stays quiet.
        let mut spans = vec![
            Span::styled(" ravyra ", theme::status_bar()),
            Span::styled(format!(" {} ", glyphs::mark()), theme::status_accent()),
        ];
        if self.compacting {
            // Compaction outranks the state label: while the summarizer runs
            // no tokens stream, so "thinking… 0s" would be a lie the user
            // reads as a hang.
            let elapsed = self
                .compaction_started
                .map_or(0.0, |started| started.elapsed().as_secs_f32());
            spans.push(Span::styled(
                format!(" {spin} compacting context… {elapsed:.0}s "),
                theme::status_bar(),
            ));
            // No early return: the queued-message counter still applies.
        } else {
            match self.state {
                AgentState::Idle => spans.push(Span::styled(" ready ", theme::status_bar())),
                AgentState::Thinking => {
                    let elapsed = self
                        .streaming
                        .as_ref()
                        .map_or(0.0, |s| s.started.elapsed().as_secs_f32());
                    spans.push(Span::styled(
                        format!(" {spin} thinking… {elapsed:.0}s "),
                        theme::status_bar(),
                    ));
                }
                AgentState::Running => {
                    let tool = self.running_tool().unwrap_or("tool");
                    spans.push(Span::styled(
                        format!(" {spin} running: {tool} "),
                        theme::status_bar(),
                    ));
                }
                AgentState::Cancelled => spans.push(Span::styled(
                    format!(" {} cancelled ", glyphs::cancelled()),
                    theme::status_bar(),
                )),
                AgentState::Errored => spans.push(Span::styled(
                    format!(" {} error ", glyphs::err()),
                    theme::status_bar(),
                )),
            }
        }
        if !self.queue.is_empty() {
            // A held queue says so: after an Esc the session waits for a new
            // message, so the counter must not read as "about to run".
            let state = if self.queue_on_hold {
                "paused"
            } else {
                "queued"
            };
            spans.push(Span::styled(
                format!(" {}{} {state} ", glyphs::queued_msg(), self.queue.len()),
                theme::status_bar(),
            ));
        }
        spans
    }

    /// Tokens the context meter shows right now: the worker's authoritative
    /// count plus whatever the reply in flight has cost so far.
    ///
    /// One accessor because the header percent and the side panel must never
    /// disagree — they are the same quantity read in two places.
    pub(super) fn context_tokens(&self) -> usize {
        self.session_tokens + (self.stream_weighted / 1_000) as usize
    }

    /// Context usage percent (0-100), shown in the header bar.
    pub(super) fn context_percent(&self) -> u8 {
        (self
            .context_tokens()
            .saturating_mul(100)
            .div_euclid(self.context_window.max(1)))
        .min(100) as u8
    }

    /// Right-side chrome, dropping lowest-priority fields until it fits.
    fn status_chrome_fitting(&self, budget: usize) -> Vec<Span<'static>> {
        // The folder already sits in the header, so down here only the branch
        // earns its space — and it is spelled out, not just a glyph, so the bar
        // reads without the icon.
        let branch = self
            .git_branch
            .as_ref()
            .map(|branch| Span::styled(format!(" Branch: {branch} "), theme::status_bar()));

        let spans: Vec<Span<'static>> = std::iter::once(branch).flatten().collect();
        let width: usize = spans.iter().map(Span::width).sum();
        if width <= budget {
            return spans;
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::AgentState;
    use super::super::testkit::seeded_app;
    use super::App;

    /// Flatten every span of the bar, so assertions read what a user actually sees.
    fn status_text(app: &App, width: u16) -> String {
        app.status_line(width)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn branch_is_labelled_in_words() {
        let mut app = seeded_app();
        app.git_branch = Some("main".to_string());
        assert!(status_text(&app, 120).contains("Branch: main"));
    }

    /// The thinking line is an activity line, not a meter: token counts live
    /// only in the side panel and the status ctx. If a token count ever creeps
    /// back into the activity span, this goes red.
    #[test]
    fn the_thinking_line_carries_no_token_count() {
        let mut app = seeded_app();
        app.state = AgentState::Thinking;
        app.session_tokens = 12_345;
        let text = app.status_activity_text();
        assert!(text.contains("thinking…"), "activity missing: {text}");
        assert!(
            !text.contains("tok") && !text.contains("12345"),
            "token count leaked into the activity line: {text}"
        );
    }

    #[test]
    fn workdir_stays_out_of_the_status_bar() {
        // The header owns the folder name; repeating it down here is noise.
        let mut app = seeded_app();
        app.git_branch = Some("main".to_string());
        let text = status_text(&app, 120);
        assert!(text.contains("Branch: main"));
        assert!(!text.contains("tmp"));
    }
}
