//! Worker events folded into transcript state.

use crate::llm::text_without_tool_call;
use crate::tui::chrome::glyphs;
use std::time::Instant;

use super::model::{AgentState, StreamingBuf, ToolCard, ToolStatus, TranscriptItem, UiEvent};
use super::App;
impl App {
    /// Apply one event from the agent worker.
    pub fn apply_event(&mut self, event: UiEvent) {
        let appends_output = matches!(
            &event,
            UiEvent::Delta(_)
                | UiEvent::Message { .. }
                | UiEvent::ToolOutput { .. }
                | UiEvent::Compacted { .. }
        );
        match event {
            UiEvent::Delta(delta) => {
                if !self.cancel_pending {
                    self.state = AgentState::Thinking;
                }
                let est = delta.chars().count() / 4;
                // Per-turn output estimate for the spinner only. The context
                // meter is driven by ContextUsage, not by this accumulator —
                // adding deltas here left the meter blind to every tool
                // result, system prompt and tool schema.
                self.tokens += est;
                self.streaming
                    .get_or_insert_with(|| StreamingBuf {
                        text: String::new(),
                        started: Instant::now(),
                    })
                    .text
                    .push_str(&delta);
            }
            UiEvent::ToolStart { id, tool, summary } => {
                // Drop raw streamed tool markup; keep only visible preamble text.
                if let Some(buf) = self.streaming.take() {
                    let visible = crate::llm::visible_reply(&buf.text);
                    if !visible.trim().is_empty() {
                        self.transcript.push(TranscriptItem::Assistant {
                            content: visible,
                            cancelled: false,
                        });
                    }
                }
                self.transcript.push(TranscriptItem::Tool(ToolCard {
                    id,
                    tool,
                    summary,
                    status: ToolStatus::Queued,
                    output: String::new(),
                    diff: None,
                    image: None,
                    expanded: false,
                    started: Instant::now(),
                    finished: None,
                }));
                if !self.cancel_pending {
                    self.state = AgentState::Running;
                }
            }
            UiEvent::ToolRunning { id } => {
                if let Some(card) = self.tool_card_mut(id) {
                    card.status = ToolStatus::Running;
                }
            }
            UiEvent::ToolOutput {
                id,
                output,
                ok,
                diff,
                image,
            } => {
                if let Some(card) = self.tool_card_mut(id) {
                    card.output = output;
                    card.diff = diff;
                    card.image = image.map(Box::new);
                    card.status = if ok { ToolStatus::Ok } else { ToolStatus::Err };
                    card.finished = Some(Instant::now());
                }
                // A tool that was still running when the user pressed Esc
                // reports in anyway. Recording its output is right; reviving the
                // turn is not — `stop_now` deliberately cleared the spinner and
                // put the session in `Cancelled`, and flipping back to `Thinking`
                // would light the spinner on a session Mike just stopped.
                if !self.cancel_pending {
                    self.state = AgentState::Thinking;
                }
            }
            UiEvent::Message { content } => {
                // The worker streamed this same text as deltas; drop the
                // live tail instead of flushing it, otherwise the message
                // would enter the transcript a second time.
                self.streaming = None;
                if !content.trim().is_empty() {
                    self.transcript.push(TranscriptItem::Assistant {
                        content,
                        cancelled: false,
                    });
                }
            }
            UiEvent::ContextUsage { tokens } => {
                self.session_tokens = tokens;
            }
            UiEvent::TurnDone => {
                self.flush_streaming(false);
                // A turn that ends always ends its compaction too, even when
                // the worker never reported an outcome (panic, cancel mid-pass).
                self.compacting = false;
                self.compaction_started = None;
                self.state = AgentState::Idle;
            }
            UiEvent::Cancelled => {
                self.compacting = false;
                self.compaction_started = None;
                self.flush_streaming(true);
                // Esc already put the red "session stopped" line on the chat;
                // this event only confirms it, so never print a second notice.
                if !self.cancel_pending {
                    self.transcript.push(TranscriptItem::Note(format!(
                        "{} turn cancelled — partial output kept",
                        glyphs::cancelled()
                    )));
                }
                self.state = AgentState::Cancelled;
                self.hold_queue_after_cancel();
            }
            UiEvent::CompactionStarted => {
                self.compacting = true;
                self.compaction_started = Some(Instant::now());
            }
            UiEvent::Compacted { tokens_freed, note } => {
                self.compacting = false;
                self.compaction_started = None;
                self.flush_streaming(false);
                self.transcript.push(TranscriptItem::Note(format!(
                    "{} context compacted — freed ~{tokens_freed} tokens · {note}",
                    glyphs::gear()
                )));
            }
            UiEvent::CompactionFailed(reason) => {
                self.compacting = false;
                self.compaction_started = None;
                self.transcript.push(TranscriptItem::Note(format!(
                    "{} compaction skipped — {reason}",
                    glyphs::gear()
                )));
            }
            UiEvent::ModelChanged(cfg, supports_images, context_window) => {
                self.model = cfg.model.clone();
                self.base_url = Some(cfg.base_url.clone());
                self.thinking = Some(cfg.thinking.label().to_string());
                self.vision = cfg.vision;
                self.model_supports_images = supports_images;
                // A different model can report a different context window.
                // Keep the meter's denominator in step with the worker's new
                // compaction policy instead of showing last model's budget.
                self.context_window = context_window.max(1);
            }
            UiEvent::Note(text) => {
                self.transcript.push(TranscriptItem::Note(text));
            }
            UiEvent::Error(message) => {
                // Includes the worker-died note: a worker that dies inside a
                // compaction pass must not leave the bar pinned on "compacting".
                self.compacting = false;
                self.compaction_started = None;
                self.flush_streaming(false);
                self.transcript.push(TranscriptItem::Error(message));
                self.state = AgentState::Errored;
            }
        }
        if appends_output && !self.auto_scroll {
            self.new_output = true;
        }
    }

