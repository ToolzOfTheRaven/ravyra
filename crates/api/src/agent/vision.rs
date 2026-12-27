//! Image payloads, MIME sniffing and multimodal message construction.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use base64::Engine as _;
use serde_json::{Value, json};

use crate::tui::app::ToolImage;
use ravyra_infrastructure::tools;

/// Text actually sent to the model: the cleaned text, except when every
/// token was an image ref that failed to resolve — then the original prose
/// is kept so the turn is not reduced to an empty "analyze nothing" message.
pub(crate) fn effective_user_text(
    original: &str,
    cleaned: &str,
    candidates: &[String],
    resolved: &[PathBuf],
) -> String {
    if cleaned.is_empty() && !candidates.is_empty() && resolved.is_empty() {
        original.to_string()
    } else {
        cleaned.to_string()
    }
}

const MAX_IMAGE_ATTACHMENTS: usize = 4;
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

pub(crate) fn build_user_message(text: &str, image_paths: &[PathBuf]) -> Result<Value> {
    if image_paths.is_empty() {
        return Ok(json!({"role":"user","content": text}));
    }
    anyhow::ensure!(
        image_paths.len() <= MAX_IMAGE_ATTACHMENTS,
        "too many images attached ({}). Maximum is {MAX_IMAGE_ATTACHMENTS}.",
        image_paths.len()
    );
    let mut parts: Vec<Value> = Vec::new();
    let prompt = if text.trim().is_empty() {
        "Please analyze the attached image(s).".to_string()
    } else {
        text.to_string()
    };
    parts.push(json!({"type":"text","text": prompt}));
    for path in image_paths {
        let meta = std::fs::metadata(path)
            .with_context(|| format!("reading image metadata {}", path.display()))?;
        anyhow::ensure!(
            meta.len() <= MAX_IMAGE_BYTES,
            "image {} is too large ({} bytes, max {MAX_IMAGE_BYTES} bytes)",
            path.display(),
            meta.len()
        );
        let bytes =
            std::fs::read(path).with_context(|| format!("reading image {}", path.display()))?;
        let (payload, mime) = vision_payload(path, &bytes);
        let b64 = base64::engine::general_purpose::STANDARD.encode(payload);
        let url = format!("data:{mime};base64,{b64}");
        parts.push(json!({"type":"image_url","image_url":{"url": url}}));
    }
    Ok(json!({"role":"user","content": parts}))
}

/// Prepare one attached image for the model: downscale it to the shared vision
/// bound, and report the MIME its bytes actually have.
///
/// The resize is what closes review m5. Attachments used to be base64-encoded
/// at full size while `view_image` capped the long edge at 1568px, so the same
/// file reached the model at two different resolutions — an oversized paste
/// burned vision tokens on detail no encoder keeps, and some servers rejected
/// it outright on their own tile limits.
///
/// Failures fall back to the original bytes. An undecodable format (animated
/// GIF, a file the decoder refuses) still goes out with its sniffed MIME:
/// sending a slightly large image is better than dropping the attachment, and
/// the server is the one that decides whether it can read it.
fn vision_payload(path: &Path, bytes: &[u8]) -> (Vec<u8>, &'static str) {
    match ravyra_infrastructure::tools::view_image::downscale_for_vision(bytes) {
        // The helper reports the MIME the returned bytes actually carry, so a
        // kept-small JPEG stays `image/jpeg` and a resampled one becomes PNG.
        Ok((payload, mime, _, _)) => (payload, mime),
        Err(_) => (bytes.to_vec(), image_mime_type(path, bytes)),
    }
}

/// MIME type for an attached image: sniff the content first (like pi's read
/// tool does) and fall back to the file extension. A mislabeled extension
/// would send the server the wrong MIME and get the attachment rejected.
pub(crate) fn image_mime_type(path: &Path, bytes: &[u8]) -> &'static str {
    let sniffed = match image::guess_format(bytes) {
        Ok(image::ImageFormat::Png) => Some("image/png"),
        Ok(image::ImageFormat::Jpeg) => Some("image/jpeg"),
        Ok(image::ImageFormat::Gif) => Some("image/gif"),
        Ok(image::ImageFormat::WebP) => Some("image/webp"),
        // Formats we cannot map (or cannot decode): let the extension decide.
        _ => None,
    };
    if let Some(mime) = sniffed {
        return mime;
    }
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => "application/octet-stream",
    }
}

/// Build the `TOOL_RESULT` user message, attaching a tool-generated PNG as an
/// `image_url` part when the model is image-capable.
///
/// The image is a base64 payload returned by `draw_picture::view`; it is
/// removed from the JSON *before* the text is formatted, so it can never be
/// persisted as text or shown in a tool card. Without vision the message is
/// plain text and says why the image was omitted (P3: a legible boundary).
/// Extract the inline-display payload from a tool result before the model
/// message consumes the base64 `image` key. Only image-attaching tools
/// (view_image, draw_picture view) produce one. Dimensions come from the
/// PNG IHDR — attached bytes are always PNG — with the tool's details as
/// fallback for hand-built results.
pub(crate) fn tool_image_payload(tool: &str, result: &Value) -> Option<ToolImage> {
    let b64 = result.get("image")?.as_str()?;
    let png = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    if png.len() < 24 {
        return None;
    }
    let (width, height) = png_dimensions(&png).or_else(|| {
        let details = &result["details"];
        Some((
            details["width"].as_u64()? as u32,
            details["height"].as_u64()? as u32,
        ))
    })?;
    let label = match result["details"]["path"].as_str() {
        Some(path) => format!("{tool}: {path}"),
        None => tool.to_string(),
    };
    Some(ToolImage {
        png,
        width,
        height,
        label,
    })
}

