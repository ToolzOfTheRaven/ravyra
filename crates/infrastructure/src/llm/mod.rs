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
use scoville::Client;
use scoville::providers::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use scoville::types::{
    ChatRequest, Content, ContentPart, FinishReason, Message, ModelInfo, Reasoning, Role,
    StreamEvent, Usage,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// M12: the timeout ladder and redirect budget live in `crate::net` so the policy
// has one owner rather than a constant per call site; `MAX_REDIRECTS` is handed
// to scoville's provider so a looping URL fails loudly instead of being followed.
use crate::net::{
    MAX_REDIRECTS, METADATA_TIMEOUT, RESPONSE_HEADER_TIMEOUT, STREAM_IDLE_TIMEOUT, classify_status,
};

/// Poll interval of the cancel watcher; bounds Esc latency against a silent
/// stream (the watcher is raced against every stream event).
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);

use crate::config::Config;
use crate::models::{ModelConfig, ThinkingStyle, normalize_base_url};

/// Provider id used for the local OpenAI-compatible endpoint.
const LOCAL_PROVIDER_ID: &str = "ravyra";

/// Scoville-backed client for the configured inference endpoint.
pub struct LlmClient {
    inference: Client,
    config: Config,
    /// Id the currently registered provider sits under in `inference`.
    provider_id: String,
    /// The context window this harness is operating under, tagged onto every
    /// request so scoville echoes it back in `StreamEvent::ContextUsage`.
    ///
    /// This is the *effective* window — `RAVYRA_CONTEXT_WINDOW` override, else
    /// the server-reported one, else the documented fallback — i.e. exactly the
    /// number the compaction policy enforces. It is harness-supplied metadata:
    /// scoville never sends it to the provider, and never guesses it itself.
    context_window: Option<usize>,
}

/// One assistant turn: either plain text content or a requested tool call.
#[derive(Clone, Debug)]
pub struct AssistantTurn {
    pub content: String,
    pub tool_call: Option<Value>,
    /// Every tool call this turn carried, in issue order.
    ///
    /// `tool_call` is the first of these, kept for callers that only ever
    /// handle one. The fan-out path reads this field instead, so a turn that
    /// batched several read-only calls is not silently truncated to its first.
    pub tool_calls: Vec<Value>,
    /// The server's own count of prompt tokens for the request that produced
    /// this turn, when it reported one (`None` for servers that omit `usage`).
    ///
    /// M11: this is the ground truth the token estimator calibrates against. A
    /// character heuristic can never see image tiles, chat-template overhead or
    /// a tokenizer's quirks; the server's count can.
    pub prompt_tokens: Option<usize>,
    /// Scoville's typed usage report for this call, when the provider reported
    /// one (0.2.0's `StreamEvent::ContextUsage`).
    ///
    /// Carried alongside `prompt_tokens` rather than replacing it: scoville
    /// 0.2.2's parser reads the same token-spelling chains (Ollama's
    /// `prompt_eval_count`, Anthropic-style `input_tokens`, …), but Ravyra's
    /// raw arm stays as a second reader — it knows one more spelling
    /// (`input_token_count`) and rejects zero counts. `usage.input_tokens()`
    /// is the window-occupying count with cache hits added back, which is the
    /// number a context gauge wants.
    pub usage: Option<Usage>,
}

impl LlmClient {
    pub fn new(config: Config) -> Self {
        let mut client = Self {
            inference: Client::new(),
            config,
            provider_id: String::new(),
            context_window: None,
        };
        client.register_provider();
        client
    }

