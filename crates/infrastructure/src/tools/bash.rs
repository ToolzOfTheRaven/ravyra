//! The `bash` tool: the escape hatch — run arbitrary shell commands.
//!
//! Design follows paper §4.4: fresh shell per call but a persistent working
//! directory, stdout+stderr combined into one bounded output with the exit
//! code, head+tail truncation with a loud marker, a default/max timeout whose
//! expiry returns partial output plus a remedy, background jobs with handles,
//! and no TTY (interactive commands fail — the description says so).

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{
    JobRecord, ToolContext, compose_prompt_output, own_process_group, read_bounded_output,
    truncate_output_report,
};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Why we stopped waiting for a foreground command.
enum Wait {
    /// The command exited on its own.
    Finished(std::process::ExitStatus),
    /// Its own timeout expired.
    TimedOut,
    /// The user pressed Esc.
    Cancelled,
    /// Waiting/reaping failed.
    Failed(std::io::Error),
}

/// Default command timeout and hard maximum, in milliseconds.
const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;

/// Command shapes that reliably outlive the short default. A fixed list on
/// purpose: guessing from output would need a pre-execution hook that does not
/// exist, and a wrong guess here is a wedged process eating ten minutes.
const LONG_RUNNING: &[&str] = &[
    "cargo build",
    "cargo test",
    "cargo clippy",
    "cargo check",
    "make",
];

/// Bounded grace between SIGTERM and SIGKILL when a command must be stopped.
const KILL_GRACE: Duration = Duration::from_secs(2);

/// Age after which an abandoned full-output temp file is deleted.
const FULL_OUTPUT_TTL_SECS: u64 = 3600;
/// Grace added to the TTL before a temp file is swept, so a file written by a
/// concurrent invocation is never deleted out from under the model.
const FULL_OUTPUT_GRACE_SECS: u64 = 60;

/// Hard ceiling for a background job's on-disk output (bytes). Enforced via
/// `ulimit -f` (blocks of 1024) in the job script as a best-effort guard so a
/// runaway job cannot fill the filesystem (Review B2). When hit, the shell
/// writes "File size limit exceeded" and the job's process gets SIGXFSZ.
const BACKGROUND_OUTPUT_MAX_BYTES: u64 = 64 * 1024 * 1024;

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
    // N1: validate before any filesystem side effect (no silent coercion).
    let (timeout_ms, raised_shape) = resolve_timeout(call.get("timeout"), command)?;
    // N5: never lossily convert the cwd into a different directory. A cwd with
    // invalid UTF-8 cannot be quoted into a shell script faithfully, so fail
    // closed instead of silently `cd`-ing to the workdir.
    let cwd = ctx.cwd.to_str().context(
        "the persistent working directory is not valid UTF-8 — run `cd` to a valid directory first",
    )?;
    let workdir = ctx.config.workdir.to_str().context(
        "the configured working directory is not valid UTF-8 — restart with a valid --workdir",
    )?;

    // N2: the retention sweep does blocking `read_dir`/`metadata`/`remove_file`
    // work; keep it off the async executor.
    let protected: std::collections::HashSet<std::path::PathBuf> =
        ctx.jobs.values().map(|j| j.out_path.clone()).collect();
    let sweep_workdir = ctx.config.workdir.clone();
    let _ =
        tokio::task::spawn_blocking(move || prune_temp_artifacts(&sweep_workdir, &protected)).await;

    // Per-call temp files: combined output, and (foreground only) the
    // shell's final cwd so the working directory persists across calls.
    let (out_file, pwd_file) = temp_paths();
    let background = call["run_in_background"].as_bool().unwrap_or(false);
    // Pwd capture is a foreground concern: `run_foreground` reads the file to
    // adopt the shell's final cwd, while background jobs never read it. This
    // flag used to be inverted (`background.then_some`), which handed exactly
    // the jobs whose stdout runs unbounded to a /tmp artifact the pwd-capture
    // script shape, and starved foreground of its capture. `job_script` now
    // caps EVERY script, so the inversion could no longer orphan an uncapped
    // `yes`; keeping the flag correct also stops background jobs from racing
    // the pwd-file deletion below.
    let script = job_script(
        cwd,
        workdir,
        command,
        (!background).then_some(pwd_file.as_path()),
    )?;

    if background {
        // Background jobs don't need the pwd capture file.
        let _ = std::fs::remove_file(&pwd_file);
        return start_background(ctx, command, &script, out_file);
    }
    run_foreground(ctx, &script, out_file, pwd_file, timeout_ms, raised_shape).await
}

/// Spawn the command without waiting; return its job handle immediately
/// (P1: turns are the loop's clock — long jobs must not block it).
fn start_background(
    ctx: &mut ToolContext,
    command: &str,
    script: &str,
    out_file: std::path::PathBuf,
) -> Result<Value> {
    // M6/M7: O_EXCL + 0600, no symlink follow, no predictable name reuse.
    let handle = create_private_file(&out_file)?;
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
            poll_offset: 0,
        },
    );
    Ok(json!({
        "ok": true,
        "job_id": job_id,
        "started": true,
        "output_capped_at_bytes": BACKGROUND_OUTPUT_MAX_BYTES,
        "note": "Background job output is capped on disk (best-effort via ulimit -f); very chatty jobs will be truncated at the cap.",
        "hint": format!("Poll with {{\"tool\": \"jobs\", \"action\": \"poll\", \"job_id\": \"{job_id}\"}}"),
    }))
}

