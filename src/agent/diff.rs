//! Old/new edit previews for the TUI.
use std::io::Read as _;

use serde_json::Value;

use crate::config::Config;
use crate::tui::app::ToolDiff;

/// Old/new text of a file edit/write, for diff rendering in the TUI.
/// For edits this shows the actual replacement (old_string -> new_string).
/// For writes it shows previous content (when overwriting) vs new content.
/// Review (Low): diff previews are UI conveniences, not data transfers —
/// cap both sides so a huge file can't blow up the preview overlay.
const DIFF_CONTENT_CAP: usize = 64 * 1024;

/// Truncate `text` at a char boundary within DIFF_CONTENT_CAP, marking the cut.
pub(crate) fn cap_diff_text(text: &str) -> String {
    if text.len() <= DIFF_CONTENT_CAP {
        return text.to_string();
    }
    let mut cut = DIFF_CONTENT_CAP;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n[... diff preview truncated at {} KiB ...]",
        &text[..cut],
        DIFF_CONTENT_CAP / 1024
    )
}

pub(crate) fn build_diff(call: &Value, previous_content: Option<String>) -> Option<ToolDiff> {
    let tool = call["tool"].as_str()?;
    if !matches!(tool, "edit" | "write") {
        return None;
    }
    let path = call["file_path"].as_str()?.to_string();
    let (old, new) = match tool {
        "edit" => {
            if let (Some(old), Some(new)) =
                (call["old_string"].as_str(), call["new_string"].as_str())
            {
                (old.to_string(), new.to_string())
            } else {
                let edits = call["edits"].as_array()?;
                let mut olds = Vec::new();
                let mut news = Vec::new();
                for (i, e) in edits.iter().enumerate() {
                    let o = e["old_string"].as_str().unwrap_or("");
                    let n = e["new_string"].as_str().unwrap_or("");
                    olds.push(format!("// edit {}\n{}", i + 1, o));
                    news.push(format!("// edit {}\n{}", i + 1, n));
                }
                if olds.is_empty() {
                    return None;
                }
                (olds.join("\n\n"), news.join("\n\n"))
            }
        }
        "write" => (
            previous_content.unwrap_or_default(),
            call["content"].as_str()?.to_string(),
        ),
        _ => return None,
    };
    Some(ToolDiff {
        path,
        old: cap_diff_text(&old),
        new: cap_diff_text(&new),
    })
}

/// Read a file's current content before a mutation tool runs (best-effort).
pub(crate) fn pre_edit_content(config: &Config, call: &Value) -> Option<String> {
    let raw_path = call["file_path"].as_str()?;
    let path = if std::path::Path::new(raw_path).is_absolute() {
        std::path::PathBuf::from(raw_path)
    } else {
        config.workdir.join(raw_path)
    };
    // Review (Low): read at most DIFF_CONTENT_CAP + 1 bytes so a huge file
    // can't be fully buffered just to build a diff preview.
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take((DIFF_CONTENT_CAP + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    if bytes.len() > DIFF_CONTENT_CAP {
        Some(cap_diff_text(&text))
    } else {
        Some(text.into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_diff_text_truncates_at_char_boundary() {
        assert_eq!(cap_diff_text("hello"), "hello");

        // 2-byte chars: the byte cap lands mid-char; the cut must move back
        // to a boundary so the head stays valid UTF-8.
        let long: String = "é".repeat(DIFF_CONTENT_CAP);
        let capped = cap_diff_text(&long);
        assert!(capped.contains("[... diff preview truncated at 64 KiB ...]"));
        let head = capped.split("\n[... diff").next().unwrap();
        assert!(head.len() <= DIFF_CONTENT_CAP);
        assert!(head.len().is_multiple_of(2)); // no split multi-byte char
    }
}
