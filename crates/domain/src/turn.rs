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

/// Guard against a model stuck repeating the same tool call pattern.
#[derive(Default)]
pub struct LoopGuard {
    /// Recent (call, result) signatures, newest at the back.
    recent: VecDeque<String>,
}

impl LoopGuard {
    /// Periods the cycle detector inspects, widest last.
    pub const CYCLE_PERIODS: [usize; 3] = [2, 3, 4];
    pub const WARN_RUN: usize = 4;
    pub const STOP_RUN: usize = 8;
    pub const CYCLE_REPEATS: usize = 3;
    /// Entries kept for repetition analysis.
    ///
    /// Derived, not chosen: `cycle_repeats` can only count a repeat once the
    /// window holds `(repeats + 1) * period`, so a 12-entry window capped
    /// period 4 at exactly `CYCLE_REPEATS` — one short of the `CYCLE_REPEATS + 1`
    /// that `Stop` demands. Sizing the window from the widest period it must
    /// serve keeps that invariant true when either number changes.
    pub const WINDOW: usize =
        (Self::CYCLE_REPEATS + 1) * Self::CYCLE_PERIODS[Self::CYCLE_PERIODS.len() - 1];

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
        let sig = format!("{call_signature}\0{result_fingerprint}");
        self.recent.push_back(sig);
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

        if let Some(period) = self.repeating_cycle_period() {
            let repeats = self.cycle_repeats(period);
            if repeats >= Self::CYCLE_REPEATS {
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
        }

        LoopVerdict::Ok
    }

    /// Length of the trailing run of identical signatures.
    fn trailing_run_len(&self) -> usize {
        let Some(last) = self.recent.back() else {
            return 0;
        };
        let mut n = 0usize;
        for sig in self.recent.iter().rev() {
            if sig == last {
                n += 1;
            } else {
                break;
            }
        }
        n
    }

    fn repeating_cycle_period(&self) -> Option<usize> {
        for period in Self::CYCLE_PERIODS {
            let needed = period * Self::CYCLE_REPEATS;
            if self.recent.len() < needed {
                continue;
            }
            let tail: Vec<&String> = self.recent.iter().rev().take(needed).collect();
            let mut ok = true;
            for i in 0..(needed - period) {
                if tail[i] != tail[i + period] {
                    ok = false;
                    break;
                }
            }
            if !ok {
                continue;
            }
            // A constant run is handled by trailing_run_len; require actual
            // alternation here so the two detectors don't overlap.
            if tail.iter().take(period).all(|s| *s == tail[0]) {
                continue;
            }
            return Some(period);
        }
        None
    }

    fn cycle_repeats(&self, period: usize) -> usize {
        if self.recent.len() < period {
            return 0;
        }
        let tail: Vec<&String> = self.recent.iter().rev().collect();
        let mut repeats = 1usize;
        while tail.len() >= (repeats + 1) * period {
            let mut same = true;
            for i in 0..period {
                if tail[repeats * period + i] != tail[i] {
                    same = false;
                    break;
                }
            }
            if same {
                repeats += 1;
            } else {
                break;
            }
        }
        repeats
    }

    fn cycle_label(&self, period: usize) -> String {
        let mut labels: Vec<String> = Vec::new();
        let start = self.recent.len().saturating_sub(period);
        for sig in self.recent.iter().skip(start) {
            labels.push(sig.split('\0').next().unwrap_or("?").to_string());
        }
        labels.join(" -> ")
    }
}

/// Heuristic: model produced a visible reply after tool work, but it reads like
/// a progress update / promise to continue rather than a completed answer.
/// Conservative by design: only used after at least one tool round and capped.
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
    let continue_markers = [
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
        "then i ",
        "after that",
        "first, ",
        "second, ",
        "third, ",
    ];
    let has_continue = continue_markers.iter().any(|m| lower.contains(m));
    let ends_colon = t.ends_with(':');
    let ends_ellipsis = t.ends_with("...") || t.ends_with('…');
    let short_progress = t.chars().count() < 280
        && (lower.starts_with("ok")
            || lower.starts_with("okay")
            || lower.starts_with("sure")
            || lower.starts_with("alright")
            || lower.starts_with("got it")
            || lower.starts_with("i see")
            || lower.starts_with("now")
            || lower.starts_with("next"));

    (has_continue && (ends_colon || ends_ellipsis || short_progress || t.chars().count() < 500))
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