/// N1: reject bad timeout values instead of silently coercing them.
fn parse_timeout_ms(v: Option<&Value>) -> Result<u64> {
    let Some(v) = v else {
        return Ok(DEFAULT_TIMEOUT_MS);
    };
    // Reject non-integer numbers (floats, negative numbers) explicitly.
    let n = if let Some(n) = v.as_u64() {
        n
    } else if let Some(n) = v.as_i64() {
        anyhow::bail!(
            "'timeout' must be a positive integer number of milliseconds (got {n}). \
             Use a value between 1 and {MAX_TIMEOUT_MS}."
        );
    } else if let Some(n) = v.as_f64() {
        anyhow::bail!(
            "'timeout' must be an integer number of milliseconds (got {n}). \
             Use a value between 1 and {MAX_TIMEOUT_MS}."
        );
    } else {
        anyhow::bail!(
            "'timeout' must be an integer number of milliseconds (1..={MAX_TIMEOUT_MS})."
        );
    };
    if n == 0 {
        anyhow::bail!(
            "'timeout' must be >= 1 ms (got 0). Use a value between 1 and {MAX_TIMEOUT_MS}, or omit it for the default ({DEFAULT_TIMEOUT_MS} ms)."
        );
    }
    if n > MAX_TIMEOUT_MS {
        anyhow::bail!(
            "'timeout' {n} ms exceeds the maximum of {MAX_TIMEOUT_MS} ms. \
             Use a smaller timeout or run_in_background=true for long commands."
        );
    }
    Ok(n)
}

/// The effective timeout, plus the shape that raised it when the caller did
/// not choose one. An explicit `timeout` always wins — raising a value the
/// caller deliberately set would be the silent change this item exists to
/// avoid.
fn resolve_timeout(
    explicit: Option<&Value>,
    command: &str,
) -> Result<(u64, Option<&'static str>)> {
    if explicit.is_some() {
        return Ok((parse_timeout_ms(explicit)?, None));
    }
    match long_running_shape(command) {
        Some(shape) => Ok((MAX_TIMEOUT_MS, Some(shape))),
        None => Ok((DEFAULT_TIMEOUT_MS, None)),
    }
}

/// Matches a long-running shape at the start of a `&&`/`|` segment.
///
/// Segment-anchored rather than a bare substring: `cd x && cargo test` is the
/// work, while `grep -r "cargo test" .` carries that string as an argument.
/// The word boundary keeps `make` from matching `makemkv`.
fn long_running_shape(command: &str) -> Option<&'static str> {
    let segments: Vec<&str> = command.split(['&', '|']).map(str::trim).collect();
    LONG_RUNNING.iter().copied().find(|shape| {
        segments
            .iter()
            .any(|seg| match seg.strip_prefix(shape) {
                Some(rest) => rest.is_empty() || rest.starts_with([' ', '\t']),
                None => false,
            })
    })
}

