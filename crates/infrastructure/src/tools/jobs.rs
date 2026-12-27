//! The `jobs` tool: inspect and control bash background jobs.
//!
//! Design follows paper §4.4/§5.4: background jobs return handles, are
//! pollable and killable, and a finished job reports its exit code instead
//! of an empty observation; a dead job id fails with the live ids as remedy.

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::{
    MAX_RAW_OUTPUT_BYTES, ToolContext, compose_prompt_output, kill_process_group,
    read_bounded_output, truncate_output,
};

/// Lines of job output shown per poll/list entry.
const OUTPUT_TAIL_LINES: usize = 100;

/// Dispatch a `jobs` action: list, poll, kill, or prune.
pub fn run_jobs(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let action = call["action"].as_str().unwrap_or("list");
    match action {
        "list" => list_jobs(ctx),
        "poll" => poll_job(ctx, call),
        "kill" => kill_job(ctx, call),
        "prune" => prune_jobs(ctx),
        other => anyhow::bail!(
            "unknown jobs action '{other}'. Valid actions: list, poll (needs job_id), kill (needs job_id), prune (remove finished jobs)."
        ),
    }
}

/// Snapshot every job: id, command, running state, exit code, output tail.
fn list_jobs(ctx: &mut ToolContext) -> Result<Value> {
    let mut entries = Vec::new();
    for (id, job) in &mut ctx.jobs {
        let (running, exit_code) = job_status(job);
        let output = tail_output(&job.out_path);
        entries.push(json!({
            "job_id": id,
            "command": job.command,
            "running": running,
            "exit_code": exit_code,
            "output": output.text,
            "output_capped": output.capped,
            "output_total_bytes": output.total_bytes,
        }));
    }
    Ok(json!({"ok": true, "jobs": entries}))
}

/// Report one job's state and output tail; dead ids fail with the live ones.
fn poll_job(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let id = require_job_id(ctx, call)?;
    let job = get_job_mut(ctx, &id)?;
    let (running, exit_code) = job_status(job);
    // The first poll shows the tail; later ones show only what is new. Re-sending
    // the same window every time buries the line above the error that explains it.
    let output = if job.poll_offset == 0 {
        tail_output(&job.out_path)
    } else {
        read_since(&job.out_path, job.poll_offset)
    };
    job.poll_offset = output.offset;
    Ok(json!({
        "ok": true,
        "job_id": id,
        "running": running,
        "exit_code": exit_code,
        "output": output.text,
        "output_capped": output.capped,
        "output_total_bytes": output.total_bytes,
        "output_offset": output.offset,
    }))
}

/// Kill a running job: its whole process group, then reap it (Review 2.1).
fn kill_job(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let id = require_job_id(ctx, call)?;
    let job = get_job_mut(ctx, &id)?;
    let (running, _) = job_status(job);
    if running {
        kill_process_group(&mut job.child);
    }
    let (running_after, exit_code) = job_status(job);
    Ok(json!({
        "ok": true,
        "job_id": id,
        "killed": running,
        "running": running_after,
        "exit_code": exit_code
    }))
}

/// Remove finished jobs and their output files.
fn prune_jobs(ctx: &mut ToolContext) -> Result<Value> {
    let mut removed = Vec::new();
    let ids: Vec<String> = ctx.jobs.keys().cloned().collect();
    for id in ids {
        let running = match ctx.jobs.get_mut(&id) {
            Some(job) => job_status(job).0,
            None => false,
        };
        if !running && let Some(job) = ctx.jobs.remove(&id) {
            let _ = std::fs::remove_file(&job.out_path);
            removed.push(id);
        }
    }
    Ok(json!({"ok": true, "removed": removed, "remaining": ctx.jobs.len()}))
}

/// True while the job's process has not been reaped yet.
fn job_status(job: &mut super::JobRecord) -> (bool, Option<i32>) {
    match job.child.try_wait() {
        Ok(None) => (true, None),
        Ok(Some(status)) => (false, super::observed_exit_code(&status)),
        Err(_) => (false, None), // already reaped or vanished
    }
}

/// A job's output observation: the visible tail plus how much of the file it
/// represents.
struct JobOutput {
    text: String,
    /// True when the byte ceiling cut the file, so the tail is not the whole
    /// story and the model should know how much it is missing.
    capped: bool,
    /// Total size of the output file on disk.
    total_bytes: u64,
    /// Byte offset the next poll should resume from.
    offset: u64,
}

