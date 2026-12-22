//! The `bash` tool: the escape hatch — run arbitrary shell commands.
//!
//! Design follows paper §4.4: fresh shell per call but a persistent working
//! directory, stdout+stderr combined into one bounded output with the exit
//! code, head+tail truncation with a loud marker, a default/max timeout whose
//! expiry returns partial output plus a remedy, background jobs with handles,
//! and no TTY (interactive commands fail — the description says so).

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;

use super::{
    own_process_group, read_bounded_output, truncate_output_report, JobRecord, ToolContext,
};

/// Why we stopped waiting for a foreground command.
enum Wait {
    /// The command exited on its own, carrying its exit code.
    Finished(Option<i32>),
    /// Its own timeout expired.
    TimedOut,
    /// The user pressed Esc.
    Cancelled,
    /// Waiting failed (the child vanished / could not be reaped).
    Failed,
}

/// Default command timeout and hard maximum, in milliseconds.
const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;

/// Age after which an abandoned full-output temp file is deleted.
const FULL_OUTPUT_TTL_SECS: u64 = 3600;

/// Run a bash command in the foreground, or start it as a background job.
pub async fn run_bash(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let command = call["command"].as_str().context("bash missing 'command'")?;
    // An empty command would run the cwd preamble and nothing else, reporting
    // a successful no-op — reject it before any side effect (P4).
    if command.trim().is_empty() {
        anyhow::bail!(
            "'command' is empty — pass the shell command to run, e.g. {{\"tool\": \"bash\", \"command\": \"ls -la\"}}"
        );
    }
    // Reap abandoned full-output temp files before starting another command.
    prune_full_output_files();
    let timeout_ms = call["timeout"]
        .as_u64()
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(1, MAX_TIMEOUT_MS);

    // Per-call temp files: combined output, and (foreground only) the
    // shell's final cwd so the working directory persists across calls.
    let (out_file, pwd_file) = temp_paths();
    let background = call["run_in_background"].as_bool().unwrap_or(false);
    let script = job_script(ctx, command, background.then_some(pwd_file.as_path()));

    if background {
        // Background jobs don't need the pwd capture file.
        let _ = std::fs::remove_file(&pwd_file);
        return start_background(ctx, command, &script, out_file);
    }
    run_foreground(ctx, command, &script, out_file, pwd_file, timeout_ms).await
}

/// Spawn the command without waiting; return its job handle immediately
/// (P1: turns are the loop's clock — long jobs must not block it).
fn start_background(
    ctx: &mut ToolContext,
    command: &str,
    script: &str,
    out_file: std::path::PathBuf,
) -> Result<Value> {
    let handle = std::fs::File::create(&out_file).context("creating background job output file")?;
    let mut cmd = std::process::Command::new("bash");
    // Own process group, so `jobs kill` and shutdown can reach the whole tree
    // (Review 2.1) — not just the `bash` wrapper.
    own_process_group(&mut cmd);
    let child = cmd
        .arg("-c")
        .arg(script)
        .stdout(Stdio::from(handle.try_clone()?))
        .stderr(Stdio::from(handle))
        .spawn()
        .context("spawning background bash")?;
    let job_id = ctx.next_job_id();
    ctx.jobs.insert(
        job_id.clone(),
        JobRecord {
            command: command.to_string(),
            child,
            out_path: out_file,
        },
    );
    Ok(json!({
        "ok": true,
        "job_id": job_id,
        "started": true,
        "hint": format!("Poll with {{\"tool\": \"jobs\", \"action\": \"poll\", \"job_id\": \"{job_id}\"}}"),
    }))
}

