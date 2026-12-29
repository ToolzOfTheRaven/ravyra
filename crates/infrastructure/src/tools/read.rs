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
pub fn read_file(ctx: &ToolContext, call: &Value) -> Result<Value> {
    let path = ctx.resolve_path(call)?;
    let content = read_text_file(&path, &ctx.cwd_hint())?;
    // `char_offset` pages by character instead of by line: a minified bundle or
    // a single-line JSON file is *one line*, so line pagination cannot express
    // "the rest of it" — which is exactly the case the line cap truncates.
    let rendered = match call["char_offset"].as_u64() {
        Some(char_offset) => render_char_window(&content, char_offset as usize),
        None => {
            let offset = call["offset"].as_u64().unwrap_or(1).max(1) as usize;
            let limit = call["limit"]
                .as_u64()
                .unwrap_or(DEFAULT_LINE_LIMIT as u64)
                .max(1) as usize;
            render_window(&content, offset, limit)
        }
    };
    // The whole file, not the window above: a paginated read still has to
    // invalidate an edit to the part it never showed.
    ctx.mark_read(&path, content.as_bytes());
    // The resolved absolute path, echoed on success and not only on failure
    // (ToDo P0-2). A drifted bash cwd makes a relative path resolve somewhere
    // the caller did not mean; printing where it actually landed turns that
    // from a silent wrong file into a visible one.
    Ok(json!({"ok": true, "path": path.display().to_string(), "content": rendered}))
}

/// Read a file as text, failing with remedies for missing files, directories
/// and binaries (P3: every failure states the violated invariant and the
/// one-step recovery).
fn read_text_file(path: &std::path::Path, cwd_hint: &str) -> Result<String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let dir = path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| ".".to_string());
            anyhow::bail!(
                "{} does not exist. Check nearby paths with bash (`ls {dir}`), or create the file with `write`.{cwd_hint}",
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
    // Every other failure in this file names its recovery; a bare diagnosis
    // strands the model. Latin-1 is common in legacy German text and CSV
    // exports, so name the conversion and the byte where it breaks.
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(err) => {
            let at = err.utf8_error().valid_up_to();
            anyhow::bail!(
                "{} is not valid UTF-8 — the first invalid byte is at offset {at}. It is probably a legacy encoding: convert a copy with bash (`iconv -f latin1 -t utf8 {} > {}.utf8`) and read that file instead.",
                path.display(),
                path.display(),
                path.display()
            );
        }
    }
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
    let offsets = line_char_offsets(content);
    let mut capped_at: Option<usize> = None;
    let window = lines[start - 1..end]
        .iter()
        .enumerate()
        .map(|(i, line)| {
            if capped_at.is_none() && is_capped(line) {
                capped_at = offsets.get(start - 1 + i).copied();
            }
            cap_line(line)
        })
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
    // A cut line is not recoverable with `offset`: the rest of it sits on the
    // *same* line. Name the parameter that can actually reach it.
    if let Some(at) = capped_at {
        out.push_str(&format!(
            "\n[A long line was cut at {MAX_LINE_CHARS} characters. Re-read with char_offset={} to continue inside that line.]",
            at + MAX_LINE_CHARS
        ));
    }
    out
}

/// Render from a character offset, for content whose lines are too long to page
/// by line — minified bundles, single-line JSON, generated one-liners.
///
/// The budget is spent in characters here, not bytes; [`MAX_OUTPUT_BYTES`] is
/// the same context allowance, counted the way this window counts.
fn render_char_window(content: &str, char_start: usize) -> String {
    let total = content.chars().count();
    if char_start >= total {
        return format!(
            "[char_offset {char_start} is past the end of the file — it has {total} characters.]"
        );
    }
    let end = (char_start + MAX_OUTPUT_BYTES).min(total);
    // Slice at character boundaries: a byte offset taken from a character index
    // would panic on multibyte text.
    let byte_start = byte_offset_of_char(content, char_start);
    let window = &content[byte_start..byte_offset_of_char(content, end)];
    // The window starts mid-line at worst, and the lines after it follow in
    // order — so sequential gutter numbering stays correct.
    let start_line = 1 + content[..byte_start]
        .bytes()
        .filter(|b| *b == b'\n')
        .count();
    let mut out = render_guttered(window, start_line);
    if end < total {
        out.push_str(&format!(
            "\n[... {} characters truncated. Re-read with char_offset={} to continue.]",
            total - end,
            end
        ));
    }
    out
}

