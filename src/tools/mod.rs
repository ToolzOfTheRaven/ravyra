//! Tool registry, dispatch, and session-scoped tool state.
//!
//! The individual tool implementations live in their own modules
//! (`read`, `write`, `edit`, `bash`); this module owns the dispatch table,
//! the JSON schemas injected into the system prompt, and the [`ToolContext`]
//! that carries state across calls within one agent run.

pub mod bash;
pub mod edit;
pub mod internet;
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
        // An empty path would silently resolve to the workdir itself, turning
        // into a bizarre "is a directory" error three layers down (P3).
        if raw.trim().is_empty() {
            anyhow::bail!("'file_path' is empty — pass the path of the file to operate on");
        }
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

/// Every tool name `dispatch` accepts — the single source of truth for the
/// unknown-tool remedy, so the error can never drift from reality.
const KNOWN_TOOLS: &[&str] = &[
    "read", "write", "edit", "bash", "jobs", "remember", "internet",
];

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
        "internet" => internet::run_internet(ctx, call).await,
        // P3/P8: a typo'd or hallucinated tool name must carry the full valid
        // list plus the closest match, so recovery is one step, not a guess.
        other => anyhow::bail!(
            "unknown tool: '{other}'. Available tools: {}.{}",
            KNOWN_TOOLS.join(", "),
            near_miss_hint(other)
        ),
    }
}

/// Suggest the closest known tool when the given name is a near-miss
/// (substring in either direction); empty string otherwise.
fn near_miss_hint(given: &str) -> String {
    if given.trim().is_empty() {
        return String::new();
    }
    KNOWN_TOOLS
        .iter()
        .find(|known| given.contains(*known) || known.contains(given))
        .map(|known| format!(" Did you mean `{known}`?"))
        .unwrap_or_default()
        .to_string()
}

/// JSON schema describing available tools, injected into the system prompt.
/// Description-as-interface (paper §5.1): each entry states purpose, routing
/// (when to use it vs. its siblings), invariants, and recovery paths, so the
/// model can route correctly without trial and error.
pub fn tool_schemas() -> Value {
    json!([
        {
            "tool": "read",
            "description": "Read a text file as 1-based `cat -n` guttered output. Use for any file you may write or edit — write/edit fail on files not read this session. Missing files fail with a remedy (check with `ls`, create with `write`); directories and binaries fail with a bash remedy instead of garbage. Output is capped at 2000 lines or 50KB; truncation markers name the exact offset to continue from.",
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
            "description": "Exact string replacement in a file read this session. `old_string` must be copied verbatim from read output, and must be non-empty and differ from `new_string` — `edit` replaces existing text, it cannot insert at a position (use `write` for new files). Batch multiple disjoint replacements into one file in a single call via the `edits` array (saves turns). Fails closed: 0 matches (check whitespace, re-read) or multiple matches without replace_all (add context or set replace_all). Success returns the edited region with line numbers — no re-read needed.",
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
            "description": "Run a shell command (`bash -c`, must be non-empty) in a working directory that persists across calls — `cd` sticks, verify with `pwd`. No TTY: interactive commands hang until timeout, prefer non-interactive flags. stdout+stderr are combined into one output, head+tail-truncated with a marker; when truncated the full output is saved to a temp file and its path is returned as `full_output_path`. Timeout kills the command and returns partial output plus a remedy. Long-running commands: run_in_background=true returns a job_id immediately; manage jobs with the `jobs` tool.",
            "parameters": {
                "command": "string, required — shell command to run",
                "timeout": "integer ms, default 120000, max 600000 — kill after this long",
                "run_in_background": "boolean, default false — start a background job instead of waiting"
            }
        },
        {
            "tool": "jobs",
            "description": "List, poll, kill or prune bash background jobs from this session. `list` shows every job with its running state, exit code and output tail; `poll` does the same for one job; `kill` terminates a running job; `prune` removes finished jobs and deletes their temp output files. Missing or unknown job_ids fail with the known ids as remedy.",
            "parameters": {
                "action": "string, default 'list' — one of: list, poll, kill, prune",
                "job_id": "string, required for poll/kill — id returned by bash run_in_background"
            }
        },
        {
            "tool": "internet",
            "description": "THE ONLY TOOL ALLOWED TO USE THE INTERNET. All network access goes through pixy's embedded Arti Tor client (no external Tor service). Other tools (especially bash) must NOT make network requests. Actions: (1) search — web search via a Tor engine cascade (DDG/brave/startpage/bing); args: query (string, required), crawl (bool, default false, fetches readable text from top 2 results). (2) fetch — grab a page over Tor and return readable markdown plus grouped asset links (images/video/audio/archives/documents/links); args: url (string, required), timeout (seconds, default 60), max_bytes (default 2000000), max_links_per_bucket (default 25). (3) download — download a file over Tor to the working directory; args: url (string, required), filename (optional plain name, default derived from URL), timeout (seconds, default 120), max_bytes (default 104857600). Use https:// URLs (http:// only for .onion). On failure the error names the cause and a remedy; Tor bootstrap on first use can take ~1 minute.",
            "parameters": {
                "action": "string, required — one of: search, fetch, download",
                "query": "string, for search — the search query",
                "crawl": "boolean, for search — also fetch readable text from top results (default false)",
                "url": "string, for fetch/download — the https:// (or .onion http://) URL",
                "filename": "string, for download — plain filename to save as (no paths); default derived from URL",
                "timeout": "integer seconds, optional — per-request timeout",
                "max_bytes": "integer, optional — max response bytes",
                "max_links_per_bucket": "integer, for fetch — max links shown per asset bucket (default 25)"
            }
        },
        {
            "tool": "remember",
            "description": "Persist a durable fact (decision, preference, fix) for future sessions. The most recent stored facts are injected into the system prompt at every future session start. Use sparingly — only facts worth keeping, not transient state. Empty or overlong facts are rejected.",
            "parameters": {
                "fact": "string, required — concise durable fact to store (max 500 chars)"
            }
        }
    ])
}

