//! Pure turn state and repetition-detection rules.
//!
//! The loop guard is *loop protection*, not a round cap: it detects no-progress
//! repetition (identical calls returning identical results, or short cycles of
//! them) and tells the model to change approach. A legitimate workflow that
//! polls a job or makes many different calls is unaffected. Adapters reduce
//! their tool-call and result representations to a canonical signature and a
//! short label; this module owns the state machine and the escalation policy.

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Verdict on one completed tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopVerdict {
    /// No repetition detected.
    Ok,
    /// Repetition detected; warn the model and let it try a different call.
    Warn(String),
    /// Repetition persisted; stop the turn.
    Stop(String),
}

/// The loop-guard view of one tool call.
///
/// Adapters own the JSON/tool semantics (normalizing volatile args, choosing a
/// label, deciding exemption); the domain owns the state machine. Carrying the
/// observation as one value keeps those concerns separated and prevents the two
/// call sites from drifting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopObservation {
    /// Normalized identity of the call; volatile paging args are removed by the
    /// adapter so a widened re-issue compares equal to the original.
    pub signature: String,
    /// Short human-readable name of the call, used in diagnostics.
    pub label: String,
    /// True when repeating this call with an unchanged result is expected
    /// behavior (e.g. job polling), so the guard ignores it.
    pub exempt: bool,
}

/// One recorded tool call.
///
/// Both the normalized signature and the result are stored as 64-bit FNV-1a
/// fingerprints, so the bounded history holds integers instead of unbounded
/// tool JSON. The label travels with the entry so cycle diagnostics name the
/// calls without parsing a fingerprint back into JSON (which is what made the
/// old api fork label every cycle `"?"`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Recorded {
    call: u64,
    result: u64,
    label: String,
}

/// Guard against a model stuck repeating the same tool call pattern.
#[derive(Default)]
pub struct LoopGuard {
    /// Recent calls, newest at the back.
    recent: VecDeque<Recorded>,
}

impl LoopGuard {
    /// Periods the cycle detector inspects, widest last.
    pub const CYCLE_PERIODS: [usize; 3] = [2, 3, 4];
    pub const WARN_RUN: usize = 4;
    pub const STOP_RUN: usize = 8;
    pub const CYCLE_REPEATS: usize = 3;
    /// Entries kept for repetition analysis.
    ///
    /// Derived, not chosen: `stop` on a cycle of `period` calls needs
    /// `(CYCLE_REPEATS + 1) * period` observations to *see* that fourth repeat,
    /// so the window must hold that many for the widest period. That invariant
    /// is what lets a persisting 4-call cycle escalate to `Stop` instead of
    /// warning forever.
    pub const WINDOW: usize =
        (Self::CYCLE_REPEATS + 1) * Self::CYCLE_PERIODS[Self::CYCLE_PERIODS.len() - 1];

    /// Record one completed tool call and return a verdict.
    pub fn observe(
        &mut self,
        observation: &LoopObservation,
        result_fingerprint: u64,
    ) -> LoopVerdict {
        self.check(
            &observation.signature,
            result_fingerprint,
            &observation.label,
            observation.exempt,
        )
    }

