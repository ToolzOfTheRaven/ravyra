//! Minimal HTTP/1.1 over Arti `DataStream`s — the network edge of `internet`.
//!
//! pixy deliberately avoids a heavyweight HTTP stack here. Like the pi Tor
//! extensions did with curl, we hand-roll GET requests over Tor streams with
//! browser-like headers, manual redirect following, gzip decoding and hard
//! byte caps: the whole tool exists to keep the harness's only internet path
//! small, auditable and bounded.

use std::collections::HashMap;
use std::io::Read as _;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use arti_client::DataStream;
use arti_client::TorClient;
use flate2::read::GzDecoder;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};
use tor_rtcompat::PreferredRuntime;
use url::Url;

/// Hard cap on redirects followed before the fetch fails loudly.
const MAX_REDIRECTS: usize = 5;
/// A response head larger than this is hostile or broken — refuse to parse.
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Gzip of HTML rarely beats ~16:1; bound the compressed read by this much
/// of the decoded cap so a zip bomb can't run away.
const GZIP_RAW_MULTIPLIER: usize = 16;

/// A browser fingerprint: user agent plus the headers realistic browsers send.
pub struct Fingerprint {
    pub user_agent: &'static str,
    pub accept: &'static str,
    pub accept_language: &'static str,
}

/// Ported from the pi `tor-search.ts` cascade — rotate per host so one
/// fingerprint doesn't accumulate reputation across a whole session.
const FINGERPRINTS: &[Fingerprint] = &[
    Fingerprint {
        user_agent: "Mozilla/5.0 (X11; Linux x86_64; rv:139.0) Gecko/20100101 Firefox/139.0",
        accept: "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        accept_language: "en-US,en;q=0.9",
    },
    Fingerprint {
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/138.0.0.0 Safari/537.36",
        accept: "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
        accept_language: "en-US,en;q=0.9",
    },
    Fingerprint {
        user_agent: "Mozilla/5.0 (X11; Linux x86_64; rv:147.0) Gecko/20100101 Firefox/147.0",
        accept: "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        accept_language: "en-US,en;q=0.9",
    },
];

/// Picks a fingerprint deterministically from the host, so the same site
/// always sees the same browser within and across runs.
pub fn pick_fingerprint(host: &str) -> &'static Fingerprint {
    let hash = host.bytes().fold(0u32, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(u32::from(b))
    });
    &FINGERPRINTS[hash as usize % FINGERPRINTS.len()]
}

/// Bounds for one fetch: wall-clock budget and decoded-body byte cap.
pub struct FetchOptions {
    pub timeout: Duration,
    pub max_bytes: usize,
}

/// A completed response: status, headers, gzip-decoded body, final URL.
pub struct HttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    pub final_url: Url,
}

/// Fetches `url` through Tor: validates it, picks a fingerprint, enforces the
/// time budget, follows redirects and decodes gzip.
pub async fn fetch(
    client: &TorClient<PreferredRuntime>,
    url: Url,
    opts: &FetchOptions,
) -> Result<HttpResponse> {
    validate_url(&url)?;
    let fingerprint = pick_fingerprint(url.host_str().unwrap_or(""));
    match tokio::time::timeout(
        opts.timeout,
        fetch_with_redirects(client, url.clone(), opts, fingerprint),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => bail!(
            "fetch of {url} timed out after {} s — the target may be slow or the Tor \
             circuit still building; retry (the next attempt reuses the warm circuit) \
             or raise the timeout",
            opts.timeout.as_secs()
        ),
    }
}

/// Rejects anything outside the envelope: plain HTTP only for `.onion`
/// (there TLS termination is the hidden service's own choice), HTTPS for
/// everything else, no other schemes.
fn validate_url(url: &Url) -> Result<()> {
    match url.scheme() {
        "https" => Ok(()),
        "http" if url.host_str().is_some_and(|h| h.ends_with(".onion")) => Ok(()),
        "http" => bail!(
            "plain HTTP is only allowed for .onion addresses — everything else must \
             stay inside the TLS tunnel, so use the https:// version of this URL"
        ),
        other => bail!(
            "unsupported URL scheme '{other}' — only https (and http for .onion) are supported"
        ),
    }
}

/// Fetches `url`, following redirects up to [`MAX_REDIRECTS`] times.
async fn fetch_with_redirects(
    client: &TorClient<PreferredRuntime>,
    url: Url,
    opts: &FetchOptions,
    fingerprint: &Fingerprint,
) -> Result<HttpResponse> {
    let mut url = url;
    for _ in 0..=MAX_REDIRECTS {
        validate_url(&url)?;
        let (status, headers, body) = fetch_once(client, &url, opts, fingerprint)
            .await
            .with_context(|| format!("fetching {url} through Tor"))?;
        if !is_redirect(status) {
            return Ok(HttpResponse {
                status,
                headers,
                body,
                final_url: url,
            });
        }
        let location = headers
            .get("location")
            .context("redirect response without a Location header — cannot follow")?
            .clone();
        url = url
            .join(&location)
            .with_context(|| format!("resolving redirect target {location:?} from {url}"))?;
    }
    bail!("more than {MAX_REDIRECTS} redirects — giving up (the URL probably loops)")
}