/// Byte offset of the `index`-th character of `content`, or the length of
/// `content` when `index` runs past its end.
fn byte_offset_of_char(content: &str, index: usize) -> usize {
    content
        .char_indices()
        .nth(index)
        .map(|(byte, _)| byte)
        .unwrap_or(content.len())
}

/// Character offset at which each line of `content` starts, so a cut line can
/// name the `char_offset` that continues it.
///
/// Every character counts, `\r` included, so CRLF files stay aligned with what
/// `lines()` reports.
fn line_char_offsets(content: &str) -> Vec<usize> {
    let mut offsets = vec![0usize];
    let mut count = 0usize;
    for ch in content.chars() {
        count += 1;
        if ch == '\n' {
            offsets.push(count);
        }
    }
    // A trailing newline yields one offset past the last line.
    offsets.truncate(content.lines().count());
    offsets
}

/// True when `line` exceeds the per-line character cap and has not already been
/// capped by an earlier pass.
fn is_capped(line: &str) -> bool {
    line.chars().count() > MAX_LINE_CHARS && !line.ends_with(CAP_MARKER)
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
        let (ctx, dir) = test_tool_context();
        let err = read_file(&ctx, &json!({"file_path": "nope.txt"})).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("does not exist"), "names the problem: {msg}");
        assert!(msg.contains("`write`"), "names the create remedy: {msg}");
        assert!(msg.contains("ls "), "names the check remedy: {msg}");
        // No drift, so no cwd note: the hint must stay silent when it adds nothing.
        assert!(
            !msg.contains("persistent working directory"),
            "silent while the cwd is the workdir: {msg}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A drifted cwd is the usual reason a path the model can plainly see with
    /// `ls` still "does not exist". Without the note the model hunts for a
    /// deleted file instead of checking `pwd`.
    #[test]
    fn a_missing_file_error_names_a_drifted_cwd() {
        let (mut ctx, dir) = test_tool_context();
        let nested = dir.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        ctx.cwd = nested.clone();
        let err = read_file(&ctx, &json!({"file_path": "nope.txt"}))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("persistent working directory"),
            "names the cause: {err}"
        );
        assert!(
            err.contains(&nested.display().to_string()),
            "names where relative paths landed: {err}"
        );
        assert!(err.contains("pwd"), "names the check: {err}");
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
        let (ctx, dir) = test_tool_context();
        let path = dir.join("picture.png");
        std::fs::write(
            &path,
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0],
        )
        .unwrap();
        let err = read_file(&ctx, &json!({"file_path": "picture.png"})).unwrap_err();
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

    /// Pull the recovery offset out of a truncation marker, the way the model
    /// would: the marker keeps talking after the number, so take the digits and
    /// stop. Panics if the output never named an offset — that is the bug.
    fn hinted_char_offset(text: &str) -> usize {
        let hint = text
            .lines()
            .find(|l| l.contains("char_offset="))
            .unwrap_or_else(|| panic!("the output names a recovery offset: {text}"));
        hint.split("char_offset=")
            .nth(1)
            .unwrap()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or_else(|_| panic!("the recovery offset is a number: {hint}"))
    }

    /// Regression: a 198KB single-line file truncated at 2000 characters with no
    /// parameter that could reach the rest — `offset` is line-based and the file
    /// has one line, so `offset=2` answered "past the end".
    #[test]
    fn a_single_line_file_is_recoverable_by_char_offset() {
        let (ctx, dir) = test_tool_context();
        let path = dir.join("bundle.js");
        std::fs::write(&path, "var x=".repeat(50_000)).unwrap();
        let first = read_file(&ctx, &json!({"file_path": "bundle.js"})).unwrap();
        let text = first["content"].as_str().unwrap();
        assert!(
            text.contains("chars truncated"),
            "cuts the long line: {text}"
        );
        let next = hinted_char_offset(text);
        // Following it returns different content, and keeps paginating.
        let second = read_file(
            &ctx,
            &json!({"file_path": "bundle.js", "char_offset": next}),
        )
        .unwrap();
        let second_text = second["content"].as_str().unwrap();
        assert_ne!(second_text, text, "the offset actually moves the window");
        assert!(
            second_text.contains("char_offset="),
            "and the new window paginates too: {second_text}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn char_offset_past_end_reports_the_character_count() {
        let out = render_char_window("abc", 99);
        assert!(
            out.contains("past the end of the file — it has 3 characters"),
            "{out}"
        );
    }

    /// Every other failure names its recovery; the encoding failure used to stop
    /// at a diagnosis. Latin-1 is common in legacy German text and CSV exports.
    #[test]
    fn invalid_utf8_error_names_the_conversion_remedy() {
        let (ctx, dir) = test_tool_context();
        let path = dir.join("legacy.txt");
        std::fs::write(&path, b"caf\xe9 latin1\n").unwrap();
        let err = read_file(&ctx, &json!({"file_path": "legacy.txt"})).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("iconv"), "names the remedy: {msg}");
        assert!(msg.contains("latin1"), "names the likely encoding: {msg}");
        assert!(msg.contains("offset"), "locates the bad byte: {msg}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_cut_line_names_the_char_offset_that_continues_it() {
        // The long line is the *second* one, so the hint must carry its own
        // offset rather than assuming the cut happened on line 1.
        let content = format!("short\n{}\nlast", "z".repeat(MAX_LINE_CHARS + 500));
        let out = render_window(&content, 1, 10);
        let next = hinted_char_offset(&out);
        // "short\n" is 6 characters, so line 2 starts at 6.
        assert_eq!(next, 6 + MAX_LINE_CHARS);
    }

    #[test]
    fn char_window_gutter_numbers_the_line_it_starts_on() {
        // Character 6 is the 's' of "second", which sits on line 2.
        let out = render_char_window("first\nsecond\n", 6);
        assert!(out.starts_with("     2\tsecond\n"), "{out}");
    }

    /// The character offset is converted to a byte offset to slice the string, so
    /// a multibyte file would panic on a boundary lands mid-character. Every
    /// offset in this window must slice cleanly.
    #[test]
    fn char_window_never_slices_mid_character() {
        // "ä" is 2 bytes, "€" is 3 — mixed widths, so byte and char counts differ.
        let content = "aä€b".repeat(500);
        let total = content.chars().count();
        for offset in (0..total).step_by(7) {
            // A panic here is the failure this test exists to catch.
            let out = render_char_window(&content, offset);
            assert!(out.starts_with(' '));
        }
        // And the very last character is reachable, not one past it.
        assert!(render_char_window(&content, total - 1).starts_with(' '));
        assert!(render_char_window(&content, total).contains("past the end"));
    }

    #[test]
    fn line_char_offsets_track_crlf_and_trailing_newlines() {
        // LF: line 2 starts after "short\n".
        assert_eq!(line_char_offsets("short\nsecond"), vec![0, 6]);
        // CRLF counts the \r, so the offsets still land on the right characters.
        assert_eq!(line_char_offsets("short\r\nsecond"), vec![0, 7]);
        // A trailing newline must not invent an offset past the last line.
        assert_eq!(line_char_offsets("a\nb\n"), vec![0, 2]);
    }
}
