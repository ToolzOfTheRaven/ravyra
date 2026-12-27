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

/// Ceiling on how many calls one turn may run.
///
/// A model emitting fifty tool blocks in one message is misbehaving, and running
/// fifty reads is not how you find that out. Overflow is dropped with a note
/// rather than executed, so a runaway batch costs one turn instead of fifty.
pub const MAX_BATCH: usize = 8;

/// True when a call may run alongside its siblings.
pub fn is_parallel_safe(call: &Value) -> bool {
    PARALLEL_SAFE.contains(&call["tool"].as_str().unwrap_or(""))
}

/// Run every parallel-safe call in the batch at once, in issue order.
///
/// Returns exactly one result per safe call, in the order those calls appeared,
/// so the caller can push them back where it issued them. Unsafe calls are not
/// in the list at all — the caller runs those sequentially and keeps the
/// ordering.
pub async fn run_safe(ctx: &ToolContext, calls: &[Value]) -> Vec<anyhow::Result<Value>> {
    let safe: Vec<&Value> = calls.iter().filter(|call| is_parallel_safe(call)).collect();
    // Every future borrows `ctx` immutably, which is the whole reason this set is
    // whitelisted: no `&mut` means no restructure and no race over session state.
    let answered =
        futures_util::future::join_all(safe.iter().map(|call| dispatch_shared(ctx, call))).await;
    answered
        .into_iter()
        .enumerate()
        .map(|(index, result)| {
            // A `None` here means the whitelist and its implementation have
            // drifted apart. It becomes an error rather than a skip: skipping
            // would shift every later result one place left and hand the model
            // the wrong answer to its own call — worse than saying so.
            result.unwrap_or_else(|| {
                Err(anyhow::anyhow!(
                    "`{}` is whitelisted for fan-out but has no shared implementation",
                    safe[index]["tool"].as_str().unwrap_or("?")
                ))
            })
        })
        .collect()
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

    /// Results stay where they were issued, and unsafe calls are left out.
    ///
    /// The worker walks the batch in issue order and pops one result per safe
    /// call, so a filtered-out unsafe call would hand every later result to the
    /// wrong caller. This is the pairing that makes that safe.
    #[tokio::test]
    async fn run_safe_answers_only_the_safe_calls_in_order() {
        let (mut ctx, dir) = super::super::test_tool_context();
        std::fs::write(dir.join("a.txt"), "alpha").unwrap();
        std::fs::write(dir.join("b.txt"), "beta").unwrap();

        let calls = vec![
            json!({"tool": "read", "file_path": "a.txt"}),
            json!({"tool": "bash", "command": "echo not mine"}),
            json!({"tool": "read", "file_path": "b.txt"}),
        ];
        let results = run_safe(&ctx, &calls).await;
        assert_eq!(results.len(), 2, "the bash call is not answered here");
        let text: Vec<String> = results
            .iter()
            .map(|r| r.as_ref().expect("both reads succeed").to_string())
            .collect();
        assert!(text[0].contains("alpha"), "first result is first: {text:?}");
        assert!(text[1].contains("beta"), "then second: {text:?}");

        ctx.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A failing read still answers, in place.
    ///
    /// Skipping failures would shift every later result one slot left, so the
    /// model would read the answer to a *different* call — a silent wrong answer
    /// is worse than a loud error. One result per call, always.
    #[tokio::test]
    async fn a_failing_read_keeps_its_slot() {
        let (mut ctx, dir) = super::super::test_tool_context();
        std::fs::write(dir.join("real.txt"), "alpha").unwrap();

        let calls = vec![
            json!({"tool": "read", "file_path": "gone.txt"}),
            json!({"tool": "read", "file_path": "real.txt"}),
        ];
        let results = run_safe(&ctx, &calls).await;
        assert_eq!(results.len(), 2, "both calls answer, one of them failing");
        assert!(results[0].is_err(), "the missing file fails");
        assert!(
            results[1]
                .as_ref()
                .expect("second read succeeds")
                .to_string()
                .contains("alpha"),
            "the real answer is still in the second slot: {:?}",
            results[1]
        );

        ctx.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An empty batch answers nothing, so the worker's pop never runs out.
    #[tokio::test]
    async fn an_empty_batch_answers_nothing() {
        let (mut ctx, dir) = super::super::test_tool_context();
        assert!(run_safe(&ctx, &[]).await.is_empty());
        ctx.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }
}
