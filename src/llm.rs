//! Chat client over [scoville](https://crates.io/crates/scoville) — the common
//! AI-inference API.
//!
//! The transport belongs to scoville: request body, SSE decoding and provider
//! errors are its job. What stays here is the harness's own contract — the
//! tool-call text protocol below, the cancel and timeout bounds, and the
//! mapping from Ravyra's config onto a scoville `ChatRequest`.
//!
//! Two bounds scoville does not provide are enforced here instead, because a
//! wedged local server must never freeze a turn:
//!   * `RESPONSE_HEADER_TIMEOUT` wraps the whole `chat_stream` call — the
//!     provider's client bounds only the connect phase (10s, since alpha.3) and
//!     sets no overall deadline;
//!   * `STREAM_IDLE_TIMEOUT` bounds every individual stream event, raced
//!     against the cancel watcher so Esc works on a silent socket.

use anyhow::{Context, Result};
use futures_util::StreamExt;
use scoville::providers::{
    AnthropicConfig, AnthropicProvider, CopilotConfig, CopilotProvider, OpenAiCompatibleConfig,
    OpenAiCompatibleProvider, OpenRouterConfig, OpenRouterProvider,
};
use scoville::types::{ChatRequest, Content, ContentPart, Message, Reasoning, Role, StreamEvent};
use scoville::{AuthStatus, Client, LoginAction, LoginOptions, UsageCost};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// M12: these bounds are shared with the Tor HTTP stack through `crate::net`,
// so the two transports cannot drift apart on timeout policy.
use crate::net::{
    classify_status, MAX_REDIRECTS, METADATA_TIMEOUT, RESPONSE_HEADER_TIMEOUT, STREAM_IDLE_TIMEOUT,
};

/// Poll interval of the cancel watcher; bounds Esc latency against a silent
/// stream (the watcher is raced against every stream event).
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);

use crate::config::Config;
use crate::models::{normalize_base_url, ModelConfig, ProviderKind, ThinkingStyle};

/// Provider id used for the local OpenAI-compatible endpoint.
///
/// Only that one is ours to choose: scoville's hosted providers each hardcode
/// their own id, so the id actually registered is recorded on the client
/// instead of assumed to be a constant.
const LOCAL_PROVIDER_ID: &str = "ravyra";

/// Scoville-backed client for the configured inference endpoint.
pub struct LlmClient {
    inference: Client,
    config: Config,
    /// Id the currently registered provider sits under in `inference`.
    provider_id: String,
}

/// One assistant turn: either plain text content or a requested tool call.
#[derive(Clone, Debug)]
pub struct AssistantTurn {
    pub content: String,
    pub tool_call: Option<Value>,
    /// The server's own count of prompt tokens for the request that produced
    /// this turn, when it reported one (`None` for servers that omit `usage`).
    ///
    /// M11: this is the ground truth the token estimator calibrates against. A
    /// character heuristic can never see image tiles, chat-template overhead or
    /// a tokenizer's quirks; the server's count can.
    pub prompt_tokens: Option<usize>,
    /// Estimated USD cost of this call, priced by scoville's catalog (or a
    /// registered rate) from the response's own usage. `None` when the model
    /// is unpriced or the response carried no billable tokens.
    pub turn_cost: Option<UsageCost>,
}

impl LlmClient {
    pub fn new(config: Config) -> Self {
        let mut client = Self {
            inference: Client::new(),
            config,
            provider_id: String::new(),
        };
        client.register_provider();
        client
    }

    /// (Re)register the configured endpoint with scoville.
    ///
    /// Called on construction and whenever the model config changes, because
    /// the provider owns the base URL and cannot be edited in place.
    ///
    /// The provider kind decides which scoville provider gets built, because
    /// these are different wire protocols and not just different URLs: Anthropic
    /// wants `/v1/messages` with `x-api-key`, Copilot wants
    /// `Authorization: Token`, OpenRouter wants attribution headers. Sending an
    /// OpenAI-shaped body at any of them fails in a way that reads like a server
    /// problem rather than a misconfiguration.
    fn register_provider(&mut self) {
        // Copied out first: the arms below take `&mut self` to register.
        let kind = self.config.provider;
        let base_url = self.config.base_url.clone();
        let model = self.config.model.clone();
        let api_key = self.config.api_key.clone();

        let outcome = match kind {
            ProviderKind::OpenAiCompatible => {
                let mut config =
                    OpenAiCompatibleConfig::new(LOCAL_PROVIDER_ID, "Ravyra endpoint", base_url)
                        .with_default_model(model)
                        // The redirect budget is the *shared* one. Left unset, scoville
                        // follows reqwest's default of 10 hops while the Tor stack stops
                        // at 5 — so the same looping URL was "gives up" over here and
                        // "still working" over there. One number, two stacks.
                        .with_max_redirects(MAX_REDIRECTS);
                if let Some(key) = api_key {
                    config = config.with_api_key(key);
                }
                OpenAiCompatibleProvider::new(config).and_then(|p| self.register(p))
            }
            // `AnthropicConfig::default()` already picks up ANTHROPIC_API_KEY,
            // so an unset `api_key` here still means "let scoville find it".
            ProviderKind::Anthropic => {
                let mut config = AnthropicConfig::default()
                    .with_base_url(base_url)
                    .with_default_model(model);
                if let Some(key) = api_key {
                    config = config.with_api_key(key);
                }
                AnthropicProvider::new(config).and_then(|p| self.register(p))
            }
            ProviderKind::OpenRouter => {
                let mut config = OpenRouterConfig::default()
                    .with_base_url(base_url)
                    .with_default_model(model)
                    // OpenRouter asks for attribution so a key can be tied to an app.
                    .with_x_title("ravyra");
                if let Some(key) = api_key {
                    config = config.with_api_key(key);
                }
                OpenRouterProvider::new(config).and_then(|p| self.register(p))
            }
            // Ravyra owns the endpoint, so Copilot is used as the OpenAI-compatible
            // front: that honours both `base_url` and an explicit key. The CLI-driven
            // variant is a separate kind (`copilot_cli`) below, because the two
            // disagree about where the endpoint comes from.
            ProviderKind::Copilot => {
                CopilotProvider::new(CopilotConfig::openai_compatible(base_url, api_key))
                    .and_then(|p| self.register(p))
            }
            // Explicit opt-in to the vendor CLI's own credentials: `/login` runs
            // `copilot login` and imports the token, which is the one Copilot
            // setup where that command does something real instead of printing
            // an instruction. `base_url` and `api_key` deliberately do not
            // travel here — scoville takes both the endpoint and the credential
            // from the CLI, so passing them would imply a control this provider
            // does not actually have.
            ProviderKind::CopilotCli => {
                CopilotProvider::new(CopilotConfig::default().with_default_model(model))
                    .and_then(|p| self.register(p))
            }
        };

        // m6: building the provider can fail (its reqwest client), and a
        // degraded state nobody reports is indistinguishable from a working
        // one until the first turn dies with "provider not found". Say so.
        if let Err(err) = outcome {
            // Forget the id as well: scoville keeps the previously registered
            // provider and still treats it as default, so a failed switch would
            // otherwise keep answering from the endpoint the user just left.
            self.provider_id.clear();
            crate::notify::note(format!(
                "inference provider could not be built: {err}. Chat will not work until the endpoint is reconfigured."
            ));
        }
    }

    /// Record the id under which `provider` registers, then hand it to the client.
    ///
    /// Every request has to be aimed at this id: it is `"ravyra"` for the local
    /// endpoint, but scoville's hosted providers each name themselves.
    ///
    /// This registers the provider for *auth* as well as inference, and that is
    /// the whole point of the bound. `register_provider` only fills scoville's
    /// inference map, which leaves its auth map empty — so `/login` would answer
    /// "provider does not expose login flow" for a provider that plainly does.
    /// `register_auth_provider` stores one `Arc` under both ids, which also means
    /// a credential imported by a login is visible to the very next request.
    fn register<P>(&mut self, provider: P) -> scoville::Result<()>
    where
        P: scoville::InferenceProvider + scoville::AuthProvider + 'static,
    {
        self.provider_id = provider.id().to_owned();
        self.inference.register_auth_provider(provider);
        Ok(())
    }

    /// The id a request has to be aimed at.
    ///
    /// Never `None` on purpose: scoville falls back to its *default* provider,
    /// which survives a failed re-registration, so asking for "the default" can
    /// reach an endpoint the user has already switched away from. An empty id
    /// means nothing is registered, and that has to be said out loud.
    fn active_provider(&self) -> Result<&str> {
        anyhow::ensure!(
            !self.provider_id.is_empty(),
            "no inference provider is registered — the last one failed to build, see the notification above"
        );
        Ok(self.provider_id.as_str())
    }

    /// Authentication state of the active provider.
    ///
    /// Never a guess: scoville reads the vendor's own credential sources (env
    /// var, CLI config, OAuth store) and reports expiry itself, so an expired
    /// subscription is distinguishable from a missing one instead of both
    /// surfacing as a 401 on the next turn.
    pub async fn auth_status(&self) -> Result<AuthStatus> {
        let id = self.active_provider()?;
        self.inference
            .auth_status(id)
            .await
            .with_context(|| format!("could not read auth status for '{id}'"))
    }

    /// Run the active provider's login flow.
    ///
    /// This *blocks*: scoville spawns the vendor CLI and then polls its
    /// credential store until the flow completes or the deadline passes (180s
    /// by default). It must therefore be driven from the worker task, never
    /// from the TUI thread, or the interface freezes for the whole flow.
    pub async fn login(&self, options: LoginOptions) -> Result<LoginAction> {
        let id = self.active_provider()?;
        self.inference
            .login(id, options)
            .await
            .with_context(|| format!("login failed for '{id}'"))
    }

    /// Clear the active provider's local credentials.
    pub async fn logout(&self) -> Result<()> {
        let id = self.active_provider()?;
        self.inference
            .logout(id)
            .await
            .with_context(|| format!("logout failed for '{id}'"))
    }

