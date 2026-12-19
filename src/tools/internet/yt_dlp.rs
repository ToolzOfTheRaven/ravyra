//! The `video` action: yt-dlp, routed through the embedded Tor client.
//!
//! yt-dlp is a Python program with no way to drive an in-process Arti client,
//! so pixy does the one thing it *can*: start a loopback SOCKS5 relay in front
//! of the shared Tor client ([`super::socks`]) and hand yt-dlp its address via
//! `--proxy`. That keeps the promise the internet tool makes — every byte goes
//! over Tor — while still getting a mature extractor instead of a hand-rolled
//! media downloader.
//!
//! The child is spawned argument-by-argument (never through a shell), and every
//! model-supplied string is validated first: yt-dlp's own `--exec` and
//! `--postprocessor-args` would be remote command execution wearing a
//! media-downloader costume, so they are not merely rejected but never offered.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::socks;
use super::ToolContext;

/// Default wall-clock budget for one yt-dlp run. Downloads over Tor are slow
/// by construction, so this is already generous for a single video.
pub const DEFAULT_TIMEOUT_SECS: u64 = 600;
pub const MAX_TIMEOUT_SECS: u64 = 1800;
/// Default ceiling on the bytes one call may write.
pub const DEFAULT_MAX_BYTES: u64 = 500 * 1024 * 1024;
/// Hard ceiling — refuse anything beyond rather than fill a disk.
pub const MAX_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Cap on retained yt-dlp output, so a chatty extractor cannot materialize
/// gigabytes in the harness before truncation.
const MAX_OUTPUT_BYTES: u64 = 256 * 1024;

/// A validated `video` request, ready to become an argument list.
pub struct VideoRequest {
    /// The media or playlist URL.
    pub url: String,
    /// Output filename template, resolved to a plain name inside the workdir.
    pub outtmpl: String,
    /// yt-dlp format selector (`-f`), already validated.
    pub format: Option<String>,
    /// Follow the playlist instead of just the first video.
    pub playlist: bool,
}

/// One file a run left behind in the workdir.
#[derive(Debug, Clone)]
pub struct DownloadedFile {
    pub path: PathBuf,
    pub bytes: u64,
}

/// Run one yt-dlp call through the Tor relay.
pub async fn run(
    ctx: &mut ToolContext,
    request: &VideoRequest,
    timeout_secs: u64,
    max_bytes: u64,
) -> Result<Value> {
    let proxy_addr = ensure_relay(ctx).await?;
    let before = snapshot(&ctx.cwd);
    let mut command = Command::new(resolve_binary()?);
    build_arguments(&mut command, request, proxy_addr, max_bytes);
    let outcome = execute(ctx, &mut command, request, timeout_secs).await?;
    let files = new_files(&ctx.cwd, &before, max_bytes);
    Ok(report(&outcome, &files, max_bytes))
}

/// yt-dlp's location, found via `PATH` so a distro package and a pip user
/// install both work. There is no bundled copy.
fn resolve_binary() -> Result<PathBuf> {
    let path = std::env::var_os("PATH").context("PATH is not set")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("yt-dlp");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!(
        "yt-dlp is not installed or not on PATH — install it (`pip install yt-dlp` or your \
         package manager) and retry; the `video` action shells out to yt-dlp rather than \
         reimplementing its extractors"
    )
}

/// Compose the yt-dlp argument list.
///
/// The proxy pins every request to the Tor relay; `--ignore-config` keeps a
/// stray `~/.config/yt-dlp.conf` from injecting arguments the model never saw;
/// `--max-filesize` makes yt-dlp abort before writing past the cap. Notably
/// absent: `--exec`, `--postprocessor-args` and `--ffmpeg-location`, which are
/// the flags that would let a URL turn into a command.
fn build_arguments(
    command: &mut Command,
    request: &VideoRequest,
    proxy_addr: SocketAddr,
    max_bytes: u64,
) {
    command
        .arg("--proxy")
        .arg(socks::proxy_arg(proxy_addr))
        .arg("--ignore-config")
        .arg("--newline")
        .arg("--no-colors")
        .arg("--progress")
        .arg("--max-filesize")
        .arg(max_bytes.to_string());
    if !request.playlist {
        // Single video, not the whole playlist — the common intent, and it
        // bounds the run instead of quietly fetching forty episodes.
        command.arg("--no-playlist");
    }
    if let Some(format) = &request.format {
        command.arg("--format").arg(format);
    }
    command
        .arg("--restrict-filenames")
        .arg("-o")
        .arg(&request.outtmpl)
        .arg("--")
        .arg(&request.url);
}

enum Wait {
    Finished(Option<i32>),
    TimedOut,
    Cancelled,
    Failed,
}

