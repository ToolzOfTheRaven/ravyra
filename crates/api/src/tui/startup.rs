//! Startup: server probes, context-window resolution, session seeding, worker
//! spawn.
//!
//! The order of these steps is load-bearing, not stylistic — see
//! [`Session`] and the note on `ToolContext` below.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use tokio::sync::mpsc;

use crate::agent;
use crate::tui::app::{App, UiEvent};
use ravyra_infrastructure::compaction;
use ravyra_infrastructure::config::Config;
use ravyra_infrastructure::llm::LlmClient;
use ravyra_infrastructure::models::VisionMode;
use ravyra_infrastructure::tools::ToolContext;

use super::bridge::{Pipes, Worker};

/// Everything the render loop needs that startup had to establish.
pub struct Runtime {
    /// Live worker bridge (commands out, death flag).
    pub worker: Worker,
    /// Agent events, drained every iteration.
    pub events: mpsc::UnboundedReceiver<UiEvent>,
    /// The UI state, seeded with the resolved model/vision settings.
    pub app: App,
}

/// Probe the server, resolve model capabilities, seed the session and spawn
/// the agent worker.
///
/// Ask the server for its real context window, then resolve the effective
/// window once (env override → server → fallback) and share it between the
/// agent worker and the UI usage bar.
pub async fn boot(
    config: Config,
    mut tools: ToolContext,
    graphics_enabled: bool,
) -> Result<Runtime> {
    let mut client = LlmClient::new(config.clone());
    let server_context = client.fetch_context_window().await;
    let context_window = compaction::resolve_context_window(server_context);
    // Tag the effective window onto every request so scoville echoes it back on
    // `ContextUsage`. This is the window the compaction policy enforces, not a
    // claim about what the server reported.
    client.set_context_window(Some(context_window));

    // Resolve image/vision capability through the single rule in models.rs:
    // explicit On/Off wins without a probe; Auto probes /models once and the
    // result is stored so a later model switch can invalidate it.
    //
    // This MUST complete before the session is seeded AND before the worker
    // takes the ToolContext: the system message carries the tool schemas and
    // `view_image` is only advertised when the model is image-capable, and
    // `ToolContext` owns its own Config clone (dispatch checks image_support
    // on it). Seeding first — or leaving the context on its stale clone —
    // keeps the whole TUI run vision-blind no matter what the probe says.
    let mut config = config;
    let vision_probe = if matches!(config.vision, VisionMode::Auto) {
        client.fetch_model_supports_images().await
    } else {
        None
    };
    ravyra_infrastructure::models::warn_if_vision_unknown(config.vision, vision_probe);
    config.vision_probe = vision_probe;
    config.model_supports_images =
        ravyra_infrastructure::models::resolve_image_support(config.vision, vision_probe);
    tools.config.vision_probe = vision_probe;
    tools.config.model_supports_images = config.model_supports_images;

    // Measure internet reachability before the session is seeded, for the same
    // reason the vision probe runs first: the system message carries the network
    // rule, and seeding first would freeze "not probed" into every turn of this
    // run. Bounded at two seconds, so a machine with no route out costs startup
    // a moment rather than a hang.
    config.network = ravyra_infrastructure::network::probe().await;
    // The worker owns its own `Config` clone, and it re-seeds the system message
    // from that clone on a model switch — so the verdict has to land on both.
    tools.config.network = config.network;

    let session = agent::init_session(&config)?;

    // The TUI owns the cancel flag so quit can interrupt a stuck stream from
    // outside (the `chat_stream` cancel watcher wakes on it) before the
    // bounded join below.
    let cancel = Arc::new(AtomicBool::new(false));
    let (worker, events) =
        Worker::spawn(client, tools, session, context_window, Pipes::new(), cancel);

    let mut app = App::new_with_vision(
        config.model.clone(),
        config.base_url.clone(),
        config.thinking,
        config.vision,
        config.workdir.clone(),
        config.home.clone(),
        config.persona.display_name().to_string(),
        server_context,
        config.model_supports_images,
    );
    app.set_inline_images(graphics_enabled);
    // Seed the view with the config that was actually loaded, not with the
    // display fields `App::new_with_vision` was handed: the API key lives here,
    // and `/model` switches from this. Without it the first `/model <id>` would
    // rebuild a config out of the status-bar strings and drop the credential.
    app.set_model_config(config.model_config());

    Ok(Runtime {
        worker,
        events,
        app,
    })
}