    /// Update the active model configuration.
    pub fn set_model_config(&mut self, cfg: &ModelConfig) {
        self.config.base_url = normalize_base_url(&cfg.base_url);
        self.config.model = cfg.model.trim().to_string();
        // Both decide which provider gets built, so they travel with the rest.
        self.config.provider = cfg.provider;
        self.config.api_key = cfg.api_key.clone();
        self.config.thinking = cfg.thinking;
        self.config.vision = cfg.vision;
        self.config.thinking_style = cfg.thinking_style;
        // A new model invalidates any earlier probe result; the worker
        // re-probes right after and refreshes via set_vision_probe.
        self.config.vision_probe = None;
        self.config.model_supports_images =
            crate::models::resolve_image_support(self.config.vision, None);
        // The provider carries the base URL and default model, so a change to
        // either has to be re-registered rather than patched in place.
        self.register_provider();
    }

    /// Record a fresh server probe for the current model and refresh the
    /// resolved image-support flag through the shared vision rule.
    pub fn set_vision_probe(&mut self, probe: Option<bool>) {
        self.config.vision_probe = probe;
        self.config.model_supports_images =
            crate::models::resolve_image_support(self.config.vision, probe);
    }

    /// Current model configuration.
    pub fn model_config(&self) -> ModelConfig {
        self.config.model_config()
    }

    /// Fetch the server's model catalog as the raw `/models` entries.
    ///
    /// Ravyra's capability rules read provider-specific fields that scoville's
    /// `ModelInfo` does not model (Strata's `architecture.modalities`,
    /// llama.cpp's `context_length`), so the raw entries are kept and re-wrapped
    /// into the shape those rules already parse. Dropping them here would mean
    /// losing vision auto-detect and context-window discovery.
    ///
    /// m1: bounded by `METADATA_TIMEOUT` and raced against Esc, so a wedged
    /// server cannot outlive the cancel key.
    async fn model_catalog(&self, cancel: &AtomicBool) -> Result<Vec<Value>> {
        let models = tokio::select! {
            _ = wait_for_cancel(cancel) => anyhow::bail!("cancelled while listing models"),
            result = tokio::time::timeout(
                METADATA_TIMEOUT,
                self.inference.list_models(Some(self.active_provider()?)),
            ) => result,
        }
        .context("requesting /models")?
        .context("reading /models response")?;
        Ok(models
            .iter()
            .filter_map(|model| model.raw.clone())
            .collect())
    }

    /// Best-effort lookup of the server-reported context window for the
    /// configured model, via the OpenAI-compatible `GET /models` endpoint.
    /// Returns `None` on any error or missing metadata.
    pub async fn fetch_context_window(&self) -> Option<usize> {
        let never = AtomicBool::new(false);
        let catalog = self.model_catalog(&never).await.ok()?;
        parse_context_window(&catalog_body(&catalog), &self.config.model)
    }

    /// Fetch available model ids from the server (`GET /models`).
    ///
    /// Takes the cancel flag so a wedged server cannot outlive Esc (m1).
    pub async fn fetch_models(&self, cancel: &AtomicBool) -> Result<Vec<String>> {
        let catalog = self.model_catalog(cancel).await?;
        let mut models = catalog
            .iter()
            .filter_map(|m| m["id"].as_str().map(str::to_string))
            .collect::<Vec<_>>();
        models.sort();
        models.dedup();
        Ok(models)
    }

    /// Best-effort probe: does the configured model advertise image/vision input?
    /// Returns `None` when the server does not expose enough metadata.
    pub async fn fetch_model_supports_images(&self) -> Option<bool> {
        let never = AtomicBool::new(false);
        let catalog = self.model_catalog(&never).await.ok()?;
        parse_model_supports_images(&catalog_body(&catalog), &self.config.model)
    }

    /// Buffered chat: send messages, return the complete assistant turn.
    pub async fn chat(&self, messages: &[Value], cancel: &AtomicBool) -> Result<AssistantTurn> {
        self.chat_stream(messages, cancel, |_| {}).await
    }

    /// Streaming chat: invoke `on_delta` for every content token as it
    /// arrives, then return the complete assistant turn. Stops early (with
    /// whatever arrived so far) when `cancel` is set — the cancel watcher is
    /// raced against every stream event, so Esc works even while the socket is
    /// silent. Fails loudly if the server stops sending events for
    /// `STREAM_IDLE_TIMEOUT`. Generic over the callback so the returned
    /// future stays `Send` when the closure is.
    pub async fn chat_stream<F>(
        &self,
        messages: &[Value],
        cancel: &AtomicBool,
        mut on_delta: F,
    ) -> Result<AssistantTurn>
    where
        F: FnMut(&str) + Send,
    {
        let request = self.build_request(messages);
        // RESPONSE_HEADER_TIMEOUT bounds the whole call. scoville's client bounds
        // the connect phase (10s) but sets no overall deadline, so a server that
        // answers headers and then wedges would hang the turn without this.
        let mut stream = tokio::time::timeout(
            RESPONSE_HEADER_TIMEOUT,
            self.inference
                .chat_stream(Some(self.active_provider()?), request),
        )
        .await
        .context(format!(
            "server did not answer chat/completions within {}s — is the model or server wedged?",
            RESPONSE_HEADER_TIMEOUT.as_secs()
        ))?
        .map_err(map_scoville_error)?;

        let mut full = String::new();
        let mut reasoning_open = false;
        // alpha.7: the final response carries the provider's own usage; the
        // turn's cost is priced from it and reported out (the session ledger
        // lives on the worker, which owns session scope).
        // M11: the server's own prompt-token count, when it reports one.
        let mut prompt_tokens = None;
        let mut turn_cost = None;

        loop {
            // Race the cancel watcher against one event: Esc breaks out even
            // when the socket has gone silent, and a genuinely dead connection
            // surfaces as an error instead of an infinite hang.
            let next = tokio::select! {
                _ = wait_for_cancel(cancel) => break,
                event = tokio::time::timeout(STREAM_IDLE_TIMEOUT, stream.next()) => event,
            };
            match next {
                Err(_elapsed) => anyhow::bail!(
                    "LLM server went silent for {}s mid-stream — the connection is dead. \
                     Check the server (is the model still loaded?) and retry.",
                    STREAM_IDLE_TIMEOUT.as_secs()
                ),
                Ok(None) => break, // stream ended (EOF)
                Ok(Some(event)) => match event.map_err(map_scoville_error)? {
                    StreamEvent::ReasoningDelta { delta } => {
                        open_reasoning(&mut full, &mut reasoning_open, &mut on_delta);
                        on_delta(&delta);
                        full.push_str(&delta);
                    }
                    StreamEvent::TextDelta { delta } => {
                        close_reasoning(&mut full, &mut reasoning_open, &mut on_delta);
                        on_delta(&delta);
                        full.push_str(&delta);
                    }
                    // M11: scoville hands over the *raw* usage object here, so
                    // Ravyra's own `parse_prompt_tokens` reads it — that rule
                    // knows five spellings (`input_tokens`,
                    // `prompt_eval_count`, …) where scoville's narrower one
                    // knows only `prompt_tokens`. Ollama-shaped servers would
                    // otherwise report nothing and the estimator would fall
                    // back to guessing.
                    StreamEvent::Metadata { value } => {
                        prompt_tokens =
                            crate::tokens::parse_prompt_tokens(&value).or(prompt_tokens);
                    }
                    // Ravyra speaks tool calls as text (see `extract_tool_call`),
                    // so native tool-call deltas are not part of this protocol.
                    StreamEvent::ToolCallDelta { .. } => {}
                    StreamEvent::Done { response } => {
                        turn_cost = self.inference.estimate_cost(&response);
                    }
                    StreamEvent::Error { message } => {
                        anyhow::bail!("LLM server error: {message}");
                    }
                },
            }
        }
        if reasoning_open {
            let tag = "</thinking>";
            on_delta(tag);
            full.push_str(tag);
        }

        Ok(AssistantTurn {
            tool_call: extract_tool_call(&full),
            content: full,
            prompt_tokens,
            turn_cost,
        })
    }

    /// Build the scoville request for this turn.
    fn build_request(&self, messages: &[Value]) -> ChatRequest {
        let request = ChatRequest::new(messages.iter().map(message_from_value).collect())
            .model(self.config.model.clone())
            .temperature(0.7);
        self.with_thinking(request)
    }

    /// Attach the reasoning request in the one shape the backend expects.
    ///
    /// M10: this used to set `reasoning_effort`, a nested `reasoning` object
    /// *and* llama.cpp's `chat_template_kwargs` in the same request. Any server
    /// that validates its body rejects that outright — the opposite of
    /// "compatible". The style is explicit (`thinking_style` in `models.yaml`),
    /// and `ThinkingStyle::None` sends nothing at all.
    fn with_thinking(&self, request: ChatRequest) -> ChatRequest {
        let Some(effort) = self.config.thinking.reasoning_effort() else {
            return request;
        };
        match self.config.thinking_style {
            ThinkingStyle::None => request,
            // scoville maps an effort onto the wire itself. Ravyra's `max`
            // (ExtraHigh) has no scoville variant, so it goes through the
            // passthrough rather than being rounded down to `high` and
            // silently thinking less than asked.
            ThinkingStyle::OpenAi => match reasoning_effort(effort) {
                Some(effort) => request.reasoning(Reasoning::with_effort(effort)),
                None => request.extra("reasoning_effort", json!(effort)),
            },
            ThinkingStyle::Nested => request.extra("reasoning", json!({ "effort": effort })),
            ThinkingStyle::ChatTemplate => {
                request.extra("chat_template_kwargs", json!({ "enable_thinking": true }))
            }
        }
    }
}

/// Wrap raw `/models` entries into the `data` array shape the capability rules
/// in this module parse.
fn catalog_body(entries: &[Value]) -> Value {
    json!({ "data": entries })
}

/// Translate a scoville error into the harness's error text.
///
/// M12: the verdict comes from the shared status rule, so the message says
/// whether *our* request was refused or the endpoint is simply broken — the two
/// need different reactions from the user.
fn map_scoville_error(err: scoville::Error) -> anyhow::Error {
    match err {
        scoville::Error::Provider {
            status, message, ..
        } => {
            let verdict = classify_status(status);
            anyhow::anyhow!(
                "LLM server error {status} — {phrase}: {message}",
                phrase = verdict.phrase()
            )
        }
        other => anyhow::anyhow!(other),
    }
}

