//! Canonical loop-guard observation for tool calls.
//!
//! The domain owns the repetition state machine ([`ravyra_domain::turn::LoopGuard`]);
//! this module owns the only place that understands how a tool call's JSON shape
//! maps to that state machine. Keeping it here (not in the API, not in the
//! application) means every execution path — the interactive worker and the
//! `RunTurn` use case — classifies calls identically.
//!
//! Two rules matter for correctness:
//! - **Exemption is narrow.** Only a call whose unchanged result is expected
//!   (`jobs poll`, which waits on an external process, and `draw view`, which
//!   re-renders a canvas) is exempt. `jobs list` is *not* exempt: a model
//!   spamming it with the same result is a stuck poll under another name.
//! - **Widening is not progress.** Paging/limit arguments (`limit`, `offset`,
//!   `char_offset`, ...) change how much of a target is returned, not which
//!   target. Normalizing them away collapses a page-by-page stall into one
//!   observation so the guard can see it.

use ravyra_domain::turn::LoopObservation;
use serde_json::Value;

/// Argument keys that tune *how much* of a target you look at without changing
/// which target it is.
const VOLATILE_ARG_KEYS: [&str; 6] = [
    "limit",
    "max_hits",
    "max_bytes",
    "char_offset",
    "context",
    "offset",
];

/// Build the loop-guard observation for a tool call.
pub fn observe(call: &Value) -> LoopObservation {
    LoopObservation {
        signature: signature(call),
        label: label(call),
        exempt: exempt(call),
    }
}

/// Build the loop-guard observation from a canonical tool-call JSON string.
///
/// An unparseable call is observed by its raw text and never exempted, so the
/// guard fails closed rather than silently ignoring a malformed repeat.
pub fn observe_call_json(call_json: &str) -> LoopObservation {
    match serde_json::from_str::<Value>(call_json) {
        Ok(value) => observe(&value),
        Err(_) => LoopObservation {
            signature: call_json.to_string(),
            label: compact_label(call_json),
            exempt: false,
        },
    }
}

/// True when repetition is the intended behavior, not a loop.
fn exempt(call: &Value) -> bool {
    match call.get("tool").and_then(Value::as_str) {
        // Only `poll`: its result legitimately stays the same while the job
        // outside the tool runs. `jobs list` with an unchanged result is a
        // stuck poll, not progress.
        Some("jobs") => call.get("action").and_then(Value::as_str) == Some("poll"),
        Some("draw") => call.get("action").and_then(Value::as_str) == Some("view"),
        _ => false,
    }
}

/// Stable signature for a tool call.
///
/// Volatile paging keys are dropped so a widened re-issue of the same read
/// collapses to one observation. Every other field stays byte-exact.
fn signature(call: &Value) -> String {
    let mut normalized = call.clone();
    if let Some(object) = normalized.as_object_mut() {
        for key in VOLATILE_ARG_KEYS {
            object.remove(key);
        }
    }
    serde_json::to_string(&normalized).unwrap_or_else(|_| call.to_string())
}

/// Short human label for diagnostics (tool name + key argument).
fn label(call: &Value) -> String {
    let tool = call.get("tool").and_then(Value::as_str).unwrap_or("?");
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
    .find_map(|key| call.get(*key).and_then(Value::as_str))
    .unwrap_or("");
    if arg.is_empty() {
        tool.to_string()
    } else {
        format!("{tool} {}", compact_label(arg))
    }
}

fn compact_label(text: &str) -> String {
    const MAX: usize = 80;
    let mut out: String = text.chars().take(MAX).collect();
    if text.chars().count() > MAX {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_poll_and_canvas_view_are_exempt() {
        assert!(observe(&json!({"tool":"jobs","action":"poll","id":"1"})).exempt);
        assert!(observe(&json!({"tool":"draw","action":"view"})).exempt);
        assert!(!observe(&json!({"tool":"jobs","action":"list"})).exempt);
        assert!(!observe(&json!({"tool":"draw","action":"draw"})).exempt);
        assert!(!observe(&json!({"tool":"read","file_path":"a.rs"})).exempt);
    }

    #[test]
    fn widened_reads_collapse_to_one_signature() {
        let narrow = observe(&json!({"tool":"read","file_path":"a.rs","limit":40}));
        let wide = observe(&json!({"tool":"read","file_path":"a.rs","limit":200,"offset":2}));
        let other = observe(&json!({"tool":"read","file_path":"b.rs","limit":40}));
        assert_eq!(narrow.signature, wide.signature);
        assert_ne!(narrow.signature, other.signature);
    }

    #[test]
    fn label_names_tool_and_key_arg() {
        let obs = observe(&json!({"tool":"read","file_path":"src/main.rs"}));
        assert_eq!(obs.label, "read src/main.rs");
    }

    #[test]
    fn unparseable_call_is_not_exempt() {
        let obs = observe_call_json("not json");
        assert!(!obs.exempt);
        assert_eq!(obs.signature, "not json");
    }
}