    /// Turn the streaming buffer into a final transcript entry.
    pub(super) fn flush_streaming(&mut self, cancelled: bool) {
        let Some(streaming) = self.streaming.take() else {
            return;
        };
        let visible = text_without_tool_call(&streaming.text);
        if !visible.trim().is_empty() {
            self.transcript.push(TranscriptItem::Assistant {
                content: visible,
                cancelled,
            });
        }
    }

    fn tool_card_mut(&mut self, id: u64) -> Option<&mut ToolCard> {
        self.transcript
            .iter_mut()
            .rev()
            .find_map(|item| match item {
                TranscriptItem::Tool(card) if card.id == id => Some(card),
                _ => None,
            })
    }

    /// Toggle expansion of the most recent tool card (Ctrl+T key).
    pub(super) fn toggle_last_card(&mut self) {
        let last = self.transcript.iter().rev().find_map(|item| match item {
            TranscriptItem::Tool(card) => Some(card.id),
            _ => None,
        });
        if let Some(id) = last {
            self.toggle_card(id);
        }
    }

    /// Toggle expansion of the card with this id.
    pub(super) fn toggle_card(&mut self, id: u64) {
        if let Some(card) = self.tool_card_mut(id) {
            card.expanded = !card.expanded;
        }
    }
}

#[cfg(test)]
mod tests {

    use crate::models::ModelConfig;
    use crate::tui::app::testkit::*;
    use crate::tui::app::App;
    use std::path::PathBuf;

    use crate::models::ThinkingMode;

