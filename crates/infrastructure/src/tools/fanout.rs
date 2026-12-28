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
//!
//! ## Why there is no DAG here (stage 3, measured and declined)
//!
//! The plan carried a stage 3: real dependency edges, topological execution, and
//! a `ToolContext` split into shared-read plus per-call-mutable so `internet` and
//! `jobs` could join a batch. It was gated on one question — *does the model
//! batch well?* — and the answer from 156 sessions of real usage is no.
//!
//! Measured over the six hours after this shipped: 16 sessions, 1272 assistant
//! messages, **10 messages carried more than one tool call — 0.8%.** And the
//! batches that do occur are small and *flat*: mostly 2s and 3s, one 6. Flat is
//! the shape `plan` already handles optimally, as a single consecutive run.
//!
//! That is the whole argument. A DAG exists to schedule *dependencies*, and the
//! model is not emitting graphs — it is emitting two or three independent reads,
//! which is one run with no edges in it. A topological executor would have
//! nothing to schedule, and the `ToolContext` restructure it requires would buy
//! two more whitelisted tools for a 0.8% slice of turns.
//!
//! Revisit it if the batching rate rises and the batches grow *edges*. The
//! measurement is cheap: count `<tool_call>` blocks per assistant message in
//! `~/.ravyra/sessions/*.jsonl`.

use serde_json::Value;

use super::{ToolContext, dispatch_shared};

/// Tools safe to run concurrently: they take `&ToolContext` and touch no
/// persistent session state.
///
/// `bash` is absent on purpose — it owns the session's working directory, so two
/// of them racing would make `pwd` a lie. `read`, `view_image` and `seek` qualify
/// because the read-state map is interior-mutable and a stamp is last-writer-wins;
/// `seek` additionally walks the tree read-only and keeps no session state, which
/// makes a batch of searches the cheapest parallelism in the whole toolset.
pub const PARALLEL_SAFE: &[&str] = &["read", "seek", "view_image"];

/// Ceiling on how many calls one turn may run.
///
/// A model emitting fifty tool blocks in one message is misbehaving, and running
/// fifty reads is not how you find that out. Overflow is dropped with a note
/// rather than executed, so a runaway batch costs one turn instead of fifty.
pub const MAX_BATCH: usize = 8;

/// True when a call may run alongside its siblings.
///
/// **The single definition of "safe".** `alone_reason` delegates here instead
/// of testing `PARALLEL_SAFE` itself, so the plan that splits a batch and the
/// filter in `run_safe` cannot come apart. Keep it that way: a whitelist with
/// two implementations is a whitelist that will disagree on a Tuesday.
pub fn is_parallel_safe(call: &Value) -> bool {
    PARALLEL_SAFE.contains(&call["tool"].as_str().unwrap_or(""))
}

/// Why a call runs alone rather than beside its siblings.
///
/// The reason is reported, not merely enforced: a batch that quietly ran one call
/// at a time looks like a bug, and "because `bash` moves the working directory"
/// is the answer anyone would otherwise have to go dig out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Alone {
    /// It moves the session's working directory, so a relative path later in the
    /// same batch cannot be resolved without knowing whether it ran first.
    WorkingDirectory,
    /// It holds persistent state — a canvas, a rendered file.
    PersistentState,
    /// It needs `&mut ToolContext`, so nothing else may hold the context.
    ExclusiveContext,
}

impl Alone {
    /// The clause that goes in the note, phrased so it reads as a cause.
    pub fn reason(self) -> &'static str {
        match self {
            Alone::WorkingDirectory => "it moves the working directory",
            Alone::PersistentState => "it holds persistent state",
            Alone::ExclusiveContext => "it needs exclusive access to the tool context",
        }
    }
}

/// A maximal run of consecutive calls that may execute at once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    /// Indices into the batch, in issue order.
    pub indices: Vec<usize>,
    /// Why this group runs alone. `None` when it ran beside siblings.
    pub alone: Option<Alone>,
}

impl Group {
    /// True when more than one call runs at once.
    pub fn concurrent(&self) -> bool {
        self.indices.len() > 1
    }
}

/// Split a batch into the runs that can execute together.
///
/// **Consecutive, not pairwise.** A `bash` between two reads breaks the run even
/// though the two reads do not conflict with each other, because a batch's *order*
/// is part of what the model asked for. Grouping by independence alone would let
/// a read resolve against a working directory the model had already moved — which
/// is a wrong answer, not a slow one.
pub fn plan(calls: &[Value]) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        match alone_reason(call) {
            Some(alone) => groups.push(Group {
                indices: vec![index],
                alone: Some(alone),
            }),
            // A safe call joins the run before it, unless that run is already
            // alone for a stated reason.
            None => match groups.last_mut() {
                Some(last) if last.alone.is_none() => last.indices.push(index),
                _ => groups.push(Group {
                    indices: vec![index],
                    alone: None,
                }),
            },
        }
    }
    groups
}

/// Why a call cannot run beside its siblings, or `None` when it can.
fn alone_reason(call: &Value) -> Option<Alone> {
    match call["tool"].as_str().unwrap_or("") {
        "bash" => Some(Alone::WorkingDirectory),
        "draw_picture" | "sound" => Some(Alone::PersistentState),
        // One predicate decides what may run beside its siblings, so `plan()`
        // and `run_safe()` cannot drift apart. They used to answer this
        // question twice, which is how a whitelist quietly splits in two.
        _ if is_parallel_safe(call) => None,
        _ => Some(Alone::ExclusiveContext),
    }
}

