//! Tool registry, dispatch, and session-scoped tool state.
//!
//! The individual tool implementations live in their own modules
//! (`read`, `write`, `edit`, `bash`); this module owns the dispatch table,
//! the JSON schemas injected into the system prompt, and the [`ToolContext`]
//! that carries state across calls within one agent run.

pub mod bash;
pub mod edit;
pub mod jobs;
pub mod read;
pub mod write;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::config::Config;

/// A bash background job: handle + where its combined output lands.
pub struct JobRecord {
    pub command: String,
    pub child: std::process::Child,
    pub out_path: PathBuf,
}

/// State shared across tool calls within one agent run: the config plus the
/// in-session read-state that read-before-write/edit guards rely on
/// (paper §4.2–4.3, principle P4 "guardrails before mutation").
pub struct ToolContext {
    pub config: Config,
    /// Canonicalized paths a `read` call succeeded on this session.
    reads: HashSet<PathBuf>,
    /// Persistent working directory for `bash` (paper §4.4/§5.4: session-
    /// persistent state the model can verify with one `pwd`).
    pub cwd: PathBuf,
    /// Background jobs started this session, keyed by job id.
    pub jobs: std::collections::HashMap<String, JobRecord>,
    next_job_id: u32,
}

impl ToolContext {
    pub fn new(config: Config) -> Self {
        let cwd = config.workdir.clone();
        Self {
            config,
            reads: HashSet::new(),
            cwd,
            jobs: std::collections::HashMap::new(),
            next_job_id: 1,
        }
    }

    /// Allocate the next background-job id ("job-1", "job-2", …).
    pub fn next_job_id(&mut self) -> String {
        let id = format!("job-{}", self.next_job_id);
        self.next_job_id += 1;
        id
    }

    /// Resolve a tool call's `file_path` argument against the working directory.
    pub fn resolve_path(&self, call: &Value) -> Result<PathBuf> {
        let raw = call["file_path"]
            .as_str()
            .context("tool call missing 'file_path'")?;
        let path = Path::new(raw);
        Ok(if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.config.workdir.join(path)
        })
    }

    /// Record a file as read this session (guard bookkeeping).
    pub fn mark_read(&mut self, path: &Path) {
        self.reads.insert(canonical_or_self(path));
    }

    /// True when a `read` call succeeded on this path during this session.
    pub fn has_read(&self, path: &Path) -> bool {
        self.reads.contains(&canonical_or_self(path))
    }
}

/// Canonicalize for stable read-state keys; fall back to the plain path when
/// the file does not exist yet (canonicalize fails on missing paths).
fn canonical_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Render text lines with 1-based `cat -n` gutters, numbering the first line
/// as `first_line`. Shared by `read` and `edit` (verify-by-return region).
pub(crate) fn render_guttered(text: &str, first_line: usize) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        let _ = writeln!(out, "{:>6}\t{}", first_line + i, line);
    }
    out
}

/// Dispatch a parsed tool call to its implementation.
pub async fn dispatch(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let tool = call["tool"]
        .as_str()
        .context("tool call missing 'tool' field")?;
    match tool {
        "read" => read::read_file(ctx, call),
        "write" => write::write_file(ctx, call),
        "edit" => edit::edit_file(ctx, call),
        "bash" => bash::run_bash(ctx, call).await,
        "jobs" => jobs::run_jobs(ctx, call),
        "remember" => remember(ctx, call),
        other => anyhow::bail!("unknown tool: {other}"),
    }
}