    use crate::tui::app::model::{ToolCard, ToolStatus, TranscriptItem, UiEvent};
    use crossterm::event::KeyCode;
    use std::time::Instant;
    #[test]
    fn streamed_message_lands_once_in_transcript() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.pixy"),
            None,
        );
        app.apply_event(UiEvent::Delta("hey there".to_string()));
        app.apply_event(UiEvent::Delta(", what's up?".to_string()));
        app.apply_event(UiEvent::Message {
            content: "hey there, what's up?".to_string(),
        });
        app.apply_event(UiEvent::TurnDone);

        let assistants = app
            .transcript
            .iter()
            .filter(|item| matches!(item, TranscriptItem::Assistant { .. }))
            .count();
        assert_eq!(
            assistants, 1,
            "assistant message landed in the transcript twice"
        );
    }

    /// The status bar must announce a running compaction instead of showing a
    /// frozen "thinking" with no tokens arriving, and clear it when the pass
    /// ends or fails.
    #[test]
    fn compaction_indicator_tracks_the_summarizer_pass() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.pixy"),
            None,
        );
        app.begin_turn();
        let status_before = app.status_activity_text();
        assert!(
            status_before.contains("thinking"),
            "a fresh turn reads as thinking: {status_before}"
        );

        app.apply_event(UiEvent::CompactionStarted);
        let status_during = app.status_activity_text();
        assert!(
            status_during.contains("compacting"),
            "the running summarizer must be visible: {status_during}"
        );
        assert!(
            !status_during.contains("thinking"),
            "compaction outranks the thinking label: {status_during}"
        );

        app.apply_event(UiEvent::Compacted {
            tokens_freed: 4096,
            note: "llm summary".to_string(),
        });
        assert!(
            !app.status_activity_text().contains("compacting"),
            "the indicator clears once the pass is done"
        );
        assert!(
            app.transcript
                .iter()
                .any(|item| matches!(item, TranscriptItem::Note(note) if note.contains("4096"))),
            "the outcome still lands in the transcript"
        );

        // A failed pass clears the indicator too, and says why.
        app.apply_event(UiEvent::CompactionStarted);
        app.apply_event(UiEvent::CompactionFailed("server unreachable".to_string()));
        assert!(!app.status_activity_text().contains("compacting"));
        assert!(
                app.transcript
                    .iter()
                    .any(|item| matches!(item, TranscriptItem::Note(note) if note.contains("server unreachable"))),
                "a failed summarizer must not be invisible"
            );
    }

    /// Every terminal outcome clears the indicator. A worker that dies inside
    /// a compaction pass sends no `Compacted`, so the error and cancel paths
    /// have to release the flag or the bar stays pinned on "compacting" forever.
    #[test]
    fn terminal_events_clear_a_stuck_compaction_indicator() {
        for terminal_event in [
            UiEvent::TurnDone,
            UiEvent::Cancelled,
            UiEvent::Error("boom".to_string()),
        ] {
            let mut app = App::new(
                "test-model".to_string(),
                "http://127.0.0.1:8080/v1".to_string(),
                crate::models::ThinkingMode::Off,
                PathBuf::from("/tmp"),
                PathBuf::from("/tmp/.pixy"),
                None,
            );
            app.begin_turn();
            app.apply_event(UiEvent::CompactionStarted);
            app.apply_event(terminal_event);
            assert!(
                !app.status_activity_text().contains("compacting"),
                "a terminal event must release the indicator"
            );
        }
    }

    #[test]
    fn model_change_refreshes_the_context_window_denominator() {
        let mut app = seeded_app();
        app.apply_event(UiEvent::ModelChanged(
            ModelConfig::new("http://127.0.0.1:8080/v1", "small-model", ThinkingMode::Off),
            false,
            65_536,
        ));
        assert_eq!(app.context_window, 65_536);

        app.apply_event(UiEvent::ContextUsage { tokens: 32_768 });
        assert_eq!(app.context_percent(), 50, "percent uses the new window");
    }

    /// The context meter must track the worker's measurement, not the stream.
    ///
    /// Regression guard for the overflow reported in the field: tool results, the system
    /// prompt and the tool schemas never arrive as deltas, so accumulating
    /// streamed text left the meter reading a small fraction of the real
    /// prompt. The header said ~14k while the server saw 142k.
    #[test]
    fn context_meter_follows_worker_usage_not_streamed_deltas() {
        let mut app = seeded_app();
        app.session_tokens = 0;
        app.tokens = 0;

        // A long streamed reply is per-turn output, not prompt growth.
        app.apply_event(UiEvent::Delta("x".repeat(4_000)));
        assert_eq!(app.tokens, 1_000, "spinner estimate still advances");
        assert_eq!(app.session_tokens, 0, "deltas must not drive the meter");

        // The authoritative measurement does.
        app.apply_event(UiEvent::ContextUsage { tokens: 16_384 });
        assert_eq!(app.session_tokens, 16_384);
        assert_eq!(app.context_percent(), 50);

        // Later rounds overwrite rather than accumulate, so a compaction that
        // shrinks the context is reflected instead of being masked.
        app.apply_event(UiEvent::ContextUsage { tokens: 4_096 });
        assert_eq!(app.context_percent(), 12);
    }

    /// After Esc the turn is over. A tool that was still running when the user
    /// cancelled finishes anyway, and its result must not put the session back
    /// into a live state — that would light the spinner on a stopped turn.
    #[test]
    fn a_late_tool_result_does_not_revive_a_cancelled_turn() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::Tool(ToolCard {
            id: 7,
            tool: "bash".to_string(),
            summary: "sleep 10".to_string(),
            status: ToolStatus::Running,
            output: String::new(),
            diff: None,
            image: None,
            expanded: false,
            started: Instant::now(),
            finished: None,
        }));
        app.begin_turn();
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.is_busy(), "Esc must stop the turn");

        // The dying tool reports in.
        app.apply_event(UiEvent::ToolOutput {
            id: 7,
            output: "killed".to_string(),
            ok: false,
            diff: None,
            image: None,
        });
        assert!(
            !app.is_busy(),
            "a late tool result must not make a cancelled turn busy again"
        );
    }

    /// A late delta after Esc must not stream text into the transcript or flip
    /// the state back to thinking.
    #[test]
    fn late_deltas_after_cancel_do_not_stream_or_revive() {
        let mut app = seeded_app();
        app.begin_turn();
        app.handle_key(key(KeyCode::Esc));
        app.apply_event(UiEvent::Delta("text that arrives too late".to_string()));
        assert!(
            !app.is_busy(),
            "a late delta must not revive a cancelled turn"
        );
        assert!(
            !app.transcript.iter().any(|item| matches!(
                item,
                TranscriptItem::Assistant { content, .. } if content.contains("too late")
            )),
            "late streamed text must not enter the transcript"
        );
    }
}