    /// Record one completed tool call and return a verdict.
    ///
    /// `call_signature` uniquely identifies the call, `result_fingerprint`
    /// fingerprints its result (so a large image payload is never copied into
    /// history), `label` names the call in diagnostics, and `exempt` marks
    /// calls where repetition is the intended behavior (polling, canvas view).
    pub fn check(
        &mut self,
        call_signature: &str,
        result_fingerprint: u64,
        label: &str,
        exempt: bool,
    ) -> LoopVerdict {
        if exempt {
            return LoopVerdict::Ok;
        }
        self.recent.push_back(Recorded {
            call: fingerprint(call_signature.as_bytes()),
            result: result_fingerprint,
            label: label.to_string(),
        });
        while self.recent.len() > Self::WINDOW {
            self.recent.pop_front();
        }

        let run = self.trailing_run_len();
        if run >= Self::STOP_RUN {
            return LoopVerdict::Stop(format!(
                "model loop protection: the same tool call returned the same result {run} times in a row \
                 ({label}). Stopping to avoid an infinite loop. Try a different approach or report \
                 what is blocking progress."
            ));
        }
        if run == Self::WARN_RUN {
            return LoopVerdict::Warn(format!(
                "SYSTEM_NOTE: Model loop protection: you have called {label} {run} times in a row and received \
                 the same result each time. Do not repeat it again. Change your arguments or approach, \
                 use a different tool, or answer the user with what you found and what is blocking you."
            ));
        }

        if let Some((period, repeats)) = self.repeating_cycle() {
            let names = self.cycle_label(period);
            if repeats > Self::CYCLE_REPEATS {
                return LoopVerdict::Stop(format!(
                    "model loop protection: detected a repeating {period}-call cycle ({names}) \
                     with unchanged results, repeated {repeats} times. Stopping to avoid an infinite \
                     loop. Try a different approach or report what is blocking progress."
                ));
            }
            return LoopVerdict::Warn(format!(
                "SYSTEM_NOTE: Model loop protection: detected a repeating {period}-call cycle ({names}) \
                 with unchanged results, repeated {repeats} times. Do not keep repeating this pattern. \
                 Change your approach, or answer the user with what is blocking you."
            ));
        }

        LoopVerdict::Ok
    }

    /// Entry `offset` positions back from the newest observation.
    fn entry_from_back(&self, offset: usize) -> &Recorded {
        &self.recent[self.recent.len() - 1 - offset]
    }

    /// Length of the trailing run of identical observations.
    fn trailing_run_len(&self) -> usize {
        let Some(last) = self.recent.back() else {
            return 0;
        };
        self.recent
            .iter()
            .rev()
            .take_while(|entry| same_observation(entry, last))
            .count()
    }

    /// The shortest alternating cycle repeating at least [`Self::CYCLE_REPEATS`]
    /// times at the tail, as `(period, repeats)`.
    fn repeating_cycle(&self) -> Option<(usize, usize)> {
        for period in Self::CYCLE_PERIODS {
            let repeats = self.repeats_of_period(period);
            if repeats >= Self::CYCLE_REPEATS && !self.constant_period(period) {
                return Some((period, repeats));
            }
        }
        None
    }

    /// Number of consecutive repeats of a `period`-long block at the tail.
    fn repeats_of_period(&self, period: usize) -> usize {
        if self.recent.len() < period {
            return 0;
        }
        let mut repeats = 1usize;
        while self.recent.len() >= (repeats + 1) * period {
            let matches = (0..period).all(|i| {
                same_observation(
                    self.entry_from_back(repeats * period + i),
                    self.entry_from_back(i),
                )
            });
            if !matches {
                break;
            }
            repeats += 1;
        }
        repeats
    }

    /// True when the newest `period` observations are all identical, in which
    /// case the run detector owns the shape and the cycle detector stays quiet.
    fn constant_period(&self, period: usize) -> bool {
        (1..period).all(|i| same_observation(self.entry_from_back(0), self.entry_from_back(i)))
    }

    /// The labels of the last `period` entries, joined in order.
    fn cycle_label(&self, period: usize) -> String {
        (0..period)
            .rev()
            .map(|offset| self.entry_from_back(offset).label.as_str())
            .collect::<Vec<_>>()
            .join(" -> ")
    }
}

/// Two entries are the same observation when the call and its result match.
fn same_observation(a: &Recorded, b: &Recorded) -> bool {
    a.call == b.call && a.result == b.result
}

