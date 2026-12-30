//! Minimal HTTP/1.1 over Arti `DataStream`s — the network edge of `internet`.
//!
//! ravyra deliberately avoids a heavyweight HTTP stack here. Like the pi Tor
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

use anyhow::{Context, Result, anyhow, bail};
use arti_client::DataStream;
use arti_client::TorClient;
use flate2::read::GzDecoder;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};
use tor_rtcompat::PreferredRuntime;
use url::Url;

// M12: the redirect budget, head cap, gzip multiplier and status verdicts are
// shared with the reqwest stack through `crate::net`, so the two transports
// cannot drift apart on policy. Only the transport itself stays here.
use crate::net::{
    MAX_HEAD_BYTES, MAX_REDIRECTS, StatusVerdict, classify_status, compressed_body_limit,
    is_redirect, redact_userinfo,
};

/// What a failed request tells us about *where* it died.
///
/// The retry layer needs this distinction. A request that fell over on the way
/// through the network is worth carrying again on a different circuit; one the
/// target refused, or that the caller described wrongly, fails identically no
/// matter which exit delivers it — and burning two more circuits on it only
/// makes the tool feel slow while hiding the real message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The path failed: the stream never opened, the circuit timed out while
    /// building, or the relay hung up mid-exchange.
    Path,
    /// The exit answered 5xx — that specific relay is broken or overloaded. A
    /// 429 is deliberately *not* here: the target was healthy enough to answer
    /// and asked us to slow down, which is its decision to make (phase 4).
    Exit,
    /// The target refused the request or the request itself was malformed.
    Target,
}

impl FailureKind {
    /// Whether a different circuit could plausibly produce a different answer.
    pub fn is_retryable(self) -> bool {
        matches!(self, FailureKind::Path | FailureKind::Exit)
    }

    /// Short label for logs and tool results.
    pub fn label(self) -> &'static str {
        match self {
            FailureKind::Path => "the Tor path failed",
            FailureKind::Exit => "the Tor exit failed",
            FailureKind::Target => "the target refused us",
        }
    }
}

/// A failure carrying its [`FailureKind`], so the retry layer can decide from a
/// typed field instead of pattern-matching an error message.
#[derive(Debug)]
pub struct ClassifiedFailure {
    pub kind: FailureKind,
    pub detail: String,
}

impl std::fmt::Display for ClassifiedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for ClassifiedFailure {}

/// Reads the [`FailureKind`] attached to an error, if any.
///
/// An unmarked error counts as [`FailureKind::Path`]: anything refused by the
/// target arrives as a *response* rather than an error, so an error reaching
/// here almost always means the network path gave out underneath us.
pub fn classify(error: &anyhow::Error) -> FailureKind {
    error
        .downcast_ref::<ClassifiedFailure>()
        .map_or(FailureKind::Path, |failure| failure.kind)
}

/// The identity this client presents: one user agent, never rotated.
///
/// The string is a headless-Chrome fingerprint, chosen over the app name so a
/// site that answers `ravyra/…` with a 403 answers a browser-shaped agent
/// instead.
///
/// That reverses the policy that stood here before — one honest agent, never a
/// browser it is not — and the argument is kept on the record rather than
/// deleted, because it is still true and someone should be able to read what it
/// cost: a browser-shaped UA is bot-detection evasion, it makes a site's block
/// of us indistinguishable from its block of a real browser, and the repo URL
/// that made a block actionable went away with the app name. The policy changed
/// by decision, not by accident.
///
/// What did *not* change is the rotation. The code before this cycled three
/// fake Firefox/Chrome fingerprints per host "so one fingerprint doesn't
/// accumulate reputation"; that stays out, and one identity stays pinned on the
/// bytes that leave the process.
pub const FINGERPRINT: Fingerprint = Fingerprint {
    user_agent: concat!(
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) ",
        "HeadlessChrome/120.0.0.0 Safari/537.36"
    ),
    accept: "*/*",
    accept_language: "en",
};

/// The headers a request carries. One identity, stated plainly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    pub user_agent: &'static str,
    pub accept: &'static str,
    pub accept_language: &'static str,
}

impl Fingerprint {
    /// The product token a robots.txt `User-agent:` group names.
    ///
    /// Deliberately *not* derived from [`Fingerprint::user_agent`], and the two
    /// no longer agree: the wire carries a browser string while robots matching
    /// stays on our own name. That is the safe direction to be wrong in —
    /// honouring rules written for `ravyra` can only apply more restrictions
    /// than we are obliged to — whereas matching on browser tokens would let a
    /// site's `User-agent: Chrome` rules pass straight by unnoticed.
    pub fn agent_token(self) -> &'static str {
        "ravyra"
    }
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
    let echo = redacted(&url);
    match tokio::time::timeout(
        opts.timeout,
        fetch_with_redirects(client, url.clone(), opts),
    )
    .await
    {
        Ok(result) => result,
        // A timeout is the classic symptom of a circuit that never finished
        // building or an exit that went dark, so it is tagged as a path failure
        // and the caller may retry it somewhere else in the network.
        Err(_) => Err(anyhow::Error::new(ClassifiedFailure {
            kind: FailureKind::Path,
            detail: format!(
                "fetch of {echo} timed out after {} s — the target may be slow or the Tor \
                 circuit still building; the retry uses a fresh circuit, or raise the timeout",
                opts.timeout.as_secs()
            ),
        })),
    }
}