/// The fix must reach the screen, not just the state: after a cancel, a late
/// tool result must leave the status bar saying "cancelled", not spinning.
#[cfg(test)]
mod late_tool_screen {
    use crate::tui::app::model::{ToolCard, ToolStatus, TranscriptItem, UiEvent};
    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn status_bar_stays_cancelled_after_a_late_tool_result() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.transcript.push(TranscriptItem::Tool(ToolCard {
            id: 7,
            tool: "bash".to_string(),
            summary: "sleep 10".to_string(),
            status: ToolStatus::Running,
            output: String::new(),
            diff: None,
            image: None,
            expanded: false,
            started: std::time::Instant::now(),
            finished: None,
        }));
        app.begin_turn();
        app.handle_key(key(KeyCode::Esc));
        app.apply_event(UiEvent::ToolOutput {
            id: 7,
            output: "killed".to_string(),
            ok: false,
            diff: None,
            image: None,
        });

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        terminal.draw(|f| app.render(f)).expect("draw");
        let buf = terminal.backend().buffer().clone();
        let painted: String = buf
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<Vec<_>>()
            .join("");
        assert!(
            painted.contains("session stopped"),
            "the stop notice must survive a late tool result"
        );
        assert!(
            !painted.contains("thinking"),
            "the status bar must not claim a stopped session is thinking"
        );
    }
}
