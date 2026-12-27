//! The `context` tool: a window onto the session's own context budget.
//!
//! The worker publishes a [`ContextSnapshot`] at each turn boundary and this
//! reads it. Everything reported comes from the session — the calibrated meter
//! and the compaction outcome — rather than a second estimate here, because a
//! tool that guessed at its own budget would eventually disagree with the thing
//! it is reporting on.
//!
//! Read-only by construction. Nothing in here can change what the model sees.

use serde_json::{Value, json};

use super::{Result, ToolContext};

/// How many evictions to report — enough to see what was dropped recently
/// without the receipt becoming a transcript of its own.
const RECENT_EVICTIONS: usize = 5;

/// Report the current context: sections, budget, and what compaction dropped.
pub fn run(ctx: &ToolContext) -> Result<Value> {
    Ok(read_handle(&ctx.context))
}

/// Read the published snapshot and shape the receipt. Split from [`run`] so the
/// read path is testable without a [`ToolContext`], which needs a full [`Config`].
fn read_handle(handle: &crate::context::ContextHandle) -> Value {
    // A poisoned lock means a writer panicked, not that the numbers are wrong;
    // reporting them beats failing the call.
    let snapshot = handle
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    report(&snapshot)
}

/// Shape the receipt.
fn report(snapshot: &crate::context::ContextSnapshot) -> Value {
    let evicted: Vec<Value> = snapshot
        .evicted
        .iter()
        .take(RECENT_EVICTIONS)
        .map(|entry| json!({ "dropped": entry }))
        .collect();

    json!({
        "ok": true,
        "budget": snapshot.budget,
        "used": snapshot.used(),
        "remaining": snapshot.remaining(),
        "sections": snapshot
            .sections
            .iter()
            .map(|(name, tokens)| json!({ "section": name, "tokens": tokens }))
            .collect::<Vec<_>>(),
        "evicted": evicted,
        "exhausted": snapshot.exhausted,
        "note": if snapshot.exhausted {
            "compaction has stopped helping; a new session is the only way out"
        } else if snapshot.budget == 0 {
            "the context window is not known yet — it is learned from the model on the first turn"
        } else {
            "numbers are the session's own, refreshed at the last turn boundary"
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ContextSnapshot, new_handle};

    /// The cheap version reports sections, budget and evictions — no action
    /// parameter, so there is nothing to get wrong.
    #[test]
    fn it_reports_sections_budget_and_evictions() {
        let out = report(&ContextSnapshot {
            sections: vec![("system".to_string(), 300), ("history".to_string(), 200)],
            budget: 1000,
            evicted: vec!["turn 3".to_string(), "turn 7".to_string()],
            exhausted: false,
        });

        assert_eq!(out["used"], 500);
        assert_eq!(out["remaining"], 500);
        assert_eq!(out["sections"].as_array().unwrap().len(), 2);
        assert_eq!(out["evicted"].as_array().unwrap().len(), 2);
        assert_eq!(out["exhausted"], false);
    }

    /// An unknown window must not read as "no room left" — that would be a
    /// false crisis on the very first call of a session.
    #[test]
    fn an_unknown_budget_says_so_instead_of_clamming_to_zero() {
        let out = report(&ContextSnapshot::default());
        assert_eq!(out["budget"], 0);
        assert!(out["note"].as_str().unwrap().contains("not known yet"));
    }

    /// Exhaustion is the one answer that changes what to do next, so it has to
    /// be loud rather than a bare boolean.
    #[test]
    fn exhaustion_is_reported_as_a_remedy_not_a_flag() {
        let out = report(&ContextSnapshot {
            sections: vec![("system".to_string(), 8000)],
            budget: 8000,
            evicted: vec![],
            exhausted: true,
        });
        assert_eq!(out["exhausted"], true);
        assert!(out["note"].as_str().unwrap().contains("new session"));
    }

    /// A long eviction history must not become a transcript of its own.
    #[test]
    fn evictions_are_capped() {
        let out = report(&ContextSnapshot {
            sections: vec![],
            budget: 1000,
            evicted: (0..50).map(|i| format!("turn {i}")).collect(),
            exhausted: false,
        });
        assert_eq!(out["evicted"].as_array().unwrap().len(), RECENT_EVICTIONS);
    }

    /// The tool must read what the worker published rather than inventing its
    /// own numbers.
    #[test]
    fn it_reads_the_published_snapshot() {
        let handle = new_handle();
        *handle.write().unwrap() = ContextSnapshot {
            sections: vec![("system".to_string(), 120)],
            budget: 900,
            evicted: vec![],
            exhausted: false,
        };
        let out = read_handle(&handle);
        assert_eq!(out["used"], 120);
        assert_eq!(out["remaining"], 780);
    }

    /// A handle nobody has published to still answers, rather than failing.
    #[test]
    fn an_unpublished_handle_reports_an_empty_context() {
        let out = read_handle(&new_handle());
        assert_eq!(out["ok"], true);
        assert_eq!(out["used"], 0);
    }

    #[test]
    fn a_fresh_handle_is_empty() {
        assert!(ContextSnapshot::default() == *new_handle().read().unwrap());
    }
}