/// Last N lines of a job's output file, bounded twice over (M7).
///
/// The line window protects the model's context; `read_bounded_output` protects
/// the harness's RAM. A background `yes` or `find /` writes gigabytes to the
/// temp file, and reading it whole before windowing would materialize all of it
/// as a `String` first — one poll could OOM the process. Invalid UTF-8 is
/// replaced by that reader rather than failing the call.
fn tail_output(path: &std::path::Path) -> JobOutput {
    let (content, capped, total_bytes) = read_bounded_output(path);
    let lines: Vec<&str> = content.lines().collect();
    let mut text = if lines.len() <= OUTPUT_TAIL_LINES {
        truncate_output(&content)
    } else {
        let tail = lines[lines.len() - OUTPUT_TAIL_LINES..].join("\n");
        let hidden = lines.len() - OUTPUT_TAIL_LINES;
        format!("[... {hidden} earlier lines omitted ...]\n{tail}")
    };
    // The cap marker is prepended here rather than left to the byte reader,
    // which stamps none (Review N6): a huge output usually still has more than
    // `OUTPUT_TAIL_LINES` lines, so any mid-file marker would be windowed away
    // and the observation would look complete while silently missing gigabytes.
    if capped {
        text = format!(
            "[... output capped at {} MiB of {} bytes total, middle skipped ...]\n{text}",
            MAX_RAW_OUTPUT_BYTES / (1024 * 1024),
            total_bytes
        );
    }
    // M5: the same prompt-side ceiling as `bash`, so a `jobs poll` cannot ship
    // 8 MiB into the transcript either.
    let (text, _) = compose_prompt_output(&text, &[], "");
    JobOutput {
        text,
        capped,
        total_bytes,
        // The tail is the whole file's end, so the next poll resumes from there.
        offset: total_bytes,
    }
}

/// Output written since `from`, bounded by the same raw ceiling as the tail.
///
/// Returns the new bytes plus the offset to resume from, so a poll shows what
/// changed instead of re-sending the same window. A file that shrank (truncated
/// or replaced) restarts from the beginning rather than reporting nothing
/// forever against an offset past its end.
fn read_since(path: &std::path::Path, from: u64) -> JobOutput {
    use std::io::{Read, Seek, SeekFrom};
    let empty = |offset: u64, total_bytes: u64| JobOutput {
        text: String::new(),
        capped: false,
        total_bytes,
        offset,
    };
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return empty(from, 0),
    };
    let total = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = if total < from { 0 } else { from };
    if total <= start {
        return empty(total, total);
    }
    let want = (total - start).min(MAX_RAW_OUTPUT_BYTES);
    let mut buf = vec![0u8; want as usize];
    let ok = file
        .seek(SeekFrom::Start(start))
        .and_then(|_| file.read_exact(&mut buf))
        .is_ok();
    if !ok {
        return empty(start, total);
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    // M5 again: an incremental window can be up to the raw ceiling, so it gets
    // the same prompt-side cap as the tail — otherwise one poll of a chatty job
    // ships megabytes into the transcript.
    let (text, _) = compose_prompt_output(&text, &[], "");
    JobOutput {
        text,
        capped: want < total - start,
        total_bytes: total,
        offset: start + want,
    }
}

/// Require a `job_id`, with the live job ids as the remedy (P3: the model
/// can recover in one step without a separate `list` call).
fn require_job_id(ctx: &ToolContext, call: &Value) -> Result<String> {
    call["job_id"].as_str().map(String::from).with_context(|| {
        format!(
            "jobs poll/kill missing 'job_id' — known jobs: {}",
            known_ids(ctx)
        )
    })
}

/// Fetch a job by id; unknown ids fail with the live job ids as remedy.
/// `known_ids` is computed before the mutable borrow (borrowck, not cleverness).
fn get_job_mut<'a>(ctx: &'a mut ToolContext, id: &'a str) -> Result<&'a mut super::JobRecord> {
    let known = known_ids(ctx);
    ctx.jobs
        .get_mut(id)
        .with_context(|| format!("no job '{id}' — known jobs: {known}"))
}