/// Map Ravyra's effort spelling onto scoville's `ReasoningEffort`.
///
/// `None` for Ravyra's `max` (ExtraHigh), which scoville has no variant for.
/// The caller sends that through the passthrough rather than rounding it down
/// to `high` and silently thinking less than asked.
fn reasoning_effort(effort: &str) -> Option<scoville::types::ReasoningEffort> {
    use scoville::types::ReasoningEffort;
    match effort {
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        _ => None,
    }
}

/// Convert one OpenAI-shaped message into scoville's `Message`.
///
/// The conversion is faithful for the shapes this harness produces — plain
/// text, and the `image_url` parts the vision tool builds — because scoville
/// re-serializes on the way out. A part shape it cannot represent is kept as
/// JSON rather than dropped: a degraded payload is recoverable, a silently
/// missing turn is not.
fn message_from_value(message: &Value) -> Message {
    let role = match message["role"].as_str() {
        Some("system") => Role::System,
        Some("assistant") => Role::Assistant,
        Some("tool") => Role::Tool,
        _ => Role::User,
    };
    let mut out = Message::new(role, Content::Text(String::new()));
    out.content = content_from_value(&message["content"]);
    if let Some(id) = message["tool_call_id"].as_str() {
        out.tool_call_id = Some(id.to_string());
    }
    if let Some(name) = message["name"].as_str() {
        out.name = Some(name.to_string());
    }
    out
}

/// Convert OpenAI-shaped content (a string, or an array of typed parts) into
/// scoville's `Content`.
fn content_from_value(content: &Value) -> Content {
    match content {
        Value::String(text) => Content::Text(text.clone()),
        Value::Array(parts) => {
            let mut out = Vec::with_capacity(parts.len());
            for part in parts {
                match part["type"].as_str() {
                    Some("text") => out.push(ContentPart::Text {
                        text: part["text"].as_str().unwrap_or_default().to_string(),
                    }),
                    Some("image_url") => out.push(ContentPart::ImageUrl {
                        url: part["image_url"]["url"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                    }),
                    // No OpenAI-native slot for this shape: keep the payload so
                    // it is degraded, not dropped.
                    _ => out.push(ContentPart::Json {
                        value: part.clone(),
                    }),
                }
            }
            Content::Parts(out)
        }
        // An assistant message carrying only tool calls has null content; an
        // empty string round-trips, the literal "null" would not.
        Value::Null => Content::Text(String::new()),
        other => Content::Text(other.to_string()),
    }
}

/// Open the reasoning span on first thought, closing any previous one.
fn open_reasoning<F: FnMut(&str)>(full: &mut String, reasoning_open: &mut bool, on_delta: &mut F) {
    if *reasoning_open {
        return;
    }
    *reasoning_open = true;
    let tag = "<thinking>";
    on_delta(tag);
    full.push_str(tag);
}

/// Close the reasoning span when the answer starts.
fn close_reasoning<F: FnMut(&str)>(full: &mut String, reasoning_open: &mut bool, on_delta: &mut F) {
    if !*reasoning_open {
        return;
    }
    *reasoning_open = false;
    let tag = "</thinking>";
    on_delta(tag);
    full.push_str(tag);
}

/// Resolve when `cancel` is set. An `AtomicBool` can only be *polled*, so
/// this bridges it into a future `tokio::select!` can race against the
/// stream — the difference between "Esc works" and "Esc is ignored while a
/// hung socket swallows the turn".
pub(crate) async fn wait_for_cancel(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
    }
}

/// Best-effort: infer whether a model supports image/vision inputs from /models metadata.
///
/// M4: the entry must be the configured model. Falling back to `data.first()`
/// lets a typo or stale alias borrow vision from an unrelated model, which
/// advertises `view_image` and sends image payloads a text-only endpoint
/// rejects. The single-entry exception mirrors `parse_context_window`; explicit
/// `VisionMode::On/Off` stays the override path.
fn parse_model_supports_images(body: &Value, model: &str) -> Option<bool> {
    let data = body["data"].as_array()?;
    let entry = match data.iter().find(|m| m["id"].as_str() == Some(model)) {
        Some(entry) => entry,
        None if data.len() == 1 => data.first()?,
        None => return None,
    };

    for key in [
        "supports_vision",
        "vision",
        "image_input",
        "supports_images",
        "multimodal",
    ] {
        if let Some(v) = entry.get(key).and_then(Value::as_bool) {
            return Some(v);
        }
    }
    for path in [
        "/capabilities/vision",
        "/capabilities/image",
        "/capabilities/input/image",
        "/capabilities/multimodal",
        "/meta/vision",
        "/metadata/vision",
    ] {
        if let Some(v) = entry.pointer(path).and_then(Value::as_bool) {
            return Some(v);
        }
    }
    if let Some(mods) = entry.get("modalities").and_then(Value::as_array) {
        let has_image = mods.iter().any(|m| {
            m.as_str().is_some_and(|s| {
                let s = s.to_ascii_lowercase();
                s.contains("image") || s.contains("vision")
            })
        });
        if has_image {
            return Some(true);
        }
    }
    if let Some(mods) = entry
        .pointer("/architecture/input_modalities")
        .and_then(Value::as_array)
    {
        let has_image = mods
            .iter()
            .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("image")));
        if has_image {
            return Some(true);
        }
    }
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(model)
        .to_ascii_lowercase();
    let hint = [
        "vision",
        "-vl",
        "_vl",
        "vl-",
        "llava",
        "pixtral",
        "minicpm-v",
        "moondream",
        "qwen2-vl",
        "qwen2.5-vl",
        "qwen-vl",
        "gemma-3",
        "idefics",
        "internvl",
    ]
    .iter()
    .any(|k| id.contains(k));
    if hint {
        return Some(true);
    }
    None
}

/// Pull the context length out of a `/models` response body. Looks up the
/// configured model in `data[]` and tries the field names seen across
/// OpenAI-compatible servers (vLLM, llama.cpp, LM Studio). If the configured
/// id is absent, a lone advertised model is assumed to be the one in use —
/// borrowing a context window from an unrelated entry is worse than falling
/// back to the conservative default.
fn parse_context_window(body: &Value, model: &str) -> Option<usize> {
    let data = body["data"].as_array()?;
    let entry = match data.iter().find(|m| m["id"].as_str() == Some(model)) {
        Some(entry) => entry,
        None if data.len() == 1 => data.first()?,
        None => return None,
    };
    [
        "/context_length",
        "/max_model_len",
        "/max_context_length",
        "/meta/n_ctx",
        "/limit/context",
    ]
    .iter()
    .filter_map(|path| entry.pointer(path)?.as_u64())
    .find(|v| *v > 0)
    .and_then(|v| usize::try_from(v).ok())
}

/// The fence that opens a harness tool-call block.
const TOOL_FENCE: &str = "```tool";
/// Tag-style block markers some chat templates emit instead of the fence:
/// `<function=name><parameter=key>value</parameter>...</function>`.
const TAG_OPEN: &str = "<function=";
const TAG_CLOSE: &str = "</function>";
const PARAM_OPEN: &str = "<parameter=";
const PARAM_CLOSE: &str = "</parameter>";
/// Chat-template wrapper that encloses a tool call: `<tool_call>…`.
/// Some templates put the call inside as a `<function=…>` tag, others as a
/// raw JSON object; both shapes are recognised.
const WRAPPER_OPEN: &str = "<tool_call>";
const WRAPPER_CLOSE: &str = "</tool_call>";

/// The tool-call block formats the model may emit.
#[derive(Clone, Copy, PartialEq)]
enum ToolBlockKind {
    Fence,
    Tag,
    Wrapper,
}

impl ToolBlockKind {
    /// Text that opens a block of this kind.
    fn marker(self) -> &'static str {
        match self {
            Self::Fence => TOOL_FENCE,
            Self::Tag => TAG_OPEN,
            Self::Wrapper => WRAPPER_OPEN,
        }
    }

    /// Text that closes a block of this kind.
    fn closer(self) -> &'static str {
        match self {
            Self::Fence => "```",
            Self::Tag => TAG_CLOSE,
            Self::Wrapper => WRAPPER_CLOSE,
        }
    }
}

/// Locate the earliest tool-call block in `content`: its byte offset and
/// format. `None` when the text holds no block opening.
fn locate_tool_block(content: &str) -> Option<(usize, ToolBlockKind)> {
    let candidates = [
        content
            .find(TOOL_FENCE)
            .map(|pos| (pos, ToolBlockKind::Fence)),
        content.find(TAG_OPEN).map(|pos| (pos, ToolBlockKind::Tag)),
        content
            .find(WRAPPER_OPEN)
            .map(|pos| (pos, ToolBlockKind::Wrapper)),
    ];
    candidates.into_iter().flatten().min_by_key(|(pos, _)| *pos)
}

/// Byte offset in `after_marker` (the text right after a block's opening
/// marker) where a block of `kind` ends — just past its closer — or `None`
/// when the block never closes. For fence blocks the closer is searched only
/// after the end of the balanced JSON object, so literal ``` fences inside
/// string values (e.g. markdown file content) do not end the block early.
fn block_body_end(after_marker: &str, kind: ToolBlockKind) -> Option<usize> {
    let closer = kind.closer();
    let search_from = match kind {
        ToolBlockKind::Fence => json_object_span(after_marker)
            .map(|(_, end)| end + 1)
            .unwrap_or(0),
        _ => 0,
    };
    after_marker[search_from..]
        .find(closer)
        .map(|rel| search_from + rel + closer.len())
}

/// Remove every tool-call block (fence or tag style, closed or still
/// streaming), keeping only visible prose. An unclosed block at the end is
/// dropped entirely so partial payloads never reach the transcript.
pub fn text_without_tool_call(content: &str) -> String {
    let mut result = String::new();
    let mut rest = content;
    while let Some((start, kind)) = locate_tool_block(rest) {
        result.push_str(&rest[..start]);
        let after_marker = &rest[start + kind.marker().len()..];
        rest = match block_body_end(after_marker, kind) {
            Some(end) => &after_marker[end..],
            None => "",
        };
    }
    result.push_str(rest);
    result.trim().to_string()
}

