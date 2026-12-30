//! The `download` action: fetch a file through Tor and save it to disk,
//! bounded by size and time. Ported from pi's `tor_file_downloader.ts` but
//! deliberately simpler — one embedded-Tor HTTP path, no Cloudflare bypass
//! circus (Tor exits are not browser-fingerprint-friendly anyway; the honest
//! answer is "this site blocks Tor" rather than impersonation theater).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use arti_client::TorClient;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tor_rtcompat::PreferredRuntime;
use url::Url;

use super::http::{self, FetchOptions};
use crate::tools::ToolContext;

/// Default download cap (100 MB) — large enough for real files, small enough
/// to not fill a disk by accident.
pub const DEFAULT_MAX_BYTES: usize = 100 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
const HASH_CHUNK: usize = 64 * 1024;

pub struct DownloadReport {
    pub path: PathBuf,
    pub bytes: usize,
    pub content_type: String,
    pub status: u16,
    pub final_url: String,
    /// SHA-256 of the file that landed, hex-encoded.
    pub sha256: String,
}

/// Download `url` through Tor and save it inside the workdir.
///
/// The body streams straight into a temp file, so resident memory stays at one
/// read buffer however large the file is — the old version buffered all of it
/// before writing, so a 100 MB download cost 100 MB of RAM for no reason.
///
/// The final name is resolved *after* the response head arrives, which is the
/// whole point of streaming here: the caller cannot know the `Content-Type`
/// before the fetch, so it used to pass `application/octet-stream` as a
/// placeholder and an extensionless URL (`/download`) landed as `download.bin`
/// instead of `download.pdf`.
pub async fn download(
    client: &TorClient<PreferredRuntime>,
    url: Url,
    ctx: &ToolContext,
    filename: Option<&str>,
    timeout_secs: u64,
    max_bytes: usize,
) -> Result<DownloadReport> {
    // Refuse a bad name before spending bandwidth on a request whose answer we
    // would reject anyway.
    check_filename(filename)?;

    let opts = FetchOptions {
        timeout: std::time::Duration::from_secs(timeout_secs),
        max_bytes,
    };
    tokio::fs::create_dir_all(&ctx.config.workdir)
        .await
        .with_context(|| format!("creating workdir {}", ctx.config.workdir.display()))?;

    let tmp = tmp_in_workdir(&ctx.config.workdir);
    let mut f = tokio::fs::File::create(&tmp)
        .await
        .with_context(|| format!("creating {}", tmp.display()))?;
    let streamed = http::fetch_to_file(client, url, &opts, &mut f).await;
    f.flush().await.ok();
    drop(f);

    let response = match streamed {
        Ok(response) => response,
        Err(error) => {
            discard_tmp(&tmp).await;
            return Err(error);
        }
    };
    // No status check: fetch_to_file errors on every status >= 400 via
    // verdict_or_error, so a >= 400 branch here was unreachable.

    let content_type = response
        .headers
        .get("content-type")
        .cloned()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    // Resolve against the *final* URL: a redirect can end on a path whose last
    // segment is the real filename.
    let out_path = match resolve_out_path(ctx, &response.final_url, filename, &content_type) {
        Ok(path) => path,
        Err(error) => {
            discard_tmp(&tmp).await;
            return Err(error);
        }
    };
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("creating download directory {}", parent.display()))?;
    }
    let sha256 = sha256_of_file(&tmp).await?;

    // Atomic-ish write: stream to temp, then rename into place, so a failed or
    // capped download never leaves a half-file under the name the caller asked for.
    tokio::fs::rename(&tmp, &out_path)
        .await
        .with_context(|| format!("moving download into place at {}", out_path.display()))?;

    Ok(DownloadReport {
        path: out_path,
        bytes: response.bytes,
        content_type,
        status: response.status,
        final_url: response.final_url.to_string(),
        sha256,
    })
}

/// A temp path inside the workdir, unique enough that two concurrent downloads
/// cannot collide on it.
fn tmp_in_workdir(workdir: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    workdir.join(format!(".download-{}-{nanos}.part", std::process::id()))
}

/// Removes the temp file of a download that failed. Best-effort: the caller
/// needs the real error, not a complaint about cleanup.
async fn discard_tmp(tmp: &Path) {
    tokio::fs::remove_file(tmp).await.ok();
}