/// Spawn, wait under the timeout and the cancel flag, then read bounded output.
async fn execute(
    ctx: &mut ToolContext,
    command: &mut Command,
    request: &VideoRequest,
    timeout_secs: u64,
) -> Result<RunOutcome> {
    command
        .current_dir(&ctx.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .with_context(|| format!("spawning yt-dlp for {}", request.url))?;

    // Same race as `bash`: the run's own timeout, or the user's Esc. `biased`
    // polls the cancel watcher first so an Esc landing mid-exit is never lost.
    let wait = tokio::select! {
        biased;
        _ = ctx.wait_cancelled() => Wait::Cancelled,
        waited = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()) => {
            match waited {
                Ok(Ok(status)) => Wait::Finished(status.code()),
                Ok(Err(_)) => Wait::Failed,
                Err(_) => Wait::TimedOut,
            }
        }
    };
    let (exit_code, timed_out, cancelled) = match wait {
        Wait::Finished(code) => (code, false, false),
        Wait::TimedOut => (None, true, false),
        Wait::Cancelled => (None, false, true),
        Wait::Failed => (None, false, false),
    };
    if !matches!(wait, Wait::Finished(_)) {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    let mut output = String::new();
    if let Some(stdout) = child.stdout.take() {
        let _ = stdout
            .take(MAX_OUTPUT_BYTES)
            .read_to_string(&mut output)
            .await;
    }
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr
            .take(MAX_OUTPUT_BYTES)
            .read_to_string(&mut output)
            .await;
    }
    Ok(RunOutcome {
        exit_code,
        timed_out,
        cancelled,
        output,
    })
}

/// Why the wait ended, and what yt-dlp said.
struct RunOutcome {
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    output: String,
}

/// Start the SOCKS5 relay on first use, or reuse the one already running.
///
/// Lazy on purpose: an agent run that never downloads video should not pay for
/// a listener (or keep a port bound) just because the tool exists.
async fn ensure_relay(ctx: &mut ToolContext) -> Result<SocketAddr> {
    if let Some(handle) = ctx.tor_proxy.as_ref() {
        return Ok(handle.addr);
    }
    let client = ctx.tor_client()?;
    let handle = socks::Relay::start(client).await?;
    eprintln!("pixy: SOCKS5 Tor relay listening on {}", handle.addr);
    let addr = handle.addr;
    ctx.tor_proxy = Some(handle);
    Ok(addr)
}

/// Filenames present in `dir` before the run, with their sizes.
fn snapshot(dir: &Path) -> std::collections::HashMap<PathBuf, u64> {
    let mut map = std::collections::HashMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_file() {
            map.insert(entry.path(), metadata.len());
        }
    }
    map
}

/// Files that appeared during the run, newest first.
///
/// Diffing against a pre-run snapshot beats guessing from the output template:
/// yt-dlp renames `.part` files and appends extensions it decides at runtime,
/// so anything else would be a guess about its naming scheme.
fn new_files(
    dir: &Path,
    before: &std::collections::HashMap<PathBuf, u64>,
    max_bytes: u64,
) -> Vec<DownloadedFile> {
    let mut found: Vec<DownloadedFile> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let bytes = metadata.len();
        if before.get(&path).is_some() || bytes == 0 || bytes > max_bytes {
            continue;
        }
        found.push(DownloadedFile { path, bytes });
    }
    found.sort_by_key(|file| std::cmp::Reverse(file.bytes));
    found
}

/// Build the tool result: what happened, what landed on disk, how to fix it.
fn report(outcome: &RunOutcome, files: &[DownloadedFile], max_bytes: u64) -> Value {
    let mut result = json!({
        "ok": outcome.exit_code == Some(0),
        "exit_code": outcome.exit_code,
        "output": outcome.output,
        "routed_through": "embedded Tor (SOCKS5 relay)",
    });
    if !files.is_empty() {
        result["files"] = json!(files
            .iter()
            .map(|file| json!({
                "path": file.path.display().to_string(),
                "bytes": file.bytes,
            }))
            .collect::<Vec<_>>());
        result["total_bytes"] = json!(files.iter().map(|file| file.bytes).sum::<u64>());
    }
    if outcome.cancelled {
        result["cancelled"] = json!(true);
        result["remedy"] = json!(
            "The user pressed Esc: yt-dlp was killed and the turn is stopped. \
             Do not retry — wait for new instructions."
        );
    } else if outcome.timed_out {
        result["timed_out"] = json!(true);
        result["remedy"] = json!(format!(
            "yt-dlp exceeded its timeout and was killed; partial files may remain in the \
             working directory. Retry with a larger timeout (max {MAX_TIMEOUT_SECS} s) or a \
             smaller `format`."
        ));
    } else if outcome.exit_code != Some(0) {
        result["remedy"] = json!(remedy_for(&outcome.output, max_bytes));
    }
    result
}

