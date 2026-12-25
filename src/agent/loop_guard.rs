//! No-progress repetition detection: the loop guard.

use serde_json::Value;

/// Guard against a model stuck repeating the same tool call pattern.
///
/// This is loop *protection*, not a round cap: it detects no-progress
/// repetition (identical calls returning identical results, or short cycles
/// of them) and tells the model to change approach. A legitimate workflow
/// that polls a job or makes many different calls is unaffected.
#[derive(Default)]
pub(crate) struct LoopGuard {
    /// Recent (call, result) signatures, newest at the back.
    recent: std::collections::VecDeque<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoopVerdict {
    /// No repetition detected.
    Ok,
    /// Repetition detected; warn the model and let it try a different call.
    Warn(String),
    /// Repetition persisted; stop the turn.
    Stop(String),
}

impl LoopGuard {
    /// Periods the cycle detector inspects, widest last.
    const CYCLE_PERIODS: [usize; 3] = [2, 3, 4];
    const WARN_RUN: usize = 4;
    const STOP_RUN: usize = 8;
    const CYCLE_REPEATS: usize = 3;
    /// Entries kept for repetition analysis.
    ///
    /// Derived, not chosen: `cycle_repeats` can only count a repeat once the
    /// window holds `(repeats + 1) * period` entries, so a window of 12 capped
    /// period 4 at exactly `CYCLE_REPEATS` — one short of the `CYCLE_REPEATS + 1`
    /// that `Stop` demands. The widest period therefore warned forever and never
    /// stopped, which is the endless loop this module exists to prevent. Sizing
    /// the window from the widest period it must serve keeps that invariant true
    /// when either number changes; `window_covers_every_period_it_detects` pins it.
    const WINDOW: usize =
        (Self::CYCLE_REPEATS + 1) * Self::CYCLE_PERIODS[Self::CYCLE_PERIODS.len() - 1];

    /// Record one completed tool call and return a verdict about whether the
    /// model is looping. Calls whose results change are progress, not a loop.
    pub(crate) fn check(&mut self, call: &Value, result: &Value) -> LoopVerdict {
        if loop_guard_exempt(call) {
            return LoopVerdict::Ok;
        }
        let sig = format!(
            "{}{}{}",
            tool_call_signature(call),
            SIG_SEP,
            tool_result_signature(result)
        );
        self.recent.push_back(sig);
        while self.recent.len() > Self::WINDOW {
            self.recent.pop_front();
        }

        let run = self.trailing_run_len();
        if run >= Self::STOP_RUN {
            return LoopVerdict::Stop(format!(
                "model loop protection: the same tool call returned the same result {run} times in a row \
                 ({}). Stopping to avoid an infinite loop. Try a different approach or report \
                 what is blocking progress.",
                short_call_label(call)
            ));
        }
        if run == Self::WARN_RUN {
            return LoopVerdict::Warn(format!(
                "SYSTEM_NOTE: Model loop protection: you have called {} {run} times in a row and received \
                 the same result each time. Do not repeat it again. Change your arguments or approach, \
                 use a different tool, or answer the user with what you found and what is blocking you.",
                short_call_label(call)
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
                     Change your approach, or answer the user with what you found and what is blocking you."
                ));
            }
        }

        LoopVerdict::Ok
    }

    /// Length of the trailing run of identical (call, result) signatures.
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
            labels.push(short_sig_label(sig));
        }
        labels.join(" -> ")
    }
}

/// Calls where repetition is the intended behavior, not a loop: polling a
/// background job or re-viewing a canvas after an edit can legitimately
/// return the same result several times while the world outside the tool
/// changes.
fn loop_guard_exempt(call: &Value) -> bool {
    match call["tool"].as_str() {
        Some("jobs") => true,
        Some("draw_picture") => call["action"].as_str() == Some("view"),
        _ => false,
    }
}

/// Stable signature for a tool call, used by loop detection.
pub(crate) fn tool_call_signature(call: &Value) -> String {
    serde_json::to_string(call).unwrap_or_else(|_| format!("{call:?}"))
}

/// Stable fingerprint of a tool result. Hashed so a large image payload
/// never gets copied into the guard's history.
fn tool_result_signature(result: &Value) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(result)
        .unwrap_or_else(|_| format!("{result:?}"))
        .hash(&mut hasher);
    hasher.finish()
}

