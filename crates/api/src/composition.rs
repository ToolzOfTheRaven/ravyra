//! The composition root: the only place in the harness that knows every
//! concrete adapter.
//!
//! Everything inward of this file sees `Arc<dyn Port>`. That is the whole
//! point of the boundary: the use cases in `ravyra-application` can be tested
//! against fakes, and swapping a JSONL repository for another backend touches
//! nothing but here.
//!
//! The worker keeps its own streaming loop for now — deltas, mid-turn
//! interjections, vision probes and tool diffs have no representation in the
//! buffered `RunTurn` use case, and pretending otherwise would regress the TUI.
//! What this root guarantees is that the *composed* path exists, is wired once,
//! and is reachable by anything that does not need to stream.

use std::sync::Arc;

use ravyra_application::compact_context::CompactContext;
use ravyra_application::run_turn::{Compaction, RunTurn, RunTurnDeps};
use ravyra_domain::compaction::CompactionPolicy;
use ravyra_domain::message::Message;
use ravyra_domain::ports::{
    Clock, CompactionArchive, DomainEvent, MessageCodec, ModelGateway, ProgressSink,
    SessionRepository, Shutdown, ToolExecutor,
};
use ravyra_infrastructure::adapters::{
    CallbackProgressSink, DispatchToolExecutor, JsonlCompactionArchive, JsonlMessageCodec,
    JsonlSessionRepository, ScovilleModelGateway, SystemClock,
};
use ravyra_infrastructure::llm::LlmClient;
use ravyra_infrastructure::tools::ToolContext;

/// Every use case the harness can run, wired once at startup.
pub struct UseCases {
    /// One buffered agent turn: model → tools → model → answer.
    pub run_turn: Arc<RunTurn>,
    /// Compaction on its own, for the automatic gate inside a turn.
    ///
    /// There is no user-facing `/compact`: compaction is never invoked by hand,
    /// it runs from `CompactionGate` when usage crosses the trigger. This is
    /// exposed separately so a caller that only needs to compact can have it
    /// without a whole turn.
    ///
    /// `None` when the resolved window is too small to carry a policy, which is
    /// the same condition under which [`UseCases::run_turn`] will not compact.
    pub compact_context: Option<Arc<CompactContext>>,
    /// The transcript store, for anything that reads history directly.
    pub sessions: Arc<dyn SessionRepository>,
    /// Teardown for the adapters that hold process resources.
    ///
    /// The tool executor owns a `ToolContext` with background jobs, a loopback
    /// relay, a Tor client and MCP servers. Without this the composed path
    /// could run a turn but never release any of it — the leak `one_shot::run`
    /// exists to avoid.
    shutdown: Arc<dyn Shutdown>,
}