    /// (Re)register the configured endpoint with scoville.
    ///
    /// Called on construction and whenever the model config changes, because
    /// the provider owns the base URL and cannot be edited in place.
    fn register_provider(&mut self) {
        let base_url = self.config.base_url.clone();
        let model = self.config.model.clone();
        let api_key = self.config.api_key.clone();

        let mut config =
            OpenAiCompatibleConfig::new(LOCAL_PROVIDER_ID, "Ravyra endpoint", base_url)
                .with_default_model(model)
                // The redirect budget is the *shared* one, owned by `crate::net`.
                // Left unset, scoville follows reqwest's default of 10 hops, so
                // the harness's stated budget of 5 would be a comment rather than
                // a rule.
                .with_max_redirects(MAX_REDIRECTS);
        if let Some(key) = api_key {
            config = config.with_api_key(key);
        }
        let outcome = OpenAiCompatibleProvider::new(config).and_then(|p| self.register(p));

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
    fn register<P>(&mut self, provider: P) -> scoville::Result<()>
    where
        P: scoville::InferenceProvider + 'static,
    {
        self.provider_id = provider.id().to_owned();
        self.inference.register_provider(provider);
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

    /// Update the active model configuration.
    pub fn set_model_config(&mut self, cfg: &ModelConfig) {
        self.config.base_url = normalize_base_url(&cfg.base_url);
        self.config.model = cfg.model.trim().to_string();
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

    /// Tag the effective context window onto subsequent requests.
    ///
    /// Scoville does not discover or guess window sizes; the harness declares
    /// the one it is enforcing and scoville carries it back on every
    /// `StreamEvent::ContextUsage`, which is what lets a caller gauge remaining
    /// context without re-deriving it. It is not part of the wire request.
    pub fn set_context_window(&mut self, tokens: Option<usize>) {
        self.context_window = tokens.filter(|tokens| *tokens > 0);
    }

    /// Current model configuration.
    pub fn model_config(&self) -> ModelConfig {
        self.config.model_config()
    }

    /// Fetch the server's model catalog as scoville's typed `ModelInfo`s.
    ///
    /// Scoville parses the advertised fields we care about — context window and
    /// vision capability included — so those are read off the typed model. The
    /// original `/models` entry rides along in `ModelInfo::raw` for the vision
    /// probe, whose capability rules still read provider-specific keys that
    /// `ModelInfo` does not model.
    ///
    /// m1: bounded by `METADATA_TIMEOUT` and raced against Esc, so a wedged
    /// server cannot outlive the cancel key.
    async fn model_catalog(&self, cancel: &AtomicBool) -> Result<Vec<ModelInfo>> {
        let models = tokio::select! {
            _ = wait_for_cancel(cancel) => anyhow::bail!("cancelled while listing models"),
            result = tokio::time::timeout(
                METADATA_TIMEOUT,
                self.inference.list_models(Some(self.active_provider()?)),
            ) => result,
        }
        .context("requesting /models")?
        .context("reading /models response")?;
        Ok(models)
    }

    /// Best-effort lookup of the server-reported context window for the
    /// configured model, via the OpenAI-compatible `GET /models` endpoint.
    ///
    /// The window is scoville's: `ModelInfo::from_list_entry` already walks the
    /// preference chain (`max_model_len`, `context_length`, `max_context_length`,
    /// `n_ctx`, `meta.n_ctx`, `limit.context`) and rejects zeros, so this only
    /// picks the entry and reads the typed field.
    /// Returns `None` on any error or missing metadata.
    pub async fn fetch_context_window(&self) -> Option<usize> {
        let never = AtomicBool::new(false);
        let catalog = self.model_catalog(&never).await.ok()?;
        pick_catalog_model(&catalog, &self.config.model)
            .and_then(|info| info.context_window)
            .and_then(|window| usize::try_from(window).ok())
    }

    /// Fetch the server's model catalog (`GET /models`), sorted, one entry per
    /// id.
    ///
    /// Typed `ModelInfo`s rather than bare ids: the picker shows each model's
    /// published limits next to its id, which is exactly what a blind switch
    /// needs and a string column cannot carry.
    ///
    /// Takes the cancel flag so a wedged server cannot outlive Esc (m1).
    pub async fn fetch_models(&self, cancel: &AtomicBool) -> Result<Vec<ModelInfo>> {
        Ok(sorted_catalog(self.model_catalog(cancel).await?))
    }

    /// Best-effort probe: does the configured model advertise image/vision input?
    /// Returns `None` when the server does not expose enough metadata.
    pub async fn fetch_model_supports_images(&self) -> Option<bool> {
        let never = AtomicBool::new(false);
        let catalog = self.model_catalog(&never).await.ok()?;
        let body = catalog_body(&raw_catalog_entries(&catalog));
        parse_model_supports_images(&body, &self.config.model)
    }

    /// Buffered chat: send messages, return the complete assistant turn.
    pub async fn chat(&self, messages: &[Value], cancel: &AtomicBool) -> Result<AssistantTurn> {
        self.chat_stream(messages, None, cancel, |_| {}).await
    }

    /// Streaming chat: invoke `on_delta` for every content token as it
    /// arrives, then return the complete assistant turn. Stops early (with
    /// whatever arrived so far) when `cancel` is set — the cancel watcher is
    /// raced against every stream event, so Esc works even while the socket is
    /// silent. Fails loudly if the server stops sending events for
    /// `STREAM_IDLE_TIMEOUT`. Generic over the callback so the returned
    /// future stays `Send` when the closure is.
    ///
    /// `max_tokens` caps this one reply at the caller's computed window
    /// headroom; `None` leaves the server's own output cap in charge. The cap
    /// belongs to the caller because only it knows how full the window is —
    /// the client sees the request shape, the worker sees the context level.
    pub async fn chat_stream<F>(
        &self,
        messages: &[Value],
        max_tokens: Option<u32>,
        cancel: &AtomicBool,
        mut on_delta: F,
    ) -> Result<AssistantTurn>
    where
        F: FnMut(&str) + Send,
    {
        let request = self.build_request(messages);
        // Headroom cap, applied per turn: `build_request` shapes the request,
        // but the room left in the window is a property of *this* turn's
        // prompt, which the client cannot know on its own.
        let request = match max_tokens {
            Some(cap) => request.max_tokens(cap),
            None => request,
        };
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
        // M11: the server's own prompt-token count, when it reports one.
        let mut prompt_tokens = None;
        // 0.2.0: scoville's typed usage report, which knows the cache buckets
        // and normalizes them into `input_tokens()`.
        let mut usage = None;
        // The finish reason rides home on `Done`; without it a server-capped
        // reply is indistinguishable from a complete one.
        let mut finish_reason = None;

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
                    // Ravyra's own `parse_prompt_tokens` reads it. Since 0.2.2
                    // scoville's typed parser knows the same preference chains
                    // (Ollama's `prompt_eval_count`, Anthropic-style
                    // `input_tokens`, …), but this arm stays as a second
                    // reader: it knows one more spelling (`input_token_count`)
                    // and skips zero counts. 0.2.2 also filters trailing
                    // `"usage": null` chunks upstream, so no null ever lands here.
                    StreamEvent::Metadata { value } => {
                        prompt_tokens =
                            crate::tokens::parse_prompt_tokens(&value).or(prompt_tokens);
                    }
                    // 0.2.0: the typed counterpart of the raw `Metadata` above.
                    // Kept *in addition to* it, not instead: this one carries the
                    // cache buckets and normalizes them into `input_tokens()`,
                    // which the raw arm cannot express. Last report wins.
                    StreamEvent::ContextUsage { usage: report, .. } => {
                        usage = Some(report);
                    }
                    // Ravyra speaks tool calls as text (see `extract_tool_call`),
                    // so native tool-call deltas are not part of this protocol.
                    StreamEvent::ToolCallDelta { .. } => {}
                    StreamEvent::Done { response } => {
                        finish_reason = response.finish_reason;
                        // A second usage source for endpoints that report usage
                        // only in the final chunk and never fired
                        // `ContextUsage`: without this the meter stays
                        // uncalibrated on those servers.
                        if usage.is_none() && response.usage.input_tokens() > 0 {
                            usage = Some(response.usage);
                        }
                    }
                    StreamEvent::Error { message } => {
                        // Some servers report a bad model id mid-stream instead
                        // of as an HTTP status, so the hint applies here too.
                        let mut text = format!("LLM server error: {message}");
                        if let Some(hint) = corrective_hint(None, &message) {
                            text.push_str(&format!("\n\u{2192} {hint}"));
                        }
                        anyhow::bail!(text);
                    }
                },
            }
        }
        if reasoning_open {
            let tag = "</thinking>";
            on_delta(tag);
            full.push_str(tag);
        }
        if let Some(warning) = finish_reason_warning(finish_reason.as_ref()) {
            crate::notify::note(warning);
        }

        let tool_calls = extract_tool_calls(&full);
        Ok(AssistantTurn {
            tool_call: tool_calls.first().cloned(),
            tool_calls,
            content: full,
            prompt_tokens,
            usage,
        })
    }

