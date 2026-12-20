//! OpenAI-compatible chat client with streaming support.

use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// M12: these bounds are shared with the Tor HTTP stack through `crate::net`,
// so the two transports cannot drift apart on timeout or redirect policy. Only
// the cancel-watcher interval below is specific to this stream.
use crate::net::{
    classify_status, MAX_ERROR_BODY_BYTES, MAX_REDIRECTS, METADATA_TIMEOUT,
    RESPONSE_HEADER_TIMEOUT, STREAM_IDLE_TIMEOUT,
};

/// Poll interval of the cancel watcher; bounds Esc latency against a silent
/// stream (the watcher is raced against every chunk read).
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);

use crate::config::Config;
use crate::models::{normalize_base_url, ModelConfig, ThinkingMode, ThinkingStyle};

/// Thin client over an OpenAI-compatible /chat/completions endpoint.
pub struct LlmClient {
    http: reqwest::Client,
    config: Config,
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
}

impl LlmClient {
    pub fn new(config: Config) -> Self {
        // Bound the connect phase so an unreachable server fails fast instead
        // of hanging the turn. Header wait and inter-chunk silence get their
        // own bounds in `chat_stream` (RESPONSE_HEADER_TIMEOUT /
        // STREAM_IDLE_TIMEOUT) so a wedged server can never freeze a turn.
        let built = reqwest::Client::builder()
            .connect_timeout(crate::net::CONNECT_TIMEOUT)
            // M12: one redirect budget for both stacks. reqwest's default (10)
            // differed from the Tor stack's, so the same URL was followed
            // further on one transport than the other.
            .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
            .build();
        // m6: a builder failure used to fall back to `reqwest::Client::new()`
        // in silence, which drops the connect timeout above — the one bound
        // that makes an unreachable server fail fast instead of hanging the
        // turn. The fallback is still the right behavior (a client without a
        // connect bound beats no client), but it is a *degraded* state, and a
        // degraded state nobody tells you about is indistinguishable from a
        // working one until it hangs.
        let http = match built {
            Ok(client) => client,
            Err(err) => {
                crate::notify::note(format!(
                    "HTTP client fell back to defaults: {err}. The {:?} connect timeout is not applied, so an unreachable server may hang the turn instead of failing fast.",
                    crate::net::CONNECT_TIMEOUT
                ));
                reqwest::Client::new()
            }
        };
        Self { http, config }
    }