/// Wait for the command up to `timeout_ms`, reporting partial output on expiry.
#[allow(clippy::too_many_arguments)]
async fn run_foreground(
    ctx: &mut ToolContext,
    _command: &str,
    script: &str,
    out_file: std::path::PathBuf,
    pwd_file: std::path::PathBuf,
    timeout_ms: u64,
) -> Result<Value> {
    let out_handle = std::fs::File::create(&out_file).context("creating bash output file")?;
    let mut cmd = tokio::process::Command::new("bash");
    // Own process group: on timeout the whole tree dies, not just `bash`.
    own_process_group_tokio(&mut cmd);
    let mut child = cmd
        .arg("-c")
        .arg(script)
        // Both streams into one file: combined in order, never split (P2).
        .stdout(Stdio::from(out_handle.try_clone()?))
        .stderr(Stdio::from(out_handle))
        .spawn()
        .context("spawning bash")?;

    // Two ways to stop waiting: the command's own timeout, or the user's Esc.
    // Without the cancel race, Esc only took effect *after* the command ended —
    // a `sleep 600` or a wedged dev server ignored it for the whole timeout.
    // `biased` polls the cancel watcher first, so an Esc that lands while the
    // child is exiting is never lost.
    let wait = tokio::select! {
        biased;
        _ = ctx.wait_cancelled() => Wait::Cancelled,
        waited = tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()) => {
            match waited {
                Ok(Ok(status)) => Wait::Finished(status.code()),
                Ok(Err(_)) => Wait::Failed,
                Err(_) => Wait::TimedOut,
            }
        }
    };
    let (exit_code, cancelled, timed_out) = match wait {
        Wait::Finished(code) => (code, false, false),
        Wait::TimedOut => (None, false, true),
        Wait::Cancelled => (None, true, false),
        Wait::Failed => (None, false, false),
    };
    if !matches!(wait, Wait::Finished(_)) {
        // The pid is the group leader, so one TERM reaches the whole tree — not
        // just the `bash` wrapper. Then reap the tokio handle.
        signal_group_tokio(child.id());
        let _ = child.kill().await;
        let _ = child.wait().await; // reap
    }

    // Bounded read (Review 2.2): a `yes` or `find /` must not materialize
    // gigabytes in the harness before truncation runs.
    let (raw_output, capped, total_bytes) = read_bounded_output(&out_file);
    let _ = std::fs::remove_file(&out_file);

    // Adopt the shell's final working directory when we could read it.
    if let Ok(new_cwd) = std::fs::read_to_string(&pwd_file) {
        let trimmed = new_cwd.trim();
        if !trimmed.is_empty() {
            ctx.cwd = std::path::PathBuf::from(trimmed);
        }
    }
    let _ = std::fs::remove_file(&pwd_file);

    let (output, hidden) = truncate_output_report(&raw_output);
    let mut result = json!({
        "ok": exit_code == Some(0),
        "exit_code": exit_code,
        "output": output,
    });
    // Output ceiling hit: say so loudly, because the retained head+tail is
    // not the whole story and the middle was never read into memory.
    if capped {
        result["output_capped"] = json!(true);
        result["output"] = json!(format!(
            "{output}\n[Output exceeded {} MiB ({} bytes written); only the head and tail were kept. Narrow the command or redirect to a file.]",
            super::MAX_RAW_OUTPUT_BYTES / (1024 * 1024),
            total_bytes
        ));
    }
    // Truncated output: persist the full text so the dropped middle stays
    // retrievable (P3 — the marker alone would strand the model).
    if let Some(hidden) = hidden {
        let full_path = full_output_path();
        match std::fs::write(&full_path, &raw_output) {
            Ok(()) => {
                result["truncated"] = json!(true);
                result["hidden_lines"] = json!(hidden);
                result["full_output_path"] = json!(full_path.display().to_string());
                result["output"] = json!(format!(
                    "{output}\n[Full output saved to {} — read it there if you need the truncated middle.]",
                    full_path.display()
                ));
            }
            Err(err) => {
                result["truncated"] = json!(true);
                result["hidden_lines"] = json!(hidden);
                result["full_output_error"] = json!(format!("could not save full output: {err}"));
            }
        }
    }
    if cancelled {
        // Esc: the whole process group is gone. Say so plainly, so the model
        // does not immediately retry the command it was told to stop.
        result["cancelled"] = json!(true);
        result["remedy"] = json!(
            "The user pressed Esc: the command's process group was killed and the turn is stopped. \
             Do not retry this command — wait for new instructions."
        );
    } else if timed_out {
        result["timed_out"] = json!(true);
        result["remedy"] = json!(format!(
            "Command timed out after {}s and was killed; the output above is partial. Retry with a larger timeout (max {MAX_TIMEOUT_MS} ms) or run_in_background=true.",
            timeout_ms / 1000
        ));
    }
    Ok(result)
}