    /// Build the scoville request for this turn.
    fn build_request(&self, messages: &[Value]) -> ChatRequest {
        let request = ChatRequest::new(messages.iter().map(message_from_value).collect())
            .model(self.config.model.clone())
            .temperature(0.7);
        // Clamping rather than wrapping: a window past `u32::MAX` is not
        // representable in scoville's field, and "at least this large" is the
        // honest reading — a wrapped-around tiny window would misreport every
        // gauge downstream.
        let request = match self.context_window {
            Some(window) => request.context_window(u32::try_from(window).unwrap_or(u32::MAX)),
            None => request,
        };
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

/// The user-facing warning a finish reason deserves, if any.
///
/// `Stop`, `ToolCalls`, `Unknown` and `None` stay silent — an ordinary end
/// needs no annotation. `Length` means the server cut the reply off mid-word
/// (its own output ceiling), and `ContentFilter` means something refused the
/// reply; both would otherwise read as a complete answer in the transcript.
fn finish_reason_warning(reason: Option<&FinishReason>) -> Option<String> {
    match reason {
        Some(FinishReason::Length) => Some(
            "reply hit the server's output limit and was cut short — the answer above \n\
             may be incomplete; ask the model to continue or raise its max tokens."
                .to_string(),
        ),
        Some(FinishReason::ContentFilter) => Some(
            "the server's content filter cut the reply short — what you see is \n\
             all of it that passed."
                .to_string(),
        ),
        _ => None,
    }
}

/// Wrap raw `/models` entries into the `data` array shape the capability rules
/// in this module parse.
fn catalog_body(entries: &[Value]) -> Value {
    json!({ "data": entries })
}

/// The original `/models` entries behind typed models that carry one.
fn raw_catalog_entries(models: &[ModelInfo]) -> Vec<Value> {
    models
        .iter()
        .filter_map(|model| model.raw.clone())
        .collect()
}

/// Pick the catalog entry describing the configured model: exact id match,
/// with a single-entry exception — a lone advertised model is assumed to be
/// the one in use. Borrowing metadata from an unrelated entry is worse than
/// falling back: a typo'd alias must not inherit another model's context
/// window or capability flags.
fn pick_catalog_model<'a>(models: &'a [ModelInfo], model: &str) -> Option<&'a ModelInfo> {
    models
        .iter()
        .find(|info| info.id == model)
        .or_else(|| (models.len() == 1).then_some(&models[0]))
}

