//! Tool registry, dispatch, and session-scoped tool state.
//!
//! The individual tool implementations live in their own modules
//! (`read`, `write`, `edit`, `bash`); this module owns the dispatch table,
//! the JSON schemas injected into the system prompt, and the [`ToolContext`]
//! that carries state across calls within one agent run.

pub mod bash;
pub mod context;
pub mod draw_picture;
pub mod edit;
pub mod fanout;
pub mod internet;
pub mod jobs;
pub mod read;
pub mod seek;
pub mod sound;
pub mod view_image;
pub mod write;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::config::Config;
use crate::journal;

/// A bash background job: handle + where its combined output lands.
pub struct JobRecord {
    pub command: String,
    pub child: std::process::Child,
    pub out_path: PathBuf,
    /// Bytes of output already reported to the model, so the next poll can
    /// return only what is new instead of the same tail every time.
    pub poll_offset: u64,
}

/// Signal a whole process group with `kill(-pgid, sig)`.
///
/// A child spawned via [`own_process_group`] leads its own group, so its pid *is*
/// the group id and callers can pass it straight through.
///
/// This calls into `libc` rather than shelling out to `/bin/kill` on purpose: a
/// subprocess leaks its stderr into the parent (a stale pid printed
/// `kill: no such process` into an otherwise silent test suite), and it needs the
/// `kill` binary to exist at all — which minimal containers do not guarantee.
#[cfg(unix)]
pub(crate) fn signal_process_group(pgid: i32, signal: libc::c_int) -> std::io::Result<()> {
    // SAFETY: `kill` is async-signal-safe and takes only plain integers; a
    // negative pgid signals the group, which is exactly the intent here.
    let rc = unsafe { libc::kill(-pgid, signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// The exit code as the user observes it: the process's own exit status, or
/// 128 + signal for a process killed by a signal (the shell convention).
///
/// One owner for this convention, because a job killed by the disk cap
/// (SIGXFSZ) or the OOM killer (SIGKILL) must report a real code — `null`
/// reads as "job vanished", which is a different story and sends the user
/// down the wrong repair path.
#[cfg(unix)]
pub(crate) fn observed_exit_code(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.code().or_else(|| status.signal().map(|s| 128 + s))
}

/// Non-unix hosts have no signal-death statuses to normalize.
#[cfg(not(unix))]
pub(crate) fn observed_exit_code(status: &std::process::ExitStatus) -> Option<i32> {
    status.code()
}

/// Kill a spawned shell *and its whole process group* (Review 2.1).
///
/// `Child::kill` only signals the direct `bash` child, so a `bash -c 'npm start'`
/// kill leaves npm and its children running forever. Commands are spawned with
/// `process_group(0)`, which makes the shell its own group leader — so the
/// group id equals the child pid and `signal_process_group` reaches the tree.
#[cfg(unix)]
pub(crate) fn kill_process_group(child: &mut std::process::Child) {
    // TERM first so children can clean up. A group that already exited is not an
    // error worth reporting: `child.kill()` below is what guarantees the handle
    // is reaped either way.
    let _ = signal_process_group(child.id() as i32, libc::SIGTERM);
    let _ = child.kill();
    let _ = child.wait();
}

/// Non-unix fallback: signal the direct child only.
#[cfg(not(unix))]
pub(crate) fn kill_process_group(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Put a spawned shell in its own process group, so `kill_process_group` can
/// reach the whole tree. No-op on non-unix platforms.
#[cfg(unix)]
pub fn own_process_group(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
pub fn own_process_group(_command: &mut std::process::Command) {}

/// State shared across tool calls within one agent run: the config plus the
/// in-session read-state that read-before-write/edit guards rely on
/// (paper §4.2–4.3, principle P4 "guardrails before mutation").
pub struct ToolContext {
    pub config: Config,
    /// Canonicalized path -> what the last successful `read` saw, so a
    /// mutation can tell "never read" from "read, but stale".
    reads: std::sync::RwLock<HashMap<PathBuf, ReadStamp>>,
    /// Persistent working directory for `bash` (paper §4.4/§5.4: session-
    /// persistent state the model can verify with one `pwd`).
    pub cwd: PathBuf,
    /// Background jobs started this session, keyed by job id.
    pub jobs: std::collections::HashMap<String, JobRecord>,
    next_job_id: u32,
    /// The worker's cancel flag (Esc), shared so a process-spawning tool can
    /// kill its child mid-flight instead of waiting the command out.
    cancel: Arc<AtomicBool>,
    /// The process-wide Tor connection established at startup and shared by
    /// every `internet` call (dropped at agent shutdown).
    tor: Option<Arc<arti_client::TorClient<tor_rtcompat::PreferredRuntime>>>,
    /// The session's published context snapshot, refreshed by the worker at each
    /// turn boundary. A tool call has no path to the message list, so this is how
    /// `context` can report real numbers instead of a second, disagreeing guess.
    pub context: crate::context::ContextHandle,
    /// The loopback SOCKS5 relay in front of that connection, started on first
    /// use by the `internet` `video` action so yt-dlp can share the circuit.
    /// `None` for runs that never download video — nothing binds a port then.
    pub(crate) tor_proxy: Option<internet::socks::RelayHandle>,
    /// The persistent painting studio, loaded from `~/.ravyra` on first use.
    /// Kept across session restores (its state lives on disk, not in a
    /// transcript) but reset with the rest of the process.
    pub(crate) drawing: Option<draw_picture::store::DrawingStore>,
    /// Live MCP servers and their tools, started once at agent boot.
    pub mcp: crate::mcp::McpManager,
}

impl ToolContext {
    pub fn new(config: Config) -> Self {
        let cwd = config.workdir.clone();
        Self {
            config,
            reads: std::sync::RwLock::new(HashMap::new()),
            cwd,
            jobs: std::collections::HashMap::new(),
            next_job_id: 1,
            cancel: Arc::new(AtomicBool::new(false)),
            tor: None,
            context: crate::context::new_handle(),
            tor_proxy: None,
            drawing: None,
            mcp: crate::mcp::McpManager::empty(),
        }
    }

    /// Share the worker's cancel flag with every tool of this context.
    ///
    /// The flag is created outside the worker so the TUI can interrupt a stuck
    /// stream from the outside; the tools need the same instance so Esc can
    /// reach a running child process. A context built later (session restore)
    /// keeps its own flag until the worker adopts this one.
    pub fn set_cancel(&mut self, cancel: Arc<AtomicBool>) {
        self.cancel = cancel;
    }

    /// Resolve when the shared cancel flag (Esc) flips. An `AtomicBool` can
    /// only be polled; this bridges it into a future `tokio::select!` can race
    /// against — the difference between "Esc kills the command" and "Esc is
    /// ignored while a ten-minute command runs". Callers racing this against
    /// real work must use `biased` with the cancel branch first, so an Esc
    /// that lands while the work is finishing is never lost.
    pub async fn wait_cancelled(&self) {
        while !self.cancel.load(Ordering::Relaxed) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Install the Tor client established at agent startup.
    ///
    /// This is where the client is handed to the side panel as well: the panel
    /// samples whoever *owns* the connection, so ownership and visibility are
    /// decided in the same place and cannot drift apart.
    pub fn set_tor(&mut self, client: Arc<arti_client::TorClient<tor_rtcompat::PreferredRuntime>>) {
        internet::tor::register(&client);
        self.tor = Some(client);
    }

    /// Clone the shared Tor client for one `internet` call.
    pub(crate) fn tor_client(
        &self,
    ) -> Result<Arc<arti_client::TorClient<tor_rtcompat::PreferredRuntime>>> {
        if internet::tor_status().offline {
            anyhow::bail!(
                "Offline Mode — Tor is disabled for this run ({}). \
                 Restart ravyra to retry the connection and use internet tools",
                internet::offline_reason()
            );
        }
        self.tor.clone().context(
            "Tor connection is not established — it is created at agent startup; \
             restart ravyra to reconnect",
        )
    }

    /// Remove the Tor client so it is dropped at agent shutdown, and take it
    /// out of the side panel's view: a frame drawn after this must not sample a
    /// client this context has already let go of.
    pub fn take_tor(
        &mut self,
    ) -> Option<Arc<arti_client::TorClient<tor_rtcompat::PreferredRuntime>>> {
        let taken = self.tor.take();
        if taken.is_some() {
            internet::tor::unregister();
        }
        taken
    }

    /// Allocate the next background-job id ("job-1", "job-2", …).
    ///
    /// Reaps exited background children along the way so unpolled jobs do not
    /// accumulate as zombies for the life of the session (Review N3).
    ///
    /// Skips ids still present in the job map: a reaped record is kept for
    /// `jobs poll`, so handing out an occupied id would silently overwrite it
    /// and lose the ability to poll or kill the original job. Uniqueness is
    /// therefore structural, not a property of the counter staying ahead.
    pub fn next_job_id(&mut self) -> String {
        self.reap_finished_jobs();
        loop {
            let id = format!("job-{}", self.next_job_id);
            self.next_job_id += 1;
            if !self.jobs.contains_key(&id) {
                return id;
            }
        }
    }

    /// `try_wait` every background child, caching exit status without removing
    /// the job or its output file: `jobs poll` still reports the exit code and
    /// `jobs prune` still owns cleanup.
    fn reap_finished_jobs(&mut self) {
        for job in self.jobs.values_mut() {
            let _ = job.child.try_wait();
        }
    }

    /// Resolve a tool call's `file_path` argument against the working
    /// directory, confining the result to the workdir (Review 3.4).
    pub fn resolve_path(&self, call: &Value) -> Result<PathBuf> {
        let raw = call["file_path"]
            .as_str()
            .context("tool call missing 'file_path'")?;
        self.resolve_file_path(raw)
    }

    /// Join `raw` onto the persistent working directory and refuse anything
    /// that escapes the workdir. Absolute paths are allowed only when they live
    /// inside the workdir, so a hallucinated `/etc/shadow` fails here instead of
    /// silently reading (or, worse, overwriting) a system file. `bash` remains
    /// the deliberate escape hatch; the file tools are not.
    pub fn resolve_file_path(&self, raw: &str) -> Result<PathBuf> {
        // An empty path would silently resolve to the workdir itself, turning
        // into a bizarre "is a directory" error three layers down (P3).
        if raw.trim().is_empty() {
            anyhow::bail!("'file_path' is empty — pass the path of the file to operate on");
        }
        let joined = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            // Relative paths follow the *persistent* bash cwd, not the workdir
            // the process started in: `cd` sticks across calls and the model is
            // told to verify it with `pwd`. Resolving elsewhere made a file the
            // model could plainly see with `ls` report "does not exist".
            self.cwd.join(raw)
        };
        let confined = confine_to_workdir(&joined, &self.config.workdir, "file_path");
        if let Err(err) = confined {
            // A cwd that drifted outside the workdir makes the stock remedy
            // ("pass a relative path") unactionable, so name the real cause.
            if !self.cwd.starts_with(&self.config.workdir) {
                anyhow::bail!(
                    "{err}\n
                     The persistent working directory ({}) has drifted outside the \
                     workdir, so relative paths cannot resolve inside it. Pass an \
                     absolute path inside {}, or `cd {}` in bash first.",
                    self.cwd.display(),
                    self.config.workdir.display(),
                    self.config.workdir.display()
                );
            }
            return Err(err);
        }
        Ok(joined)
    }

    /// Record the content a `read` put in front of the model (guard bookkeeping).
    ///
    /// The stamp covers the **whole** file, never the window a paginated read
    /// returned: a partial read must still invalidate an edit to the part that
    /// was not shown, or the guard passes while the model edits blind.
    pub fn mark_read(&self, path: &Path, content: &[u8]) {
        if let Ok(mut reads) = self.reads.write() {
            reads.insert(canonical_or_self(path), ReadStamp::of(content));
        }
    }

    /// Terminate every background job this session started (Review 2.1).
    ///
    /// Without this the children outlive the harness: `WorkerCommand::Shutdown`
    /// just breaks the loop, and a `run_in_background` job — or a foreground
    /// command that spawned a dev server — keeps running reparented to init.
    pub fn shutdown_jobs(&mut self) {
        for job in self.jobs.values_mut() {
            kill_process_group(&mut job.child);
            let _ = std::fs::remove_file(&job.out_path);
        }
        self.jobs.clear();
    }

    /// Reap child processes, close the SOCKS relay, stop MCP servers and drop
    /// the Tor connection at agent shutdown. Idempotent, so every exit path can
    /// call it safely.
    pub async fn shutdown(&mut self) {
        self.shutdown_jobs();
        self.stop_relay();
        if self.take_tor().is_some() {
            internet::tor::mark_closed();
        }
        self.mcp.shutdown().await;
    }

    /// Stop the loopback SOCKS relay, leaving the Tor connection alive.
    ///
    /// Order matters: a listener outliving its Tor client would answer
    /// CONNECTs that can only fail, so the relay always goes first.
    pub fn stop_relay(&mut self) {
        if let Some(proxy) = self.tor_proxy.take() {
            proxy.stop();
        }
    }

    /// Release the resources that belong to *this* session while keeping the
    /// agent-owned pieces (Tor client, cancel flag, drawing store) intact.
    ///
    /// Dropping a `ToolContext` is not enough: dropping a
    /// `tokio::process::Child` does not kill the process, and the relay handle
    /// has no `Drop` impl. Without an explicit teardown, every `/sessions`
    /// restore leaves background jobs reparented to init and orphaned
    /// loopback listeners holding ports.
    pub fn release_session(&mut self) {
        self.shutdown_jobs();
        self.stop_relay();
    }

    /// True when a `read` call succeeded on this path during this session.
    pub fn has_read(&self, path: &Path) -> bool {
        self.reads
            .read()
            .is_ok_and(|r| r.contains_key(&canonical_or_self(path)))
    }

    /// Compare the bytes about to be mutated against what was read.
    ///
    /// Callers pass the content they are about to write, so the guard judges
    /// exactly those bytes: checking before the read would leave a window in
    /// which the file changes between the check and the mutation.
    pub fn read_state(&self, path: &Path, current: &[u8]) -> ReadState {
        let stamp = self
            .reads
            .read()
            .ok()
            .and_then(|r| r.get(&canonical_or_self(path)).copied());
        match stamp {
            None => ReadState::Unread,
            Some(stamp) if stamp == ReadStamp::of(current) => ReadState::Matches,
            Some(_) => ReadState::Stale,
        }
    }

    /// True when the configured model can actually receive image input.
    ///
    /// Resolved once at startup (and re-resolved on every model switch) into
    /// `config.model_supports_images`, which is the single vision rule from
    /// `models::resolve_image_support`. Tools that return an image payload
    /// gate on this so a text-only model never sees a tool it cannot use.
    pub fn image_support(&self) -> bool {
        self.config.model_supports_images
    }
}

/// What the read-before-write guard concluded about a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadState {
    /// No `read` succeeded on this path this session.
    Unread,
    /// Read, and the bytes on disk still match what the model saw.
    Matches,
    /// Read, but the file changed on disk since — the model's copy is stale.
    Stale,
}

/// What a `read` recorded about a file.
///
/// The fingerprint catches content changes; the length makes an accidental
/// collision between two different files essentially impossible at the sizes
/// this guard actually sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReadStamp {
    len: u64,
    fingerprint: u64,
}

impl ReadStamp {
    fn of(content: &[u8]) -> Self {
        Self {
            len: content.len() as u64,
            fingerprint: ravyra_domain::turn::fingerprint(content),
        }
    }
}

/// Canonicalize for stable read-state keys; fall back to the plain path when
/// the file does not exist yet (canonicalize fails on missing paths).
fn canonical_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Resolve `.`/`..` components textually, without touching the filesystem.
///
/// Used when a path cannot be canonicalized (it does not exist yet). Leading
/// `..` past the filesystem root is kept, so `/../../x` stays outside any
/// workdir rather than silently becoming `/x`.
fn lexically_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Pop the last real component, unless there is none left
                // (relative path) or we are already at the root.
                match out.components().next_back() {
                    Some(Component::Normal(_)) => {
                        out.pop();
                    }
                    _ => out.push(component.as_os_str()),
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Refuse a path that resolves outside `workdir`.
///
/// Both sides are canonicalized when they exist (so symlinks cannot smuggle a
/// path out of the workdir). A not-yet-created target is resolved through its
/// longest existing ancestor (M6), so a symlinked parent inside the workdir
/// pointing out is caught even when the leaf does not exist yet; only when no
/// ancestor exists at all does the lexical normalization decide, and lexical
/// `..` handling stays as defense in depth.
pub(crate) fn confine_to_workdir(path: &Path, workdir: &Path, arg: &str) -> Result<()> {
    let root = lexically_normalize(&canonical_or_self(workdir));
    // Canonicalize both sides; a path that does not exist yet cannot be
    // canonicalized, so fall back to a lexical normalization. Comparing the
    // raw string is not enough: `<workdir>/../etc/passwd` string-prefixes the
    // workdir while resolving to `/etc/passwd`.
    let candidate = match path.canonicalize() {
        Ok(canonical) => canonical,
        // M6: a not-yet-created target still has a *parent* that exists, and
        // that parent may be a symlink out of the workdir. Canonicalizing the
        // longest existing ancestor and re-joining the tail is what catches
        // `workdir/link/new.txt` when `link -> /outside`: full canonicalization
        // fails, but the ancestor resolves to `/outside/new.txt`.
        Err(_) => match resolve_through_ancestors(path, &root) {
            Some(candidate) => candidate,
            None => return confinement_error(path, workdir, arg),
        },
    };
    if candidate.starts_with(&root) {
        return Ok(());
    }
    confinement_error(path, workdir, arg)
}

/// Canonicalize the deepest existing ancestor of a not-yet-created `path`,
/// verify it is inside `root`, then re-join the missing tail onto it.
///
/// `None` when no ancestor exists or the ancestor itself escapes the workdir,
/// so the caller fails closed instead of guessing.
fn resolve_through_ancestors(path: &Path, root: &Path) -> Option<PathBuf> {
    let (ancestor, tail) = longest_existing_ancestor(path)?;
    let canonical_ancestor = ancestor.canonicalize().ok()?;
    if !lexically_normalize(&canonical_ancestor).starts_with(root) {
        return None;
    }
    let mut joined = canonical_ancestor;
    for component in tail {
        joined.push(component);
    }
    Some(lexically_normalize(&joined))
}

/// Split `path` into the deepest prefix that exists on disk and the not-yet
/// created components below it. `None` when nothing along the chain exists.
fn longest_existing_ancestor(path: &Path) -> Option<(PathBuf, Vec<std::ffi::OsString>)> {
    let mut candidate = path.to_path_buf();
    loop {
        if candidate.exists() || candidate.symlink_metadata().is_ok() {
            let tail: Vec<std::ffi::OsString> = path
                .strip_prefix(&candidate)
                .ok()?
                .components()
                .map(|c| c.as_os_str().to_os_string())
                .collect();
            return Some((candidate, tail));
        }
        if !candidate.pop() {
            return None;
        }
    }
}

/// The single refusal message for an escaping path, so every fail-closed branch
/// tells the model the same thing with the same remedy.
fn confinement_error(path: &Path, workdir: &Path, arg: &str) -> Result<()> {
    anyhow::bail!(
        "'{arg}' resolves to {} which is outside the working directory {}. \
         The file tools are confined to the workdir — pass a relative path or a path inside it. \
         Use `bash` if you really need to work outside it.",
        path.display(),
        workdir.display()
    );
}

/// Hard ceiling on the raw bytes the harness will read out of a bash output
/// file (Review 2.2).
///
/// The line truncation protects the model's context, not the harness's RAM:
/// `yes` or `find /` writes gigabytes to the temp file and the old
/// `read_to_string` then materialized all of it as a `String` before any
/// truncation ran. Above this ceiling the reader keeps head+tail and skips
/// the middle instead of loading it.
pub(crate) const MAX_RAW_OUTPUT_BYTES: u64 = 8 * 1024 * 1024;

/// Max bytes of one tool observation sent to the model (Review M5).
///
/// `MAX_RAW_OUTPUT_BYTES` bounds harness memory and preserves the on-disk
/// artifact; this smaller ceiling protects the prompt/context window, which
/// cannot absorb 8 MiB of text in a single tool result.
pub(crate) const MAX_PROMPT_OUTPUT_BYTES: usize = 256 * 1024;

/// Compose a model-facing observation: cap `body` on a UTF-8 char boundary,
/// then append `notes` *after* the cut so every annotation survives even when
/// the body was huge (Review M1/M5). Returns `(text, prompt_capped)`.
///
/// `overflow_note` is appended to the prompt-cap marker only when it fires, so
/// callers can point at an artifact or suggest narrowing the command without
/// paying for that text on normal-sized observations.
pub(crate) fn compose_prompt_output(
    body: &str,
    notes: &[String],
    overflow_note: &str,
) -> (String, bool) {
    let mut prompt_capped = false;
    let mut text = if body.len() > MAX_PROMPT_OUTPUT_BYTES {
        prompt_capped = true;
        let mut end = MAX_PROMPT_OUTPUT_BYTES;
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        body[..end].to_string()
    } else {
        body.to_string()
    };
    let mut all_notes = notes.to_vec();
    if prompt_capped {
        all_notes.push(format!(
            "[Output truncated to {} KB for the model context ({} bytes in the observation).{}]",
            MAX_PROMPT_OUTPUT_BYTES / 1024,
            body.len(),
            overflow_note
        ));
    }
    if !all_notes.is_empty() {
        text.push('\n');
        text.push_str(&all_notes.join("\n"));
    }
    (text, prompt_capped)
}

/// Read a bash output file under a byte ceiling (Review 2.2).
///
/// Returns `(text, capped, total_bytes)`. Small files are read whole; larger
/// ones keep the first and last `MAX_RAW_OUTPUT_BYTES / 2` bytes concatenated,
/// so memory stays bounded no matter how much the command wrote. The reader
/// stamps NO marker of its own (Review N6): `capped` is the signal and the
/// caller owns the wording — two owners saying "output capped" with different
/// numbers read as a harness bug. Invalid UTF-8 is replaced rather than
/// failing the whole call.
pub(crate) fn read_bounded_output(path: &std::path::Path) -> (String, bool, u64) {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return (String::new(), false, 0),
    };
    let total = file.metadata().map(|m| m.len()).unwrap_or(0);
    if total <= MAX_RAW_OUTPUT_BYTES {
        let mut buf = Vec::new();
        match file.read_to_end(&mut buf) {
            Ok(_) => {}
            Err(_) => return (String::new(), false, 0),
        }
        return (String::from_utf8_lossy(&buf).into_owned(), false, total);
    }

    let half = (MAX_RAW_OUTPUT_BYTES / 2) as usize;
    let mut head = vec![0u8; half];
    let mut tail = vec![0u8; half];
    let read_ok = file.read_exact(&mut head).is_ok()
        && file
            .seek(SeekFrom::End(-(half as i64)))
            .and_then(|_| file.read_exact(&mut tail))
            .is_ok();
    if !read_ok {
        // File shrank under us (or a short read): fall back to what we have.
        let mut buf = head;
        buf.extend_from_slice(&tail);
        return (String::from_utf8_lossy(&buf).into_owned(), true, total);
    }
    // No marker here on purpose (Review N6): the caller gets the bounded bytes
    // clean and the `capped` flag as the signal, so the truncation notes get
    // composed in exactly one place instead of two.
    let mut text = String::from_utf8_lossy(&head).into_owned();
    text.push_str(&String::from_utf8_lossy(&tail));
    (text, true, total)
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
pub(crate) const KNOWN_TOOLS: &[&str] = &[
    "read",
    "seek",
    "write",
    "edit",
    "bash",
    "jobs",
    "remember",
    "journal",
    "context",
    "internet",
    "draw_picture",
    "sound",
    "view_image",
];

/// Dispatch a call that is safe to run alongside its siblings. `None` for
/// anything outside the fan-out whitelist, so the caller falls back to
/// sequential rather than guessing.
pub async fn dispatch_shared(ctx: &ToolContext, call: &Value) -> Option<Result<Value>> {
    match call["tool"].as_str()? {
        "read" => Some(read::read_file(ctx, call)),
        "seek" => Some(seek::run(ctx, call)),
        "view_image" => Some(view_image::run(ctx, call)),
        _ => None,
    }
}

/// Dispatch a parsed tool call to its implementation.
pub async fn dispatch(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let tool = call["tool"]
        .as_str()
        .context("tool call missing 'tool' field")?;
    match tool {
        "read" => read::read_file(ctx, call),
        "seek" => seek::run(ctx, call),
        "write" => write::write_file(ctx, call),
        "edit" => edit::edit_file(ctx, call),
        "bash" => bash::run_bash(ctx, call).await,
        "jobs" => jobs::run_jobs(ctx, call),
        "remember" => remember(ctx, call),
        "journal" => journal::run(ctx, call),
        "context" => context::run(ctx),
        "internet" => internet::run_internet(ctx, call).await,
        "draw_picture" => draw_picture::run(ctx, call),
        "sound" => sound::run(ctx, call),
        "view_image" => view_image::run(ctx, call),
        name if name.starts_with("mcp__") => {
            let arguments = mcp_arguments(name, call)?;
            // Esc cancels an in-flight MCP call instead of waiting out its
            // timeout. The server stays alive for later turns; only this call
            // is abandoned (its request id times out on the server side).
            tokio::select! {
                biased;
                _ = ctx.wait_cancelled() => anyhow::bail!(
                    "interrupted by Esc before MCP tool '{name}' finished"
                ),
                result = ctx.mcp.call(name, arguments) => result,
            }
        }
        // P3/P8: a typo'd or hallucinated tool name must carry the full valid
        // list plus the closest match, so recovery is one step, not a guess.
        other => anyhow::bail!(
            "unknown tool: '{other}'. Available tools: {}.{}",
            available_tools_line(),
            near_miss_hint(other)
        ),
    }
}

/// Extract arguments for an MCP tool call.
///
/// Built-in tools put parameters directly on the call object; the schema shown
/// to the model follows that shape. An MCP server's native `{"arguments": {...}}`
/// shape is also accepted for models that emit it, as long as no flat parameters
/// are mixed in (mixing them is ambiguous and fails closed with a remedy).
fn mcp_arguments(name: &str, call: &Value) -> Result<Value> {
    let Some(object) = call.as_object() else {
        anyhow::bail!("MCP tool '{name}' call must be a JSON object");
    };
    let flat: Vec<_> = object
        .iter()
        .filter(|(k, _)| k.as_str() != "tool")
        .collect();
    if let Some(args) = object.get("arguments") {
        if !args.is_object() {
            anyhow::bail!(
                "'arguments' for MCP tool '{name}' must be a JSON object — pass parameters as \
                 flat keys on the call, or inside an 'arguments' object"
            );
        }
        if !flat.iter().all(|(k, _)| k.as_str() == "arguments") {
            anyhow::bail!(
                "MCP tool '{name}' mixed flat parameters with 'arguments' — pass all \
                 parameters in one shape, not both"
            );
        }
        return Ok(args.clone());
    }
    let mut args = serde_json::Map::new();
    for (key, value) in flat {
        args.insert(key.clone(), value.clone());
    }
    Ok(Value::Object(args))
}

/// Built-in tools plus any live MCP tools, for unknown-tool remedies.
pub(crate) fn available_tools_line() -> String {
    let mut names: Vec<&str> = KNOWN_TOOLS.to_vec();
    let mcp = crate::mcp::registry::names();
    if !mcp.is_empty() {
        names.extend(mcp.iter().map(String::as_str));
    }
    names.join(", ")
}

/// True when `name` is a tool `dispatch` actually implements.
///
/// Shared with the tool-call extractor: a prose example quoting a made-up tool
/// name must not win the turn over the real call further down. MCP tools are
/// dynamic, so the publish-on-change registry extends this static list.
pub(crate) fn is_known_tool(name: &str) -> bool {
    KNOWN_TOOLS.contains(&name) || crate::mcp::registry::contains(name)
}

/// Suggest the closest known tool when the given name is a near-miss
/// (substring in either direction); empty string otherwise.
///
/// Shared with the extractor's retry note: a model that invented a tool name
/// has to be told which real name it meant, or it resends the invention.
pub(crate) fn near_miss_hint(given: &str) -> String {
    if given.trim().is_empty() {
        return String::new();
    }
    let mut names: Vec<String> = KNOWN_TOOLS.iter().map(|s| (*s).to_string()).collect();
    names.extend(crate::mcp::registry::names());
    names
        .iter()
        .find(|known| given.contains(known.as_str()) || known.contains(given))
        .map(|known| format!(" Did you mean `{known}`?"))
        .unwrap_or_default()
}

/// JSON schema describing available tools, injected into the system prompt.
/// Description-as-interface (paper §5.1): each entry states purpose, routing
/// (when to use it vs. its siblings), invariants, and recovery paths, so the
/// model can route correctly without trial and error.
pub fn tool_schemas(config: &Config) -> Value {
    let mut schemas = json!([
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
            "description": "Run a shell command (`bash -c`, must be non-empty) in a working directory that persists across calls — `cd` sticks, verify with `pwd`. No TTY: interactive commands hang until timeout, prefer non-interactive flags. stdout+stderr are combined into one output bounded to 256KB for the model context, head+tail-truncated with a marker; when line-truncated the true full output is saved under <workdir>/.ravyra/tmp/ and returned as `full_output_path`, which the `read` tool can open. Timeout kills the whole process group (SIGTERM, then SIGKILL after a 2s grace) and returns partial output plus a remedy. Long-running commands: run_in_background=true returns a job_id immediately and ignores `timeout`. A background job's output is not capped on disk — it grows until the job ends or is killed, while `jobs poll` returns a bounded observation of it. Manage background jobs with the `jobs` tool.",
            "parameters": {
                "command": "string, required — shell command to run",
                "timeout": "integer ms, default 120000, max 600000 — foreground only (ignored when run_in_background=true); must be a positive integer, rejected otherwise; kill after this long",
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
            "tool": "context",
            "description": "Report the session's own context budget: token cost per prompt section, the model's window, what is left, and what compaction has dropped. Numbers come from the session's own meter and the compaction outcome, not an estimate. Read-only — nothing here changes what the model sees. Use it to decide whether to summarise, offload a finding to a file, or start a new session. Takes no arguments.",
            "parameters": {}
        },
        {
            "tool": "internet",
            "description": "THE ONLY TOOL ALLOWED TO USE THE INTERNET. All network access goes through ravyra's embedded Arti Tor client (no external Tor service). Other tools (especially bash) must NOT make network requests — the one standing exception is `git push`, which is always allowed directly via bash. Actions: (1) search — web search via a Tor engine cascade (DDG/brave/startpage/bing); args: query (string, required), crawl (bool, default false, fetches readable text from top 2 results). (2) fetch — grab a page over Tor and return readable markdown plus grouped asset links (images/video/audio/archives/documents/links); args: url (string, required), timeout (seconds, default 60), max_bytes (default 2000000), max_links_per_bucket (default 25). (3) download — download a file over Tor to the working directory; args: url (string, required), filename (optional plain name, default derived from URL), timeout (seconds, default 120), max_bytes (default 104857600). (4) video — download video/audio via yt-dlp, routed through Tor; args: url (string, required), format (optional yt-dlp format selector, e.g. `bestvideo[height<=720]+bestaudio/best`), filename (optional plain name or yt-dlp template like `%(title)s.%(ext)s`), playlist (bool, default false — false fetches only the single video), timeout (seconds, default 600, max 1800), max_bytes (default 500000000). Use `video` for media sites yt-dlp supports and `download` for plain files. On failure the error names the cause and a remedy; the Tor connection is established at agent startup, so internet tools are ready to use immediately.",
            "parameters": {
                "action": "string, required — one of: search, fetch, download, video",
                "query": "string, for search — the search query",
                "crawl": "boolean, for search — also fetch readable text from top results (default false)",
                "url": "string, for fetch/download/video — the https:// (or .onion http://) URL",
                "filename": "string, for download/video — plain filename, no paths; default derived from URL (video also accepts yt-dlp templates)",
                "format": "string, for video — yt-dlp format selector; must not start with '-'",
                "playlist": "boolean, for video — fetch the whole playlist (default false)",
                "timeout": "integer seconds, optional — per-request timeout",
                "max_bytes": "integer, optional — max response bytes",
                "max_links_per_bucket": "integer, for fetch — max links shown per asset bucket (default 25)"
            }
        },
        {
            "tool": "remember",
            "description": "Persist a durable fact (decision, preference, fix) for future sessions, or recall stored ones. `recall` filters by namespace and ranks by token overlap, so you can find what you already know instead of only seeing the newest. The most recent stored facts are injected into the system prompt at every future session start. Use sparingly — only facts worth keeping, not transient state. Empty or overlong facts are rejected.",
            "parameters": {
                "action": "string, optional, default 'store' — 'recall' searches instead of writing",
                "fact": "string, required to store — concise durable fact (max 500 chars)",
                "scope": "string, optional, default 'global' — the namespace. 'global' is injected everywhere; a project namespace like 'project:ravyra' is only visible when working in that tree. Recall a namespace sees its own facts plus every global one.",
                "query": "string, required for recall — what you are looking for; ranked by token overlap"
            }
        },
        journal::schema(config.persona.display_name()),
        draw_picture::schema(),
        sound::schema(),
        seek::schema()
    ]);
    // Only advertised to image-capable models (P6: the tool surface should show
    // the boundary). A text-only model would otherwise spend a turn on a tool
    // whose payload is dropped before it reaches the model; the dispatch arm
    // still explains the setting if a call arrives anyway.
    if config.model_supports_images {
        schemas
            .as_array_mut()
            .expect("tool schemas are a JSON array")
            .push(view_image::schema());
    }
    schemas
        .as_array_mut()
        .expect("tool schemas are a JSON array")
        .extend(crate::mcp::registry::schemas());
    schemas
}

/// Remove and return a generated image payload from a tool result.
///
/// `draw_picture::view` and `view_image` return a base64 PNG here so the agent
/// can attach it as an `image_url` part. Stripping it before the result is
/// formatted keeps base64 out of tool cards and the persisted `TOOL_RESULT`
/// text. The single call site is `agent::tool_result_message`, which both the
/// streaming and one-shot paths funnel through — there is no per-path handling
/// to keep in sync.
pub fn take_tool_image(value: &mut Value) -> Option<String> {
    value
        .as_object_mut()?
        .remove("image")
        .and_then(|image| image.as_str().map(str::to_string))
}

/// Write bytes via a sibling temp file + atomic rename, so a failure mid-write
/// never leaves the target half-written. The temp file is removed on error.
/// Shared by `write` and `edit` so both mutation paths are crash-safe (P8).
///
/// When the target already exists, its permission bits are copied onto the
/// temp file before the rename: `rename` replaces the inode, so a fresh 0644
/// temp would silently strip the executable bit from scripts (Review 1.2).
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let mode = std::fs::metadata(path).ok().map(|m| m.permissions());
    let tmp = sibling_tmp_path(path);
    let write = std::fs::write(&tmp, bytes);
    let result = write
        .and_then(|()| match &mode {
            Some(perms) => std::fs::set_permissions(&tmp, perms.clone()),
            None => Ok(()),
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(err) = result {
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

/// How many facts a `recall` returns — enough to be useful, few enough that a
/// bad query cannot flood the context.
const RECALL_LIMIT: usize = 8;

fn remember(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    if call["action"].as_str() == Some("recall") {
        return recall_facts(ctx, call);
    }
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
    let scope = fact_scope(call)?;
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
        "fact": fact,
        "scope": scope
    });
    writeln!(file, "{}", serde_json::to_string(&entry)?).context("writing memory")?;
    Ok(json!({"ok": true, "stored": fact, "scope": scope}))
}

/// The namespace a fact belongs to, defaulting to global. An empty scope is
/// refused rather than silently global, because "no namespace" is how project
/// trivia ends up injected into every future session.
fn fact_scope(call: &Value) -> Result<String> {
    match call.get("scope") {
        None | Some(Value::Null) => Ok(crate::memory::GLOBAL_SCOPE.to_string()),
        Some(value) => {
            let scope = value
                .as_str()
                .with_context(|| "remember 'scope' must be a string")?
                .trim();
            anyhow::ensure!(
                !scope.is_empty(),
                "remember 'scope' is empty — use 'global', or a project namespace like 'project:ravyra'"
            );
            Ok(scope.to_string())
        }
    }
}

/// Ranked recall: filter by namespace, then rank by token overlap.
fn recall_facts(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let query = call["query"]
        .as_str()
        .context("remember recall missing 'query'")?
        .trim();
    anyhow::ensure!(
        !query.is_empty(),
        "remember recall missing non-empty 'query' — describe what you are looking for"
    );
    let scope = call.get("scope").and_then(Value::as_str).unwrap_or("");
    let scope = if scope.trim().is_empty() {
        crate::memory::GLOBAL_SCOPE
    } else {
        scope.trim()
    };
    let facts = crate::memory::recall(&ctx.config.home, query, scope, RECALL_LIMIT);
    Ok(json!({
        "ok": true,
        "query": query,
        "scope": scope,
        "count": facts.len(),
        "facts": facts,
    }))
}
/// Build a throwaway ToolContext over a unique temp workdir for unit tests
/// (no tempfile crate; the dir is the caller's to clean up).
#[cfg(test)]
pub(crate) fn test_tool_context() -> (ToolContext, std::path::PathBuf) {
    use crate::settings::Settings;
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ravyra-test-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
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
        skills: Default::default(),
    };
    (ToolContext::new(config), dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mcp_tools_are_dynamic_in_the_registry_schemas_and_dispatch() {
        let _guard = crate::mcp::registry::TEST_LOCK.lock().await;
        crate::mcp::registry::publish(vec![crate::mcp::manager::McpToolInfo {
            name: "mcp__demo__echo".into(),
            server: "demo".into(),
            tool: "echo".into(),
            description: "Echo a word".into(),
            input_schema: json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}),
        }]);
        assert!(is_known_tool("mcp__demo__echo"));
        assert!(!is_known_tool("mcp__demo__missing"));
        let (mut probe_ctx, probe_dir) = test_tool_context();
        let schemas = tool_schemas(&probe_ctx.config);
        probe_ctx.shutdown().await;
        std::fs::remove_dir_all(probe_dir).unwrap();
        assert!(
            schemas
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["tool"] == "mcp__demo__echo")
        );
        let reason = crate::llm::unparsable_tool_block_reason(
            "```tool\n{\"tool\": \"mcp__demo__missing\"}\n```",
        );
        assert!(reason.contains("mcp__demo__echo"), "reason: {reason}");

        // Flat parameters (the schema shown to the model) and MCP's native
        // `arguments` object both work; mixing them fails closed.
        assert_eq!(
            mcp_arguments(
                "mcp__demo__echo",
                &json!({"tool": "mcp__demo__echo", "text": "hi"})
            )
            .unwrap(),
            json!({"text": "hi"})
        );
        assert_eq!(
            mcp_arguments(
                "mcp__demo__echo",
                &json!({"tool": "mcp__demo__echo", "arguments": {"text": "hi"}})
            )
            .unwrap(),
            json!({"text": "hi"})
        );
        assert!(
            mcp_arguments(
                "mcp__demo__echo",
                &json!({"tool": "mcp__demo__echo", "text": "hi", "arguments": {}})
            )
            .is_err()
        );

        // Dispatch refuses a call to an unstarted MCP tool with a remedy.
        let (mut ctx, dir) = test_tool_context();
        let error = dispatch(&mut ctx, &json!({"tool": "mcp__demo__echo", "text": "hi"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown MCP tool 'mcp__demo__echo'"));
        crate::mcp::registry::publish(Vec::new());
        ctx.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn dispatches_a_call_to_a_live_mcp_server() {
        let _guard = crate::mcp::registry::TEST_LOCK.lock().await;
        let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("id") is None:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "demo", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}]}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": msg["params"]["arguments"]["text"].upper()}]}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}) + "\n")
    sys.stdout.flush()
"#;
        let mut cfg = crate::mcp::McpConfig::default();
        cfg.servers.insert(
            "demo".into(),
            crate::mcp::config::McpServerConfig {
                command: "python3".into(),
                args: vec!["-c".into(), script.into()],
                env: Default::default(),
                enabled: true,
            },
        );
        let (mut ctx, dir) = test_tool_context();
        ctx.mcp = crate::mcp::McpManager::start_all(cfg).await;
        assert!(ctx.mcp.warnings().is_empty());

        let result = dispatch(
            &mut ctx,
            &json!({"tool": "mcp__demo__echo", "text": "hello"}),
        )
        .await
        .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["content"], "HELLO");
        assert_eq!(result["tool"], "mcp__demo__echo");

        ctx.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn tor_client_requires_the_startup_connection() {
        // Every read and write of the guarded bootstrap state happens under
        // the lock; the guard ends before the shutdown awaits so the std
        // Mutex is never held across an await point. That is safe here:
        // `shutdown` only writes the guarded state through `mark_closed`,
        // which needs an installed Tor client — and this context has none.
        let (mut ctx, dir) = {
            let _guard = internet::STATUS_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            internet::set_bootstrap_state("not started", false);
            let (ctx, dir) = test_tool_context();
            let error = match ctx.tor_client() {
                Ok(_) => panic!("a fresh context must not have a Tor connection"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("Tor connection is not established"));
            (ctx, dir)
        };
        // Shutdown is idempotent even when no connection was installed.
        ctx.shutdown().await;
        ctx.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tor_client_reports_offline_mode_with_a_retry_remedy() {
        let _guard = internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        internet::set_offline_reason(internet::OFFLINE_NO_CONNECTION);
        let (ctx, dir) = test_tool_context();
        let error = match ctx.tor_client() {
            Ok(_) => panic!("offline mode must not have a Tor connection"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("Offline Mode"));
        // Case-insensitive: this asserts the remedy is present, not its casing.
        assert!(
            error.to_lowercase().contains("restart ravyra"),
            "offline remedy must say how to retry: {error}"
        );
        std::fs::remove_dir_all(dir).unwrap();
        internet::set_bootstrap_state("not started", false);
    }

    /// B3: a failed Tor bootstrap is offline too, and the remedy must name the
    /// actual reason instead of claiming "no internet connection".
    #[test]
    fn tor_client_reports_a_bootstrap_failure_with_its_reason() {
        let _guard = internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        internet::set_offline_reason("Offline Mode — Tor unavailable: consensus blocked");
        let (ctx, dir) = test_tool_context();
        let error = match ctx.tor_client() {
            Ok(_) => panic!("a failed bootstrap must not have a Tor connection"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("Offline Mode"));
        assert!(error.contains("consensus blocked"), "{error}");
        assert!(
            error.to_lowercase().contains("restart ravyra"),
            "offline remedy must say how to retry: {error}"
        );
        std::fs::remove_dir_all(dir).unwrap();
        internet::set_bootstrap_state("not started", false);
    }

    /// An unbootstrapped client: real Arti structure, zero network traffic.
    /// Enough to prove who the side panel samples, which never needs a circuit.
    #[cfg(test)]
    fn offline_tor_client(
        tag: &str,
    ) -> Arc<arti_client::TorClient<tor_rtcompat::PreferredRuntime>> {
        let dir =
            std::env::temp_dir().join(format!("ravyra-tor-slot-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::tools::internet::tor::tor_config_for_test(&dir);
        let client = arti_client::TorClient::builder()
            .config(config)
            .create_unbootstrapped()
            .expect("an unbootstrapped client needs no network");
        std::fs::remove_dir_all(&dir).ok();
        client
    }

    /// The client the side panel samples is the one its *owner* installed, and
    /// it stops being sampled the moment that owner lets go.
    ///
    /// This is the invariant `bootstrap` used to break by registering itself:
    /// building a client is not owning one, and a client that only existed in a
    /// test hijacked the panel for the whole process.
    #[tokio::test]
    async fn the_panel_samples_the_owned_client_and_stops_when_it_is_taken() {
        let _guard = internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (mut ctx, dir) = test_tool_context();
        assert!(
            internet::tor::live_info().is_none(),
            "a context that owns nothing must leave the panel empty"
        );

        let client = offline_tor_client("installed");
        ctx.set_tor(client.clone());
        assert!(
            internet::tor::live_info().is_some(),
            "installing a client must make the panel sample it"
        );

        assert!(
            ctx.take_tor().is_some(),
            "take_tor must hand the client back"
        );
        assert!(
            internet::tor::live_info().is_none(),
            "a taken client must leave the panel, or a late frame samples a dropped client"
        );
        internet::tor::unregister();
        std::fs::remove_dir_all(dir).ok();
    }

    /// Review 1.2: rewriting an existing executable must not strip its
    /// executable bit — `rename` replaces the inode, so the temp file has to
    /// carry the original mode.
    #[test]
    fn atomic_write_preserves_the_executable_bit() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir().join(format!("ravyra-aw-mode-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let script = dir.join("script.sh");
            std::fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

            atomic_write(&script, b"#!/bin/sh\necho new\n").unwrap();

            let mode = std::fs::metadata(&script).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "executable bit was stripped");
            assert_eq!(
                std::fs::read_to_string(&script).unwrap(),
                "#!/bin/sh\necho new\n"
            );

            // A genuinely new file still gets the default (non-executable) mode.
            let fresh = dir.join("fresh.sh");
            atomic_write(&fresh, b"new\n").unwrap();
            assert_eq!(
                std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o111,
                0,
                "new files must not be executable by default"
            );

            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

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
            "ravyra-atomic-write-test-{}-{:x}",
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
    async fn wait_cancelled_resolves_when_the_flag_is_set() {
        let (mut ctx, dir) = test_tool_context();
        let cancel = Arc::new(AtomicBool::new(false));
        ctx.set_cancel(cancel.clone());
        let setter = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            cancel.store(true, Ordering::Relaxed);
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), ctx.wait_cancelled())
            .await
            .expect("the watcher must wake when the flag flips");
        setter.await.unwrap();
        std::fs::remove_dir_all(dir).ok();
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

    /// M5: the prompt-side cap must truncate the body on a char boundary while
    /// keeping every caller annotation *after* the cut, so a huge single-line
    /// output still tells the model what happened.
    #[test]
    fn compose_prompt_output_keeps_notes_after_the_cut() {
        let body = "é".repeat(MAX_PROMPT_OUTPUT_BYTES); // > 256 KB in bytes
        let notes = vec!["[Output exceeded 8 MiB]".to_string()];
        let (text, capped) =
            compose_prompt_output(&body, &notes, " Full output saved to /x — use read.");
        assert!(capped);
        assert!(text.len() <= MAX_PROMPT_OUTPUT_BYTES + 256);
        assert!(text.contains("[Output exceeded 8 MiB]"));
        assert!(text.contains("Full output saved to /x"));
        assert!(text.contains("256 KB"));
        assert!(text.is_char_boundary(text.find('\n').unwrap_or(text.len())));
    }

    /// N3: allocating a job id reaps exited children so unpolled jobs cannot
    /// accumulate as zombies. Guard: without `reap_finished_jobs`, `/proc/<pid>`
    /// still reports state `Z` after `next_job_id`.
    #[test]
    #[cfg(target_os = "linux")]
    fn next_job_id_reaps_exited_background_children() {
        let (mut ctx, dir) = test_tool_context();
        let child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = child.id();
        ctx.jobs.insert(
            "job-1".to_string(),
            JobRecord {
                command: "true".into(),
                child,
                out_path: dir.join("job.out"),
                poll_offset: 0,
            },
        );
        // Wait for the child to exit but stay unreaped (zombie).
        for _ in 0..100 {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            if stat.contains(") Z ") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(ctx.next_job_id(), "job-2");
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}/stat")).exists(),
            "exited background child must be reaped by next_job_id, not left as a zombie"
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

    /// Review 3.4: relative escapes and absolute paths outside the workdir
    /// are refused, while anything inside (including a nested subdir) passes.
    #[test]
    fn file_paths_are_confined_to_the_workdir() {
        let (ctx, dir) = test_tool_context();
        for raw in ["../etc/passwd", "../../etc/shadow", "/etc/shadow", "/tmp"] {
            let err = ctx.resolve_file_path(raw).unwrap_err().to_string();
            assert!(
                err.contains("outside the working directory"),
                "{raw}: {err}"
            );
            assert!(err.contains("bash"), "{raw} names the escape hatch");
        }
        assert!(ctx.resolve_file_path("src/main.rs").is_ok());
        assert!(ctx.resolve_file_path("a/b/c.txt").is_ok());
        assert!(
            ctx.resolve_file_path(dir.join("x.txt").to_str().unwrap())
                .is_ok()
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// The persistent bash cwd, not the startup workdir, anchors relative
    /// paths: after `cd sub`, `read sub/x.txt` must not look for `sub/sub/x.txt`
    /// at the workdir root and report a file that plainly exists as missing.
    #[test]
    fn relative_paths_follow_the_persistent_cwd() {
        let (mut ctx, dir) = test_tool_context();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/x.txt"), "hi").unwrap();

        // Before the drift both anchors agree, so the plain path resolves.
        assert!(ctx.resolve_file_path("sub/x.txt").is_ok());

        // Adopt the cwd a bash call left behind, exactly as bash.rs does.
        ctx.cwd = dir.join("sub");
        assert_eq!(
            ctx.resolve_file_path("x.txt").unwrap(),
            dir.join("sub/x.txt")
        );
        // A nested path is now relative to the cwd too, not to the workdir root.
        std::fs::create_dir_all(dir.join("sub/deep")).unwrap();
        assert_eq!(ctx.resolve_file_path("deep").unwrap(), dir.join("sub/deep"));
        std::fs::remove_dir_all(dir).ok();
    }

    /// A cwd that drifted outside the workdir makes "pass a relative path"
    /// unactionable, so the refusal has to name the drift instead.
    #[test]
    fn drifted_cwd_outside_the_workdir_explains_itself() {
        let (mut ctx, dir) = test_tool_context();
        ctx.cwd = std::env::temp_dir();
        let err = ctx.resolve_file_path("x.txt").unwrap_err().to_string();
        assert!(
            err.contains("has drifted outside the workdir"),
            "names the real cause: {err}"
        );
        assert!(
            err.contains(&ctx.cwd.display().to_string()),
            "shows where it drifted to: {err}"
        );
        assert!(
            err.contains(&dir.display().to_string()),
            "shows the workdir to return to: {err}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A symlink out of the workdir is caught even when the target exists.
    #[test]
    #[cfg(unix)]
    fn symlinks_cannot_escape_the_workdir() {
        let (ctx, dir) = test_tool_context();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write("/tmp/ravyra-outside-target.txt", "x").unwrap();
        std::os::unix::fs::symlink("/tmp/ravyra-outside-target.txt", dir.join("sub/link.txt"))
            .unwrap();
        let err = ctx
            .resolve_file_path("sub/link.txt")
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside the working directory"), "{err}");
        std::fs::remove_file("/tmp/ravyra-outside-target.txt").ok();
        std::fs::remove_dir_all(dir).ok();
    }

    /// M6: a symlinked parent inside the workdir that points outside must not
    /// let a not-yet-created leaf be written through it. Full canonicalization
    /// fails on the missing leaf, so the ancestor walk is what has to catch it.
    #[test]
    #[cfg(unix)]
    fn symlinked_parent_with_missing_leaf_is_rejected() {
        let (ctx, dir) = test_tool_context();
        let outside = std::env::temp_dir().join(format!(
            "ravyra-m6-outside-{}-{:x}",
            std::process::id(),
            nanos()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();

        let err = ctx
            .resolve_file_path("link/new.txt")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("outside the working directory"),
            "a missing leaf under a symlinked parent must fail closed: {err}"
        );
        assert!(err.contains("bash"), "{err}");
        assert!(
            !outside.join("new.txt").exists(),
            "nothing may be created through the escaping symlink"
        );

        // A genuinely new file under a real directory still resolves.
        std::fs::create_dir_all(dir.join("real")).unwrap();
        assert!(ctx.resolve_file_path("real/new.txt").is_ok());

        std::fs::remove_dir_all(&outside).ok();
        std::fs::remove_dir_all(dir).ok();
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

    /// The claim `kill_process_group` exists to make: a *grandchild* dies with
    /// the shell. `Child::kill` only signals the direct child, so a
    /// `bash -c 'npm start'` teardown used to leave npm — and its children —
    /// running forever, reparented to init.
    #[cfg(unix)]
    #[test]
    fn killing_a_process_group_reaches_grandchildren() {
        let dir = std::env::temp_dir().join(format!(
            "ravyra-group-kill-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");

        // The `npm start` shape: bash backgrounds a child and then waits, so the
        // sleep is a child of the shell and a grandchild of this test.
        let mut command = std::process::Command::new("bash");
        command
            .arg("-c")
            .arg(format!("sleep 30 & echo $! > {}; wait", pid_file.display()));
        super::own_process_group(&mut command);
        let mut child = command.spawn().expect("spawning the shell");

        // Wait for the grandchild to record its pid, so the kill is not racing
        // the spawn and asserting against an empty group.
        let grandchild = wait_for_recorded_pid(&pid_file);
        super::kill_process_group(&mut child);

        assert!(
            !pid_survives(grandchild, std::time::Duration::from_secs(2)),
            "grandchild {grandchild} outlived its process group"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Block until `path` holds a pid, or fail loudly. Polling beats a fixed
    /// sleep: the shell may not have forked yet.
    #[cfg(unix)]
    fn wait_for_recorded_pid(path: &std::path::Path) -> i32 {
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                return pid;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the shell never recorded its grandchild's pid");
    }

    /// True if `pid` is still around at the end of `budget`.
    ///
    /// The poll is not laziness: a just-signalled grandchild is reparented to
    /// init, which reaps it a moment later — and a zombie still answers
    /// `kill(pid, 0)` as alive, so one check would be a race.
    ///
    /// Returning early on death and only returning `true` once the budget burns
    /// down matters: a grandchild that ignores SIGTERM must report as *surviving*.
    /// Checking `elapsed >= budget` in the same condition as `kill != 0` would
    /// fold "still alive after two seconds" into "dead", and the test would pass
    /// against the very leak it exists to catch.
    #[cfg(unix)]
    fn pid_survives(pid: i32, budget: std::time::Duration) -> bool {
        let started = std::time::Instant::now();
        loop {
            // SAFETY: `kill` is async-signal-safe and signal 0 only performs
            // error checking — it delivers nothing.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return false; // gone: signalled, and init has reaped it
            }
            if started.elapsed() >= budget {
                return true; // alive for the whole budget: the leak
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