/// Build the per-call bash script: persistent-cwd preamble, the command, and
/// (foreground only) a trailing `pwd` capture so the cwd can be adopted.
fn job_script(ctx: &ToolContext, command: &str, pwd_file: Option<&std::path::Path>) -> String {
    let preamble = format!(
        "cd {} 2>/dev/null || cd {}",
        shell_quote(&ctx.cwd.to_string_lossy()),
        shell_quote(&ctx.config.workdir.to_string_lossy()),
    );
    match pwd_file {
        Some(path) => format!(
            "{preamble}\n{command}\n__rc=$?; pwd > {} 2>/dev/null; exit $__rc",
            shell_quote(&path.to_string_lossy())
        ),
        None => format!("{preamble}\n{command}"),
    }
}

/// Signal a spawned shell's whole process group, for tokio children whose
/// `Child` is not `std::process::Child` and so has no `kill_process_group`.
///
/// Delegates to [`super::signal_process_group`] rather than shelling out to
/// `/bin/kill`: a subprocess leaks its stderr into ours, and needs the `kill`
/// binary to exist — minimal containers do not guarantee it.
fn signal_group_tokio(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let _ = super::signal_process_group(pid as i32, libc::SIGTERM);
    }
}

/// `process_group(0)` for a tokio child command (tokio's `Command` exposes it
/// as an inherent method, unlike `std::process::Command`).
#[cfg(unix)]
fn own_process_group_tokio(command: &mut tokio::process::Command) {
    command.process_group(0);
}

#[cfg(not(unix))]
fn own_process_group_tokio(_command: &mut tokio::process::Command) {}

/// Grace added to the TTL before a full-output file is swept, so a file written
/// by a concurrent invocation is never deleted out from under the model.
const FULL_OUTPUT_GRACE_SECS: u64 = 60;

/// Delete `ravyra-full-*.out` files left by earlier truncated commands.
///
/// `jobs prune` only removes *job* output files; the full-output files written
/// for truncated foreground commands accumulated in `/tmp` forever (Review,
/// Low). Called once per bash invocation, so the directory stays bounded
/// without a background sweeper. Files younger than TTL + grace survive — the
/// path handed back to the model as a truncation remedy must still exist.
fn prune_full_output_files() {
    prune_full_output_files_in(&std::env::temp_dir());
}

/// Sweep abandoned full-output files out of `dir`. Separated from the temp-dir
/// entry point so the retention rule can be tested without touching real files.
fn prune_full_output_files_in(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = std::time::Duration::from_secs(FULL_OUTPUT_TTL_SECS)
        .saturating_add(std::time::Duration::from_secs(FULL_OUTPUT_GRACE_SECS));
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("ravyra-full-") || !name.ends_with(".out") {
            continue;
        }
        // Age is *how long ago the file was modified*, not its epoch mtime. The
        // grace window keeps a file another invocation just wrote for its own
        // truncated command out of the sweep.
        if full_output_age(&entry.path()).is_some_and(|age| age > cutoff) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// How long a `ravyra-full-*.out` file has been sitting untouched.
///
/// `None` when the mtime is unreadable or lies in the future — an unageable
/// file is kept, never deleted, because a stale read must not destroy output
/// the model was just told to go and read.
fn full_output_age(path: &std::path::Path) -> Option<std::time::Duration> {
    let mtime = path.metadata().ok()?.modified().ok()?;
    std::time::SystemTime::now().duration_since(mtime).ok()
}

/// Temp path for a persisted full output of a truncated command.
fn full_output_path() -> std::path::PathBuf {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("ravyra-full-{nonce}.out"))
}

/// Fresh temp-file paths for this invocation's output and final-cwd capture.
fn temp_paths() -> (std::path::PathBuf, std::path::PathBuf) {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    (
        std::env::temp_dir().join(format!("ravyra-bash-{nonce}.out")),
        std::env::temp_dir().join(format!("ravyra-bash-{nonce}.pwd")),
    )
}

