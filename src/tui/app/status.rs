//! Status bar: activity, spinner, context meter.

use crate::tui::chrome::glyphs;
use crate::tui::chrome::theme;
use ratatui::text::Line;
use ratatui::text::Span;

use super::model::AgentState;
use super::text::cwd_label;
use super::App;
impl App {
    /// Bottom status bar (§8): model, state, cost, git branch and cwd —
    /// left activity, right chrome, padded to fit.
    ///
    /// When space is tight, drop right-side chrome by priority (M3): cwd goes
    /// first, then branch, then cost — the left activity is never truncated.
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
        // The heart carries the rose accent; everything else stays quiet.
        let mut spans = vec![
            Span::styled(" pixy ", theme::status_bar()),
            Span::styled(format!(" {} ", glyphs::heart()), theme::status_accent()),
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
                        format!(" {spin} thinking… {elapsed:.0}s · ~{} tok ", self.tokens),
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

    /// Context usage percent (0-100), shown in the header bar.
    pub(super) fn context_percent(&self) -> u8 {
        (self
            .session_tokens
            .saturating_mul(100)
            .div_euclid(self.context_window.max(1)))
        .min(100) as u8
    }

    /// Right-side chrome, dropping lowest-priority fields until it fits.
    /// Priority (kept longest first): cost, branch, cwd.
    fn status_chrome_fitting(&self, budget: usize) -> Vec<Span<'static>> {
        let cost = self.price_per_m.map(|price| {
            let cost = self.session_tokens as f64 / 1_000_000.0 * price;
            Span::styled(format!(" ${cost:.3} "), theme::status_bar())
        });
        let branch = self.git_branch.as_ref().map(|branch| {
            Span::styled(
                format!(" {}{branch} ", glyphs::branch()),
                theme::status_bar(),
            )
        });
        let cwd = Span::styled(
            format!(" {} ", cwd_label(&self.workdir)),
            theme::status_bar(),
        );

        // Try richest to poorest: all, drop cwd, drop cwd+branch, drop all.
        let candidates: [Vec<Option<Span<'static>>>; 4] = [
            vec![cost.clone(), branch.clone(), Some(cwd.clone())],
            vec![cost.clone(), branch.clone(), None],
            vec![cost.clone(), None, None],
            vec![None, None, None],
        ];
        for cand in candidates {
            let spans: Vec<Span<'static>> = cand.into_iter().flatten().collect();
            let width: usize = spans.iter().map(Span::width).sum();
            if width <= budget {
                return spans;
            }
        }
        Vec::new()
    }
}