    /// Update the active model configuration.
    pub fn set_model_config(&mut self, cfg: &ModelConfig) {
        self.config.base_url = normalize_base_url(&cfg.base_url);
        self.config.model = cfg.model.trim().to_string();
        self.config.thinking = cfg.thinking;
        self.config.vision = cfg.vision;
        self.config.thinking_style = cfg.thinking_style;
        // A new model invalidates any earlier probe result; the worker
        // re-probes right after and refreshes via set_vision_probe.
        self.config.vision_probe = None;
        self.config.model_supports_images =
            crate::models::resolve_image_support(self.config.vision, None);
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

    /// Best-effort lookup of the server-reported context window for the
    /// configured model, via the OpenAI-compatible `GET /models` endpoint.
    /// Returns `None` on any error or missing metadata.
    pub async fn fetch_context_window(&self) -> Option<usize> {
        let response = self
            .http
            .get(format!("{}/models", self.config.base_url))
            .timeout(METADATA_TIMEOUT)
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body: Value = response.json().await.ok()?;
        parse_context_window(&body, &self.config.model)
    }

    /// Fetch available model ids from the server (`GET /models`).
    ///
    /// Takes the cancel flag so an error body cannot outlive Esc (m1): the
    /// request-level `METADATA_TIMEOUT` stops covering the body once the headers
    /// arrive, which is exactly where a wedged server hides.
    pub async fn fetch_models(&self, cancel: &AtomicBool) -> Result<Vec<String>> {
        let response = self
            .http
            .get(format!("{}/models", self.config.base_url))
            .timeout(METADATA_TIMEOUT)
            .send()
            .await
            .context("requesting /models")?;
        if !response.status().is_success() {
            let status = response.status();
            let text = bounded_error_text(response, cancel, METADATA_TIMEOUT).await;
            anyhow::bail!("server error {status}: {text}");
        }
        let body: Value = response.json().await.context("parsing /models response")?;
        let mut models = body["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str().map(str::to_string))
            .collect::<Vec<_>>();
        models.sort();
        models.dedup();
        Ok(models)
    }

    /// Best-effort probe: does the configured model advertise image/vision input?
    /// Returns `None` when the server does not expose enough metadata.
    pub async fn fetch_model_supports_images(&self) -> Option<bool> {
        let response = self
            .http
            .get(format!("{}/models", self.config.base_url))
            .timeout(METADATA_TIMEOUT)
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body: Value = response.json().await.ok()?;
        parse_model_supports_images(&body, &self.config.model)
    }

    /// Buffered chat: send messages, return the complete assistant turn.
    pub async fn chat(&self, messages: &[Value], cancel: &AtomicBool) -> Result<AssistantTurn> {
        self.chat_stream(messages, cancel, |_| {}).await
    }

    /// Streaming chat: invoke `on_delta` for every content token as it
    /// arrives, then return the complete assistant turn. Stops early (with
    /// whatever arrived so far) when `cancel` is set — the cancel watcher is
    /// raced against every chunk read, so Esc works even while the socket is
    /// silent. Fails loudly if the server stops sending chunks for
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
        let mut body = json!({
            "model": self.config.model,
            "messages": messages,
            "stream": true,
            "temperature": 0.7,
        });
        apply_thinking_mode(&mut body, self.config.thinking, self.config.thinking_style);

        let response = tokio::time::timeout(
            RESPONSE_HEADER_TIMEOUT,
            self.http
                .post(format!("{}/chat/completions", self.config.base_url))
                .json(&body)
                .send(),
        )
        .await
        .context(format!(
            "server did not answer chat/completions within {}s — is the model or server wedged?",
            RESPONSE_HEADER_TIMEOUT.as_secs()
        ))?
        .context("chat/completions request failed")?;

        if !response.status().is_success() {
            let status = response.status();
            let text = bounded_error_text(response, cancel, STREAM_IDLE_TIMEOUT).await;
            // M12: the verdict comes from the shared rule, so the message says
            // whether *our* request was refused or the endpoint is simply
            // broken — the two need different reactions from the user.
            let verdict = classify_status(status.as_u16());
            anyhow::bail!(
                "LLM server error {status} — {phrase}: {text}",
                phrase = verdict.phrase()
            );
        }

        let mut stream = response.bytes_stream();
        // M2: raw bytes, not a `String`. `bytes_stream()` yields arbitrary HTTP
        // frame boundaries, so decoding each chunk on its own turns one
        // multi-byte character split across two chunks into two U+FFFD — in the
        // visible reply, the transcript and tool arguments. Newlines are ASCII,
        // so a character can never straddle a *line* boundary: buffering bytes
        // and decoding only complete lines keeps every character whole.
        let mut buffer: Vec<u8> = Vec::new();
        let mut full = String::new();
        let mut reasoning_open = false;
        // M11: the server's own prompt-token count, when it reports one.
        let mut prompt_tokens = None;

        loop {
            // Race the cancel watcher against one chunk read: Esc breaks out
            // even when the socket has gone silent, and a genuinely dead
            // connection surfaces as an error instead of an infinite hang.
            let next = tokio::select! {
                _ = wait_for_cancel(cancel) => break,
                chunk = tokio::time::timeout(STREAM_IDLE_TIMEOUT, stream.next()) => chunk,
            };
            match next {
                Err(_elapsed) => anyhow::bail!(
                    "LLM server went silent for {}s mid-stream — the connection is dead. \
                     Check the server (is the model still loaded?) and retry.",
                    STREAM_IDLE_TIMEOUT.as_secs()
                ),
                Ok(None) => break, // stream ended (EOF)
                Ok(Some(chunk)) => {
                    let chunk = chunk.context("reading stream chunk")?;
                    buffer.extend_from_slice(&chunk);

                    for line in take_complete_lines(&mut buffer) {
                        if let Some(delta) = parse_sse_delta(line.trim()) {
                            absorb_sse_delta(delta, &mut full, &mut reasoning_open, &mut on_delta);
                        }
                        // Usage rides on a chunk with no delta, so it is read
                        // separately — folding it into `parse_sse_delta` would
                        // drop it on every server that omits content there.
                        prompt_tokens =
                            crate::tokens::parse_prompt_tokens_usage(line.trim()).or(prompt_tokens);
                    }
                }
            }
        }
        // A server may close the stream without a final newline. Dropping the
        // tail of the buffer would lose the last content chunk from both the
        // visible reply and the persisted context.
        if !buffer.is_empty() {
            let tail = String::from_utf8_lossy(&buffer).trim().to_string();
            if let Some(delta) = parse_sse_delta(&tail) {
                absorb_sse_delta(delta, &mut full, &mut reasoning_open, &mut on_delta);
            }
            prompt_tokens = crate::tokens::parse_prompt_tokens_usage(&tail).or(prompt_tokens);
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
        })
    }
}

