//! The `edit` tool: exact string replacement in a file.
//!
//! Design follows paper §4.3: string-match addressing (no line numbers, no
//! diff synthesis), ambiguity failed closed with the occurrence count and
//! both remedies, read-before-edit enforced by the harness, and a
//! verify-by-return payload so success never costs an extra re-read (P8).

use anyhow::{Context, Result};
use serde_json::{json, Value};

use super::{render_guttered, ToolContext};

/// Lines of context shown around an edit in the verify-by-return payload.
const CONTEXT_LINES: usize = 3;

/// Replace `old_string` with `new_string` in a previously-read file.
pub fn edit_file(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let path = ctx.resolve_path(call)?;
    let old = call["old_string"]
        .as_str()
        .context("edit missing 'old_string'")?;
    let new = call["new_string"]
        .as_str()
        .context("edit missing 'new_string'")?;
    let replace_all = call["replace_all"].as_bool().unwrap_or(false);

    // The old_string is only trustworthy copied from current content — a
    // stale or hallucinated match can land somewhere invisible (P4).
    if !ctx.has_read(&path) {
        anyhow::bail!(
            "{} has not been read this session. Read it first: old_string must be copied verbatim from the read output.",
            path.display()
        );
    }

    let content =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let matches = content.matches(old).count();
    if matches == 0 {
        anyhow::bail!(
            "old_string not found in {}. Check for exact whitespace/indentation — the file may differ from what you expect. Re-read it if needed.",
            path.display()
        );
    }
    if matches > 1 && !replace_all {
        anyhow::bail!(
            "old_string matches {matches} locations in {}. Add surrounding context to make it unique, or set replace_all=true if every occurrence should change.",
            path.display()
        );
    }

    // Line number of the first match in the ORIGINAL content — used to render
    // the verification region after the replacement shifts lines.
    let match_line = content[..content.find(old).expect("checked above")]
        .lines()
        .count()
        + 1;

    let updated = if replace_all {
        content.replace(old, new)
    } else {
        content.replacen(old, new, 1)
    };
    std::fs::write(&path, &updated).with_context(|| format!("writing {}", path.display()))?;

    let applied = if replace_all { matches } else { 1 };
    Ok(json!({
        "ok": true,
        "edits_applied": applied,
        "region": verify_region(&updated, match_line, new),
    }))
}

/// Render a few lines around the edit with gutters, so the agent confirms
/// placement and indentation without another call (P8).
fn verify_region(updated: &str, match_line: usize, inserted: &str) -> String {
    let lines: Vec<&str> = updated.lines().collect();
    if lines.is_empty() {
        return "(file is now empty)".to_string();
    }
    let inserted_lines = inserted.lines().count().max(1);
    let start = match_line.saturating_sub(CONTEXT_LINES).max(1);
    let end = (start + CONTEXT_LINES + inserted_lines + CONTEXT_LINES).min(lines.len());
    render_guttered(&lines[start - 1..end].join("\n"), start)
}