/// Strip `<thinking>...</thinking>` blocks from model output.
pub fn text_without_thinking(content: &str) -> String {
    let mut result = String::new();
    let mut rest = content;
    const OPEN: &str = "<thinking>";
    const CLOSE: &str = "</thinking>";
    while let Some(start) = rest.to_ascii_lowercase().find(OPEN) {
        result.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len()..];
        if let Some(end) = after.to_ascii_lowercase().find(CLOSE) {
            rest = &after[end + CLOSE.len()..];
        } else {
            // Unclosed thinking block at the tail: drop it.
            rest = "";
            break;
        }
    }
    result.push_str(rest);
    result.trim().to_string()
}

/// Final user-visible answer text: no tool-call blocks, no thinking blocks.
pub fn visible_reply(content: &str) -> String {
    text_without_thinking(&text_without_tool_call(content))
}

/// A tool call as far as the live stream has revealed it.
pub struct LiveToolCall {
    /// Tool name, or `"?"` while not yet parseable.
    pub tool: String,
    /// One-line, truncated view of the arguments received so far.
    pub args_preview: String,
}

/// True when the text contains any tool-call block marker (closed or not).
pub fn has_tool_block(content: &str) -> bool {
    locate_tool_block(content).is_some()
}

/// Split streaming text into prose (tool blocks removed) and the body of the
/// first tool block — partial while still streaming, complete once the block
/// closed. Returns `(prose, Some(body))` when a block is present. Tag-style
/// bodies keep their `<function=name>` header so the live card can name the
/// tool; fence bodies start after the opening fence.
pub fn split_tool_block(content: &str) -> (String, Option<String>) {
    let Some((start, kind)) = locate_tool_block(content) else {
        return (content.to_string(), None);
    };
    let body_start = match kind {
        ToolBlockKind::Fence => start + TOOL_FENCE.len(),
        ToolBlockKind::Tag => start,
        // The wrapper is a container, not a header: the body is whatever
        // sits between the wrapper tags (an inner function tag or raw JSON).
        ToolBlockKind::Wrapper => start + WRAPPER_OPEN.len(),
    };
    let after_marker = &content[body_start..];
    let (body, tail) = match block_body_end(after_marker, kind) {
        Some(end) => (
            &after_marker[..end - kind.closer().len()],
            &after_marker[end..],
        ),
        None => (after_marker, ""),
    };
    // A later block in the same message keeps streaming; strip it too.
    let prose = text_without_tool_call(&format!("{}{}", &content[..start], tail));
    (prose, Some(body.trim().to_string()))
}

/// Best-effort view of a (possibly partial) tool-block body: the tool name
/// and a one-line argument preview for the live card template.
pub fn salvage_live_tool_call(body: &str) -> LiveToolCall {
    if let Some(tag_body) = body.strip_prefix(TAG_OPEN) {
        return salvage_tag_tool_call(tag_body);
    }
    if let Ok(value) = serde_json::from_str::<Value>(body.trim()) {
        let tool = value
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let args_preview = tool_args_summary(&tool, &pairs_from_value(&value));
        return LiveToolCall { tool, args_preview };
    }
    let tool = salvage_tool_name(body);
    let pairs = salvage_partial_args(body);
    if pairs.is_empty() {
        // No complete pair yet: show a bounded raw view so the user sees
        // something is arriving instead of an empty card.
        return LiveToolCall {
            tool,
            args_preview: one_line_truncated(body.trim(), 72),
        };
    }
    let args_preview = tool_args_summary(&tool, &pairs);
    LiveToolCall { tool, args_preview }
}

/// Recover complete `"key": value` pairs from a partial JSON object body.
/// A pair counts only when both key and value are fully received; a trailing
/// half-written pair is ignored so the live preview never shows half a string.
fn salvage_partial_args(body: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut rest = body;
    while let Some(key_start) = rest.find('\"') {
        let (key, after_key) = match json_string(&rest[key_start..]) {
            Some((key, after)) => (key, after),
            None => break, // unterminated key: nothing more is complete
        };
        rest = after_key.trim_start();
        let Some(value_start) = rest.strip_prefix(':') else {
            break;
        };
        let value = value_start.trim_start();
        let (text, after_value) = match json_string(value) {
            Some((text, after)) => (text, after),
            // Non-string values (number/bool/null/object) run to the next
            // top-level comma or closing brace.
            None => match value.find([',', '}']) {
                Some(end) => (value[..end].trim().to_string(), &value[end..]),
                None => break,
            },
        };
        if key != "tool" {
            pairs.push((key, text));
        }
        rest = after_value;
    }
    pairs
}

/// Read one quoted JSON string from the front of `text` (the opening quote
/// is part of `text`), honouring backslash escapes. `None` if `text` does
/// not start with a quote or the string never closes.
fn json_string(text: &str) -> Option<(String, &str)> {
    let rest = text.strip_prefix('\"')?;
    let mut unescaped = String::new();
    let mut prev_was_backslash = false;
    for (idx, ch) in rest.char_indices() {
        if prev_was_backslash {
            prev_was_backslash = false;
            unescaped.push(ch);
            continue;
        }
        match ch {
            '\\' => prev_was_backslash = true,
            '\"' => return Some((unescaped, &rest[idx + 1..])),
            _ => unescaped.push(ch),
        }
    }
    None
}

/// Live view of a partial tag-style body (the `<function=` header is already
/// stripped): the tool name plus every fully-received parameter. Two body
/// shapes are understood: `<parameter=key>value</parameter>` pairs and a raw
/// JSON object (the Qwen wrapper style, whose header name is often the
/// generic `tool` — then the JSON's own `tool` name wins).
fn salvage_tag_tool_call(body: &str) -> LiveToolCall {
    let mut tool = match body.find('>') {
        Some(end) => body[..end].trim().to_string(),
        None => "?".to_string(),
    };
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut rest = body;
    while let Some(open) = rest.find(PARAM_OPEN) {
        rest = &rest[open + PARAM_OPEN.len()..];
        let Some(key_end) = rest.find('>') else { break };
        let key = rest[..key_end].trim();
        rest = &rest[key_end + 1..];
        let Some(close) = rest.find(PARAM_CLOSE) else {
            break;
        };
        pairs.push((key.to_string(), rest[..close].trim().to_string()));
        rest = &rest[close + PARAM_CLOSE.len()..];
    }
    if pairs.is_empty() {
        // No parameter tags: try a raw-JSON body instead, complete or partial.
        if let Some(json_start) = body.find('{') {
            let json_tail = &body[json_start..];
            if let Some(object) = json_object_in(json_tail) {
                if let Ok(value) = serde_json::from_str::<Value>(object) {
                    if let Some(name) = value.get("tool").and_then(Value::as_str) {
                        tool = name.to_string();
                    }
                    pairs = pairs_from_value(&value);
                }
            }
            if pairs.is_empty() {
                let salvaged_tool = salvage_tool_name(json_tail);
                if salvaged_tool != "?" {
                    tool = salvaged_tool;
                }
                pairs = salvage_partial_args(json_tail);
            }
        }
    }
    let args_preview = if pairs.is_empty() {
        one_line_truncated(body.trim(), 72)
    } else {
        tool_args_summary(&tool, &pairs)
    };
    LiveToolCall { tool, args_preview }
}

/// Pull `"tool": "name"` out of partial JSON without a full parse.
fn salvage_tool_name(body: &str) -> String {
    let Some(key_pos) = body.find("\"tool\"") else {
        return "?".to_string();
    };
    let after_key = &body[key_pos + 6..];
    let Some(open_rel) = after_key.find('\"') else {
        return "?".to_string();
    };
    let quoted = &after_key[open_rel + 1..];
    let close = quoted.find('\"').unwrap_or(quoted.len());
    quoted[..close].to_string()
}

/// One-line argument summary for a tool card, shared by the live streaming
/// card and the finished card. `write`/`edit` carry file bodies, so their
/// card shows only the target path plus a size receipt for the hidden
/// payload — the transcript never dumps file content into the chat.
/// Every other tool keeps truncated `key=value` pairs.
pub fn tool_args_summary(tool: &str, pairs: &[(String, String)]) -> String {
    let find = |key: &str| {
        pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    match tool {
        "write" => match (find("file_path"), find("content")) {
            (Some(path), Some(content)) => format!("{path} · {}", human_size(content.len())),
            (Some(path), None) => path.to_string(),
            (None, _) => "?".to_string(),
        },
        "edit" => find("file_path").unwrap_or("?").to_string(),
        _ => {
            let rendered: Vec<String> = pairs
                .iter()
                .map(|(key, value)| format!("{key}={}", one_line_truncated(value, 48)))
                .collect();
            one_line_truncated(&rendered.join(", "), 120)
        }
    }
}

/// Argument summary straight from a complete tool-call JSON object.
pub fn tool_args_summary_of(call: &Value) -> String {
    let tool = call.get("tool").and_then(Value::as_str).unwrap_or("?");
    tool_args_summary(tool, &pairs_from_value(call))
}

/// Stringified `key=value` pairs of a tool-call JSON object, minus the
/// `tool` key itself.
fn pairs_from_value(value: &Value) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    if let Some(object) = value.as_object() {
        for (key, val) in object {
            if key == "tool" {
                continue;
            }
            let text = match val {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            pairs.push((key.clone(), text));
        }
    }
    pairs
}

/// Human-readable byte size for the card receipt (`12.4 KB`).
pub fn human_size(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Collapse to one line and truncate with an ellipsis past `max` chars.
fn one_line_truncated(text: &str, max: usize) -> String {
    let collapsed = text.replace('\n', " ");
    if collapsed.chars().count() <= max {
        return collapsed;
    }
    let preview: String = collapsed.chars().take(max.saturating_sub(1)).collect();
    format!("{preview}…")
}

/// Pull the first tool-call block out of the model output, in any of the
/// three formats the model may emit: a ```tool {...}``` JSON fence
/// (preferred), a `<function=name>…</function>` tag block, or a
/// `<tool_call>{…} wrapper around a raw JSON object. All failing (or only partial
/// blocks present) yields `None`.
fn extract_tool_call(content: &str) -> Option<Value> {
    // Scan every fence, not just the first: prose may quote an example tool
    // block before the real call, and a quoted example is usually not a valid
    // call. The first fence that parses into a real call wins.
    let mut from = 0usize;
    while let Some(found) = content[from..].find(TOOL_FENCE) {
        let body = &content[from + found + TOOL_FENCE.len()..];
        let after_marker = from + found + TOOL_FENCE.len();
        let Some(closer) = body.find("```") else {
            break;
        };
        from = after_marker + closer;
        // Prefer the balanced-object scan: the JSON string values may contain
        // literal ``` fences (writing markdown files), which would otherwise
        // truncate the block at the first inner fence.
        if let Some(object) = json_object_in(body) {
            if let Some(value) = parse_lenient_json(object) {
                if is_tool_call(&value) {
                    return Some(value);
                }
            }
        }
        // Fallback for bodies without a closed object: strict region up to the
        // next fence (covers trailing text between object and closer).
        if let Some(value) = parse_lenient_json(body[..closer].trim()) {
            if is_tool_call(&value) {
                return Some(value);
            }
        }
    }
    extract_tag_tool_call(content).or_else(|| extract_wrapper_tool_call(content))
}

/// True when a parsed value names a tool this harness actually implements, so
/// a quoted example fence in prose is skipped instead of failing the whole
/// turn. Checking the *name* against the registry — not merely that a `tool`
/// key exists — is what lets the real call further down win: an example
/// quoting a made-up name is prose, not a call.
fn is_tool_call(value: &Value) -> bool {
    value
        .get("tool")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty() && crate::tools::is_known_tool(name))
}

/// Parse JSON tolerating raw control characters (literal newlines/tabs) inside
/// string values — a common model deviation when embedding multi-line file
/// content. Strict parse first; on failure, escape the raw control bytes and
/// retry. `None` only when the text is genuinely not a JSON object.
fn parse_lenient_json(text: &str) -> Option<Value> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Some(value);
    }
    let repaired = escape_control_chars_in_strings(text);
    serde_json::from_str::<Value>(&repaired).ok()
}

