//! No-progress repetition detection: the loop-guard adapter.
//!
//! The rules live in [`ravyra_domain::turn`]. This module only reduces a
//! `serde_json::Value` tool call and result to the four things the domain needs
//! — a call signature, a result fingerprint, a human label and an exemption flag
//! — and delegates. The domain is `#![no_std]` with no JSON, so the reduction is
//! the only part that belongs here.
//!
//! This used to be a second copy of the whole state machine. Two copies of a
//! safety-critical detector drift: the domain copy re-derived cycle labels by
//! parsing stored signatures back apart, which never parses (the trailing result
//! hash is not JSON), so every cycle warning read `"?"` while the api copy
//! labelled correctly. One implementation, one set of numbers.
//!
//! The nudge budgets are re-exported rather than redefined. The worker spends
//! them by pushing the rejected block back into the session — an adapter
//! concern — but the numbers themselves are a single definition.

use serde_json::Value;

use ravyra_domain::turn::{LoopGuard as DomainLoopGuard, fingerprint};

pub(crate) use ravyra_domain::turn::{
    LoopVerdict, MAX_MID_TASK_NUDGES, MAX_TOOL_ROUNDS, MAX_UNPARSABLE_TOOL_BLOCKS,
    MAX_UNPARSABLE_TOOL_CALLS, WRAP_UP_ROUNDS, looks_incomplete_reply,
};

/// Guard against a model stuck repeating the same tool call pattern.
///
/// This is loop *protection*, not a round cap: it detects no-progress
/// repetition (identical calls returning identical results, or short cycles
/// of them) and tells the model to change approach. A legitimate workflow
/// that polls a job or makes many different calls is unaffected.
#[derive(Default)]
pub(crate) struct LoopGuard {
    inner: DomainLoopGuard,
}

impl LoopGuard {
    /// Record one completed tool call and return a verdict about whether the
    /// model is looping. Calls whose results change are progress, not a loop.
    pub(crate) fn check(&mut self, call: &Value, result: &Value) -> LoopVerdict {
        self.inner.check(
            &tool_call_signature(call),
            tool_result_signature(result),
            &short_call_label(call),
            loop_guard_exempt(call),
        )
    }
}

/// Calls where repetition is the intended behavior, not a loop: polling a
/// background job or re-viewing a canvas after an edit can legitimately
/// return the same result several times while the world outside the tool
/// changes.
fn loop_guard_exempt(call: &Value) -> bool {
    match call["tool"].as_str() {
        // Only `poll`. That is the one call whose result genuinely changes as
        // the job outside the tool finishes. `jobs list` spammed with an
        // unchanged result is a stuck poll under another name, and exempting
        // every action made that shape uncatchable.
        Some("jobs") => call["action"].as_str() == Some("poll"),
        Some("draw") => call["action"].as_str() == Some("view"),
        _ => false,
    }
}

/// Argument keys that tune *how much* of a target you look at without changing
/// which target it is.
///
/// `read` with `limit: 200` after `read` with `limit: 40` is one observation
/// widened, not new work: the model did not go look anywhere else, it asked for
/// more of the same place. Counting the widening as a fresh call let a
/// page-by-page stall restart the run counter forever.
const VOLATILE_ARG_KEYS: [&str; 6] = [
    "limit",
    "max_hits",
    "max_bytes",
    "char_offset",
    "context",
    "offset",
];

/// Stable signature for a tool call, used by loop detection.
///
/// Volatile keys are dropped first, so a call and its widened re-issue collapse
/// to one observation. Everything else stays byte-exact: a different path, a
/// different command or a different query is still a different observation, and
/// collapsing those would flag legitimate work.
pub(crate) fn tool_call_signature(call: &Value) -> String {
    let mut normalized = call.clone();
    if let Some(object) = normalized.as_object_mut() {
        for key in VOLATILE_ARG_KEYS {
            object.remove(key);
        }
    }
    serde_json::to_string(&normalized).unwrap_or_else(|_| format!("{call:?}"))
}

