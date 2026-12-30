//! Buffered single-message conversation (no TUI).
//!
//! This path goes through the composition root like every other entry point:
//! one `UseCases`, one wired set of adapters. It used to build its own client,
//! policy and loop, which meant the buffered path and the composed path could
//! drift apart without anything noticing.
use anyhow::Result;

use ravyra_domain::message::{Message, Role};
use ravyra_domain::ports::CancelToken;
use ravyra_domain::session::SessionId;
use ravyra_infrastructure::config::Config;
use ravyra_infrastructure::llm::LlmClient;
use ravyra_infrastructure::models::VisionMode;
use ravyra_infrastructure::session::Session;
use ravyra_infrastructure::tools::ToolContext;

use super::prompt::system_message;
use ravyra::composition::UseCases;

/// Buffered single-shot mode: print the final answer and exit.
pub(crate) async fn run(config: Config, mut ctx: ToolContext, message: String) -> Result<()> {
    let client = LlmClient::new(config.clone());
    // Best-effort probe so one-shot and TUI share the same capability/context
    // behavior. It MUST resolve before the system prompt is built: the prompt
    // carries the tool schemas, and `view_image` is only advertised when the
    // model is image-capable. Seeding first left that schema missing for the
    // entire run, and nothing re-seeds it on this path.
    let vision_probe = match config.vision {
        VisionMode::Auto => client.fetch_model_supports_images().await,
        _ => None,
    };
    ravyra_infrastructure::models::warn_if_vision_unknown(config.vision, vision_probe);
    ctx.config.vision_probe = vision_probe;
    ctx.config.model_supports_images =
        ravyra_infrastructure::models::resolve_image_support(config.vision, vision_probe);

    // Reachability is measured before the prompt is built, for the same reason
    // the vision probe is: the prompt carries the network rule, and this path
    // seeds exactly once, so probing after seeding would never be seen.
    ctx.config.network = ravyra_infrastructure::network::probe().await;

    // The transcript must exist before the use case can load it; the repository
    // loads by id rather than accepting a session it did not create.
    let session = Session::new(&ctx.config)?;
    let id = SessionId::new(session.id())?;

    // The system prompt is passed in, not read from the transcript: it is
    // derived from live config and is never persisted, so a restore would
    // otherwise freeze a stale snapshot of persona, tool schemas and memory.
    let system = Message::text(
        Role::System,
        system_message(&ctx.config)["content"]
            .as_str()
            .unwrap_or_default(),
    );

    // One-shot has no UI, so events are dropped rather than routed to a sink.
    let cases = UseCases::compose(ctx, client, Some(system), |_| {}).await;
    let outcome = cases
        .run_turn
        .execute(id, Message::text(Role::User, message), CancelToken::new())
        .await;

    // Review 2.1: one-shot mode is scripted/CI-facing, so leaked children are
    // especially bad — reap on every exit path, including errors. The shared
    // Tor connection is closed here too.
    cases.shutdown().await;

    println!("{}", outcome?.text);
    Ok(())
}