/// SHA-256 of the file at `path`, hex-encoded.
///
/// Hashed from the finished file, not the bytes in flight: the record should
/// describe what is on disk, not what we intended to write.
async fn sha256_of_file(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("reopening {} to hash it", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK];
    loop {
        let read = file
            .read(&mut buf)
            .await
            .with_context(|| format!("reading {} to hash it", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}
/// Pick a safe filename from the URL + content-type.
pub fn filename_from_url(url: &Url, content_type: &str) -> String {
    let from_path = url
        .path_segments()
        .and_then(|mut segs| segs.rfind(|s| !s.is_empty()).map(str::to_string))
        .unwrap_or_else(|| "download".to_string());
    let name = sanitize_filename(&from_path);
    if name.contains('.') {
        return name;
    }
    let ext = ext_from_content_type(content_type).unwrap_or("bin");
    format!("{name}.{ext}")
}

fn ext_from_content_type(ct: &str) -> Option<&'static str> {
    let mime = ct
        .split(';')
        .next()
        .unwrap_or(ct)
        .trim()
        .to_ascii_lowercase();
    Some(match mime.as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/json" => "json",
        "text/plain" => "txt",
        "text/html" => "html",
        "text/css" => "css",
        "text/javascript" | "application/javascript" => "js",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "video/mp4" => "mp4",
        "application/octet-stream" => "bin",
        _ => return None,
    })
}

fn sanitize_filename(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        out = "download".to_string();
    }
    // Trim leading dots to avoid hidden/relative weirdness.
    while out.starts_with('.') {
        out.remove(0);
    }
    // A name that is only dots/underscores after stripping is not useful.
    if out.is_empty() || out.chars().all(|c| c == '_' || c == '.') {
        out = "download".to_string();
    }
    if out.len() > 120 {
        out.truncate(120);
    }
    out
}

/// Validate the explicit `filename` argument: the sanitized name, or `None`
/// when the caller wants one derived from the URL.
///
/// Split out of [`resolve_out_path`] so `download` can refuse a bad name
/// *before* fetching. There is no point streaming 100 MB to answer a request
/// whose destination we were going to reject anyway.
pub fn check_filename(filename: Option<&str>) -> Result<Option<String>> {
    match filename {
        Some(f) if !f.trim().is_empty() => {
            let raw = f.trim();
            // `\u{5C}` is the backslash: Windows-style separators are refused too,
            // not just the unix one.
            if raw.contains('/') || raw.contains('\u{5C}') || raw.contains("..") {
                bail!(
                    "filename {raw:?} must be a plain name — no path separators or '..'. \
                     Downloads are saved inside the working directory; pass just the file name."
                );
            }
            Ok(Some(sanitize_filename(raw)))
        }
        _ => Ok(None),
    }
}

/// Resolve the output path: explicit `filename` arg wins, else derive from URL.
///
/// `content_type` decides the extension for a URL whose last segment has none,
/// so callers must pass the *response's* type, not a placeholder.
///
/// Downloads always land inside the workdir. The `filename` argument must be a
/// plain name — separators and `..` are refused rather than silently
/// sanitized, because a name like `../../.bashrc` looks harmless until it is
/// written. The previous version checked the traversal guard *after*
/// sanitizing and let absolute paths through, so the guard never fired.
pub fn resolve_out_path(
    ctx: &ToolContext,
    url: &Url,
    filename: Option<&str>,
    content_type: &str,
) -> Result<PathBuf> {
    let name = match check_filename(filename)? {
        Some(name) => name,
        None => filename_from_url(url, content_type),
    };
    let out = ctx.config.workdir.join(&name);
    crate::tools::confine_to_workdir(&out, &ctx.config.workdir, "filename")?;
    Ok(out)
}

