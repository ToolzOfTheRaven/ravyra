//! Worker events folded into transcript state.

use crate::tui::chrome::glyphs;
use crate::tui::dialogs::settings;
use ravyra_infrastructure::llm::text_without_tool_call;
use std::time::Instant;

use super::App;
use super::model::{AgentState, StreamingBuf, ToolCard, ToolStatus, TranscriptItem, UiEvent};
use super::recall;
use super::text::split_thinking;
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
                // After Esc the turn is over. A dying worker still flushes the
                // tail of its stream, and buffering that text would let it
                // re-enter the transcript as a fresh reply the moment the turn
                // ends — the model appearing to answer a question you just
                // stopped. Drop late deltas instead of banking them.
                if self.cancel_pending {
                    return;
                }
                self.state = AgentState::Thinking;
                // Feed the side panel's tok/s readout. The timestamp is taken
                // here rather than in the worker so the measurement is of the
                // rate the *user* sees, including whatever the event channel
                // added on the way — and so no new plumbing is needed.
                self.throughput.observe(&delta, Instant::now());
                // Move the context meter while the reply is still arriving. The
                // worker measures the context *before* it asks, and Strata
                // reports `usage` only in the final chunk, so without this the
                // number sits frozen at the pre-request count for the whole
                // generation while the real window climbs underneath it.
                //
                // GENERIC weights rather than the session's calibrated profile:
                // this is a live overlay between two authoritative measurements,
                // and the worker's calibrated count replaces it moments later.
                self.stream_weighted +=
                    ravyra_domain::tokens::weight_sum(ravyra_domain::tokens::GENERIC, &delta);
                self.streaming
                    .get_or_insert_with(|| StreamingBuf {
                        text: String::new(),
                        started: Instant::now(),
                    })
                    .text
                    .push_str(&delta);
            }
            UiEvent::ToolStart { id, tool, summary } => {
                // Drop raw streamed tool markup only. Thinking stays: it belongs
                // to this turn and the transcript boxes it, so stripping it here
                // would silently delete the reasoning the model just streamed.
                if let Some(buf) = self.streaming.take() {
                    let visible = ravyra_infrastructure::llm::text_without_tool_call(&buf.text);
                    if !visible.trim().is_empty() {
                        self.transcript.push(TranscriptItem::Assistant {
                            content: visible,
                            cancelled: false,
                            thinking_open: false,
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
                // would light the spinner on a session the user just stopped.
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
                        thinking_open: false,
                    });
                }
            }
            UiEvent::RecallChanged => {
                // The worker just wrote to `memory.jsonl` or `journal.md`. Refresh
                // the panel now instead of at the next turn boundary, so a fact
                // stored mid-turn is visible while the turn is still running.
                self.recall = recall::read(&self.home);
            }
            UiEvent::ContextUsage { tokens } => {
                self.session_tokens = tokens;
                // The worker's count now includes everything this reply cost, so
                // the overlay is spent. Clearing it here is what keeps the two
                // from compounding into a double count.
                self.stream_weighted = 0;
            }
            UiEvent::TurnDone => {
                // A cancelled turn reports in twice: `run_turn` sends
                // `Cancelled` and returns Ok, so this always follows it. The
                // Cancelled event owns that outcome — flushing here would mark
                // the kept partial output as a clean reply and flip the session
                // back to Idle, undoing the stop.
                if self.cancel_pending {
                    self.compacting = false;
                    self.compaction_started = None;
                    return;
                }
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
            UiEvent::Interjection { content, woven } => {
                // The worker has taken what the user typed mid-turn. When it
                // wove the message into the running conversation, its staged copy
                // must leave the queue: the user can see the words land in the
                // chat *now*, instead of waiting out the turn and then watching
                // them arrive a second time as a fresh message.
                //
                // Not woven (the turn ended before a boundary): the copy stays
                // queued and the normal idle flush delivers it, so nothing typed
                // is ever lost — it is just late, which is the old behaviour.
                if woven {
                    self.drop_queued(&content);
                    self.transcript.push(super::turn::user_item(&content));
                    self.auto_scroll = true;
                }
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
                // The whole config, not just the display fields: this is the
                // worker's confirmation, and it carries the API key and the
                // thinking/vision settings a model switch must not lose.
                self.set_model_config(cfg.clone());
                self.vision = cfg.vision;
                self.model_supports_images = supports_images;
                // A different model can report a different context window.
                // Keep the meter's denominator in step with the worker's new
                // compaction policy instead of showing last model's budget.
                self.context_window = context_window.max(1);
            }
            UiEvent::ModelList(models) => {
                // An empty catalog is a fact worth stating, not a dialog with
                // nothing to choose in it: the endpoint answered and it has no
                // models. Opening a picker nobody can act on reads as a hang.
                if models.is_empty() {
                    self.transcript.push(TranscriptItem::Note(
                        "no models reported by server".to_string(),
                    ));
                    return;
                }
                // Open on the model in use, so the list shows what a change
                // would change instead of starting at row 0.
                self.dialog = Some(settings::SettingsDialog::Models(
                    settings::ModelPicker::new(models, self.model.clone()),
                ));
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
                thinking_open: false,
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

    /// Toggle the nearest expandable block, scanning the transcript from the
    /// bottom (Ctrl+O): the last Skill card toggles its expansion, otherwise
    /// the newest turn carrying a thinking box toggles that. Whichever comes
    /// last wins, so one key serves both without a mode.
    pub(super) fn toggle_nearest_expandable(&mut self) {
        for item in self.transcript.iter_mut().rev() {
            match item {
                TranscriptItem::Skill { expanded, .. } => {
                    *expanded = !*expanded;
                    return;
                }
                TranscriptItem::Assistant {
                    content,
                    thinking_open,
                    ..
                } if split_thinking(content).1.is_some() => {
                    *thinking_open = !*thinking_open;
                    return;
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::App;
    use crate::tui::app::testkit::*;
    use ravyra_infrastructure::models::ModelConfig;
    use std::path::PathBuf;

    use ravyra_infrastructure::models::ThinkingMode;

    use crate::tui::app::model::{ToolCard, ToolStatus, TranscriptItem, UiEvent};
    use crossterm::event::KeyCode;
    use std::time::Instant;
    #[test]
    fn streamed_message_lands_once_in_transcript() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ravyra_infrastructure::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.ravyra"),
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

    /// A durable write moves the panel while the turn is still running — the
    /// whole point of `RecallChanged`.
    #[test]
    fn a_durable_write_moves_the_panel_mid_turn() {
        let dir = temp_home("recall-live");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            dir.clone(),
            None,
        );
        assert_eq!(app.recall.journal, 0, "the store starts empty");
        ravyra_infrastructure::journal::append(&dir, "## Today\nA thought.").unwrap();
        std::fs::write(dir.join("memory.jsonl"), "{\"fact\":\"a\"}\n").unwrap();

        app.apply_event(UiEvent::RecallChanged);

        assert_eq!(app.recall.journal, 1, "the journal entry is counted");
        assert_eq!(app.recall.memory.facts, 1, "the fact is counted");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Reasoning must reach the transcript: everything streamed except tool
    /// markup is the turn's content, and the transcript boxes it. Stripping
    /// thinking on the way in would leave the box empty for every turn.
    #[test]
    fn reasoning_survives_the_way_into_the_transcript() {
        let mut app = seeded_app();
        app.transcript.clear();
        let think = "weigh the two options";
        app.apply_event(UiEvent::Delta(format!(
            "<thinking>{think}</thinking>the answer"
        )));
        // A tool call interrupts the stream: the preamble becomes its own turn.
        app.apply_event(UiEvent::ToolStart {
            id: 41,
            tool: "bash".to_string(),
            summary: "ls".to_string(),
        });
        let boxed = app
            .transcript
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::Assistant { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            boxed.contains(think),
            "a tool call threw away the reasoning streamed before it: {boxed}"
        );
        assert!(
            !boxed.contains("```tool"),
            "raw tool markup leaked into the transcript"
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
            ravyra_infrastructure::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/.ravyra"),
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
                ravyra_infrastructure::models::ThinkingMode::Off,
                PathBuf::from("/tmp"),
                PathBuf::from("/tmp/.ravyra"),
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

        // A long streamed reply is per-turn output, not prompt growth.
        app.apply_event(UiEvent::Delta("x".repeat(4_000)));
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

    /// The meter must move *during* a reply, not only at loop boundaries.
    ///
    /// Friend's report: the displayed usage trails the real one he sees in Strata.
    /// Cause: the worker measures before it asks and Strata reports `usage` in
    /// the final chunk, so a long generation left the header frozen at the
    /// pre-request count. The overlay closes that gap.
    #[test]
    fn the_meter_moves_while_a_reply_is_streaming() {
        let mut app = seeded_app();
        app.session_tokens = 10_000;
        app.stream_weighted = 0;
        let before = app.context_tokens();

        // 1000 letters at 215 thousandths each = 215 tokens of reply.
        app.apply_event(UiEvent::Delta("x".repeat(1_000)));
        assert_eq!(
            app.context_tokens(),
            before + 215,
            "a streaming reply must raise the meter"
        );
        // And the authoritative count is untouched by it — the guard above.
        assert_eq!(app.session_tokens, 10_000);
    }

    /// The overlay must be spent when the worker reports, or the reply would be
    /// counted twice: once in the stream weight, once in the worker's number.
    #[test]
    fn an_authoritative_report_replaces_the_overlay_instead_of_adding_to_it() {
        let mut app = seeded_app();
        app.session_tokens = 10_000;
        app.apply_event(UiEvent::Delta("x".repeat(1_000)));
        assert_eq!(app.context_tokens(), 10_215);

        // The worker's count already includes that reply.
        app.apply_event(UiEvent::ContextUsage { tokens: 10_215 });
        assert_eq!(
            app.context_tokens(),
            10_215,
            "the overlay must not stack on the authoritative count"
        );
        assert_eq!(app.stream_weighted, 0);
    }

    /// Costing a stream one delta at a time must not inflate it. Rounding each
    /// chunk up would report hundreds of phantom tokens for a fragmented reply.
    #[test]
    fn a_fragmented_stream_costs_the_same_as_the_whole_reply() {
        let text = "the quick brown fox jumps over the lazy dog".repeat(10);

        let mut whole = seeded_app();
        whole.apply_event(UiEvent::Delta(text.clone()));

        let mut fragmented = seeded_app();
        let mut piece = [0u8; 4];
        for character in text.chars() {
            fragmented.apply_event(UiEvent::Delta(
                character.encode_utf8(&mut piece).to_string(),
            ));
        }

        assert_eq!(
            fragmented.context_tokens(),
            whole.context_tokens(),
            "fragmenting the stream changed the meter"
        );
    }

    /// A cancelled or finished reply must not leave its weight behind for the
    /// next turn to stack on.
    #[test]
    fn starting_a_turn_clears_the_previous_reply_s_overlay() {
        let mut app = seeded_app();
        app.session_tokens = 10_000;
        app.apply_event(UiEvent::Delta("x".repeat(1_000)));
        assert_eq!(app.context_tokens(), 10_215);

        app.begin_turn();
        assert_eq!(
            app.context_tokens(),
            10_000,
            "last turn's stream must not be charged to this one"
        );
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
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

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

/// The worker reports a cancelled turn twice: `run_turn` sends `Cancelled` and
/// returns Ok, so `TurnDone` always follows it. Together they must not undo the
/// stop — no fresh reply from stopped text, no flip back to a live state.
#[cfg(test)]
mod cancel_then_done {
    use crate::tui::app::model::UiEvent;
    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;

    /// The exact event pair a dying worker sends after an Esc.
    #[test]
    fn the_workers_cancel_done_pair_does_not_undo_the_stop() {
        let mut app = seeded_app();
        app.begin_turn();
        // Text streamed before the cancel, then the user stops.
        app.apply_event(UiEvent::Delta("I was explaining ".to_string()));
        app.handle_key(key(KeyCode::Esc));
        app.apply_event(UiEvent::Delta("the tail that arrives too late".to_string()));
        app.apply_event(UiEvent::Cancelled);
        app.apply_event(UiEvent::TurnDone);

        assert!(
            !app.is_busy(),
            "the session must not be busy after a cancelled turn"
        );
        let rows = render_rows_at(&mut app, 80, 24).join("\n");
        assert!(
            rows.contains("session stopped"),
            "the stop notice must survive the worker's event pair"
        );
        assert!(
            !rows.contains("too late"),
            "late stream text must not enter the transcript as a fresh reply"
        );
        assert!(
            !app.status_activity_text().contains("thinking"),
            "the status bar must not claim the stopped session is thinking"
        );
    }

    /// The kept partial output stays marked as cancelled, not as a clean
    /// reply: `Cancelled` flushes it as cancelled and `TurnDone` must not
    /// re-add it.
    #[test]
    fn the_partial_output_is_kept_once_and_marked_cancelled() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.begin_turn();
        app.apply_event(UiEvent::Delta("partial answer ".to_string()));
        app.handle_key(key(KeyCode::Esc));
        app.apply_event(UiEvent::Cancelled);
        app.apply_event(UiEvent::TurnDone);

        let kept: Vec<_> = app
            .transcript
            .iter()
            .filter_map(|item| match item {
                crate::tui::app::model::TranscriptItem::Assistant {
                    content, cancelled, ..
                } => Some((content.clone(), *cancelled)),
                _ => None,
            })
            .collect();
        assert_eq!(
            kept.len(),
            1,
            "the partial output must land exactly once, got {kept:?}"
        );
        assert!(
            kept[0].1,
            "the kept partial output must be marked cancelled, got {:?}",
            kept[0]
        );
    }

    /// A normal turn must be unaffected: `TurnDone` still flushes and idles.
    #[test]
    fn a_normal_turn_still_flushes_and_idles() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.begin_turn();
        app.apply_event(UiEvent::Delta("a complete answer".to_string()));
        app.apply_event(UiEvent::TurnDone);
        assert!(!app.is_busy(), "a finished turn is not busy");
        let rows = render_rows_at(&mut app, 80, 24).join("\n");
        assert!(
            rows.contains("a complete answer"),
            "a normal turn's output must still land"
        );
        assert!(
            !rows.contains("session stopped"),
            "a normal turn must not show the stop notice"
        );
    }
}

/// The other half of the late-event fix: dropping late deltas must not break
/// the *next* turn. After an Esc, sending a new message lifts the stop and the
/// session streams normally again.
#[cfg(test)]
mod resume_after_cancel {
    use crate::tui::app::model::{InputAction, UiEvent};
    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;

    /// Esc, then a new message: the new turn must stream and land, not be
    /// silently swallowed by the late-event guard.
    #[test]
    fn a_new_turn_streams_normally_after_an_esc() {
        let mut app = seeded_app();
        app.transcript.clear();
        app.begin_turn();
        app.apply_event(UiEvent::Delta("first answer ".to_string()));
        app.handle_key(key(KeyCode::Esc));
        assert!(
            !app.is_busy(),
            "Esc must stop the turn before the next one starts"
        );

        // The user types a new message; this lifts the stop.
        for ch in "second question".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(action, InputAction::Send(_)),
            "a new message must start a turn after an Esc"
        );

        // The new turn streams.
        app.begin_turn();
        app.apply_event(UiEvent::Delta("a fresh answer ".to_string()));
        app.apply_event(UiEvent::TurnDone);

        let rows = render_rows_at(&mut app, 80, 24).join("\n");
        assert!(
            rows.contains("a fresh answer"),
            "the turn after an Esc must stream normally"
        );
        // The stopped turn's partial output is kept, marked cancelled — that is
        // the design. What must NOT appear is text that arrived after the stop.
        assert!(
            !rows.contains("too late"),
            "text arriving after the stop must never enter the transcript"
        );
        let kept: Vec<bool> = app
            .transcript
            .iter()
            .filter_map(|item| match item {
                crate::tui::app::model::TranscriptItem::Assistant {
                    content, cancelled, ..
                } => Some((*cancelled, content.clone())),
                _ => None,
            })
            .filter(|(_, content)| content.contains("first answer"))
            .map(|(cancelled, _)| cancelled)
            .collect();
        assert_eq!(
            kept,
            vec![true],
            "the kept partial output must be marked cancelled, not a clean reply"
        );
        assert!(!app.is_busy(), "a finished turn is not busy");
    }

    /// Queuing a message while busy must not be affected by the guard either:
    /// the queued text goes out on the next flush.
    #[test]
    fn a_queued_message_still_reaches_the_worker_after_an_esc() {
        let mut app = seeded_app();
        app.begin_turn();
        app.apply_event(UiEvent::Delta("working ".to_string()));
        app.handle_key(key(KeyCode::Esc));
        // A message typed while stopped resumes the session.
        for ch in "keep going".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        let action = app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(action, InputAction::Send(ref text) if text == "keep going"),
            "the resumed message must reach the worker"
        );
    }
}
