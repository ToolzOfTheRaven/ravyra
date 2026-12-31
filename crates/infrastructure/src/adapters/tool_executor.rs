//! `DispatchToolExecutor` — the `ToolExecutor` port backed by the legacy
//! `tools::dispatch`.
//!
//! The port is `&self` while dispatch needs `&mut ToolContext`, so the
//! context lives behind a tokio mutex: the guard is `Send`, which keeps the
//! boxed future `Send` across the dispatch await (a `std::sync::Mutex` guard
//! would not be). The `CancelToken` is pushed into the context before every
//! dispatch so Esc reaches a running child process, exactly like the worker.
//!
//! Tool failures are *not* port errors: the loop must never abort on a failed
//! tool, so an `Err` from dispatch becomes the `{"ok": false, "error": …}`
//! result the model reads and recovers from. Only adapter-level failures
//! (unparseable canonical call) surface as `DomainError`.

use ravyra_domain::error::DomainError;
use ravyra_domain::message::{ImageRef, ToolCall, ToolResult};
use ravyra_domain::ports::{BoxFuture, CancelToken, Shutdown, ToolExecutor, port_error};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::config::Config;
use crate::loop_guard;
use crate::tools::{self, ToolContext};

use super::message_codec::image_header;

/// One persistent [`ToolContext`] behind a mutex: read-state, cwd and jobs
/// stay session-persistent across calls, exactly like the legacy worker.
pub struct DispatchToolExecutor {
    context: Mutex<ToolContext>,
}

impl DispatchToolExecutor {
    /// Build the executor over a fresh tool context for `config`.
    ///
    /// The fresh context has no Tor client and no MCP servers, because those are
    /// wired in by startup. Prefer [`Self::with_context`] whenever a context
    /// already exists.
    pub fn new(config: Config) -> Self {
        Self {
            context: Mutex::new(ToolContext::new(config)),
        }
    }

    /// Adopt a tool context the caller already owns and has already set up.
    ///
    /// Startup wires real resources into the context before any use case exists:
    /// the shared Tor client, the MCP servers, the cancel flag. Building a fresh
    /// context instead would drop all of them *silently* — tools would still run,
    /// but `internet` would find no tunnel and every MCP server would be absent,
    /// with nothing failing loudly enough to notice.
    pub fn with_context(context: ToolContext) -> Self {
        Self {
            context: Mutex::new(context),
        }
    }
}

impl ToolExecutor for DispatchToolExecutor {
    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<ToolResult, DomainError>> {
        Box::pin(async move {
            let wire: Value = serde_json::from_str(call.as_str()).map_err(|error| {
                port_error(
                    "tool_executor",
                    format!("tool call is not valid JSON: {error}"),
                )
            })?;
            let mut context = self.context.lock().await;
            context.set_cancel(cancel.shared().clone());
            let value = match tools::dispatch(&mut context, &wire).await {
                Ok(value) => value,
                // Tool contract: a failed tool never aborts the loop —
                // the failure becomes the result the model reads.
                //
                // `{:#}` renders the *whole* anyhow chain. `to_string()` returns
                // only the outermost context, so a fetch that died inside a TLS
                // handshake reported nothing but "fetching <url> through Tor" —
                // the one layer that never explains anything.
                Err(error) => json!({"ok": false, "error": format!("{error:#}")}),
            };
            Ok(tool_result(value))
        })
    }

    fn observe(&self, call: &ToolCall) -> ravyra_domain::turn::LoopObservation {
        loop_guard::observe_call_json(call.as_str())
    }
}

/// Reap everything the context holds: background jobs, the loopback relay,
/// the Tor client and the MCP servers.
///
/// This is the teardown half of the executor, and it exists because the port
/// used to have no way to express it: `execute` was the only door, so a path
/// routed through the root would leave spawned children unreaped and the relay
/// still listening. `ToolContext::shutdown` already orders that correctly
/// (relay before Tor, so no listener outlives its tunnel), so this delegates
/// rather than re-deriving it.
impl Shutdown for DispatchToolExecutor {
    fn shutdown<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let mut context = self.context.lock().await;
            context.shutdown().await;
        })
    }
}