/// One request over a fresh Tor stream: connect, (TLS), write, read head, read body.
async fn fetch_once(
    client: &TorClient<PreferredRuntime>,
    url: &Url,
    opts: &FetchOptions,
    fingerprint: &Fingerprint,
) -> Result<(u16, HashMap<String, String>, Vec<u8>)> {
    let host = url.host_str().context("URL has no host")?;
    let port = url
        .port_or_known_default()
        .with_context(|| format!("URL {url} has no usable port"))?;
    let stream = client
        .connect((host, port))
        .await
        .with_context(|| format!("opening a Tor stream to {host}:{port}"))?;
    // Pin the raw stream before the TLS wrapper: tokio-rustls requires
    // `IO: Unpin`, which `DataStream` does not promise, while `Pin<Box<_>>` always is.
    let plain = Box::pin(stream);
    if url.scheme() == "https" {
        let tls = tls_connect(host, plain).await?;
        exchange(Box::pin(tls), url, opts, fingerprint).await
    } else {
        exchange(plain, url, opts, fingerprint).await
    }
}

/// Drives one HTTP exchange on a pinned stream: request → head → body.
///
/// Generic over the stream so the TLS and plain branches each monomorphize
/// their own instantiation — a trait object cannot carry both `AsyncRead`
/// and `AsyncWrite` (two non-auto traits), and this avoids needing one.
async fn exchange<S>(
    stream: Pin<Box<S>>,
    url: &Url,
    opts: &FetchOptions,
    fingerprint: &Fingerprint,
) -> Result<(u16, HashMap<String, String>, Vec<u8>)>
where
    S: AsyncRead + AsyncWrite,
{
    // BufReader supplies `read_until` (AsyncBufReadExt). `Pin<Box<_>>` is
    // always Unpin, so the buffered reader is too, whatever S turns out to be.
    let mut reader = tokio::io::BufReader::new(stream);
    write_request(reader.get_mut(), url, fingerprint).await?;
    let (status, headers) = read_head(&mut reader).await?;
    let body = read_body(&mut reader, &headers, opts.max_bytes).await?;
    Ok((status, headers, body))
}

/// Wraps a pinned Tor stream in TLS against the Mozilla root set (webpki-roots).
async fn tls_connect(
    host: &str,
    stream: Pin<Box<DataStream>>,
) -> Result<tokio_rustls::client::TlsStream<Pin<Box<DataStream>>>> {
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| anyhow!("cannot build a TLS server name for {host:?}: {e}"))?;
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_config()));
    connector
        .connect(server_name, stream)
        .await
        .with_context(|| format!("TLS handshake with {host} failed"))
}

/// The rustls client config: Mozilla roots + ring, TLS 1.2/1.3, HTTP/1.1 only
/// (this module hand-rolls HTTP/1.1 and must not negotiate h2). Built once;
/// `ClientConfig` clones cheaply because everything inside is Arc'd.
#[allow(deprecated)] // ring is pixy's crypto provider; default_provider() is its only entry point.
fn tls_config() -> rustls::ClientConfig {
    static CONFIG: OnceLock<rustls::ClientConfig> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("ring supports the safe default protocol versions (TLS 1.2/1.3)")
            .with_root_certificates(roots)
            .with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            config
        })
        .clone()
}

/// Writes a browser-like GET (HTTP/1.1, `Connection: close` so the body ends
/// at EOF — no keep-alive bookkeeping).
async fn write_request<S>(stream: &mut Pin<Box<S>>, url: &Url, fp: &Fingerprint) -> Result<()>
where
    S: AsyncWrite,
{
    let host = url.host_str().context("URL has no host")?;
    let default_port = if url.scheme() == "https" { 443 } else { 80 };
    let host_header = match url.port() {
        Some(port) if port != default_port => format!("{host}:{port}"),
        _ => host.to_string(),
    };
    let target = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    let request = format!(
        "GET {target} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: {}\r\n\
         Accept: {}\r\n\
         Accept-Language: {}\r\n\
         Accept-Encoding: gzip\r\n\
         Connection: close\r\n\
         \r\n",
        fp.user_agent, fp.accept, fp.accept_language
    );
    stream
        .write_all(request.as_bytes())
        .await
        .context("writing the HTTP request")?;
    stream.flush().await.context("flushing the HTTP request")?;
    Ok(())
}