/// Rejects anything outside the envelope: plain HTTP only for `.onion`
/// (there TLS termination is the hidden service's own choice), HTTPS for
/// everything else, no other schemes.
fn validate_url(url: &Url) -> Result<()> {
    // A `Location` header can introduce credentials part-way through a redirect
    // chain, so this guard belongs at the wire as well as at the tool entry point.
    if !url.username().is_empty() || url.password().is_some() {
        bail!(
            "URL {} carries user:password credentials, which are never put on the \
             wire — they would not authenticate, and echoing them would write the \
             secret into the session transcript. Follow the plain URL instead.",
            redact_userinfo(url.as_str())
        );
    }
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

/// The URL as it is safe to print.
///
/// Every message in this module becomes an error string, and error strings land
/// in the tool result and the append-only transcript. A `?api_key=` URL is a
/// legitimate target, so it reaches this layer with its secret intact — a
/// redactor sitting only at the tool's entry point would leave the same secret on
/// disk through the first failure that happens to mention the URL.
fn redacted(url: &Url) -> String {
    crate::net::redact_url(url.as_str())
}

/// Fetches `url`, following redirects up to [`MAX_REDIRECTS`] times.
async fn fetch_with_redirects(
    client: &TorClient<PreferredRuntime>,
    url: Url,
    opts: &FetchOptions,
) -> Result<HttpResponse> {
    let mut url = url;
    for _ in 0..=MAX_REDIRECTS {
        validate_url(&url)?;
        let (status, headers, body) = fetch_once(client, &url, opts)
            .await
            .with_context(|| format!("fetching {} through Tor", redacted(&url)))?;
        if !is_redirect(status) {
            // Tag the failure where we still know the URL and the status, so
            // the retry layer can tell a broken exit from a target that simply
            // means no. Both arrive as a response, so without this tag the
            // caller would have to guess from the error string. The verdict
            // itself comes from the shared rule (M12).
            verdict_or_error(status, &url)?;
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
        url = url.join(&location).with_context(|| {
            format!(
                "resolving redirect target {location:?} from {}",
                redacted(&url)
            )
        })?;
    }
    bail!("more than {MAX_REDIRECTS} redirects — giving up (the URL probably loops)")
}

/// Turn a non-redirect status into `Ok(())`, or into the classified failure.
///
/// Shared by the buffered and the streamed path so the two cannot drift on
/// whose fault a bad status is. The retry layer reads [`FailureKind`], and a
/// divergence would mean one transport retrying what the other refuses.
fn verdict_or_error(status: u16, url: &Url) -> Result<()> {
    // Every message here becomes an error string, and error strings land in the
    // tool result and the append-only transcript — so the URL is redacted on the
    // way out, not just at the tool's entry point.
    let echo = redacted(url);
    match classify_status(status) {
        StatusVerdict::Endpoint => Err(anyhow::Error::new(ClassifiedFailure {
            kind: FailureKind::Exit,
            detail: format!(
                "HTTP {status} from {echo} — the Tor exit {}; a retry may land on a \
                 different one",
                StatusVerdict::Endpoint.phrase()
            ),
        })),
        // A 429 is the target speaking, not a broken relay: it is healthy enough
        // to answer and has asked us to slow down. Retrying on a fresh circuit
        // would answer that request louder from a different address, which is
        // precisely the circumvention phase 4 exists to remove — so this stops.
        StatusVerdict::RateLimited => Err(anyhow::Error::new(ClassifiedFailure {
            kind: FailureKind::Target,
            detail: format!(
                "HTTP 429 from {echo} — {phrase}, and ravyra stops here rather than \
                 asking again on a new circuit; wait it out, or ask the site owner for \
                 access",
                phrase = StatusVerdict::RateLimited.phrase()
            ),
        })),
        StatusVerdict::Refused => Err(anyhow::Error::new(ClassifiedFailure {
            kind: FailureKind::Target,
            detail: format!(
                "HTTP {status} from {echo} — {phrase}; retrying on another circuit \
                 would not change its answer",
                phrase = StatusVerdict::Refused.phrase()
            ),
        })),
        StatusVerdict::Success => Ok(()),
    }
}

/// Read buffer for a streamed body: big enough to keep syscalls rare, small
/// enough that resident memory is a constant instead of the file's size.
const STREAM_CHUNK: usize = 64 * 1024;

/// Everything [`HttpResponse`] carries except the body, which went to disk.
pub struct StreamedResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub final_url: Url,
    /// Decoded bytes that reached the file.
    pub bytes: usize,
}

/// Fetches `url` and streams the body straight into `file`, following redirects.
///
/// `download` used to buffer the whole body before writing it, so a 500 MB
/// download cost 500 MB of resident memory for no reason. Streaming bounds that
/// to one read buffer. A gzipped response falls back to the buffered path:
/// decoding it incrementally needs a synchronous writer over an async file, and
/// compressed downloads are rare next to the binaries and archives this exists
/// for.
pub async fn fetch_to_file(
    client: &TorClient<PreferredRuntime>,
    url: Url,
    opts: &FetchOptions,
    file: &mut tokio::fs::File,
) -> Result<StreamedResponse> {
    validate_url(&url)?;
    let echo = redacted(&url);
    match tokio::time::timeout(
        opts.timeout,
        fetch_to_file_with_redirects(client, url.clone(), opts, file),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(anyhow::Error::new(ClassifiedFailure {
            kind: FailureKind::Path,
            detail: format!(
                "download of {echo} timed out after {} s — the target may be slow or the \
                 Tor circuit still building; the retry uses a fresh circuit, or raise the timeout",
                opts.timeout.as_secs()
            ),
        })),
    }
}

/// Follows redirects while streaming, writing only the final response's body.
async fn fetch_to_file_with_redirects(
    client: &TorClient<PreferredRuntime>,
    url: Url,
    opts: &FetchOptions,
    file: &mut tokio::fs::File,
) -> Result<StreamedResponse> {
    let mut url = url;
    for _ in 0..=MAX_REDIRECTS {
        validate_url(&url)?;
        let (status, headers, bytes) = fetch_to_file_once(client, &url, opts, file)
            .await
            .with_context(|| format!("fetching {} through Tor", redacted(&url)))?;
        if !is_redirect(status) {
            verdict_or_error(status, &url)?;
            return Ok(StreamedResponse {
                status,
                headers,
                final_url: url,
                bytes,
            });
        }
        let location = headers
            .get("location")
            .context("redirect response without a Location header — cannot follow")?
            .clone();
        url = url.join(&location).with_context(|| {
            format!(
                "resolving redirect target {location:?} from {}",
                redacted(&url)
            )
        })?;
    }
    bail!("more than {MAX_REDIRECTS} redirects — giving up (the URL probably loops)")
}

/// One streamed request: connect, (TLS), write, read head, stream the body.
async fn fetch_to_file_once(
    client: &TorClient<PreferredRuntime>,
    url: &Url,
    opts: &FetchOptions,
    file: &mut tokio::fs::File,
) -> Result<(u16, HashMap<String, String>, usize)> {
    let host = url.host_str().context("URL has no host")?;
    let port = url
        .port_or_known_default()
        .with_context(|| format!("URL {} has no usable port", redacted(url)))?;
    let stream = client
        .connect((host, port))
        .await
        .with_context(|| format!("opening a Tor stream to {host}:{port}"))?;
    let plain = Box::pin(stream);
    if url.scheme() == "https" {
        let tls = tls_connect(host, plain).await?;
        exchange_to_file(Box::pin(tls), url, opts, file).await
    } else {
        exchange_to_file(plain, url, opts, file).await
    }
}

/// Drives one streamed exchange: request → head → body into `file`.
async fn exchange_to_file<S>(
    stream: Pin<Box<S>>,
    url: &Url,
    opts: &FetchOptions,
    file: &mut tokio::fs::File,
) -> Result<(u16, HashMap<String, String>, usize)>
where
    S: AsyncRead + AsyncWrite,
{
    let mut reader = tokio::io::BufReader::new(stream);
    write_request(reader.get_mut(), url).await?;
    let (status, headers) = read_head(&mut reader).await?;
    let gzip = headers
        .get("content-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"));
    if gzip {
        // Buffered fallback — see `fetch_to_file`.
        let body = read_body(&mut reader, &headers, opts.max_bytes, status, url).await?;
        let bytes = body.len();
        file.write_all(&body)
            .await
            .context("writing the response body")?;
        return Ok((status, headers, bytes));
    }
    let bytes = stream_body(
        &mut reader,
        headers.get("transfer-encoding").map(String::as_str),
        file,
        opts.max_bytes,
    )
    .await?;
    // The streamed path never buffers, so nothing downstream can verify the
    // promise — it is checked here, on the raw count. Chunked responses return
    // `None` from `promised_body_len` and skip this.
    reject_short_body(promised_body_len(status, &headers), bytes, url)?;
    Ok((status, headers, bytes))
}

