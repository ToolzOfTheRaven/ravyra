//! OpenAI-compatible chat client with streaming support.

use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::config::Config;
use crate::models::{normalize_base_url, ModelConfig, ThinkingMode};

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
}

impl LlmClient {
    pub fn new(config: Config) -> Self {
        Self {
            http: reqwest::Client::new(),
            config,
        }
    }

    /// Update the active model configuration.
    pub fn set_model_config(&mut self, cfg: &ModelConfig) {
        self.config.base_url = normalize_base_url(&cfg.base_url);
        self.config.model = cfg.model.trim().to_string();
        self.config.thinking = cfg.thinking;
        self.config.vision = cfg.vision;
        self.config.model_supports_images = matches!(cfg.vision, crate::models::VisionMode::On);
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
            .timeout(std::time::Duration::from_secs(3))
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
    pub async fn fetch_models(&self) -> Result<Vec<String>> {
        let response = self
            .http
            .get(format!("{}/models", self.config.base_url))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .context("requesting /models")?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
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
            .timeout(std::time::Duration::from_secs(3))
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
    /// whatever arrived so far) when `cancel` is set. Generic over the
    /// callback so the returned future stays `Send` when the closure is.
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
        apply_thinking_mode(&mut body, self.config.thinking);

        let response = self
            .http
            .post(format!("{}/chat/completions", self.config.base_url))
            .json(&body)
            .send()
            .await
            .context("chat/completions request failed")?;

        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!("LLM server error {status}: {text}");
        }

        let mut stream = response.bytes_stream();
        let mut buffer = String::new();
        let mut full = String::new();
        let mut reasoning_open = false;

        while let Some(chunk) = stream.next().await {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let chunk = chunk.context("reading stream chunk")?;
            buffer.push_str(&String::from_utf8_lossy(&chunk));

            while let Some(pos) = buffer.find('\n') {
                let line = buffer[..pos].trim().to_string();
                buffer.drain(..=pos);
                if let Some(delta) = parse_sse_delta(&line) {
                    if !delta.reasoning.is_empty() {
                        if !reasoning_open {
                            reasoning_open = true;
                            let tag = "<thinking>";
                            on_delta(tag);
                            full.push_str(tag);
                        }
                        on_delta(&delta.reasoning);
                        full.push_str(&delta.reasoning);
                    }
                    if !delta.content.is_empty() {
                        if reasoning_open {
                            reasoning_open = false;
                            let tag = "</thinking>";
                            on_delta(tag);
                            full.push_str(tag);
                        }
                        on_delta(&delta.content);
                        full.push_str(&delta.content);
                    }
                }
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
        })
    }
}

/// Apply thinking/reasoning mode to the request body for OpenAI-compatible
/// local servers. Only add fields when a mode is explicitly selected to avoid
/// breaking servers that reject unknown parameters.
fn apply_thinking_mode(body: &mut Value, mode: ThinkingMode) {
    let Some(effort) = mode.reasoning_effort() else {
        return;
    };
    body["reasoning_effort"] = json!(effort);
    // Some backends use a nested `reasoning` object.
    body["reasoning"] = json!({"effort": effort});
    // llama.cpp-compatible servers accept this toggle.
    body["chat_template_kwargs"] = json!({"enable_thinking": true});
}