/// Wait for the command up to `timeout_ms`, reporting partial output on expiry.
async fn run_foreground(
    ctx: &mut ToolContext,
    script: &str,
    out_file: std::path::PathBuf,
    pwd_file: std::path::PathBuf,
    timeout_ms: u64,
    raised_shape: Option<&'static str>,
) -> Result<Value> {
    let out_handle = create_private_file(&out_file)?;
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
                Ok(Ok(status)) => Wait::Finished(status),
                Ok(Err(e)) => Wait::Failed(e),
                Err(_) => Wait::TimedOut,
            }
        }
    };
    let (exit_code, signal, cancelled, timed_out, wait_failed) = match &wait {
        Wait::Finished(status) => {
            #[cfg(unix)]
            let sig = std::os::unix::process::ExitStatusExt::signal(status);
            #[cfg(not(unix))]
            let sig: Option<i32> = None;
            // The 128+signal convention lives in ONE place (`observed_exit_code`);
            // this arm only extracts the raw signal for the observation's `signal` field.
            (super::observed_exit_code(status), sig, false, false, None)
        }
        Wait::TimedOut => (None, None, false, true, None),
        Wait::Cancelled => (None, None, true, false, None),
        Wait::Failed(e) => (None, None, false, false, Some(e.to_string())),
    };
    let mut group_killed = false;
    let mut group_kill_error: Option<String> = None;
    if !matches!(wait, Wait::Finished(_)) {
        // The pid is the group leader, so TERM reaches the whole tree — not
        // just the `bash` wrapper. Give the tree a bounded grace to flush,
        // then SIGKILL the GROUP (not just the wrapper) and reap the handle.
        // Only claim the group was killed after the KILL path completes (B3).
        let pid = child.id();
        #[cfg(unix)]
        signal_group_tokio(pid, libc::SIGTERM);
        #[cfg(not(unix))]
        signal_group_tokio(pid, 15);
        let reaped = match tokio::time::timeout(KILL_GRACE, child.wait()).await {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => {
                group_kill_error = Some(format!("wait failed: {e}"));
                false
            }
            Err(_) => false,
        };
        // Even when the leader exited during grace, descendants that trapped
        // TERM may linger in the same group, so always escalate to group KILL.
        match kill_group_hard(pid) {
            Ok(()) => group_killed = true,
            Err(e) => group_kill_error = Some(e.to_string()),
        }
        if !reaped {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }

    // Bounded read (Review 2.2): a `yes` or `find /` must not materialize
    // gigabytes in the harness before truncation runs.
    let (raw_output, capped, total_bytes) = read_bounded_output(&out_file);
    // `out_file` deliberately outlives this read: the full-output artifact
    // below copies its TRUE bytes (Review M2 — writing the bounded
    // `raw_output` would strand the very middle the artifact exists to keep).

    // Adopt the shell's final working directory when we could read it.
    if let Ok(new_cwd) = std::fs::read_to_string(&pwd_file) {
        let trimmed = new_cwd.trim();
        if !trimmed.is_empty() {
            ctx.cwd = std::path::PathBuf::from(trimmed);
        }
    }
    let _ = std::fs::remove_file(&pwd_file);

    let (output, hidden) = truncate_output_report(&raw_output);

    // ONE owner for every truncation note (Review M1/N6): collect them, then
    // assign `output` exactly once. Two blocks each writing `result["output"]`
    // is how the byte-cap message used to get overwritten by the save message.
    let mut notes: Vec<String> = Vec::new();
    let mut output_capped = false;
    let mut truncated = false;
    let mut hidden_lines: Option<usize> = None;
    let mut saved_full_output: Option<String> = None;
    let mut full_output_error: Option<String> = None;

    // Output ceiling hit: say so loudly, because the retained head+tail is
    // not the whole story and the middle was never read into memory.
    if capped {
        output_capped = true;
        notes.push(format!(
            "[Output exceeded {} MiB ({} bytes written); only the head and tail were kept. Narrow the command or redirect to a file.]",
            super::MAX_RAW_OUTPUT_BYTES / (1024 * 1024),
            total_bytes
        ));
    }
    // Truncated output: persist the full text so the dropped middle stays
    // retrievable (P3 — the marker alone would strand the model). Copy the
    // source file's TRUE bytes (Review M2), not the bounded `raw_output`.
    if let Some(hidden) = hidden {
        truncated = true;
        hidden_lines = Some(hidden);
        let saved = full_output_path(&ctx.config.workdir).and_then(|path| {
            copy_private(&out_file, &path)?;
            Ok(path)
        });
        match saved {
            Ok(full_path) => {
                saved_full_output = Some(full_path.display().to_string());
                notes.push(format!(
                    "[Full output saved to {} — the read tool can open it for the truncated middle.]",
                    full_path.display()
                ));
            }
            Err(err) => {
                full_output_error = Some(format!("could not save full output: {err}"));
            }
        }
    }
    let _ = std::fs::remove_file(&out_file);

    // M5: cap what crosses into the transcript separately from the 8 MiB
    // memory cap, appending our notes AFTER the cut so no annotation is lost.
    let overflow_note = match &saved_full_output {
        Some(path) => format!(" Full output saved to {path} — use `read` to inspect it."),
        None => " Narrow the command or redirect to a file.".to_string(),
    };
    let (final_output, prompt_capped) = compose_prompt_output(&output, &notes, &overflow_note);
    let mut result = json!({
        "ok": exit_code == Some(0) && signal.is_none() && wait_failed.is_none(),
        "exit_code": exit_code,
        "output": final_output,
    });
    if let Some(sig) = signal {
        result["signal"] = json!(sig);
        result["signal_name"] = json!(signal_name(sig));
        result["note"] = json!(format!(
            "Command terminated by signal {} ({})",
            sig,
            signal_name(sig)
        ));
    }
    if let Some(shape) = raised_shape {
        result["timeout_raised"] = json!(format!(
            "timeout raised to {} s (matched `{shape}`)",
            timeout_ms / 1000
        ));
    }
    if let Some(err) = &wait_failed {
        result["wait_failed"] = json!(true);
        result["remedy"] = json!(reap_failure_remedy(err));
    }
    if output_capped {
        result["output_capped"] = json!(true);
    }
    if prompt_capped {
        result["prompt_capped"] = json!(true);
    }
    if truncated {
        result["truncated"] = json!(true);
    }
    if let Some(hidden) = hidden_lines {
        result["hidden_lines"] = json!(hidden);
    }
    if let Some(path) = saved_full_output {
        result["full_output_path"] = json!(path);
    }
    if let Some(err) = full_output_error {
        result["full_output_error"] = json!(err);
    }
    if cancelled {
        // Esc: the whole process group was signalled. Only claim it was killed
        // after the escalation path completed (Review B3) — a trapped TERM that
        // outlived the grace would make a blanket "killed" claim a lie.
        result["cancelled"] = json!(true);
        if group_killed {
            result["process_group_killed"] = json!(true);
            result["remedy"] = json!(
                "The user pressed Esc: the command's process group was terminated (SIGTERM, then SIGKILL after a grace period). \
                 Do not retry this command unless the user asks."
            );
        } else {
            result["process_group_killed"] = json!(false);
            let detail = group_kill_error
                .as_deref()
                .map(|e| format!(" (SIGKILL failed: {e})"))
                .unwrap_or_default();
            result["remedy"] = json!(format!(
                "The user pressed Esc and SIGTERM was sent to the process group, but it could not be confirmed killed{detail}. \
                 The process may still be running; check with `ps` before retrying."
            ));
        }
    } else if timed_out {
        result["timed_out"] = json!(true);
        if group_killed {
            result["process_group_killed"] = json!(true);
            result["remedy"] = json!(format!(
                "Command timed out after {}s and its process group was terminated (SIGTERM, then SIGKILL after a grace period); the output above is partial. \
                 Retry with a larger timeout (max {MAX_TIMEOUT_MS} ms) or run_in_background=true.",
                timeout_ms / 1000
            ));
        } else {
            result["process_group_killed"] = json!(false);
            let detail = group_kill_error
                .as_deref()
                .map(|e| format!(" (SIGKILL failed: {e})"))
                .unwrap_or_default();
            result["remedy"] = json!(format!(
                "Command timed out after {}s and SIGTERM was sent to its process group, but it could not be confirmed killed{detail}; the output above is partial. \
                 The process may still be running; check with `ps` before retrying, or use run_in_background=true.",
                timeout_ms / 1000
            ));
        }
    }
    Ok(result)
}