/// Stable fingerprint of a tool result. Hashed so a large image payload
/// never gets copied into the guard's history.
///
/// Uses the domain's FNV-1a rather than `DefaultHasher`: the domain documents
/// why a seeded hasher is the wrong tool for a value that has to compare equal
/// across processes, and two hashes for one concept is its own small fork.
fn tool_result_signature(result: &Value) -> u64 {
    fingerprint(
        serde_json::to_string(result)
            .unwrap_or_else(|_| format!("{result:?}"))
            .as_bytes(),
    )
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
        let view = json!({"tool": "draw", "action": "view"});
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

    /// The cycle warning has to name the calls in the human form this adapter
    /// produces, not echo raw JSON and not degrade to `"?"`.
    ///
    /// The fork got this wrong in the direction that matters: its domain twin
    /// parsed stored signatures back apart, always failed, and labelled every
    /// cycle `"?"` — a warning the model cannot act on.
    #[test]
    fn cycle_warning_names_the_calls_not_raw_json() {
        let mut guard = LoopGuard::default();
        let a = json!({"tool": "read", "file_path": "a.rs"});
        let b = json!({"tool": "bash", "command": "cargo test"});
        let result = json!({"ok": true, "output": "same"});

        let mut warned = None;
        'rounds: for _ in 0..8 {
            for call in [&a, &b] {
                match guard.check(call, &result) {
                    LoopVerdict::Warn(msg) | LoopVerdict::Stop(msg) => {
                        warned = Some(msg);
                        break 'rounds;
                    }
                    LoopVerdict::Ok => {}
                }
            }
        }
        let msg = warned.expect("an alternating cycle should warn");
        assert!(msg.contains("read a.rs"), "actual: {msg}");
        assert!(msg.contains("bash cargo test"), "actual: {msg}");
        assert!(!msg.contains('"'), "labels must not be raw JSON: {msg}");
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

    /// A widened re-read is one observation, not new work: the model did not go
    /// look anywhere else, it asked for more of the same place.
    #[test]
    fn widening_a_read_does_not_count_as_a_new_call() {
        let narrow = json!({"tool": "read", "file_path": "src/main.rs", "limit": 40});
        let wide = json!({"tool": "read", "file_path": "src/main.rs", "limit": 200});
        assert_eq!(
            tool_call_signature(&narrow),
            tool_call_signature(&wide),
            "volatile keys must collapse to one observation"
        );
        // A different target is still a different observation: collapsing those
        // would flag legitimate work.
        let other = json!({"tool": "read", "file_path": "src/lib.rs", "limit": 40});
        assert_ne!(tool_call_signature(&narrow), tool_call_signature(&other));
    }

    /// The stall this closes: paging the same file with a growing `limit` and an
    /// unchanged result. Before the volatile keys were dropped every page was a
    /// fresh signature, so the run counter restarted forever and the guard never
    /// reached `Warn`.
    #[test]
    fn paging_the_same_file_with_a_fixed_result_now_trips() {
        let mut guard = LoopGuard::default();
        let result = fixed_result();
        let mut warned = false;
        for limit in [40, 80, 120, 160] {
            let call = json!({"tool": "read", "file_path": "src/main.rs", "limit": limit});
            if matches!(guard.check(&call, &result), LoopVerdict::Warn(_)) {
                warned = true;
            }
        }
        assert!(
            warned,
            "widening the same read must not reset the run counter"
        );
    }

    /// `jobs list` spammed with an unchanged result is a stuck poll under another
    /// name. Only `poll` is exempt, because only `poll` has a result that
    /// genuinely changes as the job outside the tool finishes.
    #[test]
    fn jobs_list_is_no_longer_exempt() {
        let mut guard = LoopGuard::default();
        let list = json!({"tool": "jobs", "action": "list"});
        let result = fixed_result();
        let mut tripped = false;
        for _ in 0..8 {
            if !matches!(guard.check(&list, &result), LoopVerdict::Ok) {
                tripped = true;
            }
        }
        assert!(tripped, "an unchanged jobs list should trip the guard");
    }

    /// The widest period the detector claims to cover must be able to reach
    /// `Stop`, not just `Warn`, or a persisting cycle runs the turn forever.
    ///
    /// Pinned here through the adapter as well as in the domain, because the
    /// window is the one constant an adapter could silently shadow.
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
