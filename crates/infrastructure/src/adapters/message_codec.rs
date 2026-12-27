//! JSON codec bridging the domain's typed [`Message`] and the canonical
//! OpenAI-compatible wire/persistence envelope.
//!
//! Neither the domain nor the application layer knows JSON. This adapter owns
//! the `{"role": ..., "content": ...}` shape, including multimodal content
//! parts (`text` and `image_url`) and the leading decoded image header the
//! domain uses to price attachments without decoding base64.

use base64::Engine as _;
use ravyra_domain::error::DomainError;
use ravyra_domain::message::{Content, ContentPart, ImageRef, Message, Role};
use ravyra_domain::ports::{CanonicalMessage, MessageCodec, port_error};
use serde_json::{Value, json};

/// Bytes of a PNG header needed by the domain's pixel-derived token pricing.
const PNG_HEADER_BYTES: usize = 24;
/// Bytes of a JPEG header scanned for its start-of-frame marker.
const JPEG_HEADER_SCAN_BYTES: usize = 64 * 1024;

/// JSON-backed codec for session transcripts and model requests.
#[derive(Clone, Copy, Debug, Default)]
pub struct JsonlMessageCodec;

impl MessageCodec for JsonlMessageCodec {
    fn encode(&self, messages: &[Message]) -> Result<Vec<CanonicalMessage>, DomainError> {
        messages
            .iter()
            .map(|message| {
                let content = match &message.content {
                    Content::Text(text) => json!(text),
                    Content::Parts(parts) => {
                        let parts: Vec<Value> = parts
                            .iter()
                            .map(|part| match part {
                                ContentPart::Text(text) => json!({"type": "text", "text": text}),
                                ContentPart::Image(image) => json!({
                                    "type": "image_url",
                                    "image_url": {"url": image.url},
                                }),
                            })
                            .collect();
                        Value::Array(parts)
                    }
                };
                let value = json!({"role": message.role.as_str(), "content": content});
                serde_json::to_string(&value)
                    .map(CanonicalMessage)
                    .map_err(|error| port_error("message_codec.encode", error.to_string()))
            })
            .collect()
    }

    fn decode(&self, messages: &[CanonicalMessage]) -> Result<Vec<Message>, DomainError> {
        messages
            .iter()
            .map(|message| {
                let value: Value = serde_json::from_str(message.as_str())
                    .map_err(|error| port_error("message_codec.decode", error.to_string()))?;
                let role = value
                    .get("role")
                    .and_then(Value::as_str)
                    .and_then(Role::from_name)
                    .ok_or_else(|| {
                        port_error(
                            "message_codec.decode",
                            "message is missing a valid 'role' (system, user, assistant)",
                        )
                    })?;
                let content = decode_content(value.get("content"))?;
                Ok(Message { role, content })
            })
            .collect()
    }
}

fn decode_content(content: Option<&Value>) -> Result<Content, DomainError> {
    match content {
        Some(Value::String(text)) => Ok(Content::Text(text.clone())),
        Some(Value::Array(parts)) => {
            let decoded = parts
                .iter()
                .map(|part| match part.get("type").and_then(Value::as_str) {
                    Some("text") => Ok(ContentPart::Text(
                        part.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    )),
                    Some("image_url") => {
                        let url = part
                            .get("image_url")
                            .and_then(|image| image.get("url"))
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                port_error(
                                    "message_codec.decode",
                                    "image_url part has no 'url' string",
                                )
                            })?;
                        Ok(ContentPart::Image(ImageRef {
                            url: url.to_string(),
                            header: image_header(url),
                        }))
                    }
                    other => Err(port_error(
                        "message_codec.decode",
                        format!(
                            "unsupported content part type {other:?}; expected text or image_url"
                        ),
                    )),
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Content::Parts(decoded))
        }
        Some(other) => Err(port_error(
            "message_codec.decode",
            format!("unsupported content shape {other}; expected a string or part array"),
        )),
        None => Ok(Content::Text(String::new())),
    }
}

/// Extract the leading decoded bytes of a data-URL image without decoding the
/// whole payload. Mirrors the legacy `compaction::decode_header` so the domain
/// prices the same image dimensions from the same header bytes.
pub(crate) fn image_header(url: &str) -> Vec<u8> {
    use base64::engine::general_purpose::STANDARD;
    let Some((mime, payload)) = url.split_once("base64,") else {
        return Vec::new();
    };
    let want = if mime.contains("jpeg") {
        JPEG_HEADER_SCAN_BYTES
    } else {
        PNG_HEADER_BYTES
    };
    let bytes = payload.as_bytes();
    let mut out = Vec::new();
    let mut position = 0;
    while out.len() < want && position < bytes.len() {
        let chunk = (bytes.len() - position).min(want * 2).min(4096) / 4 * 4;
        if chunk == 0 {
            break;
        }
        match STANDARD.decode(&bytes[position..position + chunk]) {
            Ok(decoded) => out.extend_from_slice(&decoded),
            Err(_) => break,
        }
        position += chunk;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;

    #[test]
    fn text_messages_round_trip_through_canonical_json() {
        let codec = JsonlMessageCodec;
        let messages = vec![
            Message::text(Role::System, "you are Ravyra"),
            Message::text(Role::User, "TOOL_RESULT: {\"ok\": true}"),
        ];
        let wire = codec.encode(&messages).unwrap();
        // Wire shape, not key order: serde_json maps sort keys, so assert fields.
        let first: serde_json::Value = serde_json::from_str(wire[0].as_str()).unwrap();
        assert_eq!(first["role"], "system");
        assert_eq!(first["content"], "you are Ravyra");
        assert_eq!(codec.decode(&wire).unwrap(), messages);
    }

    #[test]
    fn multimodal_parts_round_trip_and_keep_an_image_header() {
        let codec = JsonlMessageCodec;
        // 24-byte minimal PNG header with IHDR dimensions 2x3.
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        png[16..24].copy_from_slice(
            &2u32
                .to_be_bytes()
                .iter()
                .chain(&3u32.to_be_bytes())
                .copied()
                .collect::<Vec<_>>(),
        );
        let url = format!("data:image/png;base64,{}", STANDARD.encode(&png));
        let message = Message {
            role: Role::User,
            content: Content::Parts(vec![
                ContentPart::Text("describe this".into()),
                ContentPart::Image(ImageRef {
                    url: url.clone(),
                    header: png.clone(),
                }),
            ]),
        };
        let wire = codec.encode(core::slice::from_ref(&message)).unwrap();
        assert!(wire[0].as_str().contains("\"type\":\"image_url\""));
        let decoded = codec.decode(&wire).unwrap();
        assert_eq!(decoded, vec![message]);
        assert_eq!(decoded[0].content.text(), "describe this");
    }

    #[test]
    fn malformed_or_unknown_content_fails_closed() {
        let codec = JsonlMessageCodec;
        assert!(
            codec
                .decode(&[CanonicalMessage("not json".into())])
                .is_err()
        );
        assert!(
            codec
                .decode(&[CanonicalMessage(
                    r#"{"role":"user","content":[{"type":"audio"}]}"#.into()
                )])
                .is_err()
        );
    }
}