/// Build the per-call bash script: persistent-cwd preamble, the command, and
/// (foreground only) a trailing `pwd` capture so the cwd can be adopted.
///
/// Callers pass already-validated UTF-8 `cwd`/`workdir` (N5), so no lossy
/// conversion can silently redirect the command to another directory.
fn job_script(
    cwd: &str,
    workdir: &str,
    command: &str,
    pwd_file: Option<&std::path::Path>,
) -> Result<String> {
    // M8: if both cd attempts fail, exit 127 instead of running in an
    // arbitrary inherited directory. No 2>/dev/null on either cd so the real
    // reason survives in output.
    let preamble = format!(
        "cd {} || cd {} || exit 127",
        shell_quote(cwd),
        shell_quote(workdir),
    );
    // B2: every job's stdout/stderr lands in a /tmp artifact, so EVERY job
    // gets the on-disk cap (best effort): a runaway `yes` hits SIGXFSZ at the
    // ceiling instead of filling the filesystem. ulimit -f takes 1024-byte
    // blocks on common shells.
    let blocks = BACKGROUND_OUTPUT_MAX_BYTES / 1024;
    let mut script = format!("ulimit -f {blocks} 2>/dev/null\n{preamble}\n{command}");
    if let Some(path) = pwd_file {
        let path = path
            .to_str()
            .context("the pwd capture path is not valid UTF-8")?;
        script.push_str(&format!(
            "\n__rc=$?; pwd > {} 2>/dev/null; exit $__rc",
            shell_quote(path)
        ));
    }
    Ok(script)
}

/// Signal a spawned shell's whole process group, for tokio children whose
/// `Child` is not `std::process::Child` and so has no `kill_process_group`.
///
/// Delegates to [`super::signal_process_group`] rather than shelling out to
/// `/bin/kill`: a subprocess leaks its stderr into ours, and needs the `kill`
/// binary to exist — minimal containers do not guarantee it.
#[cfg(unix)]
fn signal_group_tokio(pid: Option<u32>, signal: libc::c_int) {
    if let Some(pid) = pid {
        let _ = super::signal_process_group(pid as i32, signal);
    }
}

#[cfg(not(unix))]
fn signal_group_tokio(_pid: Option<u32>, _signal: i32) {}

