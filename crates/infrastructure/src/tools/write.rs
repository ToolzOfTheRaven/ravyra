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

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::Path;

use super::{ReadState, ToolContext, atomic_write};

/// Create or overwrite a file with full content.
///
/// Takes `&ToolContext`, not `&mut`: every method it calls borrows, and the
/// per-path lock is interior-mutable. That is what lets `write` join a batch
/// instead of forcing the whole turn to run alone.
pub fn write_file(ctx: &ToolContext, call: &Value) -> Result<Value> {
    let path = ctx.resolve_path(call)?;
    let content = call["content"]
        .as_str()
        .context("write missing 'content'")?;
    // Guard and mutation under one lock: judging the bytes and replacing them
    // has to be a single indivisible step, or the verdict can go stale between
    // the check and the write.
    ctx.with_path_lock(&path, || write_under_lock(ctx, &path, content))
}

fn write_under_lock(ctx: &ToolContext, path: &Path, content: &str) -> Result<Value> {
    if content.contains('\0') {
        bail!(
            "content contains NUL bytes — `write` stores text only. Use the bash tool for \
             binary files (e.g. `base64 -d > {}`).",
            path.display()
        );
    }

    // Never clobber a file whose content the agent has not seen this session.
    // New files are fine — there is nothing to clobber yet.
    //
    // One read serves both the guard and the no-op check below, and the guard
    // judges those exact bytes: checking before the read would leave a window
    // in which the file changes between the check and the mutation.
    let existed = path.exists();
    let on_disk = if existed {
        Some(std::fs::read(path).map_err(|err| {
            anyhow::anyhow!(
                "reading {}: {err} — the file vanished or is unreadable. \
                 Check it with bash (`ls -l {}`), or remove it and `write` again.",
                path.display(),
                path.display()
            )
        })?)
    } else {
        None
    };

    if let Some(current) = on_disk.as_deref() {
        match ctx.read_state(path, current) {
            ReadState::Unread => bail!(
                "{} already exists and has not been read this session. Read it first before \
                 overwriting it.",
                path.display()
            ),
            ReadState::Stale => bail!(
                "{} changed on disk since you read it — overwriting it now would discard \
                 edits you have not seen. Re-read it first, then write.",
                path.display()
            ),
            ReadState::Matches => {}
        }
    }

    // No-op short-circuit: identical bytes on disk mean the write is already done.
    if on_disk.as_deref() == Some(content.as_bytes()) {
        return Ok(json!({
            "ok": true,
            "written": path.display().to_string(),
            "unchanged": true,
            "written_bytes": content.len(),
        }));
    }

    let created_dirs = ensure_parent_dir(path)?;
    atomic_write(path, content.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;

    // The agent just emitted the full content — treat it as read so a follow-up
    // write/edit needs no extra read round-trip (P8: cheapest next action).
    ctx.mark_read(path, content.as_bytes());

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::settings::Settings;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    static DIR_SEQ: AtomicU32 = AtomicU32::new(0);

    /// Fresh ToolContext over a unique temp workdir (no tempfile crate needed).
    fn ctx() -> (ToolContext, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "ravyra-write-test-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            base_url: String::new(),
            model: String::new(),
            thinking: Default::default(),
            thinking_style: Default::default(),
            vision: Default::default(),
            model_supports_images: false,
            vision_probe: None,
            token_profile: Default::default(),
            api_key: None,
            workdir: dir.clone(),
            home: dir.clone(),
            initial_message: None,
            settings: Settings::default(),
            persona: crate::persona::Persona::default(),
            offline: false,
            ignore_robots: false,
            skills: Default::default(),
        };
        (ToolContext::new(config), dir)
    }

    fn call(path: &str, content: &str) -> Value {
        json!({"file_path": path, "content": content})
    }

    #[test]
    fn creates_new_file_with_parent_dirs_and_receipt() {
        let (ctx, dir) = ctx();
        let out = write_file(&ctx, &call("a/b/c.txt", "hello\nworld\n")).unwrap();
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
        let (ctx, dir) = ctx();
        let file = dir.join("same.txt");
        std::fs::write(&file, "unchanged me\n").unwrap();
        ctx.mark_read(&file, b"unchanged me\n");

        let out = write_file(&ctx, &call("same.txt", "unchanged me\n")).unwrap();
        assert_eq!(out["unchanged"], true);
        assert!(out.get("created").is_none());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "unchanged me\n");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn nul_content_fails_with_bash_remedy() {
        let (ctx, dir) = ctx();
        let err = write_file(&ctx, &call("bin.dat", "a\u{0}b")).unwrap_err();
        assert!(
            err.to_string().contains("base64"),
            "error lacks remedy: {err}"
        );
        assert!(!dir.join("bin.dat").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn overwrite_without_read_fails_closed() {
        let (ctx, dir) = ctx();
        std::fs::write(dir.join("guard.txt"), "old").unwrap();
        let err = write_file(&ctx, &call("guard.txt", "new")).unwrap_err();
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
        let (ctx, dir) = ctx();
        std::fs::write(dir.join("g.txt"), "old").unwrap();
        ctx.mark_read(&dir.join("g.txt"), b"old");

        let out = write_file(&ctx, &call("g.txt", "new content\n")).unwrap();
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

    /// The Stale branch: overwriting a file that changed after the read would
    /// silently discard someone else's work. It must fail closed instead.
    #[test]
    fn overwrite_after_the_file_changed_on_disk_is_refused() {
        let (ctx, dir) = ctx();
        std::fs::write(dir.join("stale.txt"), "mine").unwrap();
        ctx.mark_read(&dir.join("stale.txt"), b"mine");
        std::fs::write(dir.join("stale.txt"), "theirs").unwrap();

        let err = write_file(&ctx, &call("stale.txt", "clobbered"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("changed on disk"), "names the problem: {err}");
        assert!(err.contains("Re-read"), "offers recovery: {err}");
        assert_eq!(
            std::fs::read_to_string(dir.join("stale.txt")).unwrap(),
            "theirs",
            "the newer content survives"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn write_marks_file_read_for_follow_up_edits() {
        let (ctx, dir) = ctx();
        write_file(&ctx, &call("fresh.txt", "line\n")).unwrap();
        assert!(ctx.has_read(&dir.join("fresh.txt")));
        std::fs::remove_dir_all(dir).ok();
    }

    /// The lock is **per path** — that is the whole reason a batch of writes to
    /// different files can run at once instead of queueing behind one another.
    ///
    /// Asserted on lock identity rather than by racing two threads, because the
    /// identity *is* the invariant: two distinct locks means two calls cannot
    /// possibly contend, whatever the scheduler does. A racing test would only
    /// show that two threads happened to overlap once.
    #[test]
    fn each_path_gets_its_own_lock() {
        let (ctx, dir) = ctx();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");

        let a_first = ctx.lock_for(&a);
        let a_again = ctx.lock_for(&a);
        let b_lock = ctx.lock_for(&b);

        assert!(Arc::ptr_eq(&a_first, &a_again), "one path, one lock");
        assert!(
            !Arc::ptr_eq(&a_first, &b_lock),
            "two paths must not share a lock"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Two writes to different files both land, and the second is not held up by
    /// the first having taken a lock. `edit` behaves the same way, so the pair is
    /// what a multi-file refactor actually exercises.
    #[test]
    fn writes_to_different_files_do_not_contend() {
        let (ctx, dir) = ctx();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "old a").unwrap();
        std::fs::write(&b, "old b").unwrap();
        ctx.mark_read(&a, b"old a");
        ctx.mark_read(&b, b"old b");

        let left = write_file(&ctx, &call("a.txt", "new a\n"));
        let right = write_file(&ctx, &call("b.txt", "new b\n"));
        assert!(left.is_ok() && right.is_ok(), "{left:?} {right:?}");
        assert_eq!(std::fs::read_to_string(a).unwrap(), "new a\n");
        assert_eq!(std::fs::read_to_string(b).unwrap(), "new b\n");
        std::fs::remove_dir_all(dir).ok();
    }
}