/// PNG IHDR dimensions: big-endian u32 width/height at byte offsets 16/20,
/// behind the 8-byte PNG signature. Returns None for non-PNG or truncated
/// input.
fn png_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if png.len() < 24 || png[0..8] != PNG_SIG {
        return None;
    }
    Some((
        u32::from_be_bytes([png[16], png[17], png[18], png[19]]),
        u32::from_be_bytes([png[20], png[21], png[22], png[23]]),
    ))
}

pub(crate) fn tool_result_message(mut result: Value, supports_images: bool) -> Value {
    let image = tools::take_tool_image(&mut result);
    let mut text = format!("TOOL_RESULT: {result}");
    if let Some(base64) = image {
        if supports_images {
            return json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": text},
                    {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{base64}")}}
                ],
            });
        }
        text.push_str("\n(image omitted: the current model is not image-capable)");
    }
    json!({"role": "user", "content": text})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testutil::temp_config;

    use super::super::attach::{parse_user_attachments, resolve_image_paths};
    use serde_json::json;

    #[test]
    fn build_user_message_rejects_oversized_images() {
        let (_config, dir) = temp_config();
        let path = dir.join("big.png");
        std::fs::write(&path, vec![0u8; (MAX_IMAGE_BYTES as usize) + 1]).unwrap();
        let err = build_user_message("x", &[path]).unwrap_err().to_string();
        assert!(err.contains("too large"));
    }

    /// A mislabeled file must be sent with the MIME its *bytes* claim
    /// (pi sniffs content, never trusts extensions).
    #[test]
    fn sniffs_mime_from_content_not_extension() {
        let (_config, dir) = temp_config();
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let path = dir.join("photo.png"); // wrong extension on purpose
        std::fs::write(&path, jpeg.into_inner()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(image_mime_type(&path, &bytes), "image/jpeg");
    }

    /// Unrecognizable content falls back to the extension instead of
    /// becoming application/octet-stream.
    #[test]
    fn falls_back_to_extension_when_content_is_not_an_image() {
        let (_config, dir) = temp_config();
        let path = dir.join("photo.webp");
        std::fs::write(&path, b"definitely not an image").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(image_mime_type(&path, &bytes), "image/webp");
    }

    /// End-to-end: the multipart payload carries the sniffed MIME.
    #[test]
    fn build_user_message_uses_sniffed_mime_for_mislabeled_files() {
        let (_config, dir) = temp_config();
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        let path = dir.join("weird.png");
        std::fs::write(&path, jpeg.into_inner()).unwrap();
        let message = build_user_message("look", &[path]).unwrap();
        let url = message["content"][1]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/jpeg;base64,"), "got {url:?}");
    }

    #[test]
    fn resolved_all_refs_keeps_empty_text_for_the_analyze_prompt() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("real.png"), "x").unwrap();
        let (text, candidates) = parse_user_attachments("real.png");
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert!(unresolved.is_empty());
        assert_eq!(
            effective_user_text("real.png", &text, &candidates, &resolved),
            "",
            "build_user_message substitutes the analyze prompt for empty text"
        );
    }

    /// A tool result carrying an image becomes a multimodal user message when
    /// the model is image-capable — and the base64 never leaks into the text.
    #[test]
    fn tool_result_with_image_becomes_a_multimodal_message() {
        let result = json!({
            "ok": true,
            "output": "canvas 16x16",
            "details": {"action": "view"},
            "image": "QUJD"
        });
        let message = tool_result_message(result, true);
        let parts = message["content"]
            .as_array()
            .expect("multimodal content array");
        assert_eq!(parts[0]["type"], "text");
        assert!(
            parts[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("TOOL_RESULT: ")
        );
        assert!(
            !parts[0]["text"].as_str().unwrap().contains("QUJD"),
            "no base64 in text"
        );
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/png;base64,QUJD");
    }

    /// Without vision the image is dropped and the omission is stated, so the
    /// model knows to use `save` instead (legible boundary, paper P6).
    #[test]
    fn tool_result_without_vision_drops_the_image_and_says_so() {
        let result = json!({"ok": true, "output": "done", "image": "QUJD"});
        let message = tool_result_message(result, false);
        let text = message["content"].as_str().expect("plain text content");
        assert!(text.contains("done"));
        assert!(!text.contains("QUJD"), "base64 dropped");
        assert!(
            text.contains("not image-capable"),
            "omission is stated: {text}"
        );
    }

    /// The worker extracts the inline-display payload before the model
    /// message consumes the base64 `image` key (tool_image_payload).
    #[test]
    fn tool_image_payload_extracts_png_and_dimensions() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&[0, 0, 0, 13]); // IHDR chunk length
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&2u32.to_be_bytes());
        png.extend_from_slice(&3u32.to_be_bytes());
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);

        let result = json!({"ok": true, "image": b64, "details": {"path": "/tmp/x.png"}});
        let img = tool_image_payload("view_image", &result).expect("payload");
        assert_eq!((img.width, img.height), (2, 3));
        assert_eq!(img.png, png);
        assert_eq!(img.label, "view_image: /tmp/x.png");

        // No image key -> no payload.
        assert!(tool_image_payload("bash", &json!({"ok": true})).is_none());
        // Truncated/garbage image -> no payload.
        assert!(tool_image_payload("view_image", &json!({"image": "aGk="})).is_none());
        // Non-PNG bytes of sufficient length -> no payload.
        let junk =
            base64::engine::general_purpose::STANDARD.encode(b"notapng_notapng_notapng_notapng");
        assert!(tool_image_payload("view_image", &json!({"image": junk})).is_none());
    }
}