/// SIGKILL the whole process group (B3). `ESRCH` means the group is already
/// gone, which counts as a confirmed kill rather than a failure.
#[cfg(unix)]
fn kill_group_hard(pid: Option<u32>) -> std::io::Result<()> {
    let Some(pid) = pid else {
        return Ok(());
    };
    match super::signal_process_group(pid as i32, libc::SIGKILL) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn kill_group_hard(_pid: Option<u32>) -> std::io::Result<()> {
    Ok(())
}

/// `process_group(0)` for a tokio child command (tokio's `Command` exposes it
/// as an inherent method, unlike `std::process::Command`).
#[cfg(unix)]
fn own_process_group_tokio(command: &mut tokio::process::Command) {
    command.process_group(0);
}

#[cfg(not(unix))]
fn own_process_group_tokio(_command: &mut tokio::process::Command) {}

/// Delete abandoned temp artifacts left by earlier bash invocations (B2/N2).
///
/// Sweeps:
/// - `ravyra-full-*.out` in `<workdir>/.ravyra/tmp/` (foreground full-output artifacts)
/// - orphaned `ravyra-bash-*.out` / `ravyra-bash-*.pwd` in the system temp dir
///   that are not owned by any live job in `ctx.jobs`.
///
/// Files younger than TTL + grace survive. Bounded to avoid unbounded work on
/// huge /tmp dirs (N2): we cap entries scanned per call.
fn prune_temp_artifacts(
    workdir: &std::path::Path,
    protected: &std::collections::HashSet<std::path::PathBuf>,
) {
    prune_full_output_files_in(&workdir.join(".ravyra").join("tmp"), protected, true);
    prune_full_output_files_in(&std::env::temp_dir(), protected, false);
}

/// Sweep abandoned bash temp files out of `dir`. Separated for tests.
/// When `full_only` is true, only `ravyra-full-*.out` names are considered
/// (workdir temp dir). Otherwise also sweeps orphaned `ravyra-bash-*` files.
fn prune_full_output_files_in(
    dir: &std::path::Path,
    protected: &std::collections::HashSet<std::path::PathBuf>,
    full_only: bool,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = std::time::Duration::from_secs(FULL_OUTPUT_TTL_SECS)
        .saturating_add(std::time::Duration::from_secs(FULL_OUTPUT_GRACE_SECS));
    let mut scanned = 0usize;
    for entry in entries.flatten() {
        scanned += 1;
        if scanned > 4096 {
            break; // N2: bound sweep work per invocation
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_full = name.starts_with("ravyra-full-") && name.ends_with(".out");
        let is_bash =
            name.starts_with("ravyra-bash-") && (name.ends_with(".out") || name.ends_with(".pwd"));
        if !(is_full || (!full_only && is_bash)) {
            continue;
        }
        if protected.contains(&path) {
            continue;
        }
        // Age is *how long ago the file was modified*, not its epoch mtime. The
        // grace window keeps a file another invocation just wrote for its own
        // truncated command out of the sweep.
        if full_output_age(&path).is_some_and(|age| age > cutoff) {
            let _ = std::fs::remove_file(path);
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

/// Temp path for a persisted full output of a truncated command, inside the
/// workdir's `.ravyra/tmp/` — not the system temp dir.
///
/// Review B1: the truncation remedy tells the model to `read` this file, but
/// `read` only resolves paths inside the workdir (`resolve_file_path`), so a
/// `/tmp` artifact was an unreachable remedy — a dead end exactly when the
/// model needed the dropped middle. The directory is created on demand and is
/// gitignored (`.ravyra/`), so it never pollutes the user's project history.
fn full_output_path(workdir: &std::path::Path) -> Result<std::path::PathBuf> {
    let dir = workdir.join(".ravyra").join("tmp");
    std::fs::create_dir_all(&dir).context("creating full-output directory")?;
    Ok(dir.join(format!("ravyra-full-{}.out", unique_nonce())))
}

/// Fresh temp-file paths for this invocation's output and final-cwd capture.
fn temp_paths() -> (std::path::PathBuf, std::path::PathBuf) {
    let nonce = unique_nonce();
    (
        std::env::temp_dir().join(format!("ravyra-bash-{nonce}.out")),
        std::env::temp_dir().join(format!("ravyra-bash-{nonce}.pwd")),
    )
}

/// Unpredictable-enough per-process temp name component (M6): time + pid +
/// monotonic counter, so concurrent invocations cannot collide on a nanosecond.
fn unique_nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{}-{seq}", nanos, std::process::id())
}

/// Create a new file exclusively with mode 0600 (M6/M7). Refuses to follow a
/// pre-planted symlink/name collision (`create_new` = O_EXCL).
fn create_private_file(path: &std::path::Path) -> Result<std::fs::File> {
    use std::fs::OpenOptions;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .with_context(|| format!("creating private temp file {}", path.display()))
}

/// Persist the true full output into a fresh 0600 artifact (M2/M6/M7).
/// `std::fs::copy` would follow a pre-planted symlink and leave a world-readable
/// file, so the destination goes through [`create_private_file`] instead.
fn copy_private(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    let mut reader = std::fs::File::open(src)
        .with_context(|| format!("opening full output source {}", src.display()))?;
    let mut writer = create_private_file(dst)?;
    std::io::copy(&mut reader, &mut writer)
        .with_context(|| format!("copying full output to {}", dst.display()))?;
    Ok(())
}

/// Single-quote a string for safe embedding in a bash script.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// M4: the unexpectedly-unreapable child needs the same actionable remedy as
/// every other stop condition in this module.
fn reap_failure_remedy(err: &str) -> String {
    format!(
        "The command process could not be reaped (wait failed: {err}). \
         The output above may be partial; check process state with `ps` before retrying."
    )
}

fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP".into(),
        2 => "SIGINT".into(),
        6 => "SIGABRT".into(),
        9 => "SIGKILL".into(),
        11 => "SIGSEGV".into(),
        13 => "SIGPIPE".into(),
        15 => "SIGTERM".into(),
        _ => format!("signal {sig}"),
    }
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

        let protected = std::collections::HashSet::new();
        prune_full_output_files_in(&dir, &protected, true);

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

    /// N10: drive the cancel flag from a synchronization file written by the
    /// command itself (no wall-clock floor), and assert only the upper bound.
    #[tokio::test]
    async fn esc_kills_a_running_command_instead_of_waiting_for_its_timeout() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        ctx.set_cancel(cancel.clone());
        let ready = dir.join("ready");
        let command = format!(
            "echo started; touch {}; sleep 600",
            shell_quote(&ready.to_string_lossy())
        );
        let setter = tokio::spawn(async move {
            for _ in 0..200 {
                if ready.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            run_bash(&mut ctx, &json!({"command": command, "timeout": 600000})),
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
        let remedy = result["remedy"].as_str().unwrap();
        assert!(
            remedy.contains("process group was terminated"),
            "tells the model not to retry: {result}"
        );
        assert!(
            !remedy.contains("turn is stopped"),
            "N7: whether the turn stops is the worker's decision: {remedy}"
        );
        assert_eq!(
            result["process_group_killed"],
            json!(true),
            "kill must be confirmed before claiming it: {result}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "returned after {elapsed:?}, not after the 600s timeout"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn timeout_kills_the_whole_process_group() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let pidfile = dir.join("child.pid");
        // Spawn a child that would outlive the bash wrapper if only the wrapper
        // were killed, then block forever. Timeout must kill the whole group.
        let command = format!(
            "(sleep 600) & echo $! > {}; sleep 600",
            shell_quote(&pidfile.to_string_lossy())
        );
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            run_bash(&mut ctx, &json!({"command": command, "timeout": 200})),
        )
        .await
        .expect("timeout path must return")
        .expect("timeout returns a result");
        let elapsed = started.elapsed();
        assert_eq!(
            result["timed_out"],
            json!(true),
            "must report timeout: {result}"
        );
        assert_eq!(
            result["process_group_killed"],
            json!(true),
            "group kill must be confirmed: {result}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "should not wait forever: {elapsed:?}"
        );

        // The grandchild must be gone (killed by group SIGKILL escalation).
        let pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .to_string();
        if !pid.is_empty() {
            // Give the kernel a moment to reap, then probe directly via libc
            // rather than shelling out to /bin/kill (which leaks stderr).
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let pid: i32 = pid.parse().expect("a numeric pid");
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            assert!(!alive, "grandchild pid {pid} should be dead after timeout");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    /// M3: a child killed by a signal must report the signal and normalized
    /// 128+n exit code, not an unexplained `exit_code: null`.
    #[tokio::test]
    #[cfg(unix)]
    async fn signal_killed_child_reports_signal_and_normalized_exit_code() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = run_bash(&mut ctx, &json!({"command": "kill -9 $$"}))
            .await
            .expect("signal death still returns a result");
        assert_eq!(result["ok"], json!(false));
        assert_eq!(result["exit_code"], json!(137), "128 + SIGKILL: {result}");
        assert_eq!(result["signal"], json!(9));
        assert_eq!(result["signal_name"], json!("SIGKILL"));
        assert!(
            result["note"].as_str().unwrap().contains("SIGKILL"),
            "explains the signal: {result}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// M4: the reap-failure branch must carry an actionable remedy.
    #[test]
    fn reap_failure_remedy_names_the_error() {
        let remedy = reap_failure_remedy("ECHILD (no child processes)");
        assert!(remedy.contains("ECHILD"));
        assert!(remedy.contains("ps"));
    }

    /// M6/M7: private temp files are created with O_EXCL and 0600, refusing
    /// pre-existing names and never following a pre-planted symlink.
    #[test]
    #[cfg(unix)]
    fn create_private_file_is_0600_and_refuses_existing_names() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "ravyra-private-{}-{}",
            std::process::id(),
            unique_nonce()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("secret.out");
        let file = create_private_file(&path).unwrap();
        let mode = file.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "command output must not be world-readable");
        drop(file);
        assert!(
            create_private_file(&path).is_err(),
            "O_EXCL must refuse an existing name instead of truncating it"
        );

        let victim = dir.join("victim");
        std::fs::write(&victim, "do not overwrite").unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("link.out")).unwrap();
        assert!(
            create_private_file(&dir.join("link.out")).is_err(),
            "O_EXCL must refuse a pre-planted symlink"
        );
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "do not overwrite"
        );

        std::fs::remove_dir_all(dir).ok();
    }

    /// B2: the sweep removes orphaned `ravyra-bash-*` artifacts but protects
    /// files owned by jobs still tracked in `ctx.jobs`.
    #[test]
    #[cfg(unix)]
    fn prune_sweeps_orphaned_background_files_but_protects_jobs() {
        let dir = std::env::temp_dir().join(format!(
            "ravyra-bash-sweep-{}-{}",
            std::process::id(),
            unique_nonce()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let old_age = std::time::Duration::from_secs(FULL_OUTPUT_TTL_SECS + 600);

        let stale_out = dir.join("ravyra-bash-stale.out");
        let stale_pwd = dir.join("ravyra-bash-stale.pwd");
        let active_out = dir.join("ravyra-bash-active.out");
        let fresh_out = dir.join("ravyra-bash-fresh.out");
        for path in [&stale_out, &stale_pwd, &active_out] {
            std::fs::write(path, "old job output\n").unwrap();
            set_mtime_ago(path, old_age);
        }
        std::fs::write(&fresh_out, "just written\n").unwrap();

        let protected = std::collections::HashSet::from([active_out.clone()]);
        prune_full_output_files_in(&dir, &protected, false);

        assert!(!stale_out.exists(), "orphaned stale output is swept");
        assert!(!stale_pwd.exists(), "orphaned stale pwd file is swept");
        assert!(active_out.exists(), "a job's own output file is protected");
        assert!(
            fresh_out.exists(),
            "a fresh file inside TTL + grace survives"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Kill a runaway background job and clean up after it, so a failing cap
    /// test can never leave `yes` writing to /tmp after the binary exits.
    fn abandon_job(ctx: &mut crate::tools::ToolContext, job_id: &str, dir: &std::path::Path) {
        let _ = crate::tools::jobs::run_jobs(ctx, &json!({"action": "kill", "job_id": job_id}));
        let _ = crate::tools::jobs::run_jobs(ctx, &json!({"action": "prune"}));
        std::fs::remove_dir_all(dir).ok();
    }

    /// B2: the background script caps on-disk output via `ulimit -f`, so a
    /// runaway `yes` hits SIGXFSZ instead of filling the filesystem.
    #[tokio::test]
    #[cfg(unix)]
    async fn background_job_output_is_capped_on_disk() {
        let script = job_script("/tmp", "/tmp", "yes", None).unwrap();
        assert!(
            script.contains(&format!("ulimit -f {}", BACKGROUND_OUTPUT_MAX_BYTES / 1024)),
            "background script must set the file-size cap: {script}"
        );

        let (mut ctx, dir) = crate::tools::test_tool_context();
        let started = run_bash(
            &mut ctx,
            &json!({"command": "yes", "run_in_background": true}),
        )
        .await
        .expect("background job starts");
        assert_eq!(
            started["output_capped_at_bytes"],
            json!(BACKGROUND_OUTPUT_MAX_BYTES)
        );
        let id = started["job_id"].as_str().unwrap().to_string();
        // This test runs a genuinely unbounded producer, so it must be able to
        // put the producer down: every exit path kills the job's whole process
        // group before returning. A bare `expect` here once orphaned a `yes`
        // that kept filling /tmp long after the test binary exited.
        let out_path = ctx
            .jobs
            .get(&id)
            .expect("job still recorded")
            .out_path
            .clone();
        // Poll until the cap kills the job (bounded: 64 MiB of `yes` is fast).
        // Each poll also stats the artifact: past the cap means the cap has
        // regressed — kill immediately, so a future bug costs ~2× the cap in
        // /tmp instead of the disk.
        let mut final_state = None;
        for _ in 0..200 {
            let poll =
                crate::tools::jobs::run_jobs(&mut ctx, &json!({"action": "poll", "job_id": id}))
                    .unwrap();
            if poll["running"] == json!(false) {
                final_state = Some(poll);
                break;
            }
            let len = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            if len > BACKGROUND_OUTPUT_MAX_BYTES {
                abandon_job(&mut ctx, &id, &dir);
                panic!(
                    "disk cap regressed: artifact reached {len} bytes with the job still running, past the {} byte cap",
                    BACKGROUND_OUTPUT_MAX_BYTES
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let Some(poll) = final_state else {
            abandon_job(&mut ctx, &id, &dir);
            panic!(
                "the capped background job must terminate within the poll window; killed it rather than orphaning `yes`"
            );
        };
        assert_eq!(
            poll["exit_code"],
            json!(128 + libc::SIGXFSZ),
            "SIGXFSZ proves the disk cap fired: {poll}"
        );
        let out_path = ctx
            .jobs
            .get(&id)
            .expect("job still recorded")
            .out_path
            .clone();
        assert!(
            std::fs::metadata(&out_path).unwrap().len() <= BACKGROUND_OUTPUT_MAX_BYTES,
            "on-disk output must not exceed the cap"
        );
        crate::tools::jobs::run_jobs(&mut ctx, &json!({"action": "prune"})).unwrap();
        std::fs::remove_dir_all(dir).ok();
    }

    /// A signal-killed job must report the shell-convention code (128 + signal),
    /// never `null`: `null` reads as "the job vanished", which sends the user
    /// down the wrong repair path. The disk-cap test hits this via SIGXFSZ;
    /// this pins the convention with an explicit SIGTERM.
    #[tokio::test]
    #[cfg(unix)]
    async fn a_signal_killed_background_job_reports_128_plus_signal() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        // `kill -TERM $$` kills the job's own bash wrapper (the recorded child),
        // so it dies by signal rather than by exit status.
        let started = run_bash(
            &mut ctx,
            &json!({"command": "kill -TERM $$", "run_in_background": true}),
        )
        .await
        .expect("background job starts");
        let id = started["job_id"].as_str().unwrap().to_string();
        let mut poll = json!({});
        for _ in 0..40 {
            poll = crate::tools::jobs::run_jobs(&mut ctx, &json!({"action": "poll", "job_id": id}))
                .unwrap();
            if poll["running"] == json!(false) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(
            poll["exit_code"],
            json!(128 + libc::SIGTERM),
            "a job killed by SIGTERM must report 143, not null: {poll}"
        );
        crate::tools::jobs::run_jobs(&mut ctx, &json!({"action": "prune"})).unwrap();
        std::fs::remove_dir_all(dir).ok();
    }

    /// M8: when both cd attempts fail, exit 127 instead of silently executing
    /// in the harness's inherited working directory.
    #[test]
    fn both_cd_failures_exit_127_without_running_the_command() {
        let bogus = "/nonexistent-ravyra-cwd-for-test";
        let script = job_script(bogus, bogus, "echo SHOULD_NOT_RUN", None).unwrap();
        let output = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .output()
            .expect("run bash script");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(127), "exit 127: {combined}");
        assert!(
            combined.contains("cd"),
            "the real cd failure survives: {combined}"
        );
        assert!(
            !combined.contains("SHOULD_NOT_RUN"),
            "the command must never run in the wrong directory: {combined}"
        );
    }

    /// N1: invalid timeout values get deterministic remedies instead of silent
    /// coercion to the default or clamp(1, MAX).
    #[test]
    fn invalid_timeouts_are_rejected_with_remedies() {
        let valid = [None, Some(json!(1)), Some(json!(600000))];
        for v in &valid {
            assert!(parse_timeout_ms(v.as_ref()).is_ok(), "valid: {v:?}");
        }
        let invalid = [
            json!(0),
            json!(-5),
            json!(120.5),
            json!("fast"),
            json!(600001),
        ];
        for v in &invalid {
            let err = parse_timeout_ms(Some(v)).unwrap_err().to_string();
            assert!(err.contains("'timeout'"), "{v}: {err}");
            assert!(err.contains("600000"), "names the bound/remedy: {v}: {err}");
        }
    }

    /// N11: cwd adoption persists across calls so relative paths follow `cd`.
    #[tokio::test]
    async fn cwd_adoption_persists_across_calls() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let first = run_bash(
            &mut ctx,
            &json!({"command": format!("cd {}", shell_quote(&sub.to_string_lossy()))}),
        )
        .await
        .unwrap();
        assert_eq!(first["exit_code"], json!(0));
        assert_eq!(ctx.cwd, sub, "the shell's final cwd was adopted");
        let second = run_bash(&mut ctx, &json!({"command": "pwd"}))
            .await
            .unwrap();
        assert!(
            second["output"]
                .as_str()
                .unwrap()
                .contains(&sub.to_string_lossy().to_string()),
            "the next call starts in the adopted cwd: {second}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// N11: a run_in_background call returns a pollable handle and its output
    /// is readable through `jobs poll`, then cleaned up by `jobs prune`.
    #[tokio::test]
    async fn background_job_returns_a_pollable_handle() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let started = run_bash(
            &mut ctx,
            &json!({"command": "echo bg-ok", "run_in_background": true}),
        )
        .await
        .unwrap();
        let id = started["job_id"].as_str().unwrap().to_string();
        assert!(started["hint"].as_str().unwrap().contains("jobs"));
        let mut final_state = None;
        for _ in 0..100 {
            let poll =
                crate::tools::jobs::run_jobs(&mut ctx, &json!({"action": "poll", "job_id": id}))
                    .unwrap();
            if poll["running"] == json!(false) {
                final_state = Some(poll);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let poll = final_state.expect("a trivial background job must finish");
        assert_eq!(poll["exit_code"], json!(0), "{poll}");
        assert!(poll["output"].as_str().unwrap().contains("bg-ok"), "{poll}");
        let pruned = crate::tools::jobs::run_jobs(&mut ctx, &json!({"action": "prune"})).unwrap();
        assert_eq!(pruned["removed"], json!(vec![id]));
        std::fs::remove_dir_all(dir).ok();
    }

    /// B1 regression: the truncation remedy must point at a file the `read`
    /// tool can actually open. The old `/tmp` location sat outside the workdir
    /// confinement (`resolve_file_path` rejects it), so the remedy was a dead
    /// end exactly when the model needed the dropped middle.
    #[tokio::test]
    async fn truncated_output_lands_where_read_can_open_it() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        // 2000 lines overflows the 1000+500 head/tail cap, so the middle
        // (lines 1001-1500) only exists in the persisted artifact.
        let result = run_bash(
            &mut ctx,
            &json!({"command": "for ((i=1; i<=2000; i++)); do echo $i; done"}),
        )
        .await
        .unwrap();
        assert_eq!(
            result["truncated"],
            json!(true),
            "2000 lines must trip the line cap: {result}"
        );
        let full_path = result["full_output_path"]
            .as_str()
            .expect("full_output_path is set when output is truncated");
        assert!(
            std::path::Path::new(full_path).starts_with(&dir),
            "artifact must live inside the workdir, got {full_path}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(full_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "M7: full-output artifact must be private");
        }
        // The real proof: the `read` tool opens the remedy path through the
        // same confinement the review said it failed.
        let read_result =
            crate::tools::read::read_file(&mut ctx, &json!({"file_path": full_path})).unwrap();
        let content = read_result["content"]
            .as_str()
            .expect("read returns content");
        assert!(
            content.contains("1001"),
            "the dropped middle must be retrievable via read: {content}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// M1+M2: a command that trips BOTH ceilings must keep both notes (the
    /// save message no longer clobbers the byte-cap message) and persist the
    /// TRUE full bytes, not the bounded head+tail.
    #[tokio::test]
    async fn both_caps_keep_every_annotation_and_save_the_true_bytes() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        // 250 000 lines of 40 chars ≈ 10.25 MiB: over the 8 MiB byte ceiling
        // AND over the 1 500-line ceiling, so both annotations must appear.
        let command = "yes aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa | head -n 250000";
        let result = run_bash(&mut ctx, &json!({ "command": command }))
            .await
            .expect("a huge command still returns a result");
        let output = result["output"].as_str().expect("output is a string");

        // M1: both notes survive — the save message must not clobber the cap.
        assert!(
            output.contains("Output exceeded 8 MiB"),
            "the byte-cap note must survive alongside the save note: {output}"
        );
        assert!(
            output.contains("Full output saved to"),
            "the save note must be present: {output}"
        );
        assert_eq!(result["output_capped"], json!(true));
        assert_eq!(result["truncated"], json!(true));

        // M2: the artifact holds the TRUE bytes (> 9 MiB), not the bounded
        // head+tail (which would be ≈ 8 MiB with the middle gone).
        let artifact = result["full_output_path"]
            .as_str()
            .expect("a truncated command saves a full-output artifact");
        let len = std::fs::metadata(artifact).expect("artifact exists").len();
        assert!(
            len > 9 * 1024 * 1024,
            "artifact must hold the true ~10 MiB, got {len} bytes (bounded would be ≈8 MiB)"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// N6: when only the byte ceiling fires (huge, few lines), the observation
    /// must carry exactly ONE cap note — the byte reader's marker and the
    /// harness's message used to both say "capped at 8 MiB".
    #[tokio::test]
    async fn byte_cap_alone_reports_exactly_one_cap_note() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        // 8.5 MiB on a single line: over the byte ceiling, far under the line
        // ceiling, so only the byte-cap note may appear.
        let command = "head -c 8500000 /dev/zero | tr '\\0' 'a'";
        let result = run_bash(&mut ctx, &json!({ "command": command }))
            .await
            .expect("a huge single-line command still returns a result");
        let output = result["output"].as_str().expect("output is a string");

        assert_eq!(result["output_capped"], json!(true));
        assert_eq!(
            result["prompt_capped"],
            json!(true),
            "M5: prompt ceiling fires too"
        );
        assert!(
            output.len() <= super::super::MAX_PROMPT_OUTPUT_BYTES + 512,
            "M5: the observation sent to the model must stay near 256 KB, got {}",
            output.len()
        );
        assert!(
            output.contains("Output exceeded 8 MiB"),
            "the harness must still name the ceiling: {}",
            &output[output.len().saturating_sub(512)..]
        );
        assert!(
            output.contains("256 KB"),
            "the prompt-side cap must be stated: {}",
            &output[output.len().saturating_sub(512)..]
        );
        assert_eq!(
            output.matches("8 MiB").count(),
            1,
            "exactly one cap note: a byte-reader marker plus a harness message \
             read as a harness bug"
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }

    /// The shapes that outlive the default get the raised ceiling, including
    /// when they are not the first thing on the line.
    #[test]
    fn long_running_shapes_raise_the_ceiling() {
        for cmd in [
            "cargo build",
            "cargo test --release",
            "cargo clippy --all-targets",
            "cd /tmp && cargo test",
            "make -j8",
            "ls && make && echo done",
        ] {
            assert!(
                long_running_shape(cmd).is_some(),
                "{cmd:?} should raise the ceiling"
            );
        }
    }

    /// The same string as an *argument* is not the work being done. Raising on
    /// these would hand a fast command ten minutes and hide a wedged one.
    #[test]
    fn long_running_strings_as_arguments_do_not_raise() {
        for cmd in [
            "grep -r 'cargo test' .",
            "echo cargo test",
            "cat notes.md",
            "ls -la",
        ] {
            assert!(
                long_running_shape(cmd).is_none(),
                "{cmd:?} must keep the default"
            );
        }
    }

    /// A word boundary, not a prefix: `make` must not catch an unrelated tool.
    #[test]
    fn shape_matching_respects_word_boundaries() {
        assert!(long_running_shape("makemkv foo").is_none());
        assert!(long_running_shape("cargo buildx").is_none());
        assert!(long_running_shape("make").is_some());
    }

    /// An explicit timeout is never overridden — that is the silent change
    /// this item exists to avoid.
    #[test]
    fn explicit_timeout_wins_over_the_raised_default() {
        let explicit = json!(5000);
        let (ms, raised) = resolve_timeout(Some(&explicit), "cargo build").unwrap();
        assert_eq!(ms, 5000);
        assert!(raised.is_none(), "no note when the caller chose the value");

        let (ms, raised) = resolve_timeout(None, "cargo build").unwrap();
        assert_eq!(ms, MAX_TIMEOUT_MS);
        assert_eq!(raised, Some("cargo build"));

        let (ms, raised) = resolve_timeout(None, "ls").unwrap();
        assert_eq!(ms, DEFAULT_TIMEOUT_MS);
        assert!(raised.is_none());
    }

    /// A bad explicit timeout still fails loudly rather than being coerced.
    #[test]
    fn explicit_timeout_is_still_validated() {
        let zero = json!(0);
        assert!(resolve_timeout(Some(&zero), "ls").is_err());
        let huge = json!(MAX_TIMEOUT_MS + 1);
        assert!(resolve_timeout(Some(&huge), "cargo build").is_err());
    }
}