/// Single-quote a string for safe embedding in a bash script.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Set a file's mtime to `age` seconds ago, so retention can be tested
    /// without waiting an hour.
    #[cfg(unix)]
    fn set_mtime_ago(path: &std::path::Path, age: std::time::Duration) {
        use std::fs::FileTimes;
        let when = std::time::SystemTime::now()
            .checked_sub(age)
            .expect("a finite age stays in the past");
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(when))
            .unwrap();
    }

    /// M5: the age check was inverted into `mtime - UNIX_EPOCH`, which is decades
    /// for every real file, so the sweep deleted the full-output file the model
    /// had just been told to go and read. Fresh files must survive.
    #[test]
    #[cfg(unix)]
    fn fresh_full_output_file_survives_pruning() {
        let dir = std::env::temp_dir().join(format!(
            "ravyra-m5-prune-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let fresh = dir.join("ravyra-full-fresh.out");
        std::fs::write(&fresh, "the truncated middle lives here\n").unwrap();
        let stale = dir.join("ravyra-full-stale.out");
        std::fs::write(&stale, "abandoned long ago\n").unwrap();
        set_mtime_ago(
            &stale,
            std::time::Duration::from_secs(FULL_OUTPUT_TTL_SECS + 600),
        );
        // A file inside the grace window is still someone else's business.
        let grace = dir.join("ravyra-full-grace.out");
        std::fs::write(&grace, "written moments ago\n").unwrap();
        set_mtime_ago(
            &grace,
            std::time::Duration::from_secs(FULL_OUTPUT_TTL_SECS + 10),
        );
        // Unrelated names are never touched.
        let other = dir.join("not-ours.txt");
        std::fs::write(&other, "keep me\n").unwrap();
        set_mtime_ago(
            &other,
            std::time::Duration::from_secs(FULL_OUTPUT_TTL_SECS + 600),
        );

        prune_full_output_files_in(&dir);

        assert!(
            fresh.exists(),
            "a file just written for a truncated command must survive pruning"
        );
        assert!(
            grace.exists(),
            "a file inside the grace window must survive pruning"
        );
        assert!(other.exists(), "unrelated files are out of scope");
        assert!(!stale.exists(), "a file older than TTL + grace is swept");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn empty_command_is_rejected_without_running_anything() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = run_bash(&mut ctx, &json!({"command": "   "}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("'command' is empty"),
            "explicit remedy: {}",
            err
        );
        assert!(
            err.to_string().contains("bash"),
            "shows the call shape: {}",
            err
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_normal_command_completes_instead_of_being_cancelled() {
        // Regression for BASH_ISSUE.md: the cancel race used to fire on every
        // command, so no foreground command ever produced output.
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = run_bash(&mut ctx, &json!({"command": "echo hello"}))
            .await
            .expect("a successful command returns a result");
        assert!(
            result.get("cancelled").is_none(),
            "no Esc was pressed, yet the result claims cancellation: {result}"
        );
        assert_eq!(result["ok"], json!(true), "exit 0 must be ok: {result}");
        assert_eq!(result["exit_code"], json!(0));
        assert!(
            result["output"].as_str().unwrap().contains("hello"),
            "the command's output must survive: {result}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn esc_kills_a_running_command_instead_of_waiting_for_its_timeout() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        ctx.set_cancel(cancel.clone());
        let setter = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            run_bash(
                &mut ctx,
                &json!({"command": "echo started; sleep 600", "timeout": 600000}),
            ),
        )
        .await
        .expect("Esc must interrupt well before the 600s timeout")
        .expect("a cancelled command still returns a result");
        setter.await.unwrap();
        let elapsed = started.elapsed();
        assert_eq!(result["cancelled"], json!(true), "reports the interruption");
        assert!(
            result["output"].as_str().unwrap().contains("started"),
            "the command really ran before Esc killed it: {result}"
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(250),
            "returned after {elapsed:?} — the wait must honor the Esc timing, \n             not cancel instantly like the BASH_ISSUE.md bug did"
        );
        assert!(
            result["remedy"]
                .as_str()
                .unwrap()
                .contains("process group was killed"),
            "tells the model not to retry: {}",
            result
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "returned after {elapsed:?}, not after the 600s timeout"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }
}