impl UseCases {
    /// Wire the concrete adapters into the ports and build the use cases.
    ///
    /// `emit` receives every [`DomainEvent`] the use cases produce. It runs on
    /// the calling task, so hand it a cheap sender — never a lock held across
    /// I/O.
    ///
    /// `system` is the session's system prompt. It is a parameter rather than
    /// something discovered here because the transcript never carries one: the
    /// prompt is assembled from live config by the caller, and persisting it
    /// would freeze a stale snapshot of persona, tool schemas and memory.
    /// Without it the buffered path would ask the model to work with no
    /// identity and no tools.
    pub async fn compose(
        ctx: ToolContext,
        client: LlmClient,
        system: Option<Message>,
        emit: impl Fn(DomainEvent) + Send + Sync + 'static,
    ) -> Self {
        // The context is the single source of configuration. Startup mutates
        // `ctx.config` with the vision probe *after* a caller has cloned a
        // `Config`, so reading configuration from a separate copy would quietly
        // use a stale image-capability flag and advertise `view_image` to a
        // model that cannot see.
        // Taken out of the context before it is moved into the executor, so no
        // borrow outlives that move.
        let home = ctx.config.home.clone();
        let profile = ctx.config.token_profile;
        // Resolved at startup, after the vision probe: the use case has to
        // choose between a multimodal message and a stated omission, and it
        // cannot ask the model what it can see.
        let image_capable = ctx.config.model_supports_images;
        let sessions: Arc<dyn SessionRepository> =
            Arc::new(JsonlSessionRepository::new(home.clone()));
        let archive: Arc<dyn CompactionArchive> = Arc::new(JsonlCompactionArchive::new(home));
        let codec: Arc<dyn MessageCodec> = Arc::new(JsonlMessageCodec);
        // Discovery happens here, before the client is moved into the gateway:
        // the root owns endpoint knowledge, and tagging the window is what lets
        // scoville carry it back on `ContextUsage`. Skipping the tag would leave
        // every gauge without a denominator.
        let reported = client.fetch_context_window().await;
        let window = ravyra_infrastructure::compaction::resolve_context_window(reported);
        let mut client = client;
        client.set_context_window(Some(window));
        let gateway: Arc<dyn ModelGateway> = Arc::new(ScovilleModelGateway::new(client));
        // Adopted, not built: startup already wired the shared Tor client, the
        // MCP servers and the cancel flag into this context. Building a fresh
        // one would drop all of them silently — tools would still run, but
        // `internet` would find no tunnel and every MCP server would be absent.
        //
        // Kept concrete so one handle serves as both the port and the teardown
        // target: coercing to `dyn ToolExecutor` first would drop the only
        // reference that can be shut down.
        let executor = Arc::new(DispatchToolExecutor::with_context(ctx));
        let tools: Arc<dyn ToolExecutor> = executor.clone();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let sink: Arc<dyn ProgressSink> = Arc::new(CallbackProgressSink::new(emit));

        // No fallback here on purpose. Below `MIN_WINDOW` the hysteresis band
        // cannot be derived, and substituting a larger window would place the
        // trigger *beyond* the real limit: the server rejects the request long
        // before it fires, so compaction looks enabled and never runs.
        let policy = CompactionPolicy::for_window(window);

        let compact_context = policy.map(|policy| {
            Arc::new(CompactContext::new(
                sessions.clone(),
                archive,
                gateway.clone(),
                codec.clone(),
                clock,
                sink.clone(),
                policy,
                profile,
            ))
        });
        let run_turn = Arc::new(RunTurn::new(RunTurnDeps {
            sessions: sessions.clone(),
            codec,
            gateway,
            tools,
            // One state for the pair: a policy with no runner, or a runner with
            // no policy, is not expressible here. Cloned rather than moved —
            // `UseCases` exposes the same compactor for callers that only need
            // to compact.
            compaction: match (policy, compact_context.clone()) {
                (Some(policy), Some(runner)) => Compaction::on(policy, runner),
                // The window is too small for a policy to exist, so there is
                // nothing to run — and substituting a larger one would place the
                // trigger beyond the real limit.
                _ => Compaction::off(),
            },
            sink,
            profile,
            image_capable,
            system,
        }));

        Self {
            run_turn,
            compact_context,
            sessions,
            shutdown: executor,
        }
    }

    /// Release every resource the composed adapters hold.
    ///
    /// Call it on every exit path, **including the error paths**: a run that
    /// ends in a failure has still spawned jobs and opened a tunnel. Idempotent,
    /// so a cleanup that runs after an already-failed run is safe.
    pub async fn shutdown(&self) {
        self.shutdown.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravyra_domain::compaction::MIN_WINDOW;

    #[test]
    fn the_policy_matches_the_window_it_was_given() {
        let policy = CompactionPolicy::for_window(32_768).expect("32k is compactable");
        assert!(policy.trigger_hi > policy.release_lo);
        assert!(policy.usable_budget < policy.window);
        assert_eq!(policy.window, 32_768);
    }

    /// The bug this file used to have: a policy built on a constant ignored the
    /// endpoint, so a 128k model was compacted on 32k arithmetic. The trigger
    /// line has to move with the window or compaction fires at the wrong time.
    #[test]
    fn the_policy_follows_the_window_rather_than_a_constant() {
        let small = CompactionPolicy::for_window(16_384).expect("16k is compactable");
        let large = CompactionPolicy::for_window(131_072).expect("128k is compactable");
        assert!(
            small.trigger_hi < large.trigger_hi,
            "a bigger window must raise the trigger line: {} vs {}",
            small.trigger_hi,
            large.trigger_hi
        );
        assert_eq!(large.window, 131_072);
    }

    /// This file used to answer a too-small window by substituting 32_768, on
    /// the grounds that a harness which stopped compacting would overflow.
    ///
    /// That reasoning was wrong, and the substitution made things worse. On a
    /// real 4k window the substituted policy puts the trigger near 26k, so the
    /// server rejects the request long before compaction fires: the overflow
    /// arrives exactly as before, but now behind a feature that reports itself
    /// as on. Saying "no compaction" is the honest answer, and it is what the
    /// worker and one-shot paths already did — the root was the odd one out.
    #[test]
    fn a_window_too_small_to_configure_gets_no_policy() {
        assert!(CompactionPolicy::for_window(1_024).is_none());
        let below_minimum = MIN_WINDOW - 1;
        assert!(CompactionPolicy::for_window(below_minimum).is_none());
        assert!(CompactionPolicy::for_window(MIN_WINDOW).is_some());
    }
}
