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

/// Remove the first ```tool {...}``` block, keeping only visible prose.
pub fn text_without_tool_call(content: &str) -> String {
    let Some(start) = content.find("```tool") else {
        return content.trim().to_string();
    };
    let Some(rel_end) = content[start + 7..].find("```") else {
        return content.trim().to_string();
    };
    let end = start + 7 + rel_end + 3;
    format!("{}{}", &content[..start], &content[end..])
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::{parse_context_window, Config, LlmClient};
    use serde_json::json;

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
