//! The `read` tool: turns bytes on disk into model-visible context.
//!
//! Design follows paper §4.1: `cat -n`-style line gutter for citation,
//! offset/limit pagination with server-side defaults, loud truncation that
//! names the retrieval parameter, and directory/binary failures that carry a
//! remedy instead of garbage.

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{ToolContext, render_guttered};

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
    // The whole file, not the window above: a paginated read still has to
    // invalidate an edit to the part it never showed.
    ctx.mark_read(&path, content.as_bytes());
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
        // An image is the common binary here, and `xxd` cannot answer "what does
        // it look like". Name the tool that can.
        if let Some(kind) = image_kind(&bytes) {
            anyhow::bail!(
                "{} is a {kind} image ({:.1} KB), not text. Use view_image to look at it — bash `xxd`/`strings` cannot show picture content.",
                path.display(),
                bytes.len() as f64 / 1024.0
            );
        }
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

/// Name the image format from its magic bytes, so the binary remedy can point
/// at `view_image` instead of a hex dump.
fn image_kind(bytes: &[u8]) -> Option<&'static str> {
    let starts = |magic: &[u8]| bytes.len() >= magic.len() && &bytes[..magic.len()] == magic;
    if starts(&[0x89, b'P', b'N', b'G']) {
        Some("PNG")
    } else if starts(&[0xFF, 0xD8, 0xFF]) {
        Some("JPEG")
    } else if starts(b"GIF") {
        Some("GIF")
    } else if starts(b"BM") {
        Some("BMP")
    } else if starts(b"RIFF") && bytes.len() >= 12 && &bytes[8..12] == b"WEBP" {
        Some("WebP")
    } else {
        None
    }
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

/// Rendered length of `line`, counted in **characters** (capped lines carry a
/// marker whose own length counts too).
///
/// Characters, not bytes: the cap and the marker are both stated in characters,
/// so measuring bytes inflated the 50KB budget on non-ASCII files and stopped
/// the window early (Review, Low: bytes-vs-chars drift).
fn rendered_line_len(line: &str) -> usize {
    let total = line.chars().count();
    if total <= MAX_LINE_CHARS {
        return total;
    }
    // An already-capped line must not be capped again, or the marker would be
    // counted twice and the length would drift from what is rendered.
    if line.ends_with(CAP_MARKER) {
        return total;
    }
    cap_line(line).chars().count()
}

/// Suffix `cap_line` appends; a line ending with it is already capped.
const CAP_MARKER: &str = "chars truncated]";

/// Cap a single over-long line at [`MAX_LINE_CHARS`] characters, marking how
/// many were dropped.
///
/// The budget is a character count, so the cut walks characters rather than
/// slicing at a byte offset — which is also what keeps multibyte UTF-8 from
/// panicking.
fn cap_line(line: &str) -> String {
    let total = line.chars().count();
    if total <= MAX_LINE_CHARS {
        return line.to_string();
    }
    let kept: String = line.chars().take(MAX_LINE_CHARS).collect();
    let dropped = total - MAX_LINE_CHARS;
    format!("{kept} [... +{dropped} {CAP_MARKER}")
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

    /// Review (Low): the cap and the marker are character budgets, so a
    /// multibyte line must not be cut short by its byte length.
    #[test]
    fn line_cap_counts_characters_not_bytes() {
        // 2500 two-byte characters = 5000 bytes, but only 2500 chars.
        let long = "\u{e4}".repeat(2500);
        let capped = cap_line(&long);
        assert!(capped.ends_with("[... +500 chars truncated]"), "{capped}");
        // The marker counts toward the rendered length, so the budget
        // accounts for it instead of letting a capped line overflow the 50KB
        // window — and measuring an already-capped line reports its own length
        // rather than capping it a second time.
        assert_eq!(rendered_line_len(&capped), capped.chars().count());
        // A line under the character cap is untouched even when it is long in
        // bytes.
        let under = "\u{e4}".repeat(MAX_LINE_CHARS);
        assert_eq!(cap_line(&under).chars().count(), MAX_LINE_CHARS);
    }

    /// Measuring an already-capped line reports its length unchanged, so a
    /// window of capped lines is budgeted by what is actually rendered.
    #[test]
    fn rendered_length_of_a_capped_line_is_stable() {
        let capped = cap_line(&"x".repeat(MAX_LINE_CHARS + 500));
        assert_eq!(rendered_line_len(&capped), capped.chars().count());
        assert!(capped.contains("chars truncated]"));
    }

    #[test]
    fn nul_bytes_look_binary() {
        assert!(looks_binary(b"ELF\x00stuff"));
        assert!(!looks_binary(b"plain text only"));
    }

    /// A PNG is the binary a model actually hits, and `xxd` cannot answer "what
    /// does it look like" — the remedy has to name `view_image`.
    #[test]
    fn a_png_error_points_at_view_image_not_a_hex_dump() {
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0];
        assert_eq!(image_kind(&png), Some("PNG"));
        assert_eq!(image_kind(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("JPEG"));
        assert_eq!(image_kind(b"RIFF....WEBP"), Some("WebP"));
        // An ELF or an arbitrary binary keeps the bash remedy.
        assert_eq!(image_kind(b"ELF\x00stuff"), None);
    }

    #[test]
    fn reading_a_png_names_the_image_tool() {
        let (mut ctx, dir) = test_tool_context();
        let path = dir.join("picture.png");
        std::fs::write(
            &path,
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0],
        )
        .unwrap();
        let err = read_file(&mut ctx, &json!({"file_path": "picture.png"})).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("view_image"), "names the right tool: {msg}");
        assert!(msg.contains("PNG"), "names the format: {msg}");
        // The remedy must lead with `view_image`, not send the model to a hex dump.
        assert!(
            msg.find("view_image") < msg.find("xxd"),
            "leads with the useful tool: {msg}"
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