/// Read an error body without letting a server dump megabytes into the
/// transcript.
///
/// Some servers answer a 4xx/5xx with a full HTML page or a stack trace. The
/// message is for a human, so it is truncated at the shared cap; the status
/// code carries the diagnosis either way.
///
/// m1: the cap used to be applied *after* `response.text().await`, so the whole
/// body was already in memory — and the read itself was unbounded. A server that
/// answers 500 and then stalls mid-body hung the turn forever: the header
/// timeout covers only `.send()`, and this path had no cancel watcher, so Esc
/// could not break out either. Now the body is read chunk by chunk, stops the
/// moment the cap is reached, races Esc, and gives up after `STREAM_IDLE_TIMEOUT`
/// of silence.
async fn bounded_error_text(
    response: reqwest::Response,
    cancel: &AtomicBool,
    idle: Duration,
) -> String {
    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    let mut capped = false;

    loop {
        // Esc and the silence bound race the read: a stalled error body must
        // never be the thing that keeps a turn alive.
        let next = tokio::select! {
            _ = wait_for_cancel(cancel) => break,
            chunk = tokio::time::timeout(idle, stream.next()) => chunk,
        };
        match next {
            // Silence: keep what arrived and name the timeout as the reason.
            Err(_elapsed) => {
                capped = true;
                break;
            }
            Ok(None) => break, // EOF
            Ok(Some(chunk)) => match chunk {
                Ok(chunk) => {
                    let room = MAX_ERROR_BODY_BYTES.saturating_sub(buffer.len());
                    if chunk.len() >= room {
                        buffer.extend_from_slice(&chunk[..room]);
                        capped = true;
                        break;
                    }
                    buffer.extend_from_slice(&chunk);
                }
                // A broken body is still a diagnosis: keep what arrived rather
                // than losing the server's text entirely.
                Err(_) => {
                    capped = true;
                    break;
                }
            },
        }
    }
    // Cut on a character boundary before marking: a raw slice can end mid-
    // character, which a long German or CJK error page would do.
    let text = String::from_utf8_lossy(&buffer).into_owned();
    if !capped {
        return text;
    }
    let cut = text
        .char_indices()
        .take_while(|(offset, _)| *offset <= MAX_ERROR_BODY_BYTES)
        .last()
        .map(|(offset, ch)| offset + ch.len_utf8())
        .unwrap_or(0);
    format!("{} … [truncated]", &text[..cut])
}

/// Decode and consume every complete line in `buffer`, leaving any trailing
/// partial line (and any incomplete multi-byte character at its end) for the
/// next chunk.
fn take_complete_lines(buffer: &mut Vec<u8>) -> Vec<String> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in buffer.iter().enumerate() {
        if *byte == b'\n' {
            // A line ends on an ASCII newline, so its bytes are either valid
            // UTF-8 or genuinely truncated — never a character split in half by
            // a chunk boundary.
            lines.push(String::from_utf8_lossy(&buffer[start..index]).into_owned());
            start = index + 1;
        }
    }
    buffer.drain(..start);
    lines
}

/// Resolve when `cancel` is set. An `AtomicBool` can only be *polled*, so
/// this bridges it into a future `tokio::select!` can race against the
/// stream — the difference between "Esc works" and "Esc is ignored while a
/// hung socket swallows the turn".
async fn wait_for_cancel(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
    }
}

