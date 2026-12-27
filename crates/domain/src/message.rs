//! The conversation aggregate's vocabulary: roles, messages and markers.
//!
//! Messages are typed here, not `serde_json::Value`: the domain owns what a
//! message *means* (a role, text, image references), while adapters own how it
//! is serialized on disk or on the scoville wire. Tool results and injected
//! summaries are `role: "user"` messages in this harness, identified by the
//! marker prefixes below — preserving those markers is a domain invariant,
//! because compaction's tail boundary depends on recognizing them.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Marker prefix every tool-result message carries.
pub const TOOL_RESULT_PREFIX: &str = "TOOL_RESULT: ";
/// Marker prefix of a Layer-1 tombstone. Appended *after* `TOOL_RESULT: ` so
/// a masked message still parses as a tool result and tail slicing never starts
/// with an orphaned result.
pub const TOMBSTONE_PREFIX: &str = "[pruned ";
/// Prefix of an injected context-summary message.
pub const SUMMARY_PREFIX: &str = "[CONTEXT SUMMARY] ";

/// Who authored a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "system" => Some(Self::System),
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            _ => None,
        }
    }
}

/// A vision attachment. `header` holds the leading decoded bytes of the image
/// (PNG IHDR / JPEG SOF), which lets the domain price the image by its pixel
/// dimensions without decoding or depending on an image crate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    pub url: String,
    pub header: Vec<u8>,
}

/// One part of a multimodal message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentPart {
    Text(String),
    Image(ImageRef),
}

/// Message content: plain text, or a sequence of text/image parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl Content {
    /// Concatenated text of every text part, ignoring images.
    pub fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text(text) => Some(text.as_str()),
                    ContentPart::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// A single conversation message, independent of any wire or persistence format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub content: Content,
}

impl Message {
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: Content::Text(content.into()),
        }
    }

    /// The readable text of this message (images contribute nothing).
    pub fn text_content(&self) -> String {
        self.content.text()
    }

    /// True for the `role: "user"` messages carrying a tool result.
    pub fn is_tool_result(&self) -> bool {
        self.role == Role::User && self.text_content().starts_with(TOOL_RESULT_PREFIX)
    }

    /// True for a Layer-1 tombstoned tool result.
    pub fn is_tombstone(&self) -> bool {
        let text = self.text_content();
        text.strip_prefix(TOOL_RESULT_PREFIX)
            .unwrap_or(&text)
            .starts_with(TOMBSTONE_PREFIX)
    }

    /// True for an injected context-summary message.
    pub fn is_summary(&self) -> bool {
        self.text_content().starts_with(SUMMARY_PREFIX)
    }
}

/// A tool call emitted by the model as a canonical JSON object string.
///
/// The schema itself belongs to the tool layer; the domain only needs an opaque
/// call identity to sequence turns and detect repetition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall(pub String);

impl ToolCall {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Outcome of executing a tool call (canonical JSON string), plus an optional
/// image attachment passed through the same vision channel as `view_image`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolResult {
    pub json: String,
    pub image: Option<ImageRef>,
}

/// Format a tombstone for a pruned tool result of `tokens` tokens.
pub fn tombstone_text(tokens: usize, preview: &str) -> String {
    let preview = if preview.is_empty() {
        "tool result".to_string()
    } else {
        preview.to_string()
    };
    alloc::format!(
        "{TOOL_RESULT_PREFIX}{TOMBSTONE_PREFIX}{tokens} tokens: {preview} — full text preserved in the session transcript]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    #[test]
    fn tool_result_and_tombstone_markers_are_recognized() {
        let result = Message::text(Role::User, "TOOL_RESULT: {\"ok\": true}");
        assert!(result.is_tool_result());
        assert!(!result.is_tombstone());

        let tombstone = Message::text(
            Role::User,
            "TOOL_RESULT: [pruned 300 tokens: done — full text preserved in the session transcript]",
        );
        assert!(tombstone.is_tool_result());
        assert!(tombstone.is_tombstone());
    }

    #[test]
    fn summary_and_assistant_messages_are_not_tool_results() {
        assert!(Message::text(Role::User, "[CONTEXT SUMMARY] 1. OBJECTIVE: x").is_summary());
        assert!(!Message::text(Role::Assistant, "TOOL_RESULT: x").is_tool_result());
    }

    #[test]
    fn multipart_text_is_concatenated() {
        let message = Message {
            role: Role::User,
            content: Content::Parts(vec![
                ContentPart::Text("first".into()),
                ContentPart::Image(ImageRef {
                    url: "data:image/png;base64,AAAA".into(),
                    header: Vec::new(),
                }),
                ContentPart::Text("second".into()),
            ]),
        };
        assert_eq!(message.text_content(), "first\nsecond");
    }

    #[test]
    fn tombstone_keeps_the_tool_result_prefix() {
        let text = tombstone_text(900, "first line");
        let message = Message::text(Role::User, text.clone());
        assert!(message.is_tool_result());
        assert!(message.is_tombstone());
        assert!(text.contains("900 tokens"));
    }
}