/// Streams a body (chunked or until EOF) into `file` under the byte cap.
///
/// The cap is checked by subtraction, never by addition: `written + read` would
/// wrap for a cap near `usize::MAX` and hand the check a number that passed.
async fn stream_body<R>(
    stream: &mut R,
    transfer_encoding: Option<&str>,
    file: &mut tokio::fs::File,
    limit: usize,
) -> Result<usize>
where
    R: AsyncBufRead + Unpin,
{
    let chunked = transfer_encoding.is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let mut written = 0usize;
    let mut buf = [0u8; STREAM_CHUNK];
    if chunked {
        loop {
            let size = read_chunk_size(stream).await?;
            if size == 0 {
                return Ok(written); // trailing chunk; trailers end at a blank line we ignore
            }
            if size > limit.saturating_sub(written) {
                bail!(
                    "response body exceeds the {limit}-byte cap — narrow the target, \
                     or raise max_bytes"
                );
            }
            let mut remaining = size;
            while remaining > 0 {
                let want = remaining.min(buf.len());
                stream
                    .read_exact(&mut buf[..want])
                    .await
                    .context("reading chunk data")?;
                file.write_all(&buf[..want])
                    .await
                    .context("writing the response body")?;
                written += want;
                remaining -= want;
            }
            let mut crlf = [0u8; 2];
            stream
                .read_exact(&mut crlf)
                .await
                .context("reading chunk terminator")?;
        }
    } else {
        loop {
            let read = stream
                .read(&mut buf)
                .await
                .context("reading the response body")?;
            if read == 0 {
                return Ok(written);
            }
            if read > limit.saturating_sub(written) {
                bail!(
                    "response body exceeds the {limit}-byte cap — narrow the target, \
                     or raise max_bytes"
                );
            }
            file.write_all(&buf[..read])
                .await
                .context("writing the response body")?;
            written += read;
        }
    }
}

