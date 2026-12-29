//! The `edit` tool: exact string replacement in a file, batched or single.
//!
//! Design follows paper §4.3: string-match addressing (no line numbers, no
//! diff synthesis), ambiguity failed closed with the occurrence count and
//! both remedies, read-before-edit enforced by the harness, and a
//! verify-by-return payload so success never costs an extra re-read (P8).
//! Multiple disjoint replacements can be batched into one call via the
//! `edits` array (P1: fewer turns, fewer tokens).

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;

use super::{ReadState, ToolContext, atomic_write, render_guttered};

/// Lines of context shown around an edit in the verify-by-return payload.
const CONTEXT_LINES: usize = 3;
/// Max line numbers listed by the whitespace-insensitive miss hint.
const MAX_HINT_LINES: usize = 5;
/// Max fragments listed by the inside-a-longer-word error.
const MAX_FRAGMENT_REPORT: usize = 3;
/// Line separator, as a char so `matches` needs no escaped literal.
const LINE_FEED: char = '\u{a}';

/// One replacement request inside a (possibly batched) edit call.
struct EditOp {
    old: String,
    new: String,
    replace_all: bool,
}

/// Replace one or more exact strings in a previously-read file.
///
/// Accepts either a single `old_string`/`new_string` pair or an `edits`
/// array of `{old_string, new_string, replace_all?}` objects applied in
/// order against the evolving content.
///
/// Takes `&ToolContext`: the read-state guard and its stamp are both
/// interior-mutable, and the per-path lock serializes same-file edits without
/// making the whole context exclusive.
pub fn edit_file(ctx: &ToolContext, call: &Value) -> Result<Value> {
    let path = ctx.resolve_path(call)?;
    let ops = parse_ops(call)?;
    // Guard and mutation under one lock, so `old_string` is matched against
    // bytes that cannot change underneath the replacement.
    ctx.with_path_lock(&path, || edit_under_lock(ctx, &path, ops))
}