/// Reads head lines until the blank line, then parses status + headers.
async fn read_head<R>(stream: &mut R) -> Result<(u16, HashMap<String, String>)>
where
    R: AsyncBufRead + Unpin,
{
    let mut lines: Vec<String> = Vec::new();
    let mut head_bytes = 0usize;
    loop {
        let mut line = Vec::new();
        let read = stream
            .read_until(b'\n', &mut line)
            .await
            .context("reading the response head")?;
        if read == 0 {
            break;
        }
        head_bytes += line.len();
        if head_bytes > MAX_HEAD_BYTES {
            bail!(
                "response head exceeded {MAX_HEAD_BYTES} bytes — refusing to parse a head this large"
            );
        }
        let line = String::from_utf8_lossy(&line)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        let blank = line.is_empty();
        lines.push(line);
        if blank {
            break;
        }
    }
    let mut lines = lines.into_iter();
    let status_line = lines.next().context(
        "the connection closed before any HTTP response — the target may not speak HTTP on this port",
    )?;
    let status = parse_status(&status_line)?;
    let headers = parse_headers(lines);
    Ok((status, headers))
}

/// Parses the `HTTP/1.1 200 OK` line down to its status code.
fn parse_status(line: &str) -> Result<u16> {
    let mut parts = line.split_whitespace();
    let version = parts
        .next()
        .with_context(|| format!("empty status line in response: {line:?}"))?;
    if !version.starts_with("HTTP/") {
        bail!("not an HTTP response — first line is {line:?}");
    }
    parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .with_context(|| format!("malformed status line {line:?}"))
}

/// Parses `Key: Value` lines into a lowercase-keyed map (last one wins).
fn parse_headers(lines: impl Iterator<Item = String>) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    headers
}

/// True for the status codes that carry a `Location` to follow.
fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Reads the body (chunked or until EOF) under the byte cap, then gunzips if
/// the response said so.
async fn read_body<R>(
    stream: &mut R,
    headers: &HashMap<String, String>,
    max_bytes: usize,
) -> Result<Vec<u8>>
where
    R: AsyncBufRead + Unpin,
{
    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let gzip = headers
        .get("content-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"));
    let raw_limit = if gzip {
        max_bytes.saturating_mul(GZIP_RAW_MULTIPLIER)
    } else {
        max_bytes
    };
    let raw = if chunked {
        read_chunked(stream, raw_limit).await?
    } else {
        read_until_eof(stream, raw_limit).await?
    };
    if gzip {
        gunzip(&raw, max_bytes)
    } else {
        Ok(raw)
    }
}

/// Reads until the peer closes, failing loudly past `limit` bytes.
async fn read_until_eof<R>(stream: &mut R, limit: usize) -> Result<Vec<u8>>
where
    R: AsyncBufRead + Unpin,
{
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let read = stream
            .read(&mut buf)
            .await
            .context("reading the response body")?;
        if read == 0 {
            return Ok(out);
        }
        if out.len() + read > limit {
            bail!(
                "response body exceeds the {limit}-byte cap — narrow the target, or raise max_bytes"
            );
        }
        out.extend_from_slice(&buf[..read]);
    }
}

/// Reads a chunked transfer-encoded body, failing loudly past `limit` bytes.
async fn read_chunked<R>(stream: &mut R, limit: usize) -> Result<Vec<u8>>
where
    R: AsyncBufRead + Unpin,
{
    let mut out = Vec::new();
    loop {
        let mut size_line = Vec::new();
        stream
            .read_until(b'\n', &mut size_line)
            .await
            .context("reading a chunk size")?;
        let size_line = String::from_utf8_lossy(&size_line);
        let size_text = size_line.trim_end_matches(['\r', '\n']);
        let size_text = size_text.split(';').next().unwrap_or("").trim(); // drop chunk extensions
        let size = usize::from_str_radix(size_text, 16)
            .with_context(|| format!("malformed chunk size {size_text:?}"))?;
        if size == 0 {
            return Ok(out); // trailing chunk; trailers end at a blank line we ignore
        }
        if out.len() + size > limit {
            bail!(
                "response body exceeds the {limit}-byte cap — narrow the target, or raise max_bytes"
            );
        }
        let mut chunk = vec![0u8; size];
        stream
            .read_exact(&mut chunk)
            .await
            .context("reading chunk data")?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        stream
            .read_exact(&mut crlf)
            .await
            .context("reading chunk terminator")?;
    }
}

/// Gunzips `raw`, refusing output larger than `limit` decoded bytes.
fn gunzip(raw: &[u8], limit: usize) -> Result<Vec<u8>> {
    let decoder = GzDecoder::new(raw);
    let mut out = Vec::new();
    decoder
        .take(limit as u64 + 1)
        .read_to_end(&mut out)
        .context("gunzipping the response body")?;
    if out.len() > limit {
        bail!(
            "gunzipped body exceeds the {limit}-byte cap — narrow the target, or raise max_bytes"
        );
    }
    Ok(out)
}