/// Best-effort: infer whether a model supports image/vision inputs from /models metadata.
fn parse_model_supports_images(body: &Value, model: &str) -> Option<bool> {
    let data = body["data"].as_array()?;
    let entry = data
        .iter()
        .find(|m| m["id"].as_str() == Some(model))
        .or_else(|| data.first())?;

    for key in ["supports_vision", "vision", "image_input", "supports_images", "multimodal"] {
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
        let has_image = mods.iter().any(|m| m.as_str().is_some_and(|s| {
            let s = s.to_ascii_lowercase();
            s.contains("image") || s.contains("vision")
        }));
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
        "vision", "-vl", "_vl", "vl-", "llava", "pixtral", "minicpm-v", "moondream",
        "qwen2-vl", "qwen2.5-vl", "qwen-vl", "gemma-3", "idefics", "internvl",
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
/// OpenAI-compatible servers (vLLM, llama.cpp, LM Studio).
fn parse_context_window(body: &Value, model: &str) -> Option<usize> {
    let data = body["data"].as_array()?;
    let entry = data
        .iter()
        .find(|m| m["id"].as_str() == Some(model))
        .or_else(|| data.first())?;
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

/// The fence that opens every tool-call block.
const TOOL_FENCE: &str = "```tool";

/// Remove every ```tool {...}``` block (closed or still streaming),
/// keeping only visible prose. An unclosed block at the end is dropped
/// entirely so partial JSON never reaches the transcript.
pub fn text_without_tool_call(content: &str) -> String {
    let mut result = String::new();
    let mut rest = content;
    while let Some(start) = rest.find(TOOL_FENCE) {
        result.push_str(&rest[..start]);
        rest = &rest[start + TOOL_FENCE.len()..];
        match rest.find("```") {
            Some(rel) => rest = &rest[rel + 3..],
            None => {
                rest = "";
                break;
            }
        }
    }
    result.push_str(rest);
    result.trim().to_string()
}

/// A tool call as far as the live stream has revealed it.
pub struct LiveToolCall {
    /// Tool name, or `"?"` while not yet parseable.
    pub tool: String,
    /// One-line, truncated view of the arguments received so far.
    pub args_preview: String,
}

/// Split streaming text into prose (tool blocks removed) and the body of the
/// first tool block — partial while still streaming, complete once the fence
/// closed. Returns `(prose, Some(body))` when a block is present.
pub fn split_tool_block(content: &str) -> (String, Option<String>) {
    let Some(start) = content.find(TOOL_FENCE) else {
        return (content.to_string(), None);
    };
    let body_start = start + TOOL_FENCE.len();
    let (body, tail) = match content[body_start..].find("```") {
        Some(rel) => (&content[body_start..body_start + rel], &content[body_start + rel + 3..]),
        None => (&content[body_start..], ""),
    };
    // A later block in the same message keeps streaming; strip it too.
    let prose = text_without_tool_call(&format!("{}{}", &content[..start], tail));
    (prose, Some(body.trim().to_string()))
}

/// Best-effort view of a (possibly partial) tool-block body: the tool name
/// and a one-line argument preview for the live card template.
pub fn salvage_live_tool_call(body: &str) -> LiveToolCall {
    if let Ok(value) = serde_json::from_str::<Value>(body.trim()) {
        let tool = value
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        return LiveToolCall {
            tool,
            args_preview: compact_args(&value),
        };
    }
    LiveToolCall {
        tool: salvage_tool_name(body),
        args_preview: one_line_truncated(body.trim(), 72),
    }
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

/// `key=value` pairs (excluding `tool`), one line, truncated.
fn compact_args(value: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(object) = value.as_object() {
        for (key, val) in object {
            if key == "tool" {
                continue;
            }
            let rendered = match val {
                Value::String(text) => one_line_truncated(text, 48),
                other => one_line_truncated(&other.to_string(), 48),
            };
            parts.push(format!("{key}={rendered}"));
        }
    }
    one_line_truncated(&parts.join(", "), 120)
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

#[cfg(test)]
mod tests {
    use super::{
        parse_context_window, salvage_live_tool_call, split_tool_block,
        text_without_tool_call, Config, LlmClient,
    };
    use serde_json::json;

    #[test]
    fn strips_every_closed_tool_block() {
        let content = "before ```tool {\"tool\":\"read\"}``` middle ```tool {\"tool\":\"bash\"}``` after";
        let prose = text_without_tool_call(content);
        assert!(prose.contains("before") && prose.contains("middle") && prose.contains("after"));
        assert!(!prose.contains("tool"));
    }

    #[test]
    fn strips_unclosed_trailing_tool_block() {
        let content = "prose ```tool {\"tool\":\"ba";
        assert_eq!(text_without_tool_call(content), "prose");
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
    fn salvage_falls_back_to_question_mark() {
        let live = salvage_live_tool_call("{\"comm");
        assert_eq!(live.tool, "?");
    }

    #[test]
    fn reads_context_length_for_configured_model() {
        let body = json!({"data": [{"id": "other", "context_length": 8192},
                                   {"id": "mine", "context_length": 131072}]});
        assert_eq!(parse_context_window(&body, "mine"), Some(131_072));
    }

    #[test]
    fn falls_back_to_first_model_and_llama_cpp_fields() {
        let body = json!({"data": [{"id": "x", "meta": {"n_ctx": 131072}}]});
        assert_eq!(parse_context_window(&body, "missing"), Some(131_072));
    }

    #[test]
    fn none_when_server_reports_nothing() {
        let body = json!({"data": [{"id": "x"}]});
        assert_eq!(parse_context_window(&body, "x"), None);
        assert_eq!(parse_context_window(&json!({}), "x"), None);
    }

    /// Live check against the local inference server (run with `--ignored`).
    #[tokio::test]
    #[ignore]
    async fn live_server_reports_context_window() {
        let config = Config {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: "qwen4-35b-a3b-ud-iq4_xs".to_string(),
            thinking: crate::models::ThinkingMode::Off,
            vision: crate::models::VisionMode::Auto,
            model_supports_images: false,
            workdir: std::env::current_dir().unwrap(),
            home: std::env::temp_dir(),
            initial_message: None,
            settings: Default::default(),
        };
        let client = LlmClient::new(config);
        let ctx = client.fetch_context_window().await;
        eprintln!("live context window: {ctx:?}");
        assert_eq!(ctx, Some(131_072));
    }
}

/// Pull the first ```tool {...}``` JSON block out of the model output.
fn extract_tool_call(content: &str) -> Option<Value> {
    let start = content.find("```tool")?;
    let body = &content[start + 7..];
    let end = body.find("```")?;
    serde_json::from_str(body[..end].trim()).ok()
}
