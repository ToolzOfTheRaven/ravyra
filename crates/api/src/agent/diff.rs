//! Old/new edit previews captured around a file mutation.
//!
//! Deliberately free of any `tui::` import: this module hands back a neutral
//! [`EditPreview`] and the worker maps it onto the UI type at the event
//! boundary. Capturing pre-edit content needs `ToolContext`, so this belongs
//! to the agent layer — but it must not know what renders it.
use std::io::Read as _;

use serde_json::Value;

use ravyra_infrastructure::tools::ToolContext;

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

/// Old/new text of one file mutation, independent of any UI representation.
pub(crate) struct EditPreview {
    pub path: String,
    pub old: String,
    pub new: String,
}

pub(crate) fn build_preview(call: &Value, previous_content: Option<String>) -> Option<EditPreview> {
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
    Some(EditPreview {
        path,
        old: cap_diff_text(&old),
        new: cap_diff_text(&new),
    })
}

/// Read a file's current content before a mutation tool runs (best-effort).
///
/// Resolution goes through `ToolContext::resolve_file_path`, the same code the
/// file tools use: relative paths follow the *persistent bash cwd*, and the
/// result is confined to the workdir. Resolving against `config.workdir` here
/// made the preview read a different file than the tool wrote whenever the
/// model had `cd`'d earlier, and read absolute paths with no confinement at all.
pub(crate) fn pre_edit_content(tools: &ToolContext, call: &Value) -> Option<String> {
    let raw_path = call["file_path"].as_str()?;
    let path = tools.resolve_file_path(raw_path).ok()?;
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
    use crate::agent::testutil::tool_call;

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

    /// The preview must read the file the tool will actually write: relative
    /// paths follow the persistent bash cwd, not the process workdir. Resolving
    /// against `config.workdir` here showed the old content of a *different*
    /// file whenever the model had `cd`'d earlier.
    #[test]
    fn pre_edit_content_follows_the_persistent_cwd() {
        let (config, dir) = crate::agent::testutil::temp_config();
        let nested = dir.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("a.txt"), "from-nested").unwrap();
        // Same relative name, different content at the workdir root.
        std::fs::write(dir.join("a.txt"), "from-workdir").unwrap();

        let mut tools = ToolContext::new(config);
        tools.cwd = nested;

        let call = tool_call("edit", "a.txt");
        assert_eq!(
            pre_edit_content(&tools, &call).as_deref(),
            Some("from-nested")
        );
    }

    /// The preview is best-effort and unconfined reads are not acceptable: a
    /// hallucinated absolute path outside the workdir yields no preview rather
    /// than silently buffering a system file.
    ///
    /// The outside file *exists* on purpose. With a missing file the read fails
    /// for an unrelated reason and the assertion passes no matter what, which
    /// is exactly how the first version of this test proved nothing.
    #[test]
    fn pre_edit_content_refuses_paths_outside_the_workdir() {
        let (config, _dir) = crate::agent::testutil::temp_config();
        let tools = ToolContext::new(config);

        // A real, readable file that lives outside the workdir.
        let outside = std::env::temp_dir().join(format!(
            "ravyra-diff-outside-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&outside, "secret-content").unwrap();

        let call = tool_call("write", &outside.to_string_lossy());

        // Confined: no preview, and the content never reaches us.
        assert_eq!(pre_edit_content(&tools, &call), None);

        std::fs::remove_file(&outside).ok();
    }
}
