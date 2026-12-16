//! The `write` tool: create or fully overwrite a file.
//!
//! Design follows paper §4.2: read-before-overwrite enforced by the harness
//! (P4 "guardrails before mutation"), a receipt instead of an echo, parent
//! directories created, and a singular contract — full-content writes only;
//! targeted changes belong to `edit`.

use anyhow::{Context, Result};
use serde_json::{json, Value};

use super::ToolContext;

/// Create or overwrite a file with full content.
pub fn write_file(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let path = ctx.resolve_path(call)?;
    let content = call["content"]
        .as_str()
        .context("write missing 'content'")?;

    // Never clobber a file whose content the agent has not seen this session.
    // New files are fine — there is nothing to clobber yet.
    if path.exists() && !ctx.has_read(&path) {
        anyhow::bail!(
            "{} already exists and has not been read this session. Read it first before overwriting it.",
            path.display()
        );
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("creating parent directories")?;
    }
    std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;

    // Receipt, not echo: the model just emitted the content, so echoing it
    // back buys nothing — path + byte count is the cheap anomaly signal.
    Ok(json!({
        "ok": true,
        "written": path.display().to_string(),
        "written_bytes": content.len(),
    }))
}
