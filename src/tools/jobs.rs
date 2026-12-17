//! The `jobs` tool: inspect and control bash background jobs.
//!
//! Design follows paper §4.4/§5.4: background jobs return handles, are
//! pollable and killable, and a finished job reports its exit code instead
//! of an empty observation; a dead job id fails with the live ids as remedy.

use anyhow::{Context, Result};
use serde_json::{json, Value};

use super::{truncate_output, ToolContext};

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
            "output": output,
        }));
    }
    Ok(json!({"ok": true, "jobs": entries}))
}

/// Report one job's state and output tail; dead ids fail with the live ones.
fn poll_job(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let id = require_job_id(ctx, call)?;
    let job = get_job_mut(ctx, &id)?;
    let (running, exit_code) = job_status(job);
    Ok(json!({
        "ok": true,
        "job_id": id,
        "running": running,
        "exit_code": exit_code,
        "output": tail_output(&job.out_path),
    }))
}

/// Kill a running job (SIGKILL via std::process::Child::kill) and reap it.
fn kill_job(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let id = require_job_id(ctx, call)?;
    let job = get_job_mut(ctx, &id)?;
    let (running, _) = job_status(job);
    if running {
        let _ = job.child.kill();
        let _ = job.child.wait();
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
        if !running {
            if let Some(job) = ctx.jobs.remove(&id) {
                let _ = std::fs::remove_file(&job.out_path);
                removed.push(id);
            }
        }
    }
    Ok(json!({"ok": true, "removed": removed, "remaining": ctx.jobs.len()}))
}

/// True while the job's process has not been reaped yet.
fn job_status(job: &mut super::JobRecord) -> (bool, Option<i32>) {
    match job.child.try_wait() {
        Ok(None) => (true, None),
        Ok(Some(status)) => (false, status.code()),
        Err(_) => (false, None), // already reaped or vanished
    }
}

/// Last N lines of a job's output file, bounded like bash output.
fn tail_output(path: &std::path::Path) -> String {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = content.lines().collect();
    if lines.len() <= OUTPUT_TAIL_LINES {
        return truncate_output(&content);
    }
    let tail = lines[lines.len() - OUTPUT_TAIL_LINES..].join("\n");
    let hidden = lines.len() - OUTPUT_TAIL_LINES;
    format!("[... {hidden} earlier lines omitted ...]\n{tail}")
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
        let path = std::env::temp_dir().join("pixy-jobs-test-output.txt");
        let content: String = (1..=150)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, &content).unwrap();
        let out = tail_output(&path);
        std::fs::remove_file(&path).unwrap();
        assert!(out.starts_with("[... 50 earlier lines omitted ...]\n"));
        assert!(out.ends_with("line 150"));
        // Kept window is lines 51..=150 — earlier lines must be gone.
        assert!(out.contains("line 51\nline 52"));
        assert!(!out.contains("line 50\n"));
    }

    #[test]
    fn tail_output_passes_short_content_through() {
        let path = std::env::temp_dir().join("pixy-jobs-test-short.txt");
        std::fs::write(&path, "a\nb").unwrap();
        assert_eq!(tail_output(&path), "a\nb");
        std::fs::remove_file(&path).unwrap();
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
}