/// Rewrite raw control characters (bytes < 0x20) inside JSON string literals
/// as their escape sequences, leaving everything outside strings untouched.
fn escape_control_chars_in_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            out.push(ch);
            continue;
        }
        match ch {
            '\\' if in_string => {
                escaped = true;
                out.push(ch);
            }
            '"' => {
                in_string = !in_string;
                out.push(ch);
            }
            c if in_string && (c as u32) < 0x20 => {
                for byte in escape_replacement(c).as_bytes() {
                    out.push(*byte as char);
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// JSON escape text for one raw control character.
fn escape_replacement(c: char) -> String {
    match c {
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        other => format!("\\u{:04x}", other as u32),
    }
}

/// Parse a complete tag-style block into the harness tool-call JSON shape.
/// Fail-closed: no block, no closing tag or a missing name yields `None`.
/// Malformed inner parameters are skipped, not fatal — the tool call itself
/// is still recoverable. Two body shapes are understood: `<parameter=key>`
/// pairs and a raw JSON object (some templates wrap the JSON in a generic
/// `<function=tool>` tag, in which case the object's own `tool` name wins).
fn extract_tag_tool_call(content: &str) -> Option<Value> {
    let start = content.find(TAG_OPEN)?;
    let after_marker = &content[start + TAG_OPEN.len()..];
    let name_end = after_marker.find('>')?;
    let name = after_marker[..name_end].trim();
    if name.is_empty() {
        return None;
    }
    let after_name = &after_marker[name_end + 1..];
    let close = after_name.find(TAG_CLOSE)?;
    let inner = &after_name[..close];
    if inner.contains(PARAM_OPEN) {
        return Some(call_from_tag_parameters(name, inner));
    }
    // Raw-JSON body: the object may carry the real tool name itself.
    if let Some(object) = json_object_in(inner) {
        if let Some(mut value) = parse_lenient_json(object) {
            if value.get("tool").and_then(Value::as_str).is_none() {
                value["tool"] = json!(name);
            }
            return Some(value);
        }
    }
    // Neither body style parseable: the name alone still dispatches, so the
    // tool itself reports the missing arguments (errors are prompts).
    Some(json!({"tool": name}))
}

/// Assemble the tool-call JSON from a `<parameter=key>value</parameter>`
/// body. A malformed parameter ends the loop; the call survives it.
fn call_from_tag_parameters(name: &str, inner: &str) -> Value {
    let mut call = json!({"tool": name});
    let mut rest = inner;
    while let Some(open) = rest.find(PARAM_OPEN) {
        rest = &rest[open + PARAM_OPEN.len()..];
        let Some(key_end) = rest.find('>') else { break };
        let key = rest[..key_end].trim();
        rest = &rest[key_end + 1..];
        let Some(param_close) = rest.find(PARAM_CLOSE) else {
            break;
        };
        if !key.is_empty() {
            call[key] = json!(rest[..param_close].trim());
        }
        rest = &rest[param_close + PARAM_CLOSE.len()..];
    }
    call
}

/// Parse a `<tool_call>{…}  wrapper whose body is a raw JSON object
/// (no inner `<function=` tag — that shape is handled by
/// [`extract_tag_tool_call`], which runs first). Fail-closed: a body without
/// a parseable object carrying a `tool` name yields `None`.
fn extract_wrapper_tool_call(content: &str) -> Option<Value> {
    let start = content.find(WRAPPER_OPEN)?;
    let after_open = &content[start + WRAPPER_OPEN.len()..];
    let end = after_open.find(WRAPPER_CLOSE)?;
    let object = json_object_in(after_open[..end].trim())?;
    let value = parse_lenient_json(object)?;
    value.get("tool").and_then(Value::as_str)?;
    Some(value)
}

/// Byte offsets `(start, end_inclusive)` of the first balanced `{…}` JSON
/// object in `text`, honouring string literals and backslash escapes.
/// `None` when no object closes (e.g. a half-streamed payload). Byte scanning
/// is safe: the JSON structural bytes `{`, `}` and `"` never appear inside
/// multi-byte UTF-8 sequences.
fn json_object_span(text: &str) -> Option<(usize, usize)> {
    let start = text.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &byte) in text.as_bytes().iter().enumerate().skip(start) {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'{' if !in_string => depth += 1,
            b'}' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some((start, idx));
                }
            }
            _ => {}
        }
    }
    None
}

/// Slice of the first balanced `{…}` JSON object in `text`. See
/// [`json_object_span`] for the scanning contract.
fn json_object_in(text: &str) -> Option<&str> {
    let (start, end) = json_object_span(text)?;
    Some(&text[start..=end])
}

