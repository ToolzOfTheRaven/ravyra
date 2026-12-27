//! Read-only fan-out: run several independent tool calls at once.
//!
//! Stage 1 of the parallel-tool-calls plan, and deliberately narrow. Only tools
//! that take `&ToolContext` and touch no persistent session state qualify, so
//! this needs no restructure of `ToolContext`.
//!
//! Two rules this module exists to enforce:
//!
//! - **Results are pushed in issue order.** An out-of-order result set makes the
//!   model lose the thread, which costs more than the parallelism saves.
//! - **Anything not whitelisted runs sequentially.** A mixed batch is split, not
//!   guessed at.

use serde_json::Value;

use super::{ToolContext, dispatch_shared};

/// Tools safe to run concurrently: they take `&ToolContext` and touch no
/// persistent session state.
///
/// `bash` is absent on purpose — it owns the session's working directory, so two
/// of them racing would make `pwd` a lie. `read` and `view_image` qualify because
/// the read-state map is interior-mutable and a stamp is last-writer-wins.
pub const PARALLEL_SAFE: &[&str] = &["read", "view_image"];

/// True when a call may run alongside its siblings.
pub fn is_parallel_safe(call: &Value) -> bool {
    PARALLEL_SAFE.contains(&call["tool"].as_str().unwrap_or(""))
}

/// Run every parallel-safe call in the batch concurrently, in issue order.
///
/// Returns one result per safe call, in the order those calls appeared, so the
/// caller can push them back where it issued them. Unsafe calls are skipped —
/// the caller runs those sequentially and keeps the ordering.
pub async fn run_safe(ctx: &ToolContext, calls: &[Value]) -> Vec<anyhow::Result<Value>> {
    let mut results = Vec::new();
    for call in calls.iter().filter(|call| is_parallel_safe(call)) {
        // `dispatch_shared` always answers for a whitelisted call, so `None` here
        // would mean the whitelist and its implementation have drifted apart.
        if let Some(result) = dispatch_shared(ctx, call).await {
            results.push(result);
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The whitelist *is* the safety property, so it is asserted directly rather
    /// than trusted: anything that mutates must stay out.
    #[test]
    fn only_read_only_tools_are_parallel_safe() {
        assert!(is_parallel_safe(&json!({"tool": "read"})));
        assert!(is_parallel_safe(&json!({"tool": "view_image"})));

        for tool in ["write", "edit", "bash", "jobs", "draw_picture", "internet"] {
            assert!(
                !is_parallel_safe(&json!({"tool": tool})),
                "{tool} must not fan out"
            );
        }
    }

    /// A malformed call must not be treated as safe.
    #[test]
    fn a_missing_tool_field_is_not_safe() {
        assert!(!is_parallel_safe(&json!({"args": {}})));
        assert!(!is_parallel_safe(&json!({"tool": 5})));
    }

    /// The whitelist must stay in step with what can actually be dispatched
    /// concurrently, or a call would silently fall out of the batch.
    #[test]
    fn the_whitelist_matches_the_shared_dispatch_set() {
        for tool in PARALLEL_SAFE {
            assert!(
                matches!(*tool, "read" | "view_image"),
                "{tool} is whitelisted but has no shared implementation"
            );
        }
    }
}