/// Heuristic: model produced a visible reply after tool work, but it reads like
/// a progress update / promise to continue rather than a completed answer.
/// Conservative by design: only used after at least one tool round and capped
/// by [`MAX_MID_TASK_NUDGES`].
///
/// # English only, and it fails open
///
/// Every marker below is an English substring matched after
/// [`str::to_ascii_lowercase`], so a reply in German, Chinese or any other
/// language matches nothing and this returns `false`. That is the *safe*
/// direction — a missed nudge ends the turn early and the user types
/// "continue" — but it means the guard is silently absent outside English, with
/// no error and no log. The one language-independent trigger is a trailing
/// `...` / `…`, which is punctuation rather than vocabulary.
///
/// Do not widen this by adding markers for more languages. The honest fix is a
/// structural signal from the caller — no tool call and no file mutation this
/// round — which needs the call history this function does not have.
pub fn looks_incomplete_reply(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    let done_markers = [
        "all done",
        "done.",
        "done!",
        "completed.",
        "completed!",
        "finished.",
        "finished!",
        "that's it",
        "that is it",
        "summary:",
        "in summary",
        "here's what i did",
        "here is what i did",
        "what i did:",
        "changes made:",
        "result:",
        "results:",
    ];
    if done_markers.iter().any(|m| lower.contains(m)) {
        return false;
    }
    // Handing the turn back to the user is a *closing* move, not a promise of
    // more work. "Let me know if you want the same treatment for the renderer"
    // is a finished answer that happens to contain the continuation marker
    // `"let me "`, so it has to be vetoed before the markers are consulted.
    let closing_markers = [
        "let me know",
        "feel free to",
        "feel free ",
        "happy to ",
        "just ask",
        "don't hesitate",
        "do not hesitate",
        "let me know if",
    ];
    if closing_markers.iter().any(|m| lower.contains(m)) {
        return false;
    }
    // First-person forward intent: the model announcing work it is about to do.
    let promise_markers = [
        "let me ",
        "i'll ",
        "i will ",
        "now i ",
        "next i ",
        "next, i ",
        "next step",
        "continuing",
        "continue with",
        "i'm going to",
        "i am going to",
        "going to ",
        "working on",
        "now let's",
        "now let us",
        "let's ",
        "let us ",
        "i need to ",
        "we need to ",
        "after that",
    ];
    // Sequencing words only. These appear in a mid-task plan *and* in a
    // completed recap — "First, I read the file. Then I ran the tests.
    // Everything passed." contains the same markers as a plan that stopped
    // halfway — so they never count on their own, only next to a truncation
    // signal that shows the sentence was cut off.
    let sequence_markers = ["first, ", "second, ", "third, ", "then i "];

    let has_promise = promise_markers.iter().any(|m| lower.contains(m));
    let has_sequence = sequence_markers.iter().any(|m| lower.contains(m));
    let ends_colon = t.ends_with(':');
    let ends_ellipsis = t.ends_with("...") || t.ends_with('…');
    let truncated = ends_colon || ends_ellipsis;
    let short_progress = t.chars().count() < 280
        && (lower.starts_with("ok")
            || lower.starts_with("okay")
            || lower.starts_with("sure")
            || lower.starts_with("alright")
            || lower.starts_with("got it")
            || lower.starts_with("i see")
            || lower.starts_with("now")
            || lower.starts_with("next"));

    (has_promise && (truncated || short_progress || t.chars().count() < 500))
        || (has_sequence && truncated)
        || (ends_colon && short_progress)
        || ends_ellipsis
}

/// Mid-task continuation nudges allowed per turn. Deliberately *not* reset by a
/// tool call: a counter that resets on every tool round lets the model emit a
/// progress update, run one tool, emit another progress update, and be nudged
/// forever with the turn never ending.
pub const MAX_MID_TASK_NUDGES: usize = 3;
/// Retries allowed for a tool block that will not parse, per turn.
///
/// This is the *retry* budget: past it the note escalates from "resend it"
/// to "do not resend the same block", because asking again is no longer a
/// correction.
pub const MAX_UNPARSABLE_TOOL_CALLS: usize = 2;
/// Retries allowed for a reply carrying neither a tool call nor any visible
/// text.
///
/// Ending the turn on silence would report `Done` for an answer nobody got,
/// so the model is asked once more before the turn is declared stopped.
pub const MAX_EMPTY_VISIBLE_REPLIES: usize = 2;
/// Hard ceiling on unparsable tool blocks per turn — the only thing that ends
/// a turn for this failure, since no tool call runs and `LoopGuard` is blind.
pub const MAX_UNPARSABLE_TOOL_BLOCKS: usize = 8;