/// Turn yt-dlp's own message into something actionable instead of a shrug.
fn remedy_for(output: &str, max_bytes: u64) -> String {
    let text = output.to_lowercase();
    if text.contains("no video formats") || text.contains("requested format is not available") {
        return "The site has no format yt-dlp can fetch here. Try another URL, or use `internet` \
                action=fetch to inspect the page and look for a direct media URL."
            .to_string();
    }
    if text.contains("unable to download webpage") || text.contains("urlopen error") {
        return "The page could not be reached through Tor — the site may be unreachable from a \
                Tor exit or may block Tor. Use `internet` action=fetch to confirm."
            .to_string();
    }
    if text.contains("file size") || text.contains("exceeded") {
        return format!(
            "The download hit the {max_bytes}-byte cap. Raise max_bytes (max {MAX_MAX_BYTES}) or \
             pick a smaller `format`."
        );
    }
    if text.contains("unrecognized options") || text.contains("no such option") {
        return "One of the arguments was rejected by this yt-dlp version — check `format` and \
                `playlist`, then retry."
            .to_string();
    }
    "yt-dlp exited non-zero; read the output above for the extractor's own message.".to_string()
}

/// Resolve and validate the `filename` template.
///
/// A plain name only — no separators, no `..`, no absolute path — because the
/// template is interpolated by yt-dlp and a name like `../../.bashrc` looks
/// harmless until it is written. yt-dlp's own `%(title)s`-style placeholders
/// are allowed, since those expand to a title rather than a path.
pub fn resolve_outtmpl(raw: Option<&str>) -> Result<String> {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Ok("%(title)s [%(id)s].%(ext)s".to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\u{5C}') || trimmed.contains("..") {
        bail!(
            "filename {trimmed:?} must be a plain name — no path separators or '..'. Videos are \
             saved inside the working directory; pass just the file name (yt-dlp templates like \
             `%(title)s.%(ext)s` are fine)."
        );
    }
    Ok(trimmed.to_string())
}

/// Validate a caller-supplied format selector.
///
/// Leading dashes are refused so a value cannot be re-read as a yt-dlp option;
/// the selector is passed as a single argv element, never through a shell.
pub fn validate_format(raw: Option<&str>) -> Result<Option<String>> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) if value.starts_with('-') => bail!(
            "format {value:?} starts with '-' and would be read as a yt-dlp option — pass a \
             format selector such as `bestvideo[height<=720]+bestaudio/best`"
        ),
        Some(value) => Ok(Some(value.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_binary_lookup_reports_a_remedy_when_missing() {
        let Ok(_) = resolve_binary() else {
            let error = resolve_binary().unwrap_err().to_string();
            assert!(error.contains("yt-dlp is not installed"));
            return;
        };
    }

    #[test]
    fn remedies_name_the_actual_cause() {
        assert!(remedy_for("ERROR: no video formats", 0).contains("no format"));
        assert!(remedy_for("ERROR: unable to download webpage", 0).contains("Tor exit"));
        assert!(remedy_for("ERROR: File Size Exceeded", 1024).contains("cap"));
        assert!(remedy_for("ERROR: something else", 1024).contains("non-zero"));
    }

    #[test]
    fn templates_are_confined_to_a_plain_name() {
        assert_eq!(resolve_outtmpl(None).unwrap(), "%(title)s [%(id)s].%(ext)s");
        assert_eq!(resolve_outtmpl(Some("clip.mp4")).unwrap(), "clip.mp4");
        let escaping = resolve_outtmpl(Some("../../.bashrc"))
            .unwrap_err()
            .to_string();
        assert!(escaping.contains("plain name"));
        let absolute = resolve_outtmpl(Some("/tmp/evil.mp4"))
            .unwrap_err()
            .to_string();
        assert!(absolute.contains("plain name"));
    }

    #[test]
    fn format_selectors_cannot_be_reread_as_options() {
        assert_eq!(validate_format(None).unwrap(), None);
        assert_eq!(
            validate_format(Some("best")).unwrap(),
            Some("best".to_string())
        );
        let error = validate_format(Some("--exec rm -rf /"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("yt-dlp option"));
    }

    #[test]
    fn new_files_ignores_what_was_already_there() {
        let dir = std::env::temp_dir().join(format!("pixy-ytdlp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("old.mp4"), b"pre-existing").unwrap();
        let before = snapshot(&dir);
        std::fs::write(dir.join("new.mp4"), b"fresh bytes").unwrap();

        let found = new_files(&dir, &before, 1024);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].bytes, 11);
        assert!(found[0].path.ends_with("new.mp4"));

        // Over the cap: reported as nothing rather than as a truncated win.
        assert!(new_files(&dir, &before, 4).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
