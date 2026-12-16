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
/// Global output byte cap: even within the line limit, a window of many
/// normal-length lines must not blow the context (same 50KB pi uses).
const MAX_OUTPUT_BYTES: usize = 50 * 1024;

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

/// Read a file as text, failing with remedies for missing files, directories
/// and binaries (P3: every failure states the violated invariant and the
/// one-step recovery).
fn read_text_file(path: &std::path::Path) -> Result<String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let dir = path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| ".".to_string());
            anyhow::bail!(
                "{} does not exist. Check nearby paths with bash (`ls {dir}`), or create the file with `write`.",
                path.display()
            );
        }
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", path.display()));
        }
    };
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
/// length and the total output size, and appending a loud truncation marker
/// that names the fix.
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
    // Keep lines while both the requested window and the byte cap allow;
    // the first line is always kept even if it alone exceeds the cap.
    let window_end = (start - 1 + limit).min(lines.len());
    let mut end = start;
    let mut bytes = 0;
    while end < window_end {
        let line_bytes = rendered_line_len(lines[end - 1]);
        if end > start && bytes + line_bytes > MAX_OUTPUT_BYTES {
            break;
        }
        bytes += line_bytes;
        end += 1;
    }
    let window = lines[start - 1..end]
        .iter()
        .map(|line| cap_line(line))
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = render_guttered(&window, start);
    if end < lines.len() {
        let cap_hit = end < window_end;
        let reason = if cap_hit {
            ", 50KB output cap reached"
        } else {
            ""
        };
        out.push_str(&format!(
            "\n[... {} lines truncated{reason}. Re-read with offset={} to continue.]",
            lines.len() - end,
            end + 1
        ));
    }
    out
}

/// Byte length of `line` as it would be rendered (capped lines carry a marker).
fn rendered_line_len(line: &str) -> usize {
    if line.len() <= MAX_LINE_CHARS {
        line.len()
    } else {
        cap_line(line).len()
    }
}

/// Cap a single over-long line, marking how many characters were dropped.
/// Cuts at a character boundary so multibyte UTF-8 never panics.
fn cap_line(line: &str) -> String {
    if line.len() <= MAX_LINE_CHARS {
        return line.to_string();
    }
    let mut end = MAX_LINE_CHARS;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let dropped = line.len() - end;
    format!("{} [... +{dropped} chars truncated]", &line[..end])
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_tool_context;

    #[test]
    fn missing_file_error_names_create_and_check_remedies() {
        let (mut ctx, dir) = test_tool_context();
        let err = read_file(&mut ctx, &json!({"file_path": "nope.txt"})).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("does not exist"), "names the problem: {msg}");
        assert!(msg.contains("`write`"), "names the create remedy: {msg}");
        assert!(msg.contains("ls "), "names the check remedy: {msg}");
        std::fs::remove_dir_all(dir).ok();
    }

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
    fn cap_line_does_not_panic_on_multibyte_utf8() {
        // "ä" is two bytes; a byte-slicing cap could land mid-character.
        let long = "ä".repeat(MAX_LINE_CHARS + 50);
        let capped = cap_line(&long);
        assert!(capped.contains("chars truncated]"));
        assert!(capped.starts_with('ä'));
    }

    #[test]
    fn byte_cap_truncates_and_names_offset() {
        // 100 lines of ~900 bytes: the line limit (2000) is not the binding
        // constraint — the 50KB output cap must stop the window early.
        let line = "y".repeat(900);
        let content = vec![line.as_str(); 100].join("\n");
        let out = render_window(&content, 1, 2000);
        assert!(out.contains("50KB output cap reached"));
        assert!(out.contains("Re-read with offset="));
        let kept = out.lines().filter(|l| l.starts_with(' ')).count();
        assert!(kept < 100 && kept > 0);
    }

    #[test]
    fn nul_bytes_look_binary() {
        assert!(looks_binary(b"ELF\x00stuff"));
        assert!(!looks_binary(b"plain text only"));
    }
}