/// Apply thinking/reasoning mode to the request body, in the one request shape
/// the configured backend expects.
///
/// M10: this used to set `reasoning_effort`, a nested `reasoning` object *and*
/// llama.cpp's `chat_template_kwargs` in the same request. The comment claimed
/// that avoided breaking servers rejecting unknown parameters; sending three
/// vendor-specific shapes does the opposite — any server that validates its body
/// rejects the request outright. The style is now explicit (`thinking_style` in
/// `models.yaml`), and `ThinkingStyle::None` sends nothing at all.
fn apply_thinking_mode(body: &mut Value, mode: ThinkingMode, style: ThinkingStyle) {
    let Some(effort) = mode.reasoning_effort() else {
        return;
    };
    match style {
        ThinkingStyle::None => {}
        ThinkingStyle::OpenAi => body["reasoning_effort"] = json!(effort),
        ThinkingStyle::Nested => body["reasoning"] = json!({"effort": effort}),
        ThinkingStyle::ChatTemplate => {
            body["chat_template_kwargs"] = json!({"enable_thinking": true});
        }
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

/// Parsed content/reasoning delta from one SSE data line.
#[derive(Default)]
struct SseDelta {
    content: String,
    reasoning: String,
}

/// Fold one parsed delta into the accumulated reply and the stream callback.
fn absorb_sse_delta<F: FnMut(&str)>(
    delta: SseDelta,
    full: &mut String,
    reasoning_open: &mut bool,
    on_delta: &mut F,
) {
    if !delta.reasoning.is_empty() {
        if !*reasoning_open {
            *reasoning_open = true;
            let tag = "<thinking>";
            on_delta(tag);
            full.push_str(tag);
        }
        on_delta(&delta.reasoning);
        full.push_str(&delta.reasoning);
    }
    if !delta.content.is_empty() {
        if *reasoning_open {
            *reasoning_open = false;
            let tag = "</thinking>";
            on_delta(tag);
            full.push_str(tag);
        }
        on_delta(&delta.content);
        full.push_str(&delta.content);
    }
}

/// Parse one SSE line, returning content/reasoning deltas if present.
fn parse_sse_delta(line: &str) -> Option<SseDelta> {
    let data = line.strip_prefix("data: ")?;
    if data.trim() == "[DONE]" {
        return None;
    }
    let parsed = serde_json::from_str::<Value>(data).ok()?;
    let delta = &parsed["choices"][0]["delta"];
    let content = delta["content"].as_str().unwrap_or_default().to_string();
    // OpenAI-compatible servers use different field names for reasoning.
    let reasoning = delta["reasoning_content"]
        .as_str()
        .or_else(|| delta["reasoning"].as_str())
        .or_else(|| delta["thinking"].as_str())
        .unwrap_or_default()
        .to_string();
    if content.is_empty() && reasoning.is_empty() {
        return None;
    }
    Some(SseDelta { content, reasoning })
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
    use super::{
        absorb_sse_delta, apply_thinking_mode, bounded_error_text, extract_tool_call, human_size,
        json_object_in, parse_context_window, parse_model_supports_images, salvage_live_tool_call,
        split_tool_block, take_complete_lines, text_without_tool_call, tool_args_summary_of,
        Config, LlmClient, SseDelta, WRAPPER_CLOSE, WRAPPER_OPEN,
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// M2: a multi-byte character split across two HTTP chunks must survive.
    /// Decoding each chunk on its own used to replace both halves with U+FFFD.
    #[test]
    fn sse_chunk_split_multibyte_character_is_not_corrupted() {
        let line = "data: {\"delta\":{\"content\":\"\u{2665} \u{4f60}\u{597d}\"}}\n";
        let bytes = line.as_bytes();
        // Cut inside the first byte of a multi-byte character, as a real HTTP
        // frame boundary would.
        let cut = bytes
            .iter()
            .position(|byte| *byte == 0xe2)
            .expect("multibyte");
        let chunks: Vec<&[u8]> = vec![
            &bytes[..cut + 1],
            &bytes[cut + 1..cut + 2],
            &bytes[cut + 2..],
        ];

        let mut buffer = Vec::new();
        let mut decoded = Vec::new();
        for chunk in chunks {
            buffer.extend_from_slice(chunk);
            decoded.append(&mut take_complete_lines(&mut buffer));
        }

        assert_eq!(
            decoded,
            vec![line.trim().to_string()],
            "the split stays whole"
        );
        assert!(buffer.is_empty(), "the whole line was consumed");
    }

    /// A line arriving in pieces is only reported once its newline shows up;
    /// the partial tail stays buffered for the next chunk.
    #[test]
    fn take_complete_lines_holds_a_partial_line_back() {
        let mut buffer = Vec::new();
        buffer.extend_from_slice(b"data: {\"a\":");
        assert!(take_complete_lines(&mut buffer).is_empty());
        assert_eq!(buffer, b"data: {\"a\":");

        buffer.extend_from_slice(b"1}\nsecond\n");
        let lines = take_complete_lines(&mut buffer);
        assert_eq!(
            lines,
            vec!["data: {\"a\":1}".to_string(), "second".to_string()]
        );
        assert!(buffer.is_empty());
    }

    /// Byte-by-byte delivery: the worst case for chunk-boundary corruption.
    #[test]
    fn take_complete_lines_reassembles_a_one_byte_at_a_time_stream() {
        let payload = "data: \u{4e2d}\u{6587} emoji end\n";
        let mut buffer = Vec::new();
        let mut lines = Vec::new();
        for byte in payload.bytes() {
            buffer.push(byte);
            lines.append(&mut take_complete_lines(&mut buffer));
        }
        assert_eq!(lines, vec!["data: \u{4e2d}\u{6587} emoji end".to_string()]);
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
    fn sse_delta_folds_reasoning_and_content_into_one_reply() {
        let mut full = String::new();
        let mut reasoning_open = false;
        let mut streamed = String::new();
        absorb_sse_delta(
            SseDelta {
                content: "answer".to_string(),
                reasoning: "thought".to_string(),
            },
            &mut full,
            &mut reasoning_open,
            &mut |piece: &str| streamed.push_str(piece),
        );
        assert_eq!(full, "<thinking>thought</thinking>answer");
        assert_eq!(streamed, full);
        assert!(!reasoning_open);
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

    /// M10: a request carries exactly one reasoning shape. Sending `reasoning_effort`,
    /// a nested `reasoning` object and llama.cpp's `chat_template_kwargs` together
    /// made the request unsendable to any server that validates its body — the
    /// opposite of "compatible".
    #[test]
    fn thinking_mode_sends_exactly_one_backend_shape() {
        for style in [
            crate::models::ThinkingStyle::OpenAi,
            crate::models::ThinkingStyle::Nested,
            crate::models::ThinkingStyle::ChatTemplate,
        ] {
            let mut body = json!({"model": "m", "messages": []});
            apply_thinking_mode(&mut body, crate::models::ThinkingMode::High, style);

            let reasoning_fields = [
                body.get("reasoning_effort").is_some(),
                body.get("reasoning").is_some(),
                body.get("chat_template_kwargs").is_some(),
            ];
            assert_eq!(
                reasoning_fields.iter().filter(|present| **present).count(),
                1,
                "{style:?} must send one shape: {body}"
            );
        }
    }

    /// The default style sends nothing at all, which is the only shape every
    /// OpenAI-compatible server accepts — including the strict ones that reject
    /// unknown parameters.
    #[test]
    fn the_default_thinking_style_sends_no_reasoning_field() {
        let mut body = json!({"model": "m"});
        apply_thinking_mode(
            &mut body,
            crate::models::ThinkingMode::ExtraHigh,
            Default::default(),
        );
        assert_eq!(body, json!({"model": "m"}));

        // `Off` sends nothing under any style, too.
        for style in [
            crate::models::ThinkingStyle::None,
            crate::models::ThinkingStyle::OpenAi,
            crate::models::ThinkingStyle::Nested,
            crate::models::ThinkingStyle::ChatTemplate,
        ] {
            let mut body = json!({"model": "m"});
            apply_thinking_mode(&mut body, crate::models::ThinkingMode::Off, style);
            assert_eq!(body, json!({"model": "m"}), "off under {style:?}");
        }
    }

    /// The selected shape actually carries the selected effort, so a style is a
    /// transport detail and never silently changes the model's reasoning level.
    #[test]
    fn each_style_carries_the_selected_effort() {
        let mut flat = json!({});
        apply_thinking_mode(
            &mut flat,
            crate::models::ThinkingMode::Medium,
            crate::models::ThinkingStyle::OpenAi,
        );
        assert_eq!(flat["reasoning_effort"], json!("medium"));

        let mut nested = json!({});
        apply_thinking_mode(
            &mut nested,
            crate::models::ThinkingMode::Low,
            crate::models::ThinkingStyle::Nested,
        );
        assert_eq!(nested["reasoning"], json!({"effort": "low"}));

        let mut template = json!({});
        apply_thinking_mode(
            &mut template,
            crate::models::ThinkingMode::High,
            crate::models::ThinkingStyle::ChatTemplate,
        );
        assert_eq!(
            template["chat_template_kwargs"],
            json!({"enable_thinking": true})
        );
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
            workdir: std::env::temp_dir(),
            home: std::env::temp_dir(),
            initial_message: None,
            settings: Default::default(),
            persona: crate::persona::Persona::default(),
            offline: false,
        }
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

    /// m1: the cap is applied *while* reading, not after. A server that answers
    /// 500 and then stalls mid-body must not hold the turn, and its body must
    /// not enter memory past the cap.
    #[tokio::test]
    async fn stalled_error_body_stops_at_the_cap_instead_of_hanging() {
        // 512 KB of body: far past the 64 KB cap, so a correct read stops early.
        let base = stalling_error_server(512 * 1024).await;
        let client = LlmClient::new(stub_config(base.clone()));
        let cancel = AtomicBool::new(false);

        let response = client
            .http
            .post(format!("{base}/chat/completions"))
            .timeout(crate::net::METADATA_TIMEOUT)
            .send()
            .await
            .expect("the headers arrive before the stall");

        // The stall is 60s and the idle bound 300s, so returning within 15s
        // proves the cap stopped the read — not a timeout firing behind it.
        let text = tokio::time::timeout(
            Duration::from_secs(15),
            bounded_error_text(response, &cancel, crate::net::STREAM_IDLE_TIMEOUT),
        )
        .await
        .expect("the cap must end the read, not the idle timeout");

        assert!(
            text.ends_with("[truncated]"),
            "a capped body is marked: {} chars",
            text.chars().count()
        );
        assert!(
            text.chars().count() <= crate::net::MAX_ERROR_BODY_BYTES + 16,
            "the message stays near the cap, got {} chars",
            text.chars().count()
        );
    }

    /// m1: Esc breaks out of a stalled error body. This path had no cancel
    /// watcher at all before, so a wedged 500 body swallowed the whole turn.
    #[tokio::test]
    async fn cancel_breaks_out_of_a_stalled_error_body() {
        let base = stalling_error_server(4096).await;
        let client = LlmClient::new(stub_config(base.clone()));
        let cancel = Arc::new(AtomicBool::new(false));

        let response = client
            .http
            .post(format!("{base}/chat/completions"))
            .timeout(crate::net::METADATA_TIMEOUT)
            .send()
            .await
            .expect("the headers arrive before the stall");

        let setter = {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                cancel.store(true, Ordering::Relaxed);
            })
        };

        let text = tokio::time::timeout(
            Duration::from_secs(5),
            bounded_error_text(response, &cancel, crate::net::STREAM_IDLE_TIMEOUT),
        )
        .await
        .expect("Esc must end the read, not the 300s idle bound");

        setter.await.unwrap();
        // The 4 KB that arrived before Esc is kept — a broken body is still a
        // diagnosis — and it was not cut, so it carries no truncation marker.
        assert!(
            !text.ends_with("[truncated]"),
            "what arrived before Esc is kept whole"
        );
        assert_eq!(text.len(), 4096);
    }

    /// m1 end to end: `fetch_models` takes the cancel flag and surfaces the
    /// stalled body as an error instead of hanging the startup probe.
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
        assert!(
            error.to_string().contains("server error"),
            "the status is named: {error}"
        );
    }
}
