//! Small text helpers shared across the view.

use crate::tui::chrome::glyphs;
use crate::tui::chrome::theme;
use ratatui::text::Span;
use serde_json::Value;
use std::path::Path;
/// "[Pixy] ♥ > " transcript label spans — rose identity for my messages.
pub(super) fn pixy_label_spans() -> Vec<Span<'static>> {
    vec![
        Span::styled(format!("[Pixy] {}", glyphs::heart()), theme::pixy_label()),
        Span::styled(" > ", theme::tool_text()),
    ]
}

/// Last two path segments — enough context for the status bar.
pub(super) fn cwd_label(workdir: &Path) -> String {
    let text = workdir.display().to_string();
    let parts: Vec<&str> = text.split('/').collect();
    parts[parts.len().saturating_sub(2)..].join("/")
}

/// Extract plain text from a message content value (string or multimodal parts).
pub(super) fn message_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let parts = content.as_array()?;
    let mut out = String::new();
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if !out.is_empty() && !text.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(text);
                }
            }
            Some("image_url") => {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str("[image]");
            }
            _ => {}
        }
    }
    (!out.trim().is_empty()).then_some(out)
}

/// Parse a float environment variable, ignoring garbage.
pub(super) fn env_number(name: &str) -> Option<f64> {
    std::env::var(name).ok()?.parse().ok()
}

/// Split a thinking block off the content. Supports `<thinking>...</thinking>`
/// and `<think>...</think>`. Reasoning is rendered separately (dim/italic) so it
/// is clearly distinguishable from normal assistant output.
pub(super) fn split_thinking(content: &str) -> (String, Option<String>) {
    let lower = content.to_ascii_lowercase();
    for (open, close) in [("<thinking>", "</thinking>"), ("<think>", "</think>")] {
        let Some(start) = lower.find(open) else {
            continue;
        };
        let after_open = start + open.len();
        let (think, visible) = match lower[after_open..].find(close) {
            Some(rel) => {
                let end = after_open + rel;
                (
                    content[after_open..end].trim().to_string(),
                    format!("{}{}", &content[..start], &content[end + close.len()..]),
                )
            }
            // Unclosed block (streaming): treat remainder as thinking.
            None => (
                content[after_open..].trim().to_string(),
                content[..start].to_string(),
            ),
        };
        return (visible, Some(think));
    }
    (content.to_string(), None)
}

/// First line of `text`, truncated with an ellipsis past `max` chars.
pub(super) fn first_line_preview(text: &str, max: usize) -> String {
    let mut chars = text.lines().next().unwrap_or("").chars();
    let preview: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}