#[cfg(test)]
mod tests {
    use super::MAX_REDIRECTS;
    use super::{
        close_reasoning, extract_tool_call, human_size, json_object_in, message_from_value,
        open_reasoning, parse_context_window, parse_model_supports_images, salvage_live_tool_call,
        split_tool_block, text_without_tool_call, tool_args_summary_of, Config, LlmClient,
        ProviderKind, WRAPPER_CLOSE, WRAPPER_OPEN,
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// The reasoning span opens once and closes when the answer starts, so the
    /// transcript and the streamed callback always agree.
    #[test]
    fn reasoning_span_opens_once_and_closes_on_the_answer() {
        let mut full = String::new();
        let mut open = false;
        let mut streamed = String::new();
        let mut emit = |piece: &str| streamed.push_str(piece);

        // Mirrors the stream fold: tags *and* content reach the callback.
        open_reasoning(&mut full, &mut open, &mut emit);
        open_reasoning(&mut full, &mut open, &mut emit); // no second tag
        emit("thought");
        full.push_str("thought");
        close_reasoning(&mut full, &mut open, &mut emit);
        emit("answer");
        full.push_str("answer");

        assert_eq!(full, "<thinking>thought</thinking>answer");
        assert_eq!(streamed, full, "the callback mirrors the transcript");
        assert!(!open);
    }

    #[test]
    fn closing_an_unopened_span_emits_nothing() {
        let mut full = String::new();
        let mut open = false;
        let mut streamed = String::new();
        close_reasoning(&mut full, &mut open, &mut |piece: &str| {
            streamed.push_str(piece)
        });
        assert_eq!(full, "");
        assert_eq!(streamed, "");
    }

    #[test]
    fn strips_every_closed_tool_block() {
        let content =
            "before ```tool {\"tool\":\"read\"}``` middle ```tool {\"tool\":\"bash\"}``` after";
        let prose = text_without_tool_call(content);
        assert!(prose.contains("before") && prose.contains("middle") && prose.contains("after"));
        assert!(!prose.contains("tool"));
    }

    #[test]
    fn strips_unclosed_trailing_tool_block() {
        let content = "prose ```tool {\"tool\":\"ba";
        assert_eq!(text_without_tool_call(content), "prose");
    }

    /// A model that quotes an example tool block in prose before making the
    /// real call must not lose the turn to the quoted example.
    #[test]
    fn extract_skips_prose_example_fence_and_takes_the_real_call() {
        let content =
            "Like ```tool {\"tool\": \"read\", \"file_path\": \"x.rs\"}``` now the real one.";
        assert_eq!(
            extract_tool_call(content),
            Some(json!({"tool": "read", "file_path": "x.rs"})),
            "with no better candidate, the first named call still wins"
        );

        let content = "example ```tool {\"tool\": \"not_a_tool\"}``` then ```tool {\"tool\": \"bash\", \"command\": \"ls\"}```";
        assert_eq!(
            extract_tool_call(content),
            Some(json!({"tool": "bash", "command": "ls"})),
            "the first fence that names a tool wins"
        );
    }

    /// An empty tool name is not a call, so a malformed example is skipped.
    #[test]
    fn extract_ignores_fence_with_empty_tool_name() {
        let content = "```tool {\"tool\": \"\"}``` then ```tool {\"tool\": \"read\", \"file_path\": \"a.rs\"}```";
        assert_eq!(
            extract_tool_call(content),
            Some(json!({"tool": "read", "file_path": "a.rs"}))
        );
    }

    #[test]
    fn split_extracts_closed_block_body_and_keeps_prose() {
        let content = "hi ```tool {\"tool\":\"bash\"}``` bye";
        let (prose, body) = split_tool_block(content);
        assert!(prose.contains("hi") && prose.contains("bye"));
        assert!(!prose.contains("tool"));
        assert_eq!(body.as_deref(), Some("{\"tool\":\"bash\"}"));
    }

    #[test]
    fn split_detects_partial_block_while_streaming() {
        let (prose, body) = split_tool_block("let me ```tool {\"tool\":\"bash\", \"par");
        assert_eq!(prose, "let me");
        assert_eq!(body.as_deref(), Some("{\"tool\":\"bash\", \"par"));
    }

    #[test]
    fn split_returns_none_without_fence() {
        let (prose, body) = split_tool_block("just prose");
        assert_eq!(prose, "just prose");
        assert_eq!(body, None);
    }

    #[test]
    fn salvage_reads_complete_json() {
        let live = salvage_live_tool_call(r#"{"tool": "bash", "command": "ls -la"}"#);
        assert_eq!(live.tool, "bash");
        assert_eq!(live.args_preview, "command=ls -la");
    }

    #[test]
    fn salvage_reads_tool_name_from_partial_json() {
        let live = salvage_live_tool_call("{\"tool\": \"bash\", \"comm");
        assert_eq!(live.tool, "bash");
        assert!(!live.args_preview.is_empty());
    }

    #[test]
    fn salvage_shows_write_target_without_payload() {
        // Partial stream: the unterminated content pair is dropped, so the
        // card shows just the path — never the file body.
        let live = salvage_live_tool_call(
            "{\"tool\": \"write\", \"file_path\": \"snakris.html\", \"content\": \"<!DOCTYPE ht",
        );
        assert_eq!(live.tool, "write");
        assert_eq!(live.args_preview, "snakris.html");
        assert!(!live.args_preview.contains('{'));
        assert!(!live.args_preview.contains("DOCTYPE"));
    }

    #[test]
    fn salvage_ignores_half_written_string_value() {
        // The trailing pair is unterminated, so only the first pair shows.
        let live = salvage_live_tool_call(
            "{\"tool\": \"write\", \"file_path\": \"a.txt\", \"content\": \"ab",
        );
        assert_eq!(live.args_preview, "a.txt");
    }

    #[test]
    fn write_summary_hides_content_behind_size_receipt() {
        let call = json!({
            "tool": "write",
            "file_path": "snakris.html",
            "content": "<!DOCTYPE html>",
        });
        assert_eq!(tool_args_summary_of(&call), "snakris.html · 15 B");
    }

    #[test]
    fn edit_summary_shows_path_only() {
        let live = salvage_live_tool_call(
            "{\"tool\": \"edit\", \"file_path\": \"notes.txt\", \"old_string\": \"old\", \"new_string\": \"new\"}",
        );
        assert_eq!(live.args_preview, "notes.txt");
        assert!(!live.args_preview.contains("old"));
    }

    #[test]
    fn tag_style_write_gets_size_receipt_too() {
        let live = salvage_live_tool_call(
            "<function=write><parameter=file_path>a.txt</parameter><parameter=content>hello</parameter></function>",
        );
        assert_eq!(live.tool, "write");
        assert_eq!(live.args_preview, "a.txt · 5 B");
    }

    #[test]
    fn human_size_formats_units() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2.0 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn salvage_handles_escaped_strings_in_values() {
        let live = salvage_live_tool_call("{\"tool\": \"bash\", \"command\": \"echo \\\"hi\\\"\"}");
        assert_eq!(live.args_preview, "command=echo \"hi\"");
    }

    #[test]
    fn salvage_reads_non_string_values() {
        let live = salvage_live_tool_call("{\"tool\": \"x\", \"limit\": 50, \"force\": true}");
        assert!(live.args_preview.contains("limit=50"));
        assert!(live.args_preview.contains("force=true"));
    }

    #[test]
    fn salvage_falls_back_to_question_mark() {
        let live = salvage_live_tool_call("{\"comm");
        assert_eq!(live.tool, "?");
    }

    #[test]
    fn extract_reads_tag_style_block() {
        let content = "prose <function=bash><parameter=command>ls -la</parameter></function> tail";
        let call = extract_tool_call(content).expect("tag block should parse");
        assert_eq!(call["tool"], "bash");
        assert_eq!(call["command"], "ls -la");
    }

    #[test]
    fn extract_reads_multiple_tag_parameters() {
        let content = "<function=write><parameter=file_path>a.txt</parameter><parameter=content>hi</parameter></function>";
        let call = extract_tool_call(content).unwrap();
        assert_eq!(call["tool"], "write");
        assert_eq!(call["file_path"], "a.txt");
        assert_eq!(call["content"], "hi");
    }

    #[test]
    fn extract_rejects_unclosed_tag_block() {
        assert_eq!(
            extract_tool_call("<function=bash><parameter=command>ls"),
            None
        );
    }

    #[test]
    fn extract_rejects_missing_tool_name() {
        assert_eq!(
            extract_tool_call("<function=><parameter=command>ls</parameter></function>"),
            None
        );
    }

    #[test]
    fn extract_skips_malformed_parameter_but_keeps_call() {
        let content = "<function=bash><parameter=command</parameter>x</function>";
        let call = extract_tool_call(content).expect("name + close tag are enough");
        assert_eq!(call["tool"], "bash");
    }

    #[test]
    fn strips_tag_style_blocks_from_prose() {
        let content = "before <function=bash><parameter=command>ls</parameter></function> after";
        // Whitespace around the block is preserved (harmless in the transcript).
        assert_eq!(text_without_tool_call(content), "before  after");
    }

    #[test]
    fn strips_unclosed_trailing_tag_block() {
        assert_eq!(text_without_tool_call("prose <function=bash><par"), "prose");
    }

    /// Regression (session-1797530332): a `write` call whose content is a
    /// markdown document with its own ``` fences. The naive closer search cut
    /// the block at the first inner fence, dropping the call and mangling the
    /// transcript with a mid-document fragment.
    #[test]
    fn extract_reads_write_whose_content_contains_fences() {
        let content = "writing the review\n```tool\n{\"tool\": \"write\", \"file_path\": \"REVIEW.md\", \"content\": \"# Review\n\n```sh\nbefore: a.sh 750\nafter: a.sh 644\n```\n\nDone.\n\"}\n```\nafter prose";
        let call = extract_tool_call(content)
            .expect("fences inside the string must not truncate the block");
        assert_eq!(call["tool"], "write");
        assert_eq!(call["file_path"], "REVIEW.md");
        assert!(call["content"].as_str().unwrap().contains("```sh"));
    }

    /// Same collision with *raw* newlines inside the JSON string — strict
    /// `serde_json` rejects control characters, so the lenient parser must
    /// repair them before parsing.
    #[test]
    fn extract_reads_fence_block_with_raw_newlines_in_strings() {
        let content = concat!(
            "```tool\n",
            "{\"tool\": \"write\", \"file_path\": \"a.md\", \"content\": \"line1\n\n```\ncode\n```\nline2\"}\n",
            "```"
        );
        let call =
            extract_tool_call(content).expect("raw newlines inside strings must be repaired");
        assert_eq!(call["tool"], "write");
        assert_eq!(
            call["content"].as_str().unwrap(),
            "line1\n\n```\ncode\n```\nline2"
        );
    }

    /// The transcript keeps only the prose around a fence block whose content
    /// contains ``` fences — never a mangled mid-document fragment.
    #[test]
    fn strips_fence_block_with_inner_fences_cleanly() {
        let content =
            "before\n```tool\n{\"tool\": \"bash\", \"command\": \"echo ```\"}\n```\nafter";
        // Whitespace around the removed block is preserved (harmless).
        assert_eq!(text_without_tool_call(content), "before\n\nafter");
    }

    /// An unclosed fence block is still dropped entirely (partial payloads
    /// never reach the transcript), even when the object looks balanced.
    #[test]
    fn strips_unclosed_fence_block_whose_object_is_balanced() {
        let content = "prose ```tool {\"tool\": \"bash\"}";
        assert_eq!(text_without_tool_call(content), "prose");
    }

    /// The live-stream split sees the whole body, closer included after the
    /// balanced object — inner fences must not cut the preview short.
    #[test]
    fn split_keeps_full_body_with_inner_fences() {
        let content = "```tool\n{\"tool\": \"write\", \"content\": \"a```b\"}\n```\ntail";
        let (prose, body) = split_tool_block(content);
        assert_eq!(prose, "tail");
        let body = body.expect("tool block present");
        assert!(body.contains("a```b"), "body cut at inner fence: {body}");
    }

    #[test]
    fn salvage_reads_tag_header_without_parameters() {
        let live = salvage_live_tool_call("<function=write>");
        assert_eq!(live.tool, "write");
        assert!(!live.args_preview.is_empty());
    }

    #[test]
    fn extract_reads_json_body_inside_generic_function_tag() {
        // Qwen wrapper style: the call is a raw JSON object inside a
        // `<function=tool>` tag — the object's own tool name wins.
        let content = "<function=tool>{\"tool\":\"edit\",\"file_path\":\"a.txt\",\"old_string\":\"x\",\"new_string\":\"y\"}</function>";
        let call = extract_tool_call(content).expect("JSON body should parse");
        assert_eq!(call["tool"], "edit");
        assert_eq!(call["file_path"], "a.txt");
        assert_eq!(call["old_string"], "x");
        assert_eq!(call["new_string"], "y");
    }

    #[test]
    fn extract_json_body_tool_name_wins_over_tag_name() {
        let content = "<function=bash>{\"tool\":\"read\",\"file_path\":\"a.txt\"}</function>";
        assert_eq!(extract_tool_call(content).unwrap()["tool"], "read");
    }

    #[test]
    fn extract_reads_raw_json_inside_tool_call_wrapper() {
        // Wrapper without an inner `<function=` tag: the body is the call.
        let content = format!(
            "prefix {0}{{\"tool\":\"write\",\"file_path\":\"a.txt\",\"content\":\"hi\"}}{1} suffix",
            WRAPPER_OPEN, WRAPPER_CLOSE
        );
        let call = extract_tool_call(&content).expect("wrapper JSON should parse");
        assert_eq!(call["tool"], "write");
        assert_eq!(call["content"], "hi");
    }

    #[test]
    fn extract_wrapper_without_tool_name_fails_closed() {
        // A JSON object without a tool name is not a tool call.
        let content = format!(
            "prefix {0}{{\"command\":\"ls\"}}{1}",
            WRAPPER_OPEN, WRAPPER_CLOSE
        );
        assert_eq!(extract_tool_call(&content), None);
    }

    #[test]
    fn strips_tool_call_wrapper_blocks_from_prose() {
        // Real-session shape: wrapper around a generic function tag with a
        // mismatched `</parameter>` closer before the real `</function>`.
        let content = format!(
            "before {0}<function=tool>{{\"tool\":\"bash\",\"command\":\"ls\"}}</parameter></function>{1} after",
            WRAPPER_OPEN, WRAPPER_CLOSE
        );
        assert_eq!(text_without_tool_call(&content), "before  after");
    }

    #[test]
    fn strips_unclosed_trailing_tool_call_wrapper() {
        let content = format!("prose {0}{{\"tool\":\"ba", WRAPPER_OPEN);
        assert_eq!(text_without_tool_call(&content), "prose");
    }

    #[test]
    fn split_detects_wrapper_block_while_streaming() {
        let content = format!(
            "let me {0}<function=tool>{{\"tool\":\"bash\", \"par",
            WRAPPER_OPEN
        );
        let (prose, body) = split_tool_block(&content);
        assert_eq!(prose, "let me");
        assert_eq!(
            body.as_deref(),
            Some("<function=tool>{\"tool\":\"bash\", \"par")
        );
    }

    #[test]
    fn salvage_reads_partial_json_inside_function_tag() {
        // Stream stopped mid-pair: complete pairs show, the half pair does not.
        let live = salvage_live_tool_call(
            "<function=tool>{\"tool\":\"edit\",\"file_path\":\"notes.txt\",\"old_str",
        );
        assert_eq!(live.tool, "edit");
        assert_eq!(live.args_preview, "notes.txt");
    }

    #[test]
    fn salvage_reads_json_body_with_stray_closer() {
        // Real-session shape: a stray `</parameter>` follows the JSON body;
        // salvage still names the tool and shows its target.
        let live = salvage_live_tool_call("<function=tool>{\"tool\":\"edit\",\"file_path\":\"tetris3d.html\",\"old_string\":\"a\",\"new_string\":\"b\"}</parameter>");
        assert_eq!(live.tool, "edit");
        assert_eq!(live.args_preview, "tetris3d.html");
    }

    #[test]
    fn json_object_in_respects_strings_and_escapes() {
        assert_eq!(json_object_in(r#"x {"a":"}"}y"#), Some("{\"a\":\"}\"}"));
        assert_eq!(json_object_in(r#"{"a":"\""}"#), Some("{\"a\":\"\\\"\"}"));
        assert_eq!(
            json_object_in(r#"{"nested":{"b":1}}"#),
            Some("{\"nested\":{\"b\":1}}")
        );
        assert_eq!(json_object_in("{\"unterminated"), None);
    }

    #[test]
    fn reads_context_length_for_configured_model() {
        let body = json!({"data": [{"id": "other", "context_length": 8192},
                                   {"id": "mine", "context_length": 131072}]});
        assert_eq!(parse_context_window(&body, "mine"), Some(131_072));
    }

    #[test]
    fn falls_back_only_when_one_model_and_llama_cpp_fields() {
        let body = json!({"data": [{"id": "x", "meta": {"n_ctx": 131072}}]});
        assert_eq!(parse_context_window(&body, "missing"), Some(131_072));
    }

    #[test]
    fn does_not_borrow_a_context_window_from_an_unrelated_model() {
        let body = json!({"data": [{"id": "other", "context_length": 8192},
                                   {"id": "third", "context_length": 131072}]});
        assert_eq!(parse_context_window(&body, "missing"), None);
    }

    #[test]
    fn none_when_server_reports_nothing() {
        let body = json!({"data": [{"id": "x"}]});
        assert_eq!(parse_context_window(&body, "x"), None);
        assert_eq!(parse_context_window(&json!({}), "x"), None);
    }

    #[test]
    fn detects_image_input_from_strata_architecture_modalities() {
        // Real shape reported by the local strata/llama.cpp-style server:
        // capability lives under architecture.input_modalities.
        let body = json!({"data": [{
            "id": "qwen4-35b-a3b-ud-iq4_xs",
            "max_model_len": 131072,
            "architecture": {
                "input_modalities": ["text", "image"],
                "output_modalities": ["text"]
            }
        }]});
        assert_eq!(
            parse_model_supports_images(&body, "qwen4-35b-a3b-ud-iq4_xs"),
            Some(true)
        );
    }

    /// M4: a configured id that is absent from /models must not inherit the
    /// first entry's vision flag — that advertises `view_image` to a text-only
    /// endpoint and sends payloads it rejects.
    #[test]
    fn vision_probe_does_not_borrow_first_model_capability() {
        let body = json!({"data": [
            {"id": "vision-model", "supports_vision": true},
            {"id": "text-model", "supports_vision": false}
        ]});
        assert_eq!(parse_model_supports_images(&body, "typo-model"), None);
        assert_eq!(
            parse_model_supports_images(&body, "text-model"),
            Some(false)
        );
        assert_eq!(
            parse_model_supports_images(&body, "vision-model"),
            Some(true)
        );
    }

    /// With exactly one advertised model there is nothing to borrow from, so
    /// the single-entry exception still applies (mirrors parse_context_window).
    #[test]
    fn vision_probe_accepts_the_only_advertised_model() {
        let body = json!({"data": [{"id": "only", "supports_vision": true}]});
        assert_eq!(parse_model_supports_images(&body, "configured"), Some(true));
    }

    #[test]
    fn text_only_architecture_modalities_report_unsupported() {
        let body = json!({"data": [{
            "id": "m",
            "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}
        }]});
        assert_eq!(parse_model_supports_images(&body, "m"), None);
    }

    /// Live check against the local inference server (run with `--ignored`).
    #[tokio::test]
    #[ignore]
    async fn live_server_reports_context_window() {
        let config = Config {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: "qwen4-35b-a3b-ud-iq4_xs".to_string(),
            thinking: crate::models::ThinkingMode::Off,
            thinking_style: Default::default(),
            vision: crate::models::VisionMode::Auto,
            model_supports_images: false,
            vision_probe: None,
            token_profile: Default::default(),
            provider: Default::default(),
            api_key: None,
            workdir: std::env::current_dir().unwrap(),
            home: std::env::temp_dir(),
            initial_message: None,
            settings: Default::default(),
            persona: crate::persona::Persona::default(),
            offline: false,
        };
        let client = LlmClient::new(config);
        let ctx = client.fetch_context_window().await;
        eprintln!("live context window: {ctx:?}");
        assert_eq!(ctx, Some(131_072));
    }

    /// A client pinned to one thinking mode and style, for request-shape tests.
    fn thinking_client(
        mode: crate::models::ThinkingMode,
        style: crate::models::ThinkingStyle,
    ) -> LlmClient {
        let mut client = LlmClient::new(stub_config("http://127.0.0.1:9/v1".to_string()));
        client.config.thinking = mode;
        client.config.thinking_style = style;
        client
    }

    /// M10: a request carries exactly one reasoning shape. Sending
    /// `reasoning_effort`, a nested `reasoning` object and llama.cpp's
    /// `chat_template_kwargs` together made the request unsendable to any
    /// server that validates its body — the opposite of "compatible".
    #[test]
    fn thinking_mode_sends_exactly_one_backend_shape() {
        for style in [
            crate::models::ThinkingStyle::OpenAi,
            crate::models::ThinkingStyle::Nested,
            crate::models::ThinkingStyle::ChatTemplate,
        ] {
            let client = thinking_client(crate::models::ThinkingMode::High, style);
            let request = client.build_request(&[]);

            let shapes = [
                request.reasoning.is_some(),
                request.extra.contains_key("reasoning_effort"),
                request.extra.contains_key("reasoning"),
                request.extra.contains_key("chat_template_kwargs"),
            ];
            assert_eq!(
                shapes.iter().filter(|present| **present).count(),
                1,
                "{style:?} must send one shape: {:?}",
                request.extra
            );
        }
    }

    /// The default style sends nothing at all, which is the only shape every
    /// OpenAI-compatible server accepts — including the strict ones that reject
    /// unknown parameters.
    #[test]
    fn the_default_thinking_style_sends_no_reasoning_field() {
        let client = thinking_client(crate::models::ThinkingMode::ExtraHigh, Default::default());
        let request = client.build_request(&[]);
        assert!(
            request.reasoning.is_none(),
            "the default style sets no effort"
        );
        assert!(
            request.extra.is_empty(),
            "the default style sends nothing: {:?}",
            request.extra
        );

        // `Off` sends nothing under any style, too.
        for style in [
            crate::models::ThinkingStyle::None,
            crate::models::ThinkingStyle::OpenAi,
            crate::models::ThinkingStyle::Nested,
            crate::models::ThinkingStyle::ChatTemplate,
        ] {
            let client = thinking_client(crate::models::ThinkingMode::Off, style);
            let request = client.build_request(&[]);
            assert!(
                request.reasoning.is_none() && request.extra.is_empty(),
                "off under {style:?}"
            );
        }
    }

    /// The selected shape actually carries the selected effort, so a style is a
    /// transport detail and never silently changes the model's reasoning level.
    #[test]
    fn each_style_carries_the_selected_effort() {
        let openai = thinking_client(
            crate::models::ThinkingMode::Medium,
            crate::models::ThinkingStyle::OpenAi,
        );
        let request = openai.build_request(&[]);
        assert_eq!(
            request
                .reasoning
                .and_then(|reasoning| reasoning.effort)
                .map(|effort| effort.as_str().to_string()),
            Some("medium".to_string())
        );

        let nested = thinking_client(
            crate::models::ThinkingMode::Low,
            crate::models::ThinkingStyle::Nested,
        );
        let request = nested.build_request(&[]);
        assert_eq!(
            request.extra.get("reasoning"),
            Some(&json!({"effort": "low"}))
        );

        let template = thinking_client(
            crate::models::ThinkingMode::High,
            crate::models::ThinkingStyle::ChatTemplate,
        );
        let request = template.build_request(&[]);
        assert_eq!(
            request.extra.get("chat_template_kwargs"),
            Some(&json!({"enable_thinking": true}))
        );
    }

    /// Ravyra's `max` (ExtraHigh) has no scoville `ReasoningEffort` variant. It
    /// must travel through the passthrough rather than being rounded down to
    /// `high`, which would silently think less than the user asked for.
    #[test]
    fn extra_high_passes_through_instead_of_rounding_down() {
        let client = thinking_client(
            crate::models::ThinkingMode::ExtraHigh,
            crate::models::ThinkingStyle::OpenAi,
        );
        let request = client.build_request(&[]);
        assert!(request.reasoning.is_none(), "no variant exists for max");
        assert_eq!(request.extra.get("reasoning_effort"), Some(&json!("max")));
    }

    /// The harness speaks OpenAI-shaped JSON; scoville wants `Message`. The
    /// conversion must not lose the turn, and must carry vision payloads whole.
    #[test]
    fn message_conversion_keeps_text_and_vision_payloads() {
        let plain = message_from_value(&json!({"role": "user", "content": "hi"}));
        assert_eq!(
            serde_json::to_string(&plain).unwrap().matches("hi").count(),
            1
        );

        let vision = message_from_value(&json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA"}}
            ]
        }));
        let rendered = serde_json::to_string(&vision).unwrap();
        assert!(
            rendered.contains("data:image/png;base64,AA"),
            "the image survives: {rendered}"
        );
        assert!(rendered.contains("look"), "the text survives: {rendered}");

        // An assistant message carrying only tool calls has null content; the
        // literal string "null" would be sent to the server as if it were prose.
        let empty = message_from_value(&json!({"role": "assistant", "content": null}));
        assert!(!serde_json::to_string(&empty).unwrap().contains("null\""));
    }

    #[tokio::test]
    async fn cancel_watcher_returns_immediately_when_flag_set() {
        let flag = AtomicBool::new(true);
        tokio::time::timeout(Duration::from_secs(1), super::wait_for_cancel(&flag))
            .await
            .expect("flag already set — watcher must not sleep");
    }

    #[tokio::test]
    async fn cancel_watcher_resolves_when_flag_set_later() {
        let flag = Arc::new(AtomicBool::new(false));
        let setter = {
            let flag = flag.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                flag.store(true, Ordering::Relaxed);
            })
        };
        tokio::time::timeout(Duration::from_secs(5), super::wait_for_cancel(&flag))
            .await
            .expect("flag set after 20ms — watcher must wake well within 5s");
        setter.await.unwrap();
    }

    /// A config pointed at a stub server. Only `base_url` and `model` matter on
    /// the error path these tests exercise.
    fn stub_config(base_url: String) -> Config {
        Config {
            base_url,
            model: "stub-model".to_string(),
            thinking: crate::models::ThinkingMode::Off,
            thinking_style: Default::default(),
            vision: crate::models::VisionMode::Auto,
            model_supports_images: false,
            vision_probe: None,
            token_profile: Default::default(),
            provider: Default::default(),
            api_key: None,
            workdir: std::env::temp_dir(),
            home: std::env::temp_dir(),
            initial_message: None,
            settings: Default::default(),
            persona: crate::persona::Persona::default(),
            offline: false,
        }
    }

    /// Every provider kind registers the scoville provider that speaks its wire
    /// protocol, under the id that provider actually names.
    ///
    /// The ids are not ours to choose: scoville's hosted providers each hardcode
    /// theirs, so a dispatch that assumed one constant id would aim every
    /// request at a provider that was never registered.
    #[test]
    fn each_provider_kind_registers_under_the_id_scoville_names() {
        for (kind, expected) in [
            (ProviderKind::OpenAiCompatible, "ravyra"),
            (ProviderKind::Anthropic, "anthropic"),
            (ProviderKind::OpenRouter, "openrouter"),
            (ProviderKind::Copilot, "copilot"),
            (ProviderKind::CopilotCli, "copilot"),
        ] {
            let mut config = stub_config("https://example.test/v1".to_string());
            config.provider = kind;
            let client = LlmClient::new(config);
            assert_eq!(
                client.provider_id, expected,
                "{kind:?} registered under the wrong id"
            );
            assert_eq!(client.active_provider().unwrap(), expected);
        }
    }

    /// The auth map must be populated, not just the inference map.
    ///
    /// This is the whole reason `register` goes through `register_auth_provider`:
    /// scoville keys auth by provider id, so a client registered for inference
    /// only answers `/auth` and `/login` with "provider does not expose auth
    /// status" — for a provider that plainly supports it. Every kind must clear
    /// that bar, or the commands are a lie for whoever picked it.
    #[tokio::test]
    async fn every_provider_kind_exposes_auth_not_just_inference() {
        for kind in ProviderKind::all() {
            let mut config = stub_config("https://example.test/v1".to_string());
            config.provider = *kind;
            let client = LlmClient::new(config);
            let status = client
                .auth_status()
                .await
                .unwrap_or_else(|error| panic!("{kind:?} must expose auth status, got: {error}"));
            assert_eq!(
                status.provider, client.provider_id,
                "{kind:?} reported auth for a different provider"
            );
        }
    }

    /// A client whose provider failed to build must refuse requests instead of
    /// falling back to scoville's default: that default survives a failed
    /// re-registration, so it would answer from an endpoint the user already
    /// switched away from.
    #[test]
    fn a_client_without_a_provider_refuses_rather_than_falling_back() {
        let mut client = LlmClient::new(stub_config("http://127.0.0.1:9/v1".to_string()));
        client.provider_id.clear();
        let err = client.active_provider().unwrap_err().to_string();
        assert!(err.contains("no inference provider is registered"));
    }

    /// A server that answers 500, sends `body_len` bytes, then stalls forever.
    ///
    /// This is the shape that used to hang a turn: the request-level timeout
    /// covers only `.send()`, so once the headers arrive nothing bounds the
    /// body read. Returns a base URL to point a client at.
    async fn stalling_error_server(body_len: usize) -> String {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let Ok((mut socket, _peer)) = listener.accept().await else {
                return;
            };
            let head = format!(
                "HTTP/1.1 500 Internal Server Error\r\n\
                 Content-Type: text/plain\r\n\
                 Content-Length: {body_len}\r\n\r\n"
            );
            if socket.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            // Fill the declared body, then stop talking. A write error here is
            // the *pass* condition: it means the client stopped reading.
            let chunk = vec![b'x'; 4096];
            let mut sent = 0;
            while sent < body_len {
                let n = chunk.len().min(body_len - sent);
                if socket.write_all(&chunk[..n]).await.is_err() {
                    return;
                }
                sent += n;
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        format!("http://{addr}")
    }

    /// m1 end to end: `fetch_models` stays bounded and surfaces a stalled error
    /// body as an error instead of hanging the startup probe, and the HTTP status
    /// is named so a proxy's 502 is distinguishable from the model server's 500.
    #[tokio::test]
    async fn fetch_models_reports_a_stalled_error_body() {
        let base = stalling_error_server(2048).await;
        let client = LlmClient::new(stub_config(base));
        let cancel = AtomicBool::new(false);

        // METADATA_TIMEOUT (5s) bounds the stalled body on this path.
        let result = tokio::time::timeout(Duration::from_secs(20), client.fetch_models(&cancel))
            .await
            .expect("the probe must not hang past its bound");

        let error = result.expect_err("a 500 is an error, not a model list");
        // The full chain, not just the outermost context: `to_string()` on an
        // anyhow error hides the cause, and the cause is where the status lives.
        let chain = error
            .chain()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(!chain.is_empty(), "the failure is reported, not swallowed");
        // Since scoville 0.1.0-alpha.3 the status is checked before the body is
        // parsed, so a non-JSON error body still carries its status. Before that
        // the body was parsed as JSON first and the 500 was lost, which is why
        // this test only asserted that *a* failure surfaced.
        assert!(
            chain.contains("500"),
            "the status must survive a non-JSON error body: {chain}"
        );
    }

    /// A server that answers every request with a redirect to itself, counting
    /// every request it serves.
    ///
    /// The counter is the observation that matters: "the call eventually failed"
    /// proves nothing, because a client with *no* budget also fails — just later,
    /// at reqwest's default of 10. Counting hops separates the two.
    async fn redirect_loop_server() -> (String, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        let hops = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hops);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _peer)) = listener.accept().await else {
                    return;
                };
                // One connection may carry several requests if the client pools;
                // read until it hangs up, so the count is per request rather
                // than per connection.
                loop {
                    let mut head = [0u8; 1024];
                    // EOF is `Ok(0)`, not an error: treating it as one makes the
                    // counter spin on a hung-up peer and inflate the hop count.
                    match socket.read(&mut head).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    counter.fetch_add(1, Ordering::Relaxed);
                    let response = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    if socket.write_all(response.as_bytes()).await.is_err() {
                        break;
                    }
                    if socket.flush().await.is_err() {
                        break;
                    }
                }
            }
        });
        (format!("http://{addr}"), hops)
    }

    /// A looping endpoint is refused at the harness's redirect budget.
    ///
    /// `net::MAX_REDIRECTS` exists so the two transports cannot disagree: the
    /// Tor stack gives up at 5 hops, and before scoville 0.1.0-alpha.4 the model
    /// endpoint followed reqwest's default of 10 — the same looping URL was
    /// "refused" on one stack and "still working" on the other.
    ///
    /// Removing `.with_max_redirects(MAX_REDIRECTS)` from `register_provider`
    /// makes the server see 11 requests instead of 6 and this goes red, which is
    /// the only reason it asserts a count rather than merely an error.
    #[tokio::test]
    async fn a_redirect_loop_is_refused_at_the_shared_budget() {
        let (base, hops) = redirect_loop_server().await;
        let client = LlmClient::new(stub_config(base));
        let cancel = AtomicBool::new(false);

        let result = tokio::time::timeout(Duration::from_secs(30), client.fetch_models(&cancel))
            .await
            .expect("a redirect loop must terminate rather than hang");
        result.expect_err("a redirect loop is not a model list");

        let served = hops.load(Ordering::Relaxed);
        assert!(
            served <= MAX_REDIRECTS + 1,
            "the endpoint was followed {served} times; the shared budget is {MAX_REDIRECTS} hops"
        );
    }
}
