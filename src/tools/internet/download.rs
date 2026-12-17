//! The `download` action: fetch a file through Tor and save it to disk,
//! bounded by size and time. Ported from pi's `tor_file_downloader.ts` but
//! deliberately simpler — one embedded-Tor HTTP path, no Cloudflare bypass
//! circus (Tor exits are not browser-fingerprint-friendly anyway; the honest
//! answer is "this site blocks Tor" rather than impersonation theater).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use arti_client::TorClient;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tor_rtcompat::PreferredRuntime;
use url::Url;

use super::http::{self, FetchOptions};
use crate::tools::ToolContext;

/// Default download cap (100 MB) — large enough for real files, small enough
/// to not fill a disk by accident.
pub const DEFAULT_MAX_BYTES: usize = 100 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

pub struct DownloadReport {
    pub path: PathBuf,
    pub bytes: usize,
    pub content_type: String,
    pub status: u16,
    pub final_url: String,
}

/// Download `url` through Tor and write it to `out_path`.
pub async fn download(
    client: &TorClient<PreferredRuntime>,
    url: Url,
    out_path: &Path,
    timeout_secs: u64,
    max_bytes: usize,
) -> Result<DownloadReport> {
    let opts = FetchOptions {
        timeout: std::time::Duration::from_secs(timeout_secs),
        max_bytes,
    };
    let response = http::fetch(client, url, &opts).await?;
    if response.status >= 400 {
        bail!(
            "download failed with HTTP {} from {} — the server refused the request",
            response.status,
            response.final_url
        );
    }
    let content_type = response
        .headers
        .get("content-type")
        .cloned()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let bytes = response.body.len();

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("creating download directory {}", parent.display()))?;
        }
    }
    // Atomic-ish write: write to temp then rename.
    let tmp = sibling_tmp(out_path);
    let mut f = tokio::fs::File::create(&tmp)
        .await
        .with_context(|| format!("creating {}", tmp.display()))?;
    f.write_all(&response.body)
        .await
        .with_context(|| format!("writing {}", tmp.display()))?;
    f.flush().await.ok();
    drop(f);
    tokio::fs::rename(&tmp, out_path)
        .await
        .with_context(|| format!("moving download into place at {}", out_path.display()))?;

    Ok(DownloadReport {
        path: out_path.to_path_buf(),
        bytes,
        content_type,
        status: response.status,
        final_url: response.final_url.to_string(),
    })
}

fn sibling_tmp(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    path.with_file_name(format!(".{name}.part-{}", std::process::id()))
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

/// Resolve the output path: explicit `filename` arg wins, else derive from URL.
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
    let name = match filename {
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
            sanitize_filename(raw)
        }
        _ => filename_from_url(url, content_type),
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
        "final_url": report.final_url,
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
}
