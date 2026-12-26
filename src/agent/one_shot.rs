//! Buffered single-message conversation (no TUI).
use anyhow::Result;

use crate::compaction;
use crate::compaction::CompactionPolicy;
use crate::config::Config;
use crate::llm::LlmClient;
use crate::models::VisionMode;
use crate::tools::ToolContext;

use super::prompt::init_session;
use super::turn::conversation_loop;

/// Buffered single-shot mode: print the final answer and exit.
pub(crate) async fn run(config: Config, mut ctx: ToolContext, message: String) -> Result<()> {
    let mut client = LlmClient::new(config.clone());
    // Best-effort probe so one-shot and TUI share the same capability/context
    // behavior. It MUST resolve before the session is seeded: the system message
    // carries the tool schemas, and `view_image` is only advertised when the
    // model is image-capable. Seeding first left that schema missing for the
    // entire run, and nothing re-seeds it on this path (unlike
    // `Worker::apply_model_config`).
    let vision_probe = match config.vision {
        VisionMode::Auto => client.fetch_model_supports_images().await,
        _ => None,
    };
    crate::models::warn_if_vision_unknown(config.vision, vision_probe);
    ctx.config.vision_probe = vision_probe;
    ctx.config.model_supports_images =
        crate::models::resolve_image_support(config.vision, vision_probe);
    let mut session = init_session(&ctx.config)?;
    session.push("user", &message)?;
    let context_window = compaction::resolve_context_window(client.fetch_context_window().await);
    // Tag the window this run enforces so scoville echoes it back on
    // `ContextUsage`, matching what the TUI path does.
    client.set_context_window(Some(context_window));
    let policy = CompactionPolicy::for_window(context_window);
    let result = conversation_loop(&client, &mut ctx, &mut session, policy).await;
    // Review 2.1: one-shot mode is scripted/CI-facing, so leaked children are
    // especially bad — reap on every exit path, including errors. The shared
    // Tor connection is closed here too.
    ctx.shutdown().await;
    result
}