fn known_ids(ctx: &ToolContext) -> String {
    if ctx.jobs.is_empty() {
        return "(none)".to_string();
    }
    ctx.jobs.keys().cloned().collect::<Vec<_>>().join(", ")
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_tool_context;

    #[test]
    fn tail_output_omits_earlier_lines() {
        let path = std::env::temp_dir().join("ravyra-jobs-test-output.txt");
        let content: String = (1..=150)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, &content).unwrap();
        let out = tail_output(&path).text;
        std::fs::remove_file(&path).unwrap();
        assert!(out.starts_with("[... 50 earlier lines omitted ...]\n"));
        assert!(out.ends_with("line 150"));
        // Kept window is lines 51..=150 — earlier lines must be gone.
        assert!(out.contains("line 51\nline 52"));
        assert!(!out.contains("line 50\n"));
    }

    #[test]
    fn tail_output_passes_short_content_through() {
        let path = std::env::temp_dir().join("ravyra-jobs-test-short.txt");
        std::fs::write(&path, "a\nb").unwrap();
        let out = tail_output(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(out.text, "a\nb");
        assert!(!out.capped);
        assert_eq!(out.total_bytes, 3);
    }

    /// M7: a job output file larger than the byte ceiling must still produce a
    /// bounded observation, and the observation has to admit it was cut.
    #[test]
    fn jobs_poll_uses_bounded_output() {
        use std::io::Write;
        let path =
            std::env::temp_dir().join(format!("ravyra-jobs-bounded-{}.out", std::process::id()));
        // 12 MiB of single-line output: over the 8 MiB ceiling, and the line
        // window cannot save it because it is one enormous line.
        let line = "x".repeat(1024);
        let mut file = std::fs::File::create(&path).unwrap();
        for _ in 0..(12 * 1024 * 1024 / 1024) {
            writeln!(file, "{line}").unwrap();
        }
        drop(file);

        let out = tail_output(&path);
        std::fs::remove_file(&path).unwrap();

        assert!(out.capped, "a 12 MiB file must report itself capped");
        assert_eq!(out.total_bytes, 12 * 1024 * 1024 + 12 * 1024);
        // The observation is capped at the ceiling, not at the file size: it
        // must stay near 8 MiB no matter how much the job wrote.
        assert!(
            out.text.len() < 9 * 1024 * 1024,
            "observation must stay near the ceiling: {} bytes",
            out.text.len()
        );
        assert!(
            out.text.contains("output capped at 8 MiB"),
            "the marker must name the ceiling: {}",
            &out.text[..out.text.len().min(200)]
        );
    }

    #[test]
    fn missing_job_id_error_lists_known_ids() {
        let (mut ctx, dir) = test_tool_context();
        ctx.jobs.insert(
            "job-7".to_string(),
            super::super::JobRecord {
                command: "sleep 1".to_string(),
                child: std::process::Command::new("sleep")
                    .arg("5")
                    .spawn()
                    .unwrap(),
                out_path: std::env::temp_dir(),
                poll_offset: 0,
            },
        );
        let err = require_job_id(&ctx, &json!({})).unwrap_err();
        assert!(
            err.to_string().contains("job-7"),
            "remedy names the live job: {}",
            err
        );
        assert_eq!(
            require_job_id(&ctx, &json!({"job_id": "job-1"})).unwrap(),
            "job-1"
        );
        let _ = ctx.jobs.values_mut().next().map(|j| j.child.kill());
        std::fs::remove_dir_all(dir).ok();
    }

    fn temp_out(name: &str, content: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ravyra-jobs-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.log");
        std::fs::write(&path, content).unwrap();
        path
    }

    /// The point of the whole item: a second poll returns only what is new, so
    /// the line above `error: could not compile` is not windowed away.
    #[test]
    fn incremental_poll_returns_only_new_bytes() {
        let path = temp_out("incr", "first line\n");
        let first = read_since(&path, 0);
        assert_eq!(first.text, "first line\n");
        assert_eq!(first.offset, 11);

        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"second line\n")
            .unwrap();

        let second = read_since(&path, first.offset);
        assert_eq!(second.text, "second line\n", "only the new bytes");
        assert!(!second.text.contains("first line"), "no re-send");
        assert_eq!(second.offset, 23);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// No new output means no text, and the offset must not move backwards.
    #[test]
    fn incremental_poll_with_nothing_new_is_empty() {
        let path = temp_out("quiet", "once\n");
        let first = read_since(&path, 0);
        let again = read_since(&path, first.offset);
        assert!(again.text.is_empty());
        assert_eq!(again.offset, first.offset);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// A file that shrank (truncated or replaced) leaves the offset meaningless.
    /// Reading from a stale offset past its end would report nothing forever.
    #[test]
    fn a_truncated_file_restarts_from_the_beginning() {
        let dir = std::env::temp_dir().join(format!("ravyra-jobs-trunc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.log");
        std::fs::write(&path, "0123456789").unwrap();

        let after = read_since(&path, 6);
        assert_eq!(after.text, "6789");

        std::fs::write(&path, "fresh\n").unwrap();
        let restarted = read_since(&path, after.offset);
        assert_eq!(
            restarted.text, "fresh\n",
            "a shrunken file must not read as silence"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The first poll keeps the tail behaviour, so a long-running job still
    /// shows its recent history rather than starting from byte zero.
    #[test]
    fn first_poll_falls_back_to_the_tail() {
        let dir = std::env::temp_dir().join(format!("ravyra-jobs-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.log");
        let many: String = (1..=150).map(|n| format!("line {n}\n")).collect();
        std::fs::write(&path, &many).unwrap();

        let out = tail_output(&path);
        assert!(
            out.text.contains("earlier lines omitted"),
            "the tail window still applies"
        );
        assert_eq!(out.offset, out.total_bytes, "resumes from the end");
        std::fs::remove_dir_all(&dir).ok();
    }
}