pub fn format_report(report: &DownloadReport) -> Value {
    let file_type = if report.content_type.starts_with("image/") {
        "Image"
    } else {
        "File"
    };
    json!({
        "ok": true,
        "message": format!("{file_type} downloaded to {} ({} bytes, type: {})", report.path.display(), report.bytes, report.content_type),
        "path": report.path.display().to_string(),
        "bytes": report.bytes,
        "content_type": report.content_type,
        "status": report.status,
        "final_url": crate::net::redact_url(&report.final_url),
        "sha256": report.sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_from_url_uses_last_segment() {
        let url = Url::parse("https://example.com/a/b/cat.png?x=1").unwrap();
        assert_eq!(filename_from_url(&url, "image/png"), "cat.png");
    }

    #[test]
    fn filename_from_url_adds_extension_from_content_type() {
        let url = Url::parse("https://example.com/download").unwrap();
        assert_eq!(filename_from_url(&url, "application/pdf"), "download.pdf");
    }

    #[test]
    fn sanitize_filename_strips_weird_chars() {
        assert_eq!(sanitize_filename("a b/c:d?.png"), "a_b_c_d_.png");
        assert_eq!(sanitize_filename("../.."), "download");
    }

    /// The name is resolved after the response head, so an extensionless URL
    /// gets its extension from the real content type. The old call site passed
    /// `application/octet-stream` as a placeholder, so every such download
    /// landed as `.bin` regardless of what the server actually sent.
    #[test]
    fn the_extension_comes_from_the_response_not_a_placeholder() {
        let (ctx, dir) = crate::tools::test_tool_context();
        let url = Url::parse("https://example.com/files/download").unwrap();

        let guessed = resolve_out_path(&ctx, &url, None, "application/octet-stream").unwrap();
        assert_eq!(guessed.file_name().unwrap(), "download.bin");

        let real = resolve_out_path(&ctx, &url, None, "application/pdf").unwrap();
        assert_eq!(real.file_name().unwrap(), "download.pdf");

        std::fs::remove_dir_all(dir).ok();
    }

    /// A bad name is refused before the fetch spends bandwidth on it.
    #[test]
    fn check_filename_rejects_traversal_without_touching_the_network() {
        assert!(check_filename(Some("../../.bashrc")).is_err());
        assert!(check_filename(Some("/tmp/evil.png")).is_err());
        assert!(check_filename(Some("..\\windows")).is_err());
        assert_eq!(
            check_filename(Some("kitten.png")).unwrap().as_deref(),
            Some("kitten.png")
        );
        assert_eq!(check_filename(None).unwrap(), None);
    }

    /// Review 3.5: every download lands in the workdir, whatever the caller
    /// asked for. Absolute paths no longer escape, and a traversal-looking
    /// name is refused instead of sanitized into something misleading.
    #[test]
    fn downloads_are_confined_to_the_workdir() {
        let (ctx, dir) = crate::tools::test_tool_context();
        let url = Url::parse("https://example.com/files/cat.png").unwrap();

        let derived = resolve_out_path(&ctx, &url, None, "image/png").unwrap();
        assert_eq!(derived, dir.join("cat.png"));

        let named = resolve_out_path(&ctx, &url, Some("kitten.png"), "image/png").unwrap();
        assert_eq!(named, dir.join("kitten.png"));

        let absolute = resolve_out_path(&ctx, &url, Some("/tmp/evil.png"), "image/png");
        assert!(absolute.is_err(), "absolute filenames must be refused");
        assert!(absolute.unwrap_err().to_string().contains("plain name"));

        let escaping = resolve_out_path(&ctx, &url, Some("../../.bashrc"), "text/plain");
        assert!(escaping.is_err(), "traversal must be refused");

        std::fs::remove_dir_all(dir).ok();
    }
    #[tokio::test]
    async fn the_digest_matches_the_nist_known_answer_vector() {
        let dir = std::env::temp_dir().join(format!("ravyra-sha{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("abc.txt");
        tokio::fs::write(&path, b"abc").await.unwrap();
        assert_eq!(
            sha256_of_file(&path).await.unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let empty = dir.join("empty.txt");
        tokio::fs::write(&empty, b"").await.unwrap();
        assert_eq!(
            sha256_of_file(&empty).await.unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        tokio::fs::remove_dir_all(&dir).await.ok();
    }
    #[test]
    fn the_report_publishes_the_digest_and_the_origin() {
        let report = DownloadReport {
            path: PathBuf::from("/tmp/cat.png"),
            bytes: 3,
            content_type: "image/png".to_string(),
            status: 200,
            final_url: "https://example.com/cat.png".to_string(),
            sha256: "ba7816bf".to_string(),
        };
        let value = format_report(&report);
        assert_eq!(value["sha256"], report.sha256);
        assert_eq!(value["final_url"], "https://example.com/cat.png");
    }
}