/// Run every parallel-safe call in the batch at once, in issue order.
///
/// Returns exactly one result per safe call, in the order those calls appeared,
/// so the caller can push them back where it issued them. Unsafe calls are not
/// in the list at all — the caller runs those sequentially and keeps the
/// ordering.
///
/// Callers hand this a group `plan` has already classified as concurrent-safe,
/// so the whitelist filter below is **defence in depth, not the authority** —
/// `plan` decides what runs together. It stays because both gates now derive
/// from `is_parallel_safe` and so cannot disagree, and a wrong caller should
/// cost a dropped result rather than a concurrent write.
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

    /// Three reads I know I need are the case this whole feature exists for.
    #[test]
    fn consecutive_reads_form_one_run() {
        let calls = vec![
            json!({"tool": "read", "file_path": "a.rs"}),
            json!({"tool": "read", "file_path": "b.rs"}),
            json!({"tool": "read", "file_path": "c.rs"}),
        ];
        let groups = plan(&calls);
        assert_eq!(groups.len(), 1, "all three run together: {groups:?}");
        assert_eq!(groups[0].indices, vec![0, 1, 2]);
        assert!(groups[0].concurrent());
    }

    /// **The ordering bug this stage exists to close.** A read issued after a
    /// `cd` must not resolve against the old working directory, so the `bash`
    /// breaks the run even though a read and a `cd` touch no common bytes.
    /// Independence is not the only thing a batch carries — order is.
    #[test]
    fn a_cd_breaks_the_run_even_though_nothing_overlaps() {
        let calls = vec![
            json!({"tool": "bash", "command": "cd crates"}),
            json!({"tool": "read", "file_path": "main.rs"}),
        ];
        let groups = plan(&calls);
        assert_eq!(groups.len(), 2, "the read waits for the cd: {groups:?}");
        assert_eq!(groups[0].alone, Some(Alone::WorkingDirectory));
        assert_eq!(groups[1].indices, vec![1], "the read runs after it");
    }

    /// A `bash` *between* two reads splits them, for the same reason. Pairwise
    /// grouping would have run both reads at once and resolved the second one's
    /// path against a directory the model had already left.
    #[test]
    fn a_bash_between_two_reads_splits_them() {
        let calls = vec![
            json!({"tool": "read", "file_path": "a.rs"}),
            json!({"tool": "bash", "command": "cd x"}),
            json!({"tool": "read", "file_path": "b.rs"}),
        ];
        let groups = plan(&calls);
        assert_eq!(groups.len(), 3, "three runs, in issue order: {groups:?}");
        assert_eq!(groups[0].indices, vec![0]);
        assert_eq!(groups[1].indices, vec![1]);
        assert_eq!(groups[2].indices, vec![2]);
    }

    /// Every reason has to be nameable, or the note reads as a shrug.
    #[test]
    fn each_serialized_call_carries_a_reason() {
        let cases = [
            (json!({"tool": "bash"}), Alone::WorkingDirectory),
            (json!({"tool": "draw_picture"}), Alone::PersistentState),
            (json!({"tool": "sound"}), Alone::PersistentState),
            (json!({"tool": "edit"}), Alone::ExclusiveContext),
            (json!({"tool": "write"}), Alone::ExclusiveContext),
            (json!({"tool": "internet"}), Alone::ExclusiveContext),
        ];
        for (call, expected) in cases {
            let groups = plan(std::slice::from_ref(&call));
            assert_eq!(
                groups[0].alone,
                Some(expected),
                "{} must say why it runs alone",
                call["tool"]
            );
        }
    }

    /// A reason that cannot be stated is still a reason: an unnamed call runs
    /// alone rather than being trusted, because dispatch decides what it is.
    #[test]
    fn an_unnamed_call_runs_alone_rather_than_being_trusted() {
        let groups = plan(&[json!({"args": {}})]);
        assert_eq!(groups[0].alone, Some(Alone::ExclusiveContext));
    }

    /// An empty batch plans nothing, so the worker never waits on a run that
    /// does not exist.
    #[test]
    fn an_empty_batch_has_no_runs() {
        assert!(plan(&[]).is_empty());
    }

    /// The invariant fix #1 rests on: one question, one answer.
    ///
    /// `plan` and `run_safe` both gate on safety. Before they shared a predicate
    /// they could have parted company, and the failure would have surfaced three
    /// layers up in the worker as a dropped result. This pins them together over
    /// every tool the agent actually has, including the malformed ones.
    #[test]
    fn the_safe_predicate_and_the_plan_agree_on_every_tool() {
        let names = [
            "read",
            "view_image",
            "bash",
            "draw_picture",
            "sound",
            "write",
            "edit",
            "internet",
            "jobs",
            "remember",
            "journal",
            "",
        ];
        for name in names {
            let call = json!({"tool": name});
            let group = plan(std::slice::from_ref(&call))
                .into_iter()
                .next()
                .expect("a single call always plans one group");
            assert_eq!(
                is_parallel_safe(&call),
                group.alone.is_none(),
                "`{}` must be classified the same way by both gates",
                if name.is_empty() { "<unnamed>" } else { name }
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
    ///
    /// Probed through `dispatch_shared` rather than a hand-copied list: the list
    /// *is* what drifted when `seek` landed, and a stale list keeps passing while
    /// the real invariant is broken. Missing arguments are fine — `Some(_)` proves
    /// the arm exists, and only an unknown tool yields `None`.
    #[tokio::test]
    async fn the_whitelist_matches_the_shared_dispatch_set() {
        let (ctx, _dir) = super::super::test_tool_context();
        for tool in PARALLEL_SAFE {
            let call = json!({"tool": tool});
            assert!(
                super::super::dispatch_shared(&ctx, &call).await.is_some(),
                "{tool} is whitelisted for parallel runs but dispatch_shared has no arm for it"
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