/// One request over a fresh Tor stream: connect, (TLS), write, read head, read body.
async fn fetch_once(
    client: &TorClient<PreferredRuntime>,
    url: &Url,
    opts: &FetchOptions,
) -> Result<(u16, HashMap<String, String>, Vec<u8>)> {
    let host = url.host_str().context("URL has no host")?;
    let port = url
        .port_or_known_default()
        .with_context(|| format!("URL {} has no usable port", redacted(url)))?;
    let stream = client
        .connect((host, port))
        .await
        .with_context(|| format!("opening a Tor stream to {host}:{port}"))?;
    // Pin the raw stream before the TLS wrapper: tokio-rustls requires
    // `IO: Unpin`, which `DataStream` does not promise, while `Pin<Box<_>>` always is.
    let plain = Box::pin(stream);
    if url.scheme() == "https" {
        let tls = tls_connect(host, plain).await?;
        exchange(Box::pin(tls), url, opts).await
    } else {
        exchange(plain, url, opts).await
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
) -> Result<(u16, HashMap<String, String>, Vec<u8>)>
where
    S: AsyncRead + AsyncWrite,
{
    // BufReader supplies `read_until` (AsyncBufReadExt). `Pin<Box<_>>` is
    // always Unpin, so the buffered reader is too, whatever S turns out to be.
    let mut reader = tokio::io::BufReader::new(stream);
    write_request(reader.get_mut(), url).await?;
    let (status, headers) = read_head(&mut reader).await?;
    let body = read_body(&mut reader, &headers, opts.max_bytes, status, url).await?;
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
#[allow(deprecated)] // ring is ravyra's crypto provider; default_provider() is its only entry point.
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

/// Writes a GET (HTTP/1.1, `Connection: close` so the body ends at EOF — no
/// keep-alive bookkeeping) under [`FINGERPRINT`]'s user agent.
async fn write_request<S>(stream: &mut Pin<Box<S>>, url: &Url) -> Result<()>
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
        FINGERPRINT.user_agent, FINGERPRINT.accept, FINGERPRINT.accept_language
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
    // Bound what we are willing to *buffer*, not merely what we will parse.
    // `read_until` grows its Vec until it sees a newline, so checking the
    // running total only after the fact let a peer stream gigabytes inside one
    // unterminated line and exhaust memory before MAX_HEAD_BYTES ever fired.
    // Taking one byte past the cap keeps the "too large" verdict distinguishable
    // from a head that happens to end exactly at it.
    let mut head = (&mut *stream).take(MAX_HEAD_BYTES as u64 + 1);
    let mut lines: Vec<String> = Vec::new();
    let mut head_bytes = 0usize;
    loop {
        let mut line = Vec::new();
        let read = head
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

/// The body length the head promised, when it promised one.
///
/// `None` means there is nothing to verify against, for three reasons that must
/// stay distinct:
///
/// - **Chunked.** The framing carries its own terminator, and RFC 9110 says to
///   ignore a `Content-Length` on a chunked response anyway. Policing a
///   mismatch there would reject servers that are merely sloppy.
/// - **204 / 304 / 1xx.** These carry no body by definition. A 304 in
///   particular echoes the `Content-Length` of the entity it refers to, so
///   reading that as a promise would refuse every conditional request we make.
/// - **Absent or unparseable.** No promise was made, so none can be broken.
///   An unparseable value is skipped rather than rejected: failing a download
///   outright over a header quirk is worse than an unverifiable body.
fn promised_body_len(status: u16, headers: &HashMap<String, String>) -> Option<usize> {
    if status == 204 || status == 304 || status / 100 == 1 {
        return None;
    }
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        return None;
    }
    headers.get("content-length")?.trim().parse().ok()
}

/// Fails when fewer bytes arrived than the head promised.
///
/// EOF is *not* proof of a complete body. A circuit that dies mid-transfer, or
/// an exit that hangs up early, ends the stream exactly the way a finished
/// download does — `read` returns 0 — so the count alone cannot tell the two
/// apart. Without this check a half-written file was renamed into place, hashed
/// and reported as a success: silent corruption, and the kind that surfaces
/// weeks later when an archive refuses to unpack.
///
/// The count compared is always the *raw* one. Under gzip, `Content-Length`
/// describes the compressed bytes, so checking the decoded length would compare
/// two different things and reject healthy responses.
fn reject_short_body(expected: Option<usize>, written: usize, url: &Url) -> Result<()> {
    if let Some(want) = expected
        && written < want
    {
        bail!(
            "the body ended after {written} of the {want} bytes {} promised — the \
             connection closed early, so what landed is incomplete; a retry uses a \
             fresh circuit, or the target is cutting transfers short on purpose",
            redacted(url)
        );
    }
    Ok(())
}

/// Reads the body (chunked or until EOF) under the byte cap, then gunzips if
/// the response said so.
///
/// `status` and `url` serve the completeness check, not the parsing: the raw
/// length has to be verified before decoding, which only happens in here.
async fn read_body<R>(
    stream: &mut R,
    headers: &HashMap<String, String>,
    max_bytes: usize,
    status: u16,
    url: &Url,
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
    let raw_limit = compressed_body_limit(max_bytes, gzip);
    let raw = if chunked {
        read_chunked(stream, raw_limit).await?
    } else {
        read_until_eof(stream, raw_limit).await?
    };
    reject_short_body(promised_body_len(status, headers), raw.len(), url)?;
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
        // Subtraction, not addition: see the note in `read_chunked`. `limit`
        // comes from `max_bytes`, which a caller can set near `usize::MAX`,
        // and `out.len() + read` would wrap past the check.
        if read > limit.saturating_sub(out.len()) {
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
        let size = read_chunk_size(stream).await?;
        if size == 0 {
            return Ok(out); // trailing chunk; trailers end at a blank line we ignore
        }
        // `size` is whatever the peer wrote in the chunk header, up to
        // `usize::MAX`. Adding it to `out.len()` wrapped in release builds and
        // passed the check, and the `vec![0u8; size]` below then asked the
        // allocator for exabytes and aborted the process. Subtracting instead
        // cannot overflow, so a hostile header is a clean error.
        if size > limit.saturating_sub(out.len()) {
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

/// Reads one chunk-size line and parses it, dropping chunk extensions.
async fn read_chunk_size<R>(stream: &mut R) -> Result<usize>
where
    R: AsyncBufRead + Unpin,
{
    let mut size_line = Vec::new();
    stream
        .read_until(b'\n', &mut size_line)
        .await
        .context("reading a chunk size")?;
    let size_line = String::from_utf8_lossy(&size_line);
    let size_text = size_line.trim_end_matches(['\r', '\n']);
    let size_text = size_text.split(';').next().unwrap_or("").trim();
    usize::from_str_radix(size_text, 16)
        .with_context(|| format!("malformed chunk size {size_text:?}"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    /// M12: this stack must read the *shared* redirect budget, not a private
    /// copy. If the shared number changes, this test's expectation travels with
    /// it — a hard-coded 5 here would silently pin the old policy.
    #[test]
    fn the_redirect_budget_comes_from_the_shared_policy() {
        assert_eq!(MAX_REDIRECTS, crate::net::MAX_REDIRECTS);
    }

    #[test]
    fn exit_failures_are_retryable_on_another_circuit() {
        assert!(FailureKind::Path.is_retryable());
        assert!(FailureKind::Exit.is_retryable());
    }

    #[test]
    fn target_refusals_are_not_retried() {
        assert!(!FailureKind::Target.is_retryable());
    }

    #[test]
    fn unmarked_errors_count_as_path_failures() {
        let err = anyhow!("stream to github.com:443 hung up");
        assert_eq!(classify(&err), FailureKind::Path);
    }

    #[test]
    fn a_tagged_failure_keeps_its_kind() {
        let err = anyhow::Error::new(ClassifiedFailure {
            kind: FailureKind::Target,
            detail: "HTTP 403 from example.com".into(),
        });
        assert_eq!(classify(&err), FailureKind::Target);
        assert_eq!(classify(&err).label(), "the target refused us");
    }

    /// Phase 4: a broken relay or exit blames the exit and is worth another
    /// circuit. A rate limit does not — the target is healthy and has asked us
    /// to stop, so it is classified as the target's decision.
    #[test]
    fn a_broken_exit_blames_the_exit_but_a_rate_limit_blames_the_target() {
        assert_eq!(classify_status(500), StatusVerdict::Endpoint);
        assert_eq!(classify_status(503), StatusVerdict::Endpoint);
        assert_eq!(classify_status(429), StatusVerdict::RateLimited);
        assert_eq!(classify_status(403), StatusVerdict::Refused);
        assert_eq!(classify_status(404), StatusVerdict::Refused);
        assert_eq!(classify_status(200), StatusVerdict::Success);
    }

    /// The user agent is pinned to the exact string, not merely "browser-ish".
    ///
    /// This test used to assert the opposite — that the agent names ravyra and
    /// carries no browser token at all. The policy reversed by decision, so what
    /// it now guards is the other half of the property that mattered: the string
    /// is *exact* and *stable*. A UA that drifts (a version bump, a reflowed
    /// `concat!`) changes what every fetch presents, and that deserves to fail
    /// loudly rather than quietly.
    #[test]
    fn the_user_agent_is_the_exact_string_we_agreed_on() {
        assert_eq!(
            FINGERPRINT.user_agent,
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
             HeadlessChrome/120.0.0.0 Safari/537.36"
        );
    }

    /// The robots token stays `ravyra` even though the wire says Chrome.
    ///
    /// Pinned because the two are now free to disagree, and nothing but this
    /// test notices if someone "helpfully" derives one from the other. Honouring
    /// rules written for our own name is the conservative direction; matching on
    /// browser tokens would silently drop a site's `User-agent: Chrome` rules.
    #[test]
    fn the_robots_token_is_our_name_not_the_browser_string() {
        assert_eq!(FINGERPRINT.agent_token(), "ravyra");
        assert!(
            !FINGERPRINT.user_agent.contains(FINGERPRINT.agent_token()),
            "the UA carries the robots token, so this test no longer proves they \
             are independent — if that is now intended, delete the test"
        );
    }

    /// The wire-level guard: a redirect can hand us credentials the caller never
    /// typed, and this is the last point that can refuse them before the request
    /// goes out.
    ///
    /// The password is a token that cannot occur in prose. An earlier version
    /// asserted `!err.contains("secret")` and failed against this very message,
    /// which explains that echoing credentials "would write the secret into the
    /// session transcript" — a leak check has to test for the secret itself.
    #[test]
    fn a_url_with_credentials_is_refused_at_the_wire() {
        const PASSWORD: &str = "Zz9qX7pLmR2v";
        let err =
            validate_url(&Url::parse(&format!("https://demo:{PASSWORD}@example.com/")).unwrap())
                .unwrap_err()
                .to_string();
        assert!(err.contains("never put on the wire"), "got: {err}");
        assert!(
            !err.contains(PASSWORD),
            "the password leaked into the error: {err}"
        );
        // The marker replaces the credentials, and the host still names the target.
        assert!(err.contains("[redacted]@example.com"), "got: {err}");
    }

    /// A URL without credentials must still pass this guard untouched, or every
    /// fetch would be refused.
    #[test]
    fn a_plain_url_passes_the_credential_guard() {
        assert!(validate_url(&Url::parse("https://example.com/").unwrap()).is_ok());
        assert!(
            validate_url(
                &Url::parse("http://ravyraoniontest00000000000000000000000000000000000000.onion/")
                    .unwrap()
            )
            .is_ok()
        );
    }

    /// Writes a request to one half of an in-memory duplex pipe and hands back
    /// the bytes that came out the other end — the actual wire text, with no
    /// socket and no unstable `Pin` API.
    async fn wire_text(url: &Url) -> String {
        let (sink, mut source) = tokio::io::duplex(4096);
        let mut pinned = Box::pin(sink);
        write_request(&mut pinned, url).await.unwrap();
        // Closing the write half is what lets the reader reach EOF instead of
        // blocking forever on a pipe that is merely quiet.
        drop(pinned);
        let mut wire = String::new();
        source.read_to_string(&mut wire).await.unwrap();
        wire
    }

    /// The identity that actually leaves the process, asserted on the wire.
    ///
    /// A test on `FINGERPRINT.user_agent` only proves a constant exists; this
    /// proves the constant is the thing that gets *written*. It used to assert
    /// the opposite — that the wire named ravyra and carried no browser token —
    /// which is the policy this reversed. The property worth keeping is the
    /// structural one: exactly one `User-Agent` line, holding exactly the
    /// configured string, and no credentials anywhere in the request.
    #[tokio::test]
    async fn the_wire_request_carries_one_identity_and_no_credentials() {
        let url = Url::parse("https://example.com/a/b?q=rust").unwrap();
        let wire = wire_text(&url).await;
        let mut lines = wire.lines();
        assert_eq!(lines.next(), Some("GET /a/b?q=rust HTTP/1.1"));
        assert_eq!(lines.next(), Some("Host: example.com"));
        let ua = lines.find(|l| l.starts_with("User-Agent: ")).unwrap();
        assert_eq!(
            ua,
            format!("User-Agent: {}", FINGERPRINT.user_agent),
            "the wire does not carry the configured agent: {ua}"
        );
        // One identity, one UA line — rotation would mean several or a per-host cache.
        // Counted over the whole text: `lines` was already advanced past the UA
        // by the `find` above, so filtering it again would count the remainder.
        assert_eq!(
            wire.lines()
                .filter(|l| l.starts_with("User-Agent: "))
                .count(),
            1,
            "more than one identity went out: {wire}"
        );
    }

    /// The userinfo never reaches the wire — the fact that makes the refusal in
    /// `parse_url` a real protection rather than a message. `write_request` sends
    /// only the Host header and the target, so credentials would be inert *and* leaked.
    #[tokio::test]
    async fn credentials_are_not_ever_written_to_the_wire() {
        const PASSWORD: &str = "Zz9qX7pLmR2v";
        let url = Url::parse(&format!("https://demo:{PASSWORD}@example.com/")).unwrap();
        let wire = wire_text(&url).await;
        assert!(
            !wire.contains(PASSWORD),
            "the password went on the wire: {wire}"
        );
        assert!(
            !wire.contains("demo"),
            "the username went on the wire: {wire}"
        );
        assert!(wire.contains("Host: example.com"), "got: {wire}");
    }

    /// Phase 4, on the classified failure the retry layer actually reads: a 429
    /// is the target's decision, so it is not retryable and does not buy a fresh
    /// circuit to answer the same request louder.
    #[test]
    fn a_rate_limit_is_blamed_on_the_target_and_is_not_retried() {
        let url = Url::parse("https://example.com/").unwrap();
        let error = verdict_or_error(429, &url).expect_err("a 429 must stop");
        let failure = error
            .downcast_ref::<ClassifiedFailure>()
            .expect("the failure must be tagged");
        assert_eq!(failure.kind, FailureKind::Target);
        assert!(
            !failure.kind.is_retryable(),
            "a 429 must not buy a fresh circuit"
        );
        assert!(
            failure.detail.contains("stops here rather than"),
            "the remedy does not say we stopped: {}",
            failure.detail
        );
    }

    /// The other side of phase 4: a 5xx is genuinely the exit's fault and stays
    /// retryable, or the fix would have cost us every transient relay failure.
    #[test]
    fn a_broken_exit_still_buys_a_fresh_circuit() {
        let url = Url::parse("https://example.com/").unwrap();
        let error = verdict_or_error(503, &url).expect_err("a 503 must fail");
        let failure = error
            .downcast_ref::<ClassifiedFailure>()
            .expect("the failure must be tagged");
        assert_eq!(failure.kind, FailureKind::Exit);
        assert!(failure.kind.is_retryable());
    }

    /// The status messages echo the URL into the tool result and the transcript,
    /// so they redact it too — a redactor that only guards the entry point leaves
    /// the same secret on disk via the error path.
    #[test]
    fn the_status_error_redacts_the_url_it_echoes() {
        const KEY: &str = "Zz9qX7pLmR2v";
        let url = Url::parse(&format!("https://api.example.com/?api_key={KEY}")).unwrap();
        let err = verdict_or_error(403, &url).unwrap_err().to_string();
        assert!(!err.contains(KEY), "the key leaked into the error: {err}");
        assert!(err.contains("api_key=[redacted]"), "got: {err}");
        assert!(err.contains("api.example.com"), "lost the host: {err}");
    }

    /// No message in this module interpolates a raw URL.
    ///
    /// A source-level guard, on purpose. The leak is not reachable from a unit
    /// test — it lives in the `.context(...)` strings of a fetch that needs a
    /// live Tor client — so the rule is asserted where it can actually be seen:
    /// eight sites were echoing `{url}` into the transcript before this existed,
    /// and a ninth is one careless commit away. Revert any of them and this goes
    /// red, which is the only reason it is worth having.
    ///
    /// `include_str!` resolves relative to this file, so naming the file itself
    /// is the portable way to read our own source.
    #[test]
    fn no_message_in_this_module_interpolates_a_raw_url() {
        let source = include_str!("http.rs");
        let offenders: Vec<&str> = source
            .lines()
            .filter(|line| {
                // Strip trailing comments: prose about a URL is not a leak.
                let code = line.split("//").next().unwrap_or(line);
                let builds_a_message = code.contains("format!(")
                    || code.contains("bail!(")
                    || code.contains("anyhow!(");
                builds_a_message && (code.contains("{url}") || code.contains("{url:?}"))
            })
            .map(str::trim)
            .collect();
        assert!(
            offenders.is_empty(),
            "these messages echo a raw URL into the transcript, secret and all:\n{}",
            offenders.join("\n")
        );
    }

    /// The other half of the same coin: `redacted` must leave an ordinary URL
    /// byte-identical. A redactor that mangled `?q=rust` would be worse than
    /// none, because it looks like coverage while destroying the useful part of
    /// every log line.
    #[test]
    fn redacted_leaves_an_ordinary_url_untouched() {
        let plain = Url::parse("https://example.com/a/b?q=rust&page=3").unwrap();
        assert_eq!(redacted(&plain), plain.as_str());
    }

    /// The gzip ceiling is the shared one, so this stack cannot quietly allow a
    /// looser zip-bomb bound than the policy states.
    #[test]
    fn the_gzip_ceiling_comes_from_the_shared_policy() {
        assert_eq!(
            compressed_body_limit(2_000_000, true),
            2_000_000 * crate::net::GZIP_RAW_MULTIPLIER
        );
        assert_eq!(compressed_body_limit(2_000_000, false), 2_000_000);
    }

    // ---- streaming ----

    fn tmp(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ravyra-stream-{tag}-{}.part", std::process::id()))
    }

    /// Streams `data` into a fresh temp file under `limit`, returning the
    /// outcome and where it landed. Cleans its source up either way.
    ///
    /// Real files rather than a mock reader: tokio has no `io::Cursor`, and a
    /// file is the honest stand-in for a socket anyway — both end at EOF and
    /// both can hand back a partial read.
    async fn stream(
        tag: &str,
        data: &[u8],
        transfer_encoding: Option<&str>,
        limit: usize,
    ) -> (Result<usize>, std::path::PathBuf) {
        let src = tmp(&format!("src-{tag}"));
        tokio::fs::write(&src, data).await.unwrap();
        let mut reader = tokio::io::BufReader::new(tokio::fs::File::open(&src).await.unwrap());
        let out = tmp(&format!("dst-{tag}"));
        let mut file = tokio::fs::File::create(&out).await.unwrap();
        let result = stream_body(&mut reader, transfer_encoding, &mut file, limit).await;
        drop(file);
        tokio::fs::remove_file(&src).await.ok();
        (result, out)
    }

    /// An EOF-terminated body lands in the file byte for byte, and the count
    /// handed back is the count that reached disk.
    #[tokio::test]
    async fn an_eof_body_streams_to_the_file_byte_for_byte() {
        let payload = b"the quick brown fox jumps over the lazy dog";
        let (result, out) = stream("eof", payload, None, 1024).await;
        assert_eq!(result.unwrap(), payload.len());
        assert_eq!(tokio::fs::read(&out).await.unwrap(), payload);
        tokio::fs::remove_file(&out).await.ok();
    }

    /// Chunked framing is stripped: sizes and CRLFs never reach the file.
    #[tokio::test]
    async fn a_chunked_body_streams_to_the_file_byte_for_byte() {
        let mut wire = Vec::new();
        wire.extend_from_slice(b"5\r\nhello\r\n");
        wire.extend_from_slice(b"6\r\n world\r\n");
        wire.extend_from_slice(b"0\r\n\r\n");
        let (result, out) = stream("chunked", &wire, Some("chunked"), 1024).await;
        assert_eq!(result.unwrap(), 11);
        assert_eq!(tokio::fs::read(&out).await.unwrap(), b"hello world");
        tokio::fs::remove_file(&out).await.ok();
    }

    /// A body past the cap is refused outright, not silently truncated — a
    /// short file that claims to be the whole download is worse than an error.
    #[tokio::test]
    async fn a_body_past_the_cap_is_refused_not_truncated() {
        let (result, out) = stream("cap", &vec![b'x'; 5_000], None, 1_000).await;
        let error = result.unwrap_err();
        assert!(
            error.to_string().contains("exceeds the 1000-byte cap"),
            "got: {error}"
        );
        tokio::fs::remove_file(&out).await.ok();
    }

    /// A chunk header of `usize::MAX` used to wrap `out.len() + size` in release
    /// builds, pass the cap check, and then ask the allocator for exabytes —
    /// which aborts the process instead of returning an error.
    #[tokio::test]
    async fn a_hostile_chunk_size_is_an_error_not_an_abort() {
        // 16 hex digits: `usize::MAX` on a 64-bit target, unparseable elsewhere.
        // Either way the answer must be an error, never a crash.
        let wire = b"ffffffffffffffff\r\n".to_vec();
        let (result, out) = stream("hostile", &wire, Some("chunked"), 1_024).await;
        let error = result.unwrap_err();
        assert!(error.to_string().contains("exceeds"), "got: {error}");
        tokio::fs::remove_file(&out).await.ok();
    }

    /// A cap near `usize::MAX` made `written + read` wrap and hand the check a
    /// number that passed. Subtraction cannot wrap, so this streams fine.
    #[tokio::test]
    async fn a_cap_near_usize_max_does_not_wrap() {
        let (result, out) = stream("wrap", &[b'y'; 100], None, usize::MAX).await;
        assert_eq!(result.unwrap(), 100);
        tokio::fs::remove_file(&out).await.ok();
    }

    // ---- body completeness ----

    fn head_with(status: u16, extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut headers = HashMap::new();
        for (name, value) in extra {
            headers.insert(name.to_string(), value.to_string());
        }
        let _ = status;
        headers
    }

    /// A 304 echoes the `Content-Length` of the entity it refers to while
    /// carrying no body at all. Reading that as a promise would refuse every
    /// conditional request, so these statuses promise nothing.
    #[test]
    fn a_304_and_a_204_promise_no_body() {
        let headers = head_with(304, &[("content-length", "48213")]);
        assert_eq!(promised_body_len(304, &headers), None);
        assert_eq!(promised_body_len(204, &headers), None);
        // 1xx carries no body either.
        assert_eq!(promised_body_len(101, &headers), None);
        // The same header on a 200 is a real promise.
        assert_eq!(promised_body_len(200, &headers), Some(48213));
    }

    /// Chunked framing terminates itself, and RFC 9110 says to ignore a
    /// `Content-Length` on a chunked response regardless of what it says.
    #[test]
    fn a_chunked_response_ignores_content_length() {
        let headers = head_with(
            200,
            &[("transfer-encoding", "chunked"), ("content-length", "99")],
        );
        assert_eq!(promised_body_len(200, &headers), None);
    }

    /// No header, or one we cannot parse, means no promise to break.
    #[test]
    fn an_absent_or_malformed_content_length_promises_nothing() {
        assert_eq!(promised_body_len(200, &head_with(200, &[])), None);
        let junk = head_with(200, &[("content-length", "many bytes, trust me")]);
        assert_eq!(promised_body_len(200, &junk), None);
    }

    /// The regression itself: a body that stopped short of its promise is an
    /// error, not a success. Before this check a short count was indistinguishable
    /// from a finished download, and the half-file was renamed into place with a
    /// valid hash of incomplete data.
    #[test]
    fn a_short_body_is_refused_rather_than_accepted() {
        let url = Url::parse("https://example.com/big.tar.zst").unwrap();
        let err = reject_short_body(Some(1_000_000), 40_960, &url).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("40960 of the 1000000"), "got: {text}");
        // The remedy has to name the retry, or the caller has nothing to act on.
        assert!(text.contains("fresh circuit"), "got: {text}");
        assert!(text.contains("example.com"), "lost the host: {text}");
    }

    /// An exact-length body passes, and so does one with nothing to check.
    #[test]
    fn a_complete_body_and_an_unpromised_body_both_pass() {
        let url = Url::parse("https://example.com/f").unwrap();
        reject_short_body(Some(100), 100, &url).unwrap();
        reject_short_body(None, 0, &url).unwrap();
        // Over-long is a cap violation, not a completeness one; that is caught
        // upstream, so this must not double-report it as truncation.
        reject_short_body(Some(100), 101, &url).unwrap();
    }

    /// The URL in a truncation error is redacted like every other message here.
    #[test]
    fn a_truncation_error_redacts_the_url_it_echoes() {
        const KEY: &str = "Zz9qX7pLmR2v";
        let url = Url::parse(&format!("https://cdn.example.com/f?api_key={KEY}")).unwrap();
        let text = reject_short_body(Some(500), 10, &url)
            .unwrap_err()
            .to_string();
        assert!(!text.contains(KEY), "the key leaked into the error: {text}");
        assert!(text.contains("api_key=[redacted]"), "got: {text}");
    }

    /// A stream that answers with canned bytes and swallows whatever is written
    /// to it.
    ///
    /// A `duplex` cannot express this: `exchange_to_file` writes its request
    /// before reading, and the only way to give it EOF is to drop the write half
    /// — which lands the request on a closed pipe. Canned bytes answer both
    /// halves without a race, so the exchange runs to completion every time.
    struct Canned {
        body: std::io::Cursor<Vec<u8>>,
    }

    impl AsyncRead for Canned {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let mut tmp = [0u8; 1024];
            // Qualified: `AsyncReadExt` is in scope for this module and also
            // matches a `Cursor`, so the bare method is ambiguous.
            let read = std::io::Read::read(&mut self.body, &mut tmp)?;
            if read > 0 {
                buf.put_slice(&tmp[..read]);
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for Canned {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Runs one real `exchange_to_file` against `response` and reports what
    /// happened plus the bytes that reached disk.
    async fn exchange_canned(
        tag: &str,
        response: Vec<u8>,
    ) -> (Result<(u16, usize)>, std::path::PathBuf) {
        let url = Url::parse("https://example.com/payload.bin").unwrap();
        let opts = FetchOptions {
            timeout: Duration::from_secs(5),
            max_bytes: 1024 * 1024,
        };
        let out = tmp(tag);
        let mut file = tokio::fs::File::create(&out).await.unwrap();
        let stream = Canned {
            body: std::io::Cursor::new(response),
        };
        let result = exchange_to_file(Box::pin(stream), &url, &opts, &mut file)
            .await
            .map(|(status, _headers, bytes)| (status, bytes));
        drop(file);
        (result, out)
    }

    /// Drives the real `exchange_to_file`: a head promising N bytes, fewer than
    /// N delivered, then a clean EOF. This is the shape a dying Tor circuit
    /// produces, and the case the unit tests above cannot reach.
    #[tokio::test]
    async fn a_truncated_stream_from_the_real_exchange_is_refused() {
        let mut response = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n".to_vec();
        response.extend_from_slice(&[b'z'; 40]);
        let (result, out) = exchange_canned("truncated-exchange", response).await;

        let err = result.expect_err("a truncated body must not pass as a download");
        let text = err.to_string();
        assert!(text.contains("40 of the 100"), "got: {text}");
        tokio::fs::remove_file(&out).await.ok();
    }

    /// The same exchange with a complete body must still succeed — the check has
    /// to leave healthy downloads alone or it is worse than no check at all.
    #[tokio::test]
    async fn a_complete_stream_from_the_real_exchange_succeeds() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        let (result, out) = exchange_canned("complete-exchange", response).await;

        let (status, bytes) = result.expect("a complete body must pass");
        let landed = tokio::fs::read(&out).await.unwrap();
        tokio::fs::remove_file(&out).await.ok();

        assert_eq!(status, 200);
        assert_eq!(bytes, 5);
        assert_eq!(landed, b"hello");
    }
}

#[cfg(test)]
mod root_store_probe {
    /// Guards the webpki-roots 0.26 -> 1.0 major: the API still compiles, but a
    /// silently empty or shrunken root set would break every TLS fetch.
    #[test]
    fn mozilla_root_set_survived_the_webpki_roots_major() {
        let anchors = webpki_roots::TLS_SERVER_ROOTS;
        assert!(
            anchors.len() >= 100,
            "Mozilla root set shrank to {} anchors after the webpki-roots bump",
            anchors.len()
        );
        // The built config must still wire the roots up and stay HTTP/1.1 only.
        let config = super::tls_config();
        assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }
}