/// Hard ceiling on tool rounds per turn — the backstop `LoopGuard` cannot be.
///
/// `LoopGuard` fires on an *identical* call returning an *identical* result. A
/// turn that keeps making slightly different versions of the same useless work
/// — four `seek` queries with four different match sets — satisfies neither
/// trigger and runs until the user types "stop looping". Counting rounds
/// instead of comparing them is the only detector that sees that shape.
///
/// This is a ceiling, not a budget to spend: 60 rounds of real work is a large
/// refactor, and the wrap-up below is what turns a compliant model's stop into
/// an answer rather than a silence.
pub const MAX_TOOL_ROUNDS: usize = 60;
/// Rounds before [`MAX_TOOL_ROUNDS`] at which the model is told to wrap up.
///
/// Ending at the ceiling with no final answer is worse than the loop it
/// prevents — the user gets a stopped turn and nothing to show for it. One
/// warning lets a model that can comply finish and report; the ceiling is only
/// for the one that will not.
pub const WRAP_UP_ROUNDS: usize = 10;

/// Stable 64-bit fingerprint of a tool result string, for loop detection.
///
/// FNV-1a is deterministic across processes (unlike `DefaultHasher`, whose seed
/// may vary), so two identical tool results always compare equal in the guard.
pub fn fingerprint(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// State of one agent turn, as observed by the application layer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TurnState {
    #[default]
    Idle,
    Thinking,
    ToolCall,
    Running,
    Done,
    Error,
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_reply_detects_mid_task_pause() {
        assert!(looks_incomplete_reply("Let me check the tests next."));
        assert!(looks_incomplete_reply("Now I'll fix the remaining issue:"));
        assert!(looks_incomplete_reply(
            "Next, I need to update the parser..."
        ));
        assert!(!looks_incomplete_reply(
            "Done. I fixed the parser and the tests pass."
        ));
        assert!(!looks_incomplete_reply(
            "All done! Here's what I changed:\n- fixed parser"
        ));
    }

    /// Two false positives the marker list used to produce, both of which made
    /// the guard nudge a *finished* answer and burn a turn on work already done.
    #[test]
    fn finished_answers_are_not_nudged() {
        // A closing offer contains the continuation marker "let me ", but it
        // hands the turn back to the user rather than promising more work.
        assert!(
            !looks_incomplete_reply(
                "The parser bug was an off-by-one in the clip; it is fixed and the tests pass. \
                 Let me know if you want the same treatment for the renderer."
            ),
            "a closing offer is not a promise to continue"
        );
        // Sequencing words appear in a completed recap too, so they cannot count
        // on their own without a truncation signal.
        assert!(
            !looks_incomplete_reply(
                "First, I read the file. Then I ran the tests. Everything passed."
            ),
            "a recap of finished work is not a stalled plan"
        );
        assert!(
            !looks_incomplete_reply("Feel free to ask about the diff before merging."),
            "an invitation is not a promise to continue"
        );
    }

    /// A truncated plan still nudges: the sequence markers only lost their
    /// standalone power, not their meaning next to a cut-off sentence.
    #[test]
    fn truncated_sequence_still_nudges() {
        assert!(looks_incomplete_reply(
            "First, I need to update the parser:"
        ));
        assert!(looks_incomplete_reply("Then I will run the full suite..."));
    }

    #[test]
    fn loop_guard_warns_then_stops_on_unchanged_repeats() {
        let mut guard = LoopGuard::default();
        for _ in 0..3 {
            assert_eq!(
                guard.check("{\"tool\":\"read\"}", 42, "read src/main.rs", false),
                LoopVerdict::Ok
            );
        }
        match guard.check("{\"tool\":\"read\"}", 42, "read src/main.rs", false) {
            LoopVerdict::Warn(msg) => {
                assert!(msg.contains("4 times in a row"));
                assert!(msg.contains("read src/main.rs"));
            }
            other => panic!("expected Warn, got {other:?}"),
        }
        for _ in 0..3 {
            assert_eq!(
                guard.check("{\"tool\":\"read\"}", 42, "read src/main.rs", false),
                LoopVerdict::Ok
            );
        }
        assert!(matches!(
            guard.check("{\"tool\":\"read\"}", 42, "read src/main.rs", false),
            LoopVerdict::Stop(msg) if msg.contains("8 times in a row")
        ));
    }

    #[test]
    fn changing_results_are_progress_and_exempt_calls_never_trip() {
        let mut guard = LoopGuard::default();
        for i in 0..20u64 {
            assert_eq!(
                guard.check("{\"tool\":\"bash\"}", i, "bash cargo test", false),
                LoopVerdict::Ok
            );
            assert_eq!(
                guard.check("{\"tool\":\"jobs\"}", 42, "jobs poll", true),
                LoopVerdict::Ok
            );
        }
    }

    #[test]
    fn window_covers_every_period_it_detects() {
        for period in LoopGuard::CYCLE_PERIODS {
            assert!(LoopGuard::WINDOW >= (LoopGuard::CYCLE_REPEATS + 1) * period);
        }
    }

    /// The cycle warning must name the calls the way the caller labelled them,
    /// not echo raw signatures. The api fork re-derived labels by parsing stored
    /// signatures and produced `"?"` for every cycle; storing the label beside
    /// the entry removes the parse entirely.
    #[test]
    fn cycle_warning_names_the_calls_it_was_given() {
        let mut guard = LoopGuard::default();
        let mut warned = None;
        // Interleave a and b so the trailing-run detector cannot fire; only the
        // cycle detector can name two alternating calls.
        'rounds: for _ in 0..8 {
            for (call, label) in [("a", "read a.rs"), ("b", "read b.rs")] {
                match guard.check(call, 7, label, false) {
                    LoopVerdict::Warn(msg) | LoopVerdict::Stop(msg) => {
                        warned = Some(msg);
                        break 'rounds;
                    }
                    LoopVerdict::Ok => {}
                }
            }
        }
        let msg = warned.expect("an alternating cycle should warn");
        assert!(
            msg.contains("read a.rs -> read b.rs") || msg.contains("read b.rs -> read a.rs"),
            "cycle warning should name the stored labels, got: {msg}"
        );
        assert!(!msg.contains('"'), "labels must not be raw JSON: {msg}");
    }

    #[test]
    fn observation_carries_signature_label_and_exemption() {
        let mut guard = LoopGuard::default();
        let call = LoopObservation {
            signature: "{\"tool\":\"read\",\"file_path\":\"a.rs\"}".into(),
            label: "read a.rs".into(),
            exempt: false,
        };
        let poll = LoopObservation {
            signature: call.signature.clone(),
            label: "jobs poll".into(),
            exempt: true,
        };
        // Exempt calls leave no trace, even with an identical signature.
        for _ in 0..8 {
            assert_eq!(guard.observe(&poll, 42), LoopVerdict::Ok);
        }
        for _ in 0..3 {
            assert_eq!(guard.observe(&call, 42), LoopVerdict::Ok);
        }
        match guard.observe(&call, 42) {
            LoopVerdict::Warn(msg) => {
                assert!(msg.contains("read a.rs"));
                assert!(
                    !msg.contains('{'),
                    "diagnostics must use the label, not JSON: {msg}"
                );
            }
            other => panic!("expected Warn, got {other:?}"),
        }
    }

    #[test]
    fn four_call_cycle_escalates_to_stop() {
        let mut guard = LoopGuard::default();
        let calls = ["a", "b", "c", "d"];
        let mut saw_warn = false;
        let mut saw_stop = false;
        'rounds: for _ in 0..10 {
            for (i, call) in calls.iter().enumerate() {
                match guard.check(call, i as u64, call, false) {
                    LoopVerdict::Warn(_) => saw_warn = true,
                    LoopVerdict::Stop(_) => {
                        saw_stop = true;
                        break 'rounds;
                    }
                    LoopVerdict::Ok => {}
                }
            }
        }
        assert!(saw_warn && saw_stop);
    }
}
