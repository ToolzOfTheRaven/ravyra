//! `ScovilleModelGateway` — the `ModelGateway` port backed by the legacy
//! `LlmClient`.
//!
//! The application sees only a typed `ToolCall` or a visible answer; the wire
//! protocol — tool-block syntax, thinking markup, usage fields — stays here,
//! per the handover contract that transport owns the wire. `LlmClient` owns
//! the scoville stream folding; this adapter decodes canonical envelopes,
//! maps technical failures to `DomainError::Port`, and shapes `ModelReply`.

use ravyra_domain::error::DomainError;
use ravyra_domain::message::ToolCall;
use ravyra_domain::ports::{
    BoxFuture, CancelToken, CanonicalMessage, ModelGateway, ModelReply, port_error,
};
use serde_json::Value;

use crate::llm::{
    AssistantTurn, LlmClient, count_tool_blocks, text_without_thinking, thinking_content,
    visible_reply,
};

/// The local OpenAI-compatible gateway: one legacy [`LlmClient`] behind the
/// [`ModelGateway`] port.
pub struct ScovilleModelGateway {
    client: LlmClient,
}

impl ScovilleModelGateway {
    /// Wrap an already-configured client (endpoint, model, thinking shape).
    pub fn new(client: LlmClient) -> Self {
        Self { client }
    }
}

impl ModelGateway for ScovilleModelGateway {
    fn chat<'a>(
        &'a self,
        messages: &'a [CanonicalMessage],
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<ModelReply, DomainError>> {
        Box::pin(async move {
            let wire = decode_messages(messages)?;
            let turn = self
                .client
                .chat(&wire, cancel.shared())
                .await
                .map_err(|error| port_error("model_gateway", format!("{error:#}")))?;
            Ok(reply_from_turn(&turn))
        })
    }

    fn context_window<'a>(&'a self) -> BoxFuture<'a, Result<Option<usize>, DomainError>> {
        Box::pin(async move { Ok(self.client.fetch_context_window().await) })
    }
}

/// Decode canonical envelopes into the wire JSON the legacy client expects.
/// A canonical message is opaque JSON by port design; an invalid envelope is
/// an adapter failure, reported with the offending index.
fn decode_messages(messages: &[CanonicalMessage]) -> Result<Vec<Value>, DomainError> {
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            serde_json::from_str(message.as_str()).map_err(|error| {
                port_error(
                    "model_gateway",
                    format!("canonical message {index} is not valid JSON: {error}"),
                )
            })
        })
        .collect()
}

/// Shape one legacy assistant turn into the port's `ModelReply`.
///
/// `text` is the visible answer only — thinking and tool blocks stripped,
/// because the application emits it as user-visible output; `stored_turn` is
/// the transcript form (thinking stripped, tool block kept), which the
/// application persists so a tool result stays paired with its call;
/// `thinking` is the reasoning for the thinking box; `tool_call` carries the
/// canonical JSON when the wire block parsed. `unparsable_tool_blocks` counts
/// detected but broken blocks only when no valid call came out — exactly what
/// the application's per-turn ceiling exists to catch.
fn reply_from_turn(turn: &AssistantTurn) -> ModelReply {
    ModelReply {
        text: visible_reply(&turn.content),
        stored_turn: text_without_thinking(&turn.content).trim().to_string(),
        thinking: thinking_content(&turn.content),
        tool_call: turn
            .tool_call
            .as_ref()
            .map(|value| ToolCall(value.to_string())),
        prompt_tokens: turn.prompt_tokens,
        unparsable_tool_blocks: if turn.tool_call.is_some() {
            0
        } else {
            count_tool_blocks(&turn.content)
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(content: &str, tool_call: Option<Value>) -> AssistantTurn {
        // `tool_calls` mirrors `tool_call` so the two fields cannot disagree in
        // a test: a batch of one is exactly what a single call is.
        let tool_calls = tool_call.clone().into_iter().collect();
        AssistantTurn {
            content: content.to_string(),
            tool_call,
            tool_calls,
            prompt_tokens: None,
            usage: None,
        }
    }

    #[test]
    fn a_plain_reply_carries_text_and_no_call() {
        let reply = reply_from_turn(&turn("all done~", None));
        assert_eq!(reply.text, "all done~");
        assert_eq!(reply.thinking, None);
        assert_eq!(reply.tool_call, None);
        assert_eq!(reply.unparsable_tool_blocks, 0);
    }

    #[test]
    fn thinking_markup_becomes_the_typed_thinking_field() {
        let reply = reply_from_turn(&turn("<thinking>ponder</thinking>done", None));
        assert_eq!(reply.thinking.as_deref(), Some("ponder"));
        assert_eq!(reply.text, "done");
    }

    #[test]
    fn a_parsed_tool_call_serializes_to_canonical_json() {
        let call = serde_json::json!({"tool": "read", "file_path": "a.txt"});
        let reply = reply_from_turn(&turn(
            "```tool\n{\"tool\":\"read\"}\n```",
            Some(call.clone()),
        ));
        assert_eq!(reply.tool_call, Some(ToolCall(call.to_string())));
        // The tool block must not leak into the visible answer.
        assert!(!reply.text.contains("```tool"));
    }

    #[test]
    fn the_stored_turn_keeps_the_tool_block_and_drops_thinking() {
        let call = serde_json::json!({"tool": "read", "file_path": "a.txt"});
        let reply = reply_from_turn(&turn(
            "<thinking>ponder</thinking>reading it\n```tool\n{\"tool\":\"read\"}\n```",
            Some(call),
        ));
        // Visible answer: no thinking, no tool block.
        assert_eq!(reply.text, "reading it");
        // Transcript form: thinking gone, tool block kept so the result stays
        // paired with its call.
        assert!(reply.stored_turn.contains("```tool"));
        assert!(!reply.stored_turn.contains("ponder"));
        assert!(reply.stored_turn.contains("reading it"));
    }

    #[test]
    fn broken_tool_blocks_are_counted_only_without_a_valid_call() {
        let broken = "```tool\n{\"tool\": \"\"}\n```";
        let failed = reply_from_turn(&turn(broken, None));
        assert_eq!(failed.unparsable_tool_blocks, 1);
        assert_eq!(failed.tool_call, None);

        // Once a valid call came out, leftover markers are not failures.
        let ok = reply_from_turn(&turn(broken, Some(serde_json::json!({"tool": "bash"}))));
        assert_eq!(ok.unparsable_tool_blocks, 0);
    }

    #[test]
    fn prompt_tokens_pass_through() {
        let mut assistant = turn("hi", None);
        assistant.prompt_tokens = Some(123);
        assert_eq!(reply_from_turn(&assistant).prompt_tokens, Some(123));
    }

    #[test]
    fn canonical_messages_decode_in_order() {
        let messages = [
            CanonicalMessage(r#"{"role":"user","content":"a"}"#.to_string()),
            CanonicalMessage(r#"{"role":"assistant","content":"b"}"#.to_string()),
        ];
        let wire = decode_messages(&messages).expect("valid envelopes");
        assert_eq!(wire.len(), 2);
        assert_eq!(wire[0]["role"], "user");
    }

    #[test]
    fn an_invalid_envelope_fails_closed_as_a_port_error() {
        let messages = [CanonicalMessage("not json".to_string())];
        let error = decode_messages(&messages).expect_err("must fail closed");
        assert!(
            matches!(error, DomainError::Port { .. }),
            "expected a port error, got {error:?}"
        );
    }
}
