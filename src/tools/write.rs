//! The `write` tool: create or fully overwrite a file.
//!
//! Design follows paper §4.2: read-before-overwrite enforced by the harness
//! (P4 "guardrails before mutation"), a receipt instead of an echo, parent
//! directories created, and a singular contract — full-content writes only;
//! targeted changes belong to `edit`.
//!
//! Optimizations over a plain `fs::write`:
//! - **No-op short-circuit**: content identical to what is already on disk
//!   writes nothing and reports `unchanged: true` (P1/P5 — saves a mutation,
//!   an mtime bump, and a wasted edit-invalidating rewrite).
//! - **Binary guard**: NUL bytes fail closed with a bash remedy (P3) instead
//!   of storing garbage the `read` tool will later refuse to show.
//! - **Atomic write**: content lands in a sibling temp file, then a single
//!   `rename` — a crash mid-write can never leave a half-written file (P8).
//! - **Receipt**: bytes + lines written, and whether the file was created or
//!   overwritten — enough to verify without re-reading.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::Path;

use super::ToolContext;

/// Create or overwrite a file with full content.
pub fn write_file(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let path = ctx.resolve_path(call)?;
    let content = call["content"]
        .as_str()
        .context("write missing 'content'")?;

    if content.contains('\0') {
        bail!(
            "content contains NUL bytes — `write` stores text only. Use the bash tool for \
             binary files (e.g. `base64 -d > {}`).",
            path.display()
        );
    }

    // Never clobber a file whose content the agent has not seen this session.
    // New files are fine — there is nothing to clobber yet.
    let existed = path.exists();
    if existed && !ctx.has_read(&path) {
        bail!(
            "{} already exists and has not been read this session. Read it first before \
             overwriting it.",
            path.display()
        );
    }

    // No-op short-circuit: identical bytes on disk mean the write is already done.
    if existed && std::fs::read(&path).is_ok_and(|on_disk| on_disk == content.as_bytes()) {
        return Ok(json!({
            "ok": true,
            "written": path.display().to_string(),
            "unchanged": true,
            "written_bytes": content.len(),
        }));
    }

    let created_dirs = ensure_parent_dir(&path)?;
    atomic_write(&path, content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;

    // The agent just emitted the full content — treat it as read so a follow-up
    // write/edit needs no extra read round-trip (P8: cheapest next action).
    ctx.mark_read(&path);

    Ok(json!({
        "ok": true,
        "written": path.display().to_string(),
        "created": !existed,
        "created_dirs": created_dirs,
        "written_bytes": content.len(),
        "written_lines": content.lines().count(),
    }))
}

/// Create the parent directory chain if missing. Returns whether any
/// directory had to be created (the receipt signal).
fn ensure_parent_dir(path: &Path) -> Result<bool> {
    let Some(parent) = path.parent() else {
        return Ok(false);
    };
    if parent.as_os_str().is_empty() || parent.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(parent).context("creating parent directories")?;
    Ok(true)
}

/// Write bytes via a sibling temp file + atomic rename, so a failure mid-write
/// never leaves the target half-written. The temp file is removed on error.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = sibling_tmp_path(path);
    if let Err(err) = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).context("writing via temp file");
    }
    Ok(())
}

/// Unique-ish sibling name for the temp file (same directory ⇒ same
/// filesystem, so the rename stays atomic).
fn sibling_tmp_path(path: &Path) -> std::path::PathBuf {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    path.with_file_name(format!(
        ".{file_name}.tmp-{}-{:x}",
        std::process::id(),
        nanos()
    ))
}

fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::settings::Settings;
    use std::sync::atomic::{AtomicU32, Ordering};

    static DIR_SEQ: AtomicU32 = AtomicU32::new(0);

    /// Fresh ToolContext over a unique temp workdir (no tempfile crate needed).
    fn ctx() -> (ToolContext, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "pixy-write-test-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            base_url: String::new(),
            model: String::new(),
            thinking: Default::default(),
            vision: Default::default(),
            model_supports_images: false,
            workdir: dir.clone(),
            home: dir.clone(),
            initial_message: None,
            settings: Settings::default(),
        };
        (ToolContext::new(config), dir)
    }

    fn call(path: &str, content: &str) -> Value {
        json!({"file_path": path, "content": content})
    }

    #[test]
    fn creates_new_file_with_parent_dirs_and_receipt() {
        let (mut ctx, dir) = ctx();
        let out = write_file(&mut ctx, &call("a/b/c.txt", "hello\nworld\n")).unwrap();
        assert_eq!(out["created"], true);
        assert_eq!(out["created_dirs"], true);
        assert_eq!(out["written_bytes"], 12);
        assert_eq!(out["written_lines"], 2);
        assert_eq!(
            std::fs::read_to_string(dir.join("a/b/c.txt")).unwrap(),
            "hello\nworld\n"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn identical_content_is_a_no_op() {
        let (mut ctx, dir) = ctx();
        let file = dir.join("same.txt");
        std::fs::write(&file, "unchanged me\n").unwrap();
        ctx.mark_read(&file);

        let out = write_file(&mut ctx, &call("same.txt", "unchanged me\n")).unwrap();
        assert_eq!(out["unchanged"], true);
        assert!(out.get("created").is_none());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "unchanged me\n");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn nul_content_fails_with_bash_remedy() {
        let (mut ctx, dir) = ctx();
        let err = write_file(&mut ctx, &call("bin.dat", "a\u{0}b")).unwrap_err();
        assert!(
            err.to_string().contains("base64"),
            "error lacks remedy: {err}"
        );
        assert!(!dir.join("bin.dat").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn overwrite_without_read_fails_closed() {
        let (mut ctx, dir) = ctx();
        std::fs::write(dir.join("guard.txt"), "old").unwrap();
        let err = write_file(&mut ctx, &call("guard.txt", "new")).unwrap_err();
        assert!(
            err.to_string().contains("Read it first"),
            "error lacks remedy: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("guard.txt")).unwrap(),
            "old"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn overwrite_after_read_marks_not_created_and_leaves_no_temp_files() {
        let (mut ctx, dir) = ctx();
        std::fs::write(dir.join("g.txt"), "old").unwrap();
        ctx.mark_read(&dir.join("g.txt"));

        let out = write_file(&mut ctx, &call("g.txt", "new content\n")).unwrap();
        assert_eq!(out["created"], false);
        assert_eq!(
            std::fs::read_to_string(dir.join("g.txt")).unwrap(),
            "new content\n"
        );

        // Atomic write must not leave sibling temp files behind.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn write_marks_file_read_for_follow_up_edits() {
        let (mut ctx, dir) = ctx();
        write_file(&mut ctx, &call("fresh.txt", "line\n")).unwrap();
        assert!(ctx.has_read(&dir.join("fresh.txt")));
        std::fs::remove_dir_all(dir).ok();
    }
}