fn edit_under_lock(ctx: &ToolContext, path: &Path, ops: Vec<EditOp>) -> Result<Value> {
    // Read first, then judge the bytes actually on disk: checking the guard
    // before the read would leave a window in which the file changes between
    // the check and the mutation.
    let mut content = std::fs::read_to_string(path).map_err(|err| {
        anyhow::anyhow!(
            "reading {}: {err} — the file vanished or is unreadable. \
             Re-read it to confirm, or use `write` to (re)create it.{cwd_hint}",
            path.display(),
            cwd_hint = ctx.cwd_hint()
        )
    })?;

    // The old strings are only trustworthy copied from current content — a
    // stale or hallucinated match can land somewhere invisible (P4).
    match ctx.read_state(path, content.as_bytes()) {
        ReadState::Unread => anyhow::bail!(
            "{} has not been read this session. Read it first: old_string must be copied verbatim from the read output.",
            path.display()
        ),
        ReadState::Stale => anyhow::bail!(
            "{} changed on disk since you read it — your old_string was copied from a version that no longer exists, and a stale match can land somewhere invisible. Re-read it, then edit.",
            path.display()
        ),
        ReadState::Matches => {}
    }

    let mut applied = 0;
    for (i, op) in ops.iter().enumerate() {
        let label = if ops.len() > 1 {
            format!("edits[{i}].old_string")
        } else {
            "old_string".to_string()
        };
        // P4: an empty anchor would match every position (`matches("")` counts
        // all char boundaries) — reject it before that confusing count, and
        // state that `edit` replaces text, it does not insert.
        if op.old.is_empty() {
            anyhow::bail!(
                "{label} is empty — `edit` replaces existing text, it cannot insert at a position. \
                 Use `write` for new files, or anchor on the surrounding non-empty text you want to keep."
            );
        }
        if op.old == op.new {
            anyhow::bail!(
                "{label} equals new_string — this edit would change nothing. \
                 Remove it from the batch or provide the intended replacement text."
            );
        }
        let matches = content.matches(op.old.as_str()).count();
        if matches == 0 {
            anyhow::bail!(miss_error(path, &label, &op.old, &content));
        }
        if matches > 1 && !op.replace_all {
            anyhow::bail!(
                "{label} matches {matches} locations in {}. Add surrounding context to make it unique, or set replace_all=true if every occurrence should change.",
                path.display()
            );
        }
        // A short anchor that is a fragment of a longer identifier corrupts
        // unrelated text: replacing `cat` in `concat` yields `conCATt`, while
        // the receipt still says "ok". The uniqueness count cannot catch this
        // — there is exactly one match — so check the neighbours and fail
        // closed with the whole tokens involved (Review 3.3).
        let fragments = substrings_of_longer_tokens(&content, op.old.as_str());
        if !fragments.is_empty() {
            anyhow::bail!(
                "{label} appears inside longer words: {}. Replacing it would corrupt {} into {} — `edit` matches raw substrings, not words. Extend old_string to cover the whole token, or anchor on text that starts and ends at a word boundary.",
                format_fragment_list(&fragments),
                op.old,
                fragments[0].whole
            );
        }
        content = if op.replace_all {
            content.replace(op.old.as_str(), op.new.as_str())
        } else {
            content.replacen(op.old.as_str(), op.new.as_str(), 1)
        };
        applied += matches;
    }

    atomic_write(path, content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;

    // The edit just produced these exact bytes, so the model's copy and disk
    // agree again. Without this the stamp keeps the *pre-edit* content and the
    // next edit reports "changed on disk since you read it" about a change the
    // agent itself made — a false alarm on the most common sequence there is.
    ctx.mark_read(path, content.as_bytes());

    Ok(json!({
        "ok": true,
        // Where the edit actually landed (ToDo P0-2): a drifted bash cwd can
        // resolve a relative path somewhere unintended, and a receipt that
        // names the file makes that visible instead of silent.
        "file_path": path.display().to_string(),
        "edits_applied": applied,
        "region": verify_region(&content, ops.first().expect("parse_ops guarantees >= 1")),
    }))
}

/// One occurrence of `needle` taken out of a longer word.
#[derive(Debug, PartialEq)]
struct Fragment {
    /// The whole token the fragment sits inside.
    whole: String,
    /// 1-based line number where the fragment starts.
    line: usize,
}

/// True for characters that can appear inside an identifier-like token.
fn is_token_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Every occurrence of `needle` in `content` that is glued to a token
/// character on at least one side, i.e. a fragment of a longer word.
///
/// Those are precisely the replacements that silently corrupt an identifier.
/// Anchors spanning a newline, or starting/ending with whitespace or
/// punctuation, are boundary-delimited by construction and never reported.
fn substrings_of_longer_tokens(content: &str, needle: &str) -> Vec<Fragment> {
    if needle.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut from = 0;
    // `find` on a `&str` only ever returns character boundaries, so the
    // offsets below are always safe to slice on.
    while let Some(offset) = content[from..].find(needle) {
        let start = from + offset;
        let end = start + needle.len();
        let glued = is_token_char(content[..start].chars().next_back().unwrap_or('\0'))
            || is_token_char(content[end..].chars().next().unwrap_or('\0'));
        if glued {
            let whole_start = content[..start]
                .char_indices()
                .rev()
                .find(|(_, c)| !is_token_char(*c))
                .map(|(i, _)| i + 1)
                .unwrap_or(0);
            let whole_end = content[end..]
                .char_indices()
                .find(|(_, c)| !is_token_char(*c))
                .map(|(i, _)| end + i)
                .unwrap_or(content.len());
            found.push(Fragment {
                whole: content[whole_start..whole_end].to_string(),
                // Count newlines rather than `lines().count()`: the prefix
                // ends mid-line here, and `lines()` counts that partial line
                // as a full one, reporting the next line number.
                line: content[..start].matches(LINE_FEED).count() + 1,
            });
        }
        from = end;
        if found.len() >= MAX_FRAGMENT_REPORT {
            break;
        }
    }
    found
}

/// Render "`concat` (line 3), `CATegory` (line 9)" for the error message.
fn format_fragment_list(fragments: &[Fragment]) -> String {
    let shown: Vec<String> = fragments
        .iter()
        .map(|f| format!("`{}` (line {})", f.whole, f.line))
        .collect();
    let mut out = shown.join(", ");
    if fragments.len() >= MAX_FRAGMENT_REPORT {
        out.push_str(" …");
    }
    out
}

/// Parse the single pair or the `edits` array form into [`EditOp`]s.
fn parse_ops(call: &Value) -> Result<Vec<EditOp>> {
    let mut ops = Vec::new();
    if let Some(edits) = call["edits"].as_array() {
        for (i, entry) in edits.iter().enumerate() {
            let old = entry["old_string"]
                .as_str()
                .with_context(|| format!("edits[{i}] missing 'old_string'"))?;
            let new = entry["new_string"]
                .as_str()
                .with_context(|| format!("edits[{i}] missing 'new_string'"))?;
            ops.push(EditOp {
                old: old.to_string(),
                new: new.to_string(),
                replace_all: entry["replace_all"].as_bool().unwrap_or(false),
            });
        }
    } else {
        let old = call["old_string"]
            .as_str()
            .context("edit missing 'old_string' (or an 'edits' array)")?;
        let new = call["new_string"]
            .as_str()
            .context("edit missing 'new_string'")?;
        ops.push(EditOp {
            old: old.to_string(),
            new: new.to_string(),
            replace_all: call["replace_all"].as_bool().unwrap_or(false),
        });
    }
    anyhow::ensure!(!ops.is_empty(), "edit call contains no edits");
    Ok(ops)
}

/// Error for a 0-match edit: the exact-match remedy, plus — when the text is
/// found after stripping per-line trailing whitespace — the line numbers of
/// the near-miss so the model re-reads exactly that region (P3).
fn miss_error(path: &Path, label: &str, old: &str, content: &str) -> String {
    let base = format!(
        "{label} not found in {}. Check for exact whitespace/indentation — the file may differ from what you expect.",
        path.display()
    );
    match whitespace_hint_lines(old, content) {
        Some(lines) => format!(
            "{base} A whitespace-insensitive match exists at line(s) {} — re-read around those lines and copy verbatim (trailing whitespace or indentation likely differs).",
            format_line_list(&lines)
        ),
        None => format!("{base} Re-read the file if needed."),
    }
}

/// Line numbers (1-based) where `old` matches `content` after stripping
/// per-line trailing whitespace on both sides. Line counts are preserved by
/// that normalization, so offsets map back to real lines.
fn whitespace_hint_lines(old: &str, content: &str) -> Option<Vec<usize>> {
    let normalized_old = trim_line_endings(old);
    if normalized_old.is_empty() {
        return None;
    }
    let normalized_content = trim_line_endings(content);
    let mut lines = Vec::new();
    let mut from = 0;
    while let Some(pos) = normalized_content[from..].find(normalized_old.as_str()) {
        let abs = from + pos;
        lines.push(normalized_content[..abs].lines().count() + 1);
        from = abs + normalized_old.len();
        if lines.len() >= MAX_HINT_LINES {
            break;
        }
    }
    (!lines.is_empty()).then_some(lines)
}

/// Strip trailing whitespace from every line, keeping the line structure.
fn trim_line_endings(text: &str) -> String {
    text.lines()
        .map(|line| line.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Render "1, 2, 7" (capped at [`MAX_HINT_LINES`] entries) from line numbers.
fn format_line_list(lines: &[usize]) -> String {
    lines
        .iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Render a few lines around the first inserted edit with gutters, so the
/// agent confirms placement and indentation without another call (P8). The
/// first op's `new` text is present verbatim in the updated content and
/// locates the edit; if it vanished (empty replacement), fall back to the
/// head of the file.
fn verify_region(updated: &str, first_op: &EditOp) -> String {
    let lines: Vec<&str> = updated.lines().collect();
    if lines.is_empty() {
        return "(file is now empty)".to_string();
    }
    let match_line = updated
        .find(first_op.new.as_str())
        .map(|pos| updated[..pos].lines().count() + 1)
        .unwrap_or(1);
    let inserted_lines = first_op.new.lines().count().max(1);
    let start = match_line.saturating_sub(CONTEXT_LINES).max(1);
    let end = (start + CONTEXT_LINES + inserted_lines + CONTEXT_LINES).min(lines.len());
    render_guttered(&lines[start - 1..end].join("\n"), start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_tool_context;

    /// Write `content` into the temp dir and mark it read, so guards pass.
    fn prep(ctx: &ToolContext, dir: &Path, name: &str, content: &str) -> std::path::PathBuf {
        let file = dir.join(name);
        std::fs::write(&file, content).unwrap();
        ctx.mark_read(&file, content.as_bytes());
        file
    }

    /// The guard is about the whole file, not the window: a paginated read
    /// stamps every byte, so editing a line it never displayed is legitimate —
    /// while a change on disk after that read is still caught.
    #[test]
    fn paginated_read_stamps_the_whole_file() {
        let (ctx, dir) = test_tool_context();
        let content: String = (1..=100).map(|n| format!("line {n}\n")).collect();
        let file = dir.join("big.txt");
        std::fs::write(&file, &content).unwrap();

        let out = crate::tools::read::read_file(&ctx, &json!({"file_path": "big.txt", "limit": 3}))
            .unwrap();
        let shown = out["content"].as_str().unwrap();
        assert!(shown.contains("line 1"));
        assert!(!shown.contains("line 100"), "the window really was partial");

        edit_file(
            &ctx,
            &json!({
                "file_path": "big.txt",
                "old_string": "line 100",
                "new_string": "line 100 edited"
            }),
        )
        .unwrap();
        assert!(
            std::fs::read_to_string(&file)
                .unwrap()
                .contains("line 100 edited"),
            "the unseen tail was still editable"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// P4: an old_string copied from a version that no longer exists can land
    /// somewhere invisible. The guard fails the call closed instead.
    #[test]
    fn edit_after_the_file_changed_on_disk_is_refused() {
        let (ctx, dir) = test_tool_context();
        let file = prep(&ctx, &dir, "d.txt", "original\n");
        std::fs::write(&file, "rewritten by someone else\n").unwrap();

        let err = edit_file(
            &ctx,
            &json!({"file_path": "d.txt", "old_string": "original", "new_string": "mine"}),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("changed on disk"), "names the problem: {err}");
        assert!(err.contains("Re-read"), "offers recovery: {err}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "rewritten by someone else\n",
            "the newer content survives"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn edit_of_an_unread_file_is_refused() {
        let (ctx, dir) = test_tool_context();
        let file = dir.join("e.txt");
        std::fs::write(&file, "never read\n").unwrap();

        let err = edit_file(
            &ctx,
            &json!({"file_path": "e.txt", "old_string": "never", "new_string": "always"}),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("has not been read"),
            "names the problem: {err}"
        );
        assert!(err.contains("Read it first"), "offers recovery: {err}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "never read\n",
            "content untouched"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn successful_edit_leaves_no_temp_files_next_to_the_target() {
        let (ctx, dir) = test_tool_context();
        let file = prep(&ctx, &dir, "b.txt", "hello world\n");
        edit_file(
            &ctx,
            &json!({"file_path": "b.txt", "old_string": "hello", "new_string": "bye"}),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "bye world\n");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temp leftovers: {leftovers:?}");
    }

    #[test]
    fn empty_old_string_is_rejected_with_insert_remedy() {
        let (ctx, dir) = test_tool_context();
        let file = prep(&ctx, &dir, "a.txt", "hello world\n");
        let err = edit_file(
            &ctx,
            &json!({
                "file_path": "a.txt", "old_string": "", "new_string": "x"
            }),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("empty"), "names the problem: {msg}");
        assert!(msg.contains("insert"), "explains why: {msg}");
        assert!(msg.contains("write"), "offers the create remedy: {msg}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "hello world\n",
            "content untouched"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn unchanged_edit_is_rejected() {
        let (ctx, dir) = test_tool_context();
        let file = prep(&ctx, &dir, "b.txt", "same\n");
        let err = edit_file(
            &ctx,
            &json!({
                "file_path": "b.txt", "old_string": "same", "new_string": "same"
            }),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("change nothing"),
            "explains the no-op: {}",
            err
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "same\n");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn vanished_file_error_offers_reread_remedy() {
        let (ctx, dir) = test_tool_context();
        let file = prep(&ctx, &dir, "c.txt", "gone soon\n");
        std::fs::remove_file(&file).unwrap();
        let err = edit_file(
            &ctx,
            &json!({
                "file_path": "c.txt", "old_string": "gone", "new_string": "here"
            }),
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("vanished"), "names the problem: {msg}");
        assert!(msg.contains("Re-read"), "offers recovery: {msg}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn parse_ops_accepts_single_pair() {
        let call = json!({"old_string": "a", "new_string": "b", "replace_all": true});
        let ops = parse_ops(&call).unwrap();
        assert_eq!(ops.len(), 1);
        assert!(ops[0].replace_all);
    }

    #[test]
    fn parse_ops_accepts_edits_array() {
        let call = json!({"edits": [
            {"old_string": "a", "new_string": "b"},
            {"old_string": "c", "new_string": "d", "replace_all": true}
        ]});
        let ops = parse_ops(&call).unwrap();
        assert_eq!(ops.len(), 2);
        assert!(!ops[0].replace_all);
        assert!(ops[1].replace_all);
    }

    #[test]
    fn parse_ops_rejects_empty_batch() {
        let call = json!({"edits": []});
        assert!(parse_ops(&call).is_err());
    }

    #[test]
    fn whitespace_hint_finds_trim_only_mismatch() {
        let content = "fn main() {\n    println!(\"hi\");   \n}\n";
        let old = "    println!(\"hi\");";
        assert_eq!(whitespace_hint_lines(old, content), Some(vec![2]));
        assert!(whitespace_hint_lines("nope at all", content).is_none());
    }

    #[test]
    fn miss_error_points_at_whitespace_mismatch() {
        let content = "value = 1  \n";
        let err = miss_error(
            std::path::Path::new("f.txt"),
            "old_string",
            "value = 1",
            content,
        );
        assert!(err.contains("line(s) 1"));
        assert!(err.contains("copy verbatim"));
    }

    /// Review 3.3: a needle glued to a token character on either side is a
    /// fragment of a longer word, and replacing it would corrupt that word.
    #[test]
    fn fragments_of_longer_words_are_detected() {
        let content = "cats: 1, dogs: 2\nlet concat = 4\n";
        let found = substrings_of_longer_tokens(content, "cat");
        assert_eq!(found.len(), 2, "one per line");
        assert_eq!(found[0].whole, "cats");
        assert_eq!(found[0].line, 1);
        assert_eq!(found[1].whole, "concat");
        assert_eq!(found[1].line, 2);
        // Matching is case-sensitive, exactly like the replacement itself.
        assert!(substrings_of_longer_tokens("CATegory", "cat").is_empty());
    }

    /// Standalone words and punctuation-delimited anchors are fine.
    #[test]
    fn boundary_delimited_anchors_are_not_fragments() {
        let content = "a cat sits. (cat) \"cat\"\ncat\n";
        for needle in ["cat", "(cat)", "\ncat"] {
            assert!(
                substrings_of_longer_tokens(content, needle).is_empty(),
                "{needle:?} must be allowed"
            );
        }
    }

    /// The guard fails the call closed and names the tokens it protected.
    #[test]
    fn edit_inside_a_longer_word_fails_with_the_token_names() {
        let (ctx, dir) = test_tool_context();
        let file = prep(&ctx, &dir, "ids.rs", "let concat = 1;\nlet dogs = 2;\n");
        let err = edit_file(
            &ctx,
            &json!({"file_path": "ids.rs", "old_string": "cat", "new_string": "CAT"}),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("inside longer words"),
            "names the problem: {err}"
        );
        assert!(err.contains("concat"), "names the token: {err}");
        assert!(
            err.contains("raw substrings, not words"),
            "explains why: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "let concat = 1;\nlet dogs = 2;\n",
            "content untouched"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A whole-word anchor still replaces normally — the guard is not a
    /// blanket ban on short strings.
    #[test]
    fn whole_word_anchor_still_edits() {
        let (ctx, dir) = test_tool_context();
        let file = prep(&ctx, &dir, "w.txt", "a cat sits\n");
        edit_file(
            &ctx,
            &json!({"file_path": "w.txt", "old_string": "cat", "new_string": "dog"}),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a dog sits\n");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn verify_region_locates_inserted_text() {
        let updated = "one\ntwo\nTHREE\nfour\nfive\nsix\nseven";
        let op = EditOp {
            old: "TWO".into(),
            new: "THREE".into(),
            replace_all: false,
        };
        let region = verify_region(updated, &op);
        assert!(region.contains("THREE"));
        assert!(region.starts_with("     1\tone\n") || region.contains("     2\ttwo\n"));
    }

    /// Regression: a successful edit left the read stamp on the *pre-edit*
    /// bytes, so the very next edit was refused with "changed on disk since you
    /// read it" — a false alarm about a change the agent itself had just made.
    #[test]
    fn consecutive_edits_do_not_report_a_false_staleness() {
        let (ctx, dir) = test_tool_context();
        let file = prep(&ctx, &dir, "seq.txt", "one\n");
        edit_file(
            &ctx,
            &json!({"file_path": "seq.txt", "old_string": "one", "new_string": "two"}),
        )
        .unwrap();
        // The second edit must pass the guard with no re-read in between.
        edit_file(
            &ctx,
            &json!({"file_path": "seq.txt", "old_string": "two", "new_string": "three"}),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "three\n");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The stamp update above must not weaken the guard: a change made behind
    /// the agent's back still has to be caught.
    #[test]
    fn an_external_change_still_reports_staleness() {
        let (ctx, dir) = test_tool_context();
        let file = prep(&ctx, &dir, "ext.txt", "mine\n");
        edit_file(
            &ctx,
            &json!({"file_path": "ext.txt", "old_string": "mine", "new_string": "ours"}),
        )
        .unwrap();
        std::fs::write(&file, "theirs\n").unwrap();
        let err = edit_file(
            &ctx,
            &json!({"file_path": "ext.txt", "old_string": "ours", "new_string": "x"}),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("changed on disk"), "guard still fires: {err}");
        std::fs::remove_dir_all(dir).ok();
    }
}