/// Short human label for a tool call (tool name + key arg) for diagnostics.
fn short_call_label(call: &Value) -> String {
    let tool = call["tool"].as_str().unwrap_or("?");
    let arg = [
        "file_path",
        "path",
        "command",
        "query",
        "url",
        "action",
        "name",
    ]
    .iter()
    .find_map(|k| call.get(*k).and_then(Value::as_str))
    .unwrap_or("");
    if arg.is_empty() {
        tool.to_string()
    } else {
        let arg = if arg.chars().count() > 80 {
            let mut s: String = arg.chars().take(80).collect();
            s.push('…');
            s
        } else {
            arg.to_string()
        };
        format!("{tool} {arg}")
    }
}

/// Separator between the call JSON and the result fingerprint inside a stored
/// loop-guard signature. NUL cannot occur in JSON text — it is escaped as
/// `\u0000` — so an argument can never be mistaken for the boundary.
const SIG_SEP: char = '\u{0}';

/// Label for a stored loop-guard signature (best-effort).
///
/// A stored signature is `"{call_json}{SIG_SEP}{result_hash}"`. Parsing the
/// whole string as JSON never succeeds — the trailing hash is not JSON — so
/// every cycle label used to come out as `"?"`. Split on the separator and
/// label only the call half.
fn short_sig_label(sig: &str) -> String {
    let call_part = sig.split(SIG_SEP).next().unwrap_or(sig);
    serde_json::from_str::<Value>(call_part)
        .ok()
        .map(|v| short_call_label(&v))
        .unwrap_or_else(|| "?".to_string())
}

/// Heuristic: model produced a visible reply after tool work, but it reads like
/// a progress update / promise to continue rather than a completed answer.
/// Conservative by design: only used after at least one tool round and capped.
pub(crate) fn looks_incomplete_reply(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    // Strong completion signals: don't nudge.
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

    // Explicit continuation/progress cues.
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

    // Common "stopped mid task" pattern: short status + promise/next action.
    (has_continue && (ends_colon || ends_ellipsis || short_progress || t.chars().count() < 500))
        || (ends_colon && short_progress)
        || ends_ellipsis
}

/// Mid-task continuation nudges allowed per turn.
///
/// The budget for [`looks_incomplete_reply`], and deliberately *not* reset by a
/// tool call. A counter that resets on every tool round lets the model emit a
/// progress update, run one tool, emit another progress update, and be nudged
/// forever with the turn never ending — an endless loop in the one place
/// [`LoopGuard`] cannot see, because this path involves no tool call at all.
///
/// Small on purpose: the nudge exists so the user never has to type "continue",
/// not so a model that keeps announcing progress can hold the turn open.
pub(crate) const MAX_MID_TASK_NUDGES: usize = 3;

/// Retries allowed for a tool block that will not parse, per turn.
///
/// Kept separate from [`MAX_MID_TASK_NUDGES`] and from the empty-answer budget
/// on purpose: these are three unrelated failures, and a single shared counter
/// let one fumble spend another's allowance. The count is unchanged from the
/// `> 2` it replaces — the fix is that each retry now says *why* the block was
/// rejected, so the model can correct instead of resending the same bytes.
///
/// Each retry pushes the rejected block into the session, so this budget is
/// also the bound on how much malformed markup the model can see itself
/// imitate. Raising it buys nothing if the note stays vague.
///
/// Past this point the turn does **not** end — see [`MAX_UNPARSABLE_TOOL_BLOCKS`].
pub(crate) const MAX_UNPARSABLE_TOOL_CALLS: usize = 2;