/// The catalog as the picker lists it: sorted by id, one entry per id.
///
/// Some servers advertise the same model under several aliases; with a stable
/// sort the first entry for an id wins, which is the server's own order among
/// duplicates. Pure so the ordering contract is testable without a server.
fn sorted_catalog(models: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let mut models = models;
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models.dedup_by(|a, b| a.id == b.id);
    models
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
            let mut text = format!(
                "LLM server error {status} — {phrase}: {message}",
                phrase = verdict.phrase()
            );
            if let Some(hint) = corrective_hint(Some(status), &message) {
                text.push_str(&format!("\n\u{2192} {hint}"));
            }
            anyhow::anyhow!(text)
        }
        other => anyhow::anyhow!(other),
    }
}

/// The corrective action for the failure a first run actually hits: the
/// configured model is not the one this endpoint serves.
///
/// The default `--model` is a placeholder from the maintainer's machine, so a
/// stranger's first launch names a model their server has never heard of. The
/// provider answers with a bare rejection, which states the observed state and
/// nothing else — the one case where the fix is a single command away, and the
/// message was the only place it could be said.
///
/// `None` for status when the server reported the problem mid-stream rather
/// than as a response code. Pure, so the wording is testable without a server.
fn corrective_hint(status: Option<u16>, message: &str) -> Option<&'static str> {
    const HINT: &str = "check --base-url ends in /v1, then run /models to see which model ids this endpoint serves";

    let lower = message.to_ascii_lowercase();
    // Both halves are required: "model" alone would fire on an overload or a
    // context-length complaint, where this hint is just noise.
    let names_a_model = lower.contains("model");
    let rejects_it = lower.contains("not found")
        || lower.contains("does not exist")
        || lower.contains("unknown")
        || lower.contains("no such");

    if names_a_model && rejects_it {
        Some(HINT)
    } else if status == Some(404) {
        // A 404 on the chat route is a bad base-url path or a bad model id, and
        // the two are indistinguishable from here — so the hint covers both.
        Some(HINT)
    } else {
        None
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
/// rejects. The single-entry exception mirrors `pick_catalog_model`; explicit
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

mod tool_blocks;

pub use tool_blocks::*;

#[cfg(test)]
mod tests;