/// Write bytes via a sibling temp file + atomic rename, so a failure mid-write
/// never leaves the target half-written. The temp file is removed on error.
/// Shared by `write` and `edit` so both mutation paths are crash-safe (P8).
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = sibling_tmp_path(path);
    if let Err(err) = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).context("writing via temp file");
    }
    Ok(())
}

/// Unique-ish sibling name for the temp file (same directory ⇒ same
/// filesystem, so the rename stays atomic).
fn sibling_tmp_path(path: &Path) -> PathBuf {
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
    let fact = call["fact"]
        .as_str()
        .context("remember missing 'fact'")?
        .trim();
    if fact.is_empty() {
        anyhow::bail!("remember missing non-empty 'fact' — pass a short durable fact to store");
    }
    if fact.chars().count() > 500 {
        anyhow::bail!(
            "remember fact is too long ({} chars, max 500). Store a concise fact instead.",
            fact.chars().count()
        );
    }
    let memory_file = ctx.config.home.join("memory.jsonl");
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&memory_file)
        .context("opening memory file")?;
    let entry = json!({
        "ts": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        "fact": fact
    });
    writeln!(file, "{}", serde_json::to_string(&entry)?).context("writing memory")?;
    Ok(json!({"ok": true, "stored": fact}))
}
/// Build a throwaway ToolContext over a unique temp workdir for unit tests
/// (no tempfile crate; the dir is the caller's to clean up).
#[cfg(test)]
pub(crate) fn test_tool_context() -> (ToolContext, std::path::PathBuf) {
    use crate::settings::Settings;
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pixy-test-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config = Config {
        base_url: String::new(),
        model: String::new(),
        thinking: Default::default(),
        vision: Default::default(),
        model_supports_images: false,
        vision_probe: None,
        workdir: dir.clone(),
        home: dir.clone(),
        initial_message: None,
        settings: Settings::default(),
    };
    (ToolContext::new(config), dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collect non-target file names in `dir` (for temp-leftover checks).
    fn dir_entries(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn atomic_write_replaces_content_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "pixy-atomic-write-test-{}-{:x}",
            std::process::id(),
            nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("note.txt");
        atomic_write(&target, b"old content").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old content");
        atomic_write(&target, b"new content").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new content");
        let leftovers: Vec<_> = dir_entries(&dir)
            .into_iter()
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temp leftovers: {leftovers:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn unknown_tool_error_lists_valid_tools_and_suggests_near_miss() {
        let (mut ctx, dir) = test_tool_context();
        let err = dispatch(&mut ctx, &json!({"tool": "readdir"}))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("read"), "names the near miss: {msg}");
        assert!(msg.contains("write, edit"), "lists valid tools: {msg}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn unknown_tool_without_near_miss_lists_valid_tools() {
        let (mut ctx, dir) = test_tool_context();
        let err = dispatch(&mut ctx, &json!({"tool": "glob"}))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Available tools"), "lists valid tools: {msg}");
        assert!(
            !msg.contains("Did you mean"),
            "no misleading suggestion: {msg}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn empty_file_path_is_rejected_explicitly() {
        let (mut ctx, dir) = test_tool_context();
        let err = dispatch(&mut ctx, &json!({"tool": "read", "file_path": ""}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("'file_path' is empty"),
            "explicit remedy: {}",
            err
        );
        std::fs::remove_dir_all(dir).ok();
    }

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

    #[test]
    fn remember_rejects_empty_and_overlong_facts() {
        let (mut ctx, dir) = test_tool_context();
        let err = remember(&mut ctx, &json!({"fact":"   "})).unwrap_err();
        assert!(err.to_string().contains("non-empty"));
        let err = remember(&mut ctx, &json!({"fact":"x".repeat(501)})).unwrap_err();
        assert!(err.to_string().contains("too long"));
        std::fs::remove_dir_all(dir).ok();
    }
}