/// Lift a generated image out of a dispatch value: base64 stays out of the
/// persisted `TOOL_RESULT` text, and the data URL plus sniffed header become
/// the `ImageRef` the domain prices by pixel dimensions without decoding.
fn tool_result(mut value: Value) -> ToolResult {
    let image = tools::take_tool_image(&mut value).map(|base64| {
        let url = format!("data:image/png;base64,{base64}");
        let header = image_header(&url);
        ImageRef { url, header }
    });
    ToolResult {
        json: value.to_string(),
        image,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona::Persona;
    use crate::settings::Settings;
    use crate::skills::SkillSet;
    use std::sync::Arc;

    /// A 1×1 PNG — enough bytes for the 24-byte header sniff without a real image.
    const TINY_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

    /// A throwaway config in a temp dir, mirroring `tools::test_tool_context`
    /// but yielding the `Config` the executor consumes.
    fn temp_config() -> (Config, std::path::PathBuf) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ravyra-executor-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            base_url: String::new(),
            model: String::new(),
            thinking: Default::default(),
            thinking_style: Default::default(),
            vision: Default::default(),
            model_supports_images: false,
            vision_probe: None,
            network: Default::default(),
            token_profile: Default::default(),
            api_key: None,
            workdir: dir.clone(),
            home: dir.clone(),
            initial_message: None,
            settings: Settings::default(),
            persona: Persona::default(),
            skills: SkillSet::default(),
        };
        (config, dir)
    }

    /// `RunTurn` classifies calls through `ToolExecutor::observe`. Feed that
    /// port into the domain guard to prove the two loops catch the same stalls:
    /// `jobs list` spam and reads widened with a growing `limit`.
    #[test]
    fn executor_observe_drives_the_domain_guard_on_both_stall_shapes() {
        use ravyra_domain::turn::{LoopGuard, LoopVerdict};

        let (config, dir) = temp_config();
        let executor = DispatchToolExecutor::new(config);
        let result_fingerprint = 42u64;

        let mut guard = LoopGuard::default();
        let list = ToolCall(r#"{"tool":"jobs","action":"list"}"#.to_string());
        let mut stopped = false;
        for _ in 0..8 {
            if matches!(
                guard.observe(&executor.observe(&list), result_fingerprint),
                LoopVerdict::Stop(_)
            ) {
                stopped = true;
            }
        }
        assert!(stopped, "an unchanged jobs list must trip the guard");
        assert!(
            executor
                .observe(&ToolCall(
                    r#"{"tool":"jobs","action":"poll","id":"1"}"#.to_string()
                ))
                .exempt,
            "jobs poll stays exempt"
        );

        let mut guard = LoopGuard::default();
        let mut warned = false;
        for limit in [40, 80, 120, 160] {
            let call = ToolCall(format!(
                r#"{{"tool":"read","file_path":"src/main.rs","limit":{limit}}}"#
            ));
            if matches!(
                guard.observe(&executor.observe(&call), result_fingerprint),
                LoopVerdict::Warn(_)
            ) {
                warned = true;
            }
        }
        assert!(
            warned,
            "widening the same read must not reset the run counter"
        );

        // Fail closed: garbage is not exempt.
        assert!(!executor.observe(&ToolCall("not json".to_string())).exempt);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_failed_tool_becomes_a_result_the_model_can_read() {
        let (config, dir) = temp_config();
        let executor = DispatchToolExecutor::new(config);
        let call = ToolCall(r#"{"tool":"readdir"}"#.to_string());
        let result = executor
            .execute(&call, CancelToken::new())
            .await
            .expect("a failed tool must not abort the loop");
        assert_eq!(result.image, None);
        assert!(result.json.contains("\"ok\":false"), "{}", result.json);
        assert!(result.json.contains("readdir"), "{}", result.json);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_working_call_returns_its_json() {
        let (config, dir) = temp_config();
        let executor = DispatchToolExecutor::new(config);
        let call = ToolCall(r#"{"tool":"jobs","action":"list"}"#.to_string());
        let result = executor
            .execute(&call, CancelToken::new())
            .await
            .expect("jobs list is side-effect free");
        assert!(result.json.contains("\"ok\":true"), "{}", result.json);
        assert!(result.json.contains("\"jobs\":[]"), "{}", result.json);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_unparseable_call_fails_as_a_port_error() {
        let (config, dir) = temp_config();
        let executor = DispatchToolExecutor::new(config);
        let error = executor
            .execute(&ToolCall("not json".to_string()), CancelToken::new())
            .await
            .expect_err("must fail closed");
        assert!(matches!(error, DomainError::Port { .. }), "{error:?}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Teardown must be reachable through the port, not by reaching into the
    /// adapter. Anything that holds an `Arc<dyn Shutdown>` — the composition
    /// root, a future supervisor — has to be able to reap this executor's jobs,
    /// relay, tunnel and MCP servers without naming the concrete type.
    #[tokio::test]
    async fn shutdown_is_reachable_through_the_port_and_is_idempotent() {
        let (config, dir) = temp_config();
        let executor: Arc<dyn Shutdown> = Arc::new(DispatchToolExecutor::new(config));
        // Twice on purpose: shutdown runs on every exit path, including the
        // error paths, so a second reach is normal rather than a bug.
        executor.shutdown().await;
        executor.shutdown().await;
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_generated_image_is_lifted_out_of_the_text() {
        let value = json!({"ok": true, "image": TINY_PNG_BASE64});
        let result = tool_result(value);
        let image = result.image.expect("image lifted");
        assert!(image.url.starts_with("data:image/png;base64,"));
        // The owner's contract: at least `want` bytes, signature leading —
        // chunked decoding may overshoot, exactly like legacy decode_header.
        assert!(image.header.len() >= 24, "{}", image.header.len());
        assert_eq!(&image.header[..8], &PNG_SIG);
        // Base64 never reaches the persisted result text.
        assert!(!result.json.contains("image"), "{}", result.json);
        assert!(result.json.contains("\"ok\":true"), "{}", result.json);
    }
}