/// JSON schema describing available tools, injected into the system prompt.
/// Description-as-interface (paper §5.1): each entry states purpose, routing
/// (when to use it vs. its siblings), invariants, and recovery paths, so the
/// model can route correctly without trial and error.
pub fn tool_schemas() -> Value {
    json!([
        {
            "tool": "read",
            "description": "Read a text file as 1-based `cat -n` guttered output. Use for any file you may write or edit — write/edit fail on files not read this session. Directories and binaries fail with a bash remedy instead of garbage. Output is capped at 2000 lines or 50KB; truncation markers name the exact offset to continue from.",
            "parameters": {
                "file_path": "string, required — file to read (relative paths resolve against the working directory)",
                "offset": "integer, default 1 — first line to return (1-based)",
                "limit": "integer, default 2000 — max lines to return"
            }
        },
        {
            "tool": "write",
            "description": "Create or fully overwrite a file; parent directories are created. Prefer `edit` for partial changes (cheaper and safer). Overwriting an existing file requires reading it this session, or the call fails closed. Writing content identical to what is on disk is a no-op (receipt says unchanged: true). Text only — content with NUL bytes fails; use bash for binary files.",
            "parameters": {
                "file_path": "string, required — file to create/overwrite",
                "content": "string, required — full new file content"
            }
        },
        {
            "tool": "edit",
            "description": "Exact string replacement in a file read this session. `old_string` must be copied verbatim from read output. Batch multiple disjoint replacements into one file in a single call via the `edits` array (saves turns). Fails closed: 0 matches (check whitespace, re-read) or multiple matches without replace_all (add context or set replace_all). Success returns the edited region with line numbers — no re-read needed.",
            "parameters": {
                "file_path": "string, required — file to edit",
                "old_string": "string, one of old_string/new_string or edits — exact text to replace, verbatim from read output",
                "new_string": "string, paired with old_string — replacement text",
                "replace_all": "boolean, default false — replace every occurrence instead of requiring uniqueness",
                "edits": "array of {old_string, new_string, replace_all?}, optional — batch of disjoint replacements applied in one call; use instead of old_string/new_string"
            }
        },
        {
            "tool": "bash",
            "description": "Run a shell command (`bash -c`) in a working directory that persists across calls — `cd` sticks, verify with `pwd`. No TTY: interactive commands hang until timeout, prefer non-interactive flags. stdout+stderr are combined into one output, head+tail-truncated with a marker; when truncated the full output is saved to a temp file and its path is returned as `full_output_path`. Timeout kills the command and returns partial output plus a remedy. Long-running commands: run_in_background=true returns a job_id immediately; manage jobs with the `jobs` tool.",
            "parameters": {
                "command": "string, required — shell command to run",
                "timeout": "integer ms, default 120000, max 600000 — kill after this long",
                "run_in_background": "boolean, default false — start a background job instead of waiting"
            }
        },
        {
            "tool": "jobs",
            "description": "List, poll or kill bash background jobs from this session. `list` shows every job with its running state, exit code and output tail; `poll` does the same for one job; `kill` terminates a running job. Unknown job_ids fail with the known ids as remedy.",
            "parameters": {
                "action": "string, default 'list' — one of: list, poll, kill",
                "job_id": "string, required for poll/kill — id returned by bash run_in_background"
            }
        },
        {
            "tool": "remember",
            "description": "Persist a durable fact (decision, preference, fix) for future sessions. Use sparingly — only facts worth keeping, not transient state.",
            "parameters": {
                "fact": "string, required — the durable fact to store"
            }
        }
    ])
}

/// Bound combined output head+tail with a loud, actionable marker
/// (paper §4.4/§5.3: truncation must state what was dropped and how to
/// retrieve more). Shared by `bash` and `jobs`.
pub(crate) fn truncate_output(text: &str) -> String {
    truncate_output_report(text).0
}

/// Head+tail truncation that also reports how many lines were hidden
/// (`Some(hidden)`), so callers can persist the full output for retrieval
/// instead of leaving the middle unrecoverable.
pub(crate) fn truncate_output_report(text: &str) -> (String, Option<usize>) {
    const HEAD_LINES: usize = 1000;
    const TAIL_LINES: usize = 500;
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= HEAD_LINES + TAIL_LINES {
        return (text.to_string(), None);
    }
    let head = lines[..HEAD_LINES].join("\n");
    let tail = lines[lines.len() - TAIL_LINES..].join("\n");
    let hidden = lines.len() - HEAD_LINES - TAIL_LINES;
    (
        format!(
            "{head}\n[... {hidden} lines truncated: {HEAD_LINES} kept from head, {TAIL_LINES} from tail ...]\n{tail}"
        ),
        Some(hidden),
    )
}

fn remember(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let fact = call["fact"].as_str().context("remember missing 'fact'")?;
    let memory_file = ctx.config.home.join("memory.jsonl");
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&memory_file)
        .context("opening memory file")?;
    writeln!(file, "{}", serde_json::to_string(&json!({"fact": fact}))?)
        .context("writing memory")?;
    Ok(json!({"ok": true, "stored": fact}))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gutter_numbers_lines_from_first_line() {
        let out = render_guttered("a\nb\nc", 5);
        assert_eq!(out, "     5\ta\n     6\tb\n     7\tc\n");
    }

    #[test]
    fn truncate_output_leaves_short_text_untouched() {
        let text = "one\ntwo\nthree";
        assert_eq!(truncate_output(text), text);
    }

    #[test]
    fn truncate_output_keeps_head_and_tail_with_marker() {
        let text: String = (1..=2000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = truncate_output(&text);
        assert!(out.starts_with("line 1\n"));
        assert!(out.contains("line 1000\n[... 500 lines truncated"));
        assert!(out.ends_with("line 2000"));
    }

    #[test]
    fn truncate_output_report_counts_hidden_lines() {
        let text: String = (1..=2000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (_, hidden) = truncate_output_report(&text);
        assert_eq!(hidden, Some(500));
        let (_, hidden) = truncate_output_report("short\noutput");
        assert_eq!(hidden, None);
    }
}
