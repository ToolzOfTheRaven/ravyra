//! The `read` tool: turns bytes on disk into model-visible context.
//!
//! Design follows paper §4.1: `cat -n`-style line gutter for citation,
//! offset/limit pagination with server-side defaults, loud truncation that
//! names the retrieval parameter, and directory/binary failures that carry a
//! remedy instead of garbage.

use anyhow::{Context, Result};
use serde_json::{json, Value};

use super::{render_guttered, ToolContext};

/// Lines returned per call unless `limit` says otherwise.
const DEFAULT_LINE_LIMIT: usize = 2000;
/// Per-line character cap: protects context from minified bundles/lockfiles.
const MAX_LINE_CHARS: usize = 2000;

/// Read a file window and return it with 1-based line numbers.
pub fn read_file(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let path = ctx.resolve_path(call)?;
    let content = read_text_file(&path)?;
    let offset = call["offset"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = call["limit"]
        .as_u64()
        .unwrap_or(DEFAULT_LINE_LIMIT as u64)
        .max(1) as usize;

    let rendered = render_window(&content, offset, limit);
    ctx.mark_read(&path);
    Ok(json!({"ok": true, "content": rendered}))
}

/// Read a file as text, failing with remedies for directories and binaries.
fn read_text_file(path: &std::path::Path) -> Result<String> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if meta.is_dir() {
        anyhow::bail!(
            "{} is a directory, not a file. List it with bash (`ls {}`) and read individual files.",
            path.display(),
            path.display()
        );
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if looks_binary(&bytes) {
        anyhow::bail!(
            "{} looks like a binary file. Use bash to inspect it (e.g. `xxd {} | head` or `strings {}`).",
            path.display(),
            path.display(),
            path.display()
        );
    }
    String::from_utf8(bytes).context("file is not valid UTF-8 (binary?)")
}

/// True when the first bytes contain a NUL — the classic binary heuristic.
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}

/// Render `content[start..start+limit]` with a `cat -n` gutter, capping line
/// length and appending a loud truncation marker that names the fix.
fn render_window(content: &str, start: usize, limit: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return "(empty file)".to_string();
    }
    if start > lines.len() {
        return format!(
            "[offset {start} is past the end of the file — it has {} lines.]",
            lines.len()
        );
    }
    let end = (start - 1 + limit).min(lines.len());
    let window = lines[start - 1..end]
        .iter()
        .map(|line| cap_line(line))
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = render_guttered(&window, start);
    if end < lines.len() {
        out.push_str(&format!(
            "\n[... {} lines truncated. Re-read with offset={} to continue.]",
            lines.len() - end,
            end + 1
        ));
    }
    out
}

/// Cap a single over-long line, marking how many characters were dropped.
fn cap_line(line: &str) -> String {
    if line.len() <= MAX_LINE_CHARS {
        return line.to_string();
    }
    let dropped = line.len() - MAX_LINE_CHARS;
    format!(
        "{} [... +{dropped} chars truncated]",
        &line[..MAX_LINE_CHARS]
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_renders_guttered_slice_from_offset() {
        let content = "a\nb\nc\nd";
        // Window of lines 2–3, with the truncation marker for the last line.
        let out = render_window(content, 2, 2);
        assert!(out.starts_with("     2\tb\n     3\tc\n"));
        assert!(out.contains("Re-read with offset=4"));
    }

    #[test]
    fn window_marks_truncation_with_next_offset() {
        let content = (1..=10)
            .map(|i| format!("l{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = render_window(&content, 1, 4);
        assert!(out.contains("[... 6 lines truncated. Re-read with offset=5 to continue.]"));
    }

    #[test]
    fn window_past_end_reports_line_count() {
        let out = render_window("a\nb", 99, 10);
        assert!(out.contains("past the end of the file — it has 2 lines"));
    }

    #[test]
    fn cap_line_marks_dropped_chars() {
        let long = "x".repeat(MAX_LINE_CHARS + 10);
        let capped = cap_line(&long);
        assert!(capped.ends_with("[... +10 chars truncated]"));
        assert_eq!(cap_line("short").len(), 5);
    }

    #[test]
    fn nul_bytes_look_binary() {
        assert!(looks_binary(b"ELF\x00stuff"));
        assert!(!looks_binary(b"plain text only"));
    }
}