/// Hard ceiling on unparsable tool blocks per turn, and the only thing that
/// ends a turn for this failure.
///
/// [`MAX_UNPARSABLE_TOOL_CALLS`] is the *retry* budget: past it the worker
/// stops asking for a resend and starts telling the model what went wrong and
/// how many times. This is the ceiling on that conversation, reached only when
/// the model keeps emitting broken markup after being told exactly why.
///
/// A ceiling exists at all because this path runs no tool call, so
/// [`LoopGuard`] never sees it — the one detector that could have stopped a
/// hopeless round is blind here. Without this number a model stuck on a
/// malformed block would spend tokens forever. It is set far above the old
/// limit of 2, which killed the turn on the third fumble and discarded every
/// tool result the model had already earned.
pub(crate) const MAX_UNPARSABLE_TOOL_BLOCKS: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testutil::{fixed_result, tool_call};
    use serde_json::json;

    #[test]
    fn incomplete_reply_detects_mid_task_pause() {
        assert!(looks_incomplete_reply("Let me check the tests next."));
        assert!(looks_incomplete_reply("Now I'll fix the remaining issue:"));
        assert!(looks_incomplete_reply(
            "Next, I need to update the parser..."
        ));
        assert!(looks_incomplete_reply(
            "Okay, I see the problem. Let us patch it."
        ));
        assert!(!looks_incomplete_reply(
            "Done. I fixed the parser and the tests pass."
        ));
        assert!(!looks_incomplete_reply(
            "All done! Here's what I changed:\n- fixed parser"
        ));
        assert!(!looks_incomplete_reply(
            "The bug was in anchor_for_block; it now clips bottom overflow."
        ));
    }

    #[test]
    fn loop_guard_warns_then_stops_on_unchanged_repeats() {
        let mut guard = LoopGuard::default();
        let call = tool_call("read", "src/main.rs");
        let result = fixed_result();
        for _ in 0..3 {
            assert_eq!(guard.check(&call, &result), LoopVerdict::Ok);
        }
        match guard.check(&call, &result) {
            LoopVerdict::Warn(msg) => {
                assert!(msg.contains("4 times in a row"), "actual: {msg}");
                assert!(msg.contains("read src/main.rs"), "actual: {msg}");
            }
            other => panic!("expected Warn, got {other:?}"),
        }
        for _ in 0..3 {
            assert_eq!(guard.check(&call, &result), LoopVerdict::Ok);
        }
        match guard.check(&call, &result) {
            LoopVerdict::Stop(msg) => {
                assert!(msg.contains("8 times in a row"), "actual: {msg}");
                assert!(msg.contains("infinite loop"), "actual: {msg}");
            }
            other => panic!("expected Stop, got {other:?}"),
        }
    }

    #[test]
    fn loop_guard_treats_changing_results_as_progress() {
        let mut guard = LoopGuard::default();
        let call = tool_call("bash", "cargo test");
        for i in 0..20 {
            let result = json!({"ok": true, "output": format!("test {i}")});
            assert_eq!(
                guard.check(&call, &result),
                LoopVerdict::Ok,
                "a changed result is progress even with the same call"
            );
        }
    }

    #[test]
    fn loop_guard_allows_varied_calls() {
        let mut guard = LoopGuard::default();
        for i in 0..20 {
            let call = tool_call("read", &format!("src/file{i}.rs"));
            assert_eq!(
                guard.check(&call, &fixed_result()),
                LoopVerdict::Ok,
                "varied calls must not trip guard"
            );
        }
    }

    #[test]
    fn loop_guard_exempts_polling_and_canvas_view() {
        let mut guard = LoopGuard::default();
        let jobs = json!({"tool": "jobs", "action": "poll", "id": "job-1"});
        let view = json!({"tool": "draw_picture", "action": "view"});
        for _ in 0..20 {
            assert_eq!(guard.check(&jobs, &fixed_result()), LoopVerdict::Ok);
            assert_eq!(guard.check(&view, &fixed_result()), LoopVerdict::Ok);
        }
    }

    #[test]
    fn loop_guard_detects_alternating_cycle() {
        let mut guard = LoopGuard::default();
        let a = tool_call("read", "a.rs");
        let b = tool_call("read", "b.rs");
        let result_a = json!({"ok": true, "output": "a"});
        let result_b = json!({"ok": true, "output": "b"});
        let mut saw_warn = false;
        let mut saw_stop = false;
        for _ in 0..8 {
            match guard.check(&a, &result_a) {
                LoopVerdict::Warn(_) => saw_warn = true,
                LoopVerdict::Stop(_) => {
                    saw_stop = true;
                    break;
                }
                LoopVerdict::Ok => {}
            }
            match guard.check(&b, &result_b) {
                LoopVerdict::Warn(_) => saw_warn = true,
                LoopVerdict::Stop(_) => {
                    saw_stop = true;
                    break;
                }
                LoopVerdict::Ok => {}
            }
        }
        assert!(saw_warn, "alternating cycle should warn");
        assert!(saw_stop, "persisting alternating cycle should stop");
    }

    /// m4: a stored signature is `call\0result_hash`, so the cycle label has to
    /// split it before parsing. Parsing the whole string always failed and every
    /// cycle warning read `"?"`.
    #[test]
    fn stored_signature_labels_as_its_call_not_a_question_mark() {
        let call = json!({"tool":"bash","command":"cargo test"});
        let result = json!({"ok":true,"output":"done"});
        let sig = format!(
            "{}{}{}",
            tool_call_signature(&call),
            SIG_SEP,
            tool_result_signature(&result)
        );
        assert_eq!(short_sig_label(&sig), "bash cargo test");

        // The label matches what the live call produces, so a cycle warning and
        // a run-length warning name the same thing.
        assert_eq!(short_sig_label(&sig), short_call_label(&call));

        // An argument containing the separator character still splits correctly,
        // because JSON escapes it rather than emitting a raw NUL.
        let tricky = json!({"tool":"bash","command":"echo a\u{0}b"});
        let tricky_sig = format!(
            "{}{}{}",
            tool_call_signature(&tricky),
            SIG_SEP,
            tool_result_signature(&result)
        );
        assert_eq!(short_sig_label(&tricky_sig), short_call_label(&tricky));

        // Unparsable input still degrades instead of panicking.
        assert_eq!(short_sig_label("not json"), "?");
    }

    #[test]
    fn tool_call_signature_is_stable_for_same_call() {
        let a = json!({"tool":"bash","command":"cargo test"});
        let b = json!({"tool":"bash","command":"cargo test"});
        assert_eq!(tool_call_signature(&a), tool_call_signature(&b));
        let c = json!({"tool":"bash","command":"cargo build"});
        assert_ne!(tool_call_signature(&a), tool_call_signature(&c));
        assert_eq!(tool_result_signature(&a), tool_result_signature(&b));
        assert_ne!(tool_result_signature(&a), tool_result_signature(&c));
    }

    /// The window must be able to hold a full escalation for *every* period the
    /// detector claims to cover, or the widest ones warn forever.
    #[test]
    fn window_covers_every_period_it_detects() {
        for period in LoopGuard::CYCLE_PERIODS {
            let needed_for_stop = (LoopGuard::CYCLE_REPEATS + 1) * period;
            assert!(
                LoopGuard::WINDOW >= needed_for_stop,
                "period {period} needs {needed_for_stop} entries to reach Stop, \n\
                 but the window holds only {}",
                LoopGuard::WINDOW
            );
        }
    }

    /// The widest period the detector claims to cover must be able to reach
    /// `Stop`, not just `Warn`.
    ///
    /// `cycle_repeats` only counts a repeat when `len >= (repeats + 1) * period`,
    /// so a 12-entry window caps period 4 at exactly `CYCLE_REPEATS` — and `Stop`
    /// needs one *more* than that. The guard therefore warned on every 4th call
    /// and the turn ran forever, which is the endless loop this file exists to
    /// prevent.
    #[test]
    fn a_four_call_cycle_escalates_to_stop() {
        let mut guard = LoopGuard::default();
        let calls: Vec<Value> = (0..4)
            .map(|i| tool_call("read", &format!("cycle{i}.rs")))
            .collect();
        let results: Vec<Value> = (0..4)
            .map(|i| json!({"ok": true, "output": format!("out {i}")}))
            .collect();

        let mut saw_warn = false;
        let mut saw_stop = false;
        'rounds: for _ in 0..10 {
            for (call, result) in calls.iter().zip(&results) {
                match guard.check(call, result) {
                    LoopVerdict::Warn(_) => saw_warn = true,
                    LoopVerdict::Stop(_) => {
                        saw_stop = true;
                        break 'rounds;
                    }
                    LoopVerdict::Ok => {}
                }
            }
        }
        assert!(saw_warn, "a 4-call cycle should warn");
        assert!(
            saw_stop,
            "a persisting 4-call cycle must escalate to Stop, not warn forever"
        );
    }
}
