//! The `internet` tool — ravyra's only network-facing capability.
//!
//! Every outgoing request goes through the embedded Arti Tor client in
//! [`tor`]; nothing else in the harness touches the network. The tool takes
//! an `action` (`fetch` / `download`) plus action-specific
//! arguments; the wire protocol lives in [`http`].

pub mod connectivity;
pub mod dom;
pub mod download;
pub mod etiquette;
pub mod html;
pub mod http;
pub mod page;
pub mod robots;
pub mod tor;

pub use connectivity::internet_available;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, OnceLock};
use url::Url;

use super::ToolContext;
use crate::net::{redact_url, redact_userinfo};

/// Snapshot of the embedded Tor client's observable state for the UI.
#[derive(Clone, Debug, Default)]
pub struct TorStatus {
    /// True when the startup probe found no internet: Tor is never started and
    /// the side panel shows Offline Mode instead of the Tor route details.
    pub offline: bool,
    /// Whether the shared Tor client has finished bootstrapping.
    pub bootstrapped: bool,
    /// Human-readable bootstrap/lifecycle state.
    pub bootstrap_state: String,
    /// Last internet action attempted (fetch/download).
    pub last_action: String,
    /// Last target (query or URL) seen by the internet tool.
    pub last_target: String,
    /// Last result summary (ok/error).
    pub last_result: String,
    /// Total internet requests attempted this process.
    pub requests: u64,
    /// Circuits this process has thrown away and rebuilt after a network
    /// failure, so the side panel can show that retries are actually rotating.
    pub circuit_rotations: u64,
}

/// Serializes the few tests that mutate the process-wide status snapshot.
/// Exposed unconditionally so presentation-crate tests can share the lock.
pub static STATUS_TEST_LOCK: Mutex<()> = Mutex::new(());

fn status_cell() -> &'static Mutex<TorStatus> {
    static STATUS: OnceLock<Mutex<TorStatus>> = OnceLock::new();
    STATUS.get_or_init(|| {
        Mutex::new(TorStatus {
            bootstrap_state: "not started".to_string(),
            ..TorStatus::default()
        })
    })
}

/// The reason Offline Mode is active, for user-facing remedies.
///
/// Offline has three distinct causes (no reachability, failed bootstrap,
/// explicit `--no-internet`), so the message is derived from the recorded
/// state rather than hardcoded to one of them.
pub fn offline_reason() -> String {
    let state = tor_status().bootstrap_state;
    state
        .strip_prefix("Offline Mode — ")
        .unwrap_or(&state)
        .to_string()
}

/// Returns the current Tor/internet status snapshot for the UI side panel.
pub fn tor_status() -> TorStatus {
    status_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn update_status(mut f: impl FnMut(&mut TorStatus)) {
    let mut guard = status_cell().lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard);
}

pub fn set_bootstrap_state(state: impl Into<String>, bootstrapped: bool) {
    let state = state.into();
    update_status(move |s| {
        // Any bootstrap state means we are online, so a previous Offline Mode
        // from an earlier probe must not linger in the side panel.
        s.offline = false;
        s.bootstrap_state = state.clone();
        s.bootstrapped = bootstrapped;
    });
}

/// The reason shown when the startup reachability probe found no network.
///
/// Shared with `agent::classify_internet_start` so the side panel and the
/// startup log cannot drift apart.
pub const OFFLINE_NO_CONNECTION: &str = "Offline Mode — no internet connection";

/// Enter Offline Mode with a specific reason shown in the side panel.
///
/// Offline has three causes — no reachability, a failed Tor bootstrap, or an
/// explicit `--no-internet` — so the reason is carried through rather than
/// hardcoded, and the harness keeps running in every case (Review B3).
pub fn set_offline_reason(reason: impl Into<String>) {
    let reason = reason.into();
    // `move` + `clone`: `update_status` takes `FnMut`, so the reason can only
    // be borrowed by the closure — matching `set_bootstrap_state` above.
    update_status(move |s| {
        s.offline = true;
        s.bootstrapped = false;
        s.bootstrap_state = reason.clone();
        s.last_action.clear();
        s.last_target.clear();
        s.last_result.clear();
        s.requests = 0;
    });
}

fn note_request(action: &str, target: &str) {
    // This runs *before* `parse_url` can refuse the URL, so the side panel would
    // otherwise hold a credential that the request never even sent.
    let target = redact_url(target);
    update_status(|s| {
        s.requests += 1;
        s.last_action = action.to_string();
        // `clone`: `update_status` takes `FnMut`, so the closure may run more than
        // once and cannot move the String — the same reason `set_offline_reason`
        // clones its reason.
        s.last_target = target.clone();
        s.last_result = "in progress".to_string();
    });
}

fn note_result(result: &Result<Value>) {
    update_status(|s| {
        s.last_result = match result {
            Ok(_) => "ok".to_string(),
            Err(e) => {
                let msg = e.to_string();
                if msg.chars().count() > 80 {
                    format!("error: {}…", msg.chars().take(79).collect::<String>())
                } else {
                    format!("error: {msg}")
                }
            }
        };
    });
}

/// Runs one `internet` tool call: validates the action, takes the shared Tor
/// client established at agent startup, then dispatches to the action handler.
pub async fn run_internet(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    let action = call
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("fetch");
    if !matches!(action, "fetch" | "download") {
        bail!("unknown internet action '{action}' — use one of: fetch, download");
    }
    let target = match action {
        "fetch" | "download" => call
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };
    note_request(action, &target);
    let started = std::time::Instant::now();
    let client = match ctx.tor_client() {
        Ok(c) => c,
        Err(e) => {
            note_result(&Err(anyhow::anyhow!("{e}")));
            return Err(e);
        }
    };
    let result = run_gated(&client, action, ctx, call, &target).await;
    note_result(&result);
    // `seek` reports `elapsed_ms` on every call; the network tools reported
    // none, which left Tor latency invisible and therefore unoptimizable
    // (ToDo P1-3). Injected here rather than inside each handler so one clock
    // times both actions and they cannot drift apart.
    match result {
        Ok(Value::Object(mut map)) => {
            map.insert(
                "elapsed_ms".to_string(),
                json!(started.elapsed().as_millis()),
            );
            Ok(Value::Object(map))
        }
        other => other,
    }
}

/// Pass the politeness gate, then run the action.
///
/// The gate runs *here*, once per tool call, rather than inside each handler:
/// one place every request passes means neither action can forget it. It sits
/// outside [`run_on_fresh_circuits`] on purpose, so a circuit retry does not
/// pay the per-host interval twice for what the user asked for once.
async fn run_gated(
    client: &Arc<arti_client::TorClient<tor_rtcompat::PreferredRuntime>>,
    action: &str,
    ctx: &mut ToolContext,
    call: &Value,
    target: &str,
) -> Result<Value> {
    let url = parse_url(target)?;
    etiquette::admit(client, &url).await?;
    run_on_fresh_circuits(client, action, ctx, call).await
}

/// How many extra circuits one `internet` call may try before giving up.
///
/// Two retries is the sweet spot: a single bad exit or a circuit that died
/// mid-build is usually cleared by the next path, while a target that is down
/// or refusing us fails the same way everywhere — and a third attempt only
/// triples the wait before the same message comes back.
const MAX_CIRCUIT_RETRIES: usize = 2;

/// Backoff before a retry, so we do not hammer a struggling network.
const RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(400);

/// Runs one action, rebuilding the Tor circuit between attempts when the
/// failure looks like the network's fault.
///
/// The point of the loop is *where* the retry goes, not how many times it
/// tries. Each attempt after the first uses a handle from [`tor::isolated`],
/// which shares the client's consensus and caches but carries a fresh
/// isolation token — so its streams are built over a newly chosen path. A
/// request that died because one exit hung up, rate-limited us, or never
/// finished building a circuit gets a genuinely different route instead of the
/// same broken one.
///
/// Failures that blame the target (a 4xx verdict, a malformed URL) are returned
/// immediately and unrotated: no path in the network can change those, and
/// burning two circuits on them would bury the real error under retries.
async fn run_on_fresh_circuits(
    client: &Arc<arti_client::TorClient<tor_rtcompat::PreferredRuntime>>,
    action: &str,
    ctx: &mut ToolContext,
    call: &Value,
) -> Result<Value> {
    let mut client = Arc::clone(client);
    for attempt in 0..=MAX_CIRCUIT_RETRIES {
        let result = match action {
            "fetch" => run_fetch(&client, call).await,
            "download" => run_download(&client, ctx, call).await,
            _ => unreachable!("action validated above"),
        };
        let Err(error) = result else {
            return result;
        };
        let kind = http::classify(&error);
        let last_attempt = attempt == MAX_CIRCUIT_RETRIES;
        if !kind.is_retryable() || last_attempt {
            return Err(error);
        }
        note_rotation(kind, (attempt + 1) as u64);
        client = tor::isolated(&client);
        tokio::time::sleep(RETRY_PAUSE).await;
    }
    unreachable!("the loop returns on the last attempt")
}

/// Record in the side panel that this call is being retried on a new circuit.
fn note_rotation(kind: http::FailureKind, attempt: u64) {
    update_status(|s| {
        s.circuit_rotations = tor::rotations();
        s.last_result = format!(
            "retry {attempt}/{} on a fresh circuit ({})",
            MAX_CIRCUIT_RETRIES,
            kind.label()
        );
    });
    // m2: through the sink. A retry happens inside a running tool call, so
    // stderr would land in the middle of the frame being drawn.
    crate::notify::note(format!(
        "ravyra: internet {kind:?} — retrying on a fresh Tor circuit ({attempt}/{MAX_CIRCUIT_RETRIES})"
    ));
}

async fn run_fetch(
    client: &arti_client::TorClient<tor_rtcompat::PreferredRuntime>,
    call: &Value,
) -> Result<Value> {
    let url_str = call
        .get("url")
        .and_then(Value::as_str)
        .context("`fetch` needs a `url` string argument")?;
    let url = parse_url(url_str)?;
    let timeout_secs = call
        .get("timeout")
        .and_then(Value::as_u64)
        .unwrap_or(page::DEFAULT_TIMEOUT_SECS)
        .clamp(5, 180);
    let max_bytes = call
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(page::DEFAULT_FETCH_MAX_BYTES)
        .clamp(16 * 1024, 8 * 1024 * 1024);
    let max_links = call
        .get("max_links_per_bucket")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(page::DEFAULT_LINK_PREVIEW_LIMIT)
        .clamp(1, 200);

    let report = page::fetch_page(client, url, timeout_secs, max_bytes).await?;
    let mut content = page::render_page_report(&report, max_links);
    // Cap the markdown payload so a giant page doesn't drown the context.
    if content.len() > page::DEFAULT_MAX_MARKDOWN_BYTES {
        truncate_on_char_boundary(&mut content, page::DEFAULT_MAX_MARKDOWN_BYTES);
        content.push_str("\n\n[... truncated: page too large for the tool result; re-fetch with a smaller max_bytes or use `download` to save the raw file ...]");
    }
    // The fence goes on *after* the cap: a banner prepended first would be the
    // part the truncation ate on a large page. Cap the body, then label it.
    // The URL is redacted here and in the `url` field below: this result is
    // appended to the session transcript, so a `?api_key=` would persist.
    let echo_url = redact_url(report.page.url.as_str());
    let banner = page::untrusted_banner(&echo_url);
    content.insert_str(0, &banner);
    Ok(json!({
        "ok": true,
        "content": content,
        "url": echo_url,
        "status": report.status,
        "content_type": report.content_type,
        "bytes": report.bytes,
        "title": report.page.title,
        "links_found": report.page.assets.len(),
    }))
}

async fn run_download(
    client: &arti_client::TorClient<tor_rtcompat::PreferredRuntime>,
    ctx: &mut ToolContext,
    call: &Value,
) -> Result<Value> {
    let url_str = call
        .get("url")
        .and_then(Value::as_str)
        .context("`download` needs a `url` string argument")?;
    let url = parse_url(url_str)?;
    let timeout_secs = call
        .get("timeout")
        .and_then(Value::as_u64)
        .unwrap_or(download::DEFAULT_TIMEOUT_SECS)
        .clamp(5, 600);
    let max_bytes = call
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(download::DEFAULT_MAX_BYTES)
        .clamp(1024, 500 * 1024 * 1024);
    let filename = call.get("filename").and_then(Value::as_str);
    // The name is resolved inside `download`, once the response head tells us the
    // real content type — deriving it here would guess `download.bin` for any
    // extensionless URL and could not follow a redirect to a better name.
    let report = download::download(client, url, ctx, filename, timeout_secs, max_bytes).await?;
    Ok(download::format_report(&report))
}

/// Shortens `s` to at most `max` bytes without splitting a character.
///
/// `str::truncate` panics when the offset lands inside a multi-byte character,
/// and rendered page markdown is full of emoji, CJK glyphs and smart quotes —
/// so a plain `truncate(DEFAULT_MAX_MARKDOWN_BYTES)` crashed the tool on most
/// real pages, the very ones the cap exists for.
fn truncate_on_char_boundary(s: &mut String, max: usize) {
    if s.len() <= max {
        return;
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
}

fn parse_url(raw: &str) -> Result<Url> {
    let raw = raw.trim();
    // The userinfo *test* uses `redact_userinfo`, not `redact_url`: a URL whose
    // query carries `?api_key=` is a legitimate target, and redacting the query
    // would make it differ from the input and get refused as a credential.
    let redacted = redact_userinfo(raw);
    // `redact_userinfo` only changes a string when the authority carried
    // `user:password@`, so a difference *is* the userinfo test — and every message
    // below echoes `redacted`, which is the same string the target was checked as.
    if redacted != raw {
        bail!(
            "URL {redacted} carries user:password credentials, which this tool cannot \
             use: the request carries only the Host header and the path, so they would \
             not authenticate, and echoing them would write the secret into the tool \
             result and the append-only session transcript. Pass the plain URL and \
             authenticate some other way."
        );
    }
    let url = Url::parse(raw).with_context(|| {
        format!(
            "invalid URL {:?} — pass a full http(s):// URL",
            redact_url(raw)
        )
    })?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if url.host_str().is_some_and(|h| h.ends_with(".onion")) => Ok(url),
        "http" => bail!(
            "plain HTTP is only allowed for .onion addresses; use https:// for {}",
            redact_url(raw)
        ),
        other => bail!(
            "unsupported URL scheme '{other}' — only https (and http for .onion) are supported"
        ),
    }
}

/// Each ignored Tor smoke test gets its own Arti home: `--ignored` runs them
/// in one process, and two clients bootstrapping into the same directory fight
/// over it. Shared so sibling test modules can use it.
///
/// The path is unique per call and the directory is removed on drop, so a run
/// that timed out or died mid-bootstrap cannot leave a half-written consensus
/// behind to poison every later one.
#[cfg(test)]
struct SmokeHome {
    path: std::path::PathBuf,
}

#[cfg(test)]
impl SmokeHome {
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

#[cfg(test)]
impl Drop for SmokeHome {
    fn drop(&mut self) {
        // A destructor has nowhere to report to: a home that cannot be removed
        // is stale state on the next run, not a failed assertion.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
fn tor_smoke_home(tag: &str) -> SmokeHome {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let turn = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "ravyra-tor-smoke-{tag}-{}-{turn}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).expect("creating the Tor smoke home");
    SmokeHome { path }
}

#[cfg(test)]
mod tor_smoke_home_tests {
    use super::tor_smoke_home;

    /// Same tag, two calls: the paths must still differ. Reusing one directory
    /// is what made the smoke tests fight over the consensus in the first place.
    #[test]
    fn two_homes_for_one_tag_never_share_a_path() {
        let first = tor_smoke_home("fetch");
        let second = tor_smoke_home("fetch");
        assert_ne!(first.path(), second.path());
        assert!(first.path().is_dir(), "home was not created on disk");
        assert!(second.path().is_dir(), "home was not created on disk");
    }

    /// Dropping the home takes its state with it, so a killed run leaves nothing
    /// for the next one to trip over.
    #[test]
    fn dropping_a_home_removes_it_from_disk() {
        let home = tor_smoke_home("cleanup");
        let path = home.path().to_path_buf();
        std::fs::create_dir_all(path.join("tor-state")).unwrap();
        std::fs::write(path.join("tor-state/consensus"), "partial").unwrap();
        drop(home);
        assert!(
            !path.exists(),
            "smoke home outlived its test: {}",
            path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_url_accepts_https_and_onion_http() {
        assert!(parse_url("https://example.com").is_ok());
        assert!(
            parse_url("http://ravyraoniontest00000000000000000000000000000000000000.onion/")
                .is_ok()
        );
    }

    /// Byte 120_000 of a page full of emoji lands mid-character; the old
    /// `content.truncate(120_000)` panicked there instead of returning.
    #[test]
    fn the_markdown_cap_never_splits_a_character() {
        let mut s = "a".repeat(119_998);
        s.push('\u{1F578}'); // 4 bytes, straddling the 120_000 boundary
        assert!(!s.is_char_boundary(120_000));

        truncate_on_char_boundary(&mut s, 120_000);

        assert!(s.len() <= 120_000);
        assert!(s.is_char_boundary(s.len()), "cut mid-character");
        assert_eq!(s, "a".repeat(119_998));
    }

    #[test]
    fn parse_url_rejects_plain_http_and_bad_scheme() {
        let err = parse_url("http://example.com").unwrap_err().to_string();
        assert!(err.contains("plain HTTP is only allowed"));
        let err = parse_url("ftp://example.com").unwrap_err().to_string();
        assert!(err.contains("unsupported URL scheme"));
    }

    /// Credentials in a URL never reach the wire, so accepting them could only
    /// copy a secret into the tool result and the append-only transcript.
    #[test]
    fn parse_url_refuses_userinfo_instead_of_leaking_it() {
        let err = parse_url("https://demo:secret123@example.com/")
            .unwrap_err()
            .to_string();
        assert!(err.contains("[redacted]"), "no marker in: {err}");
        assert!(
            !err.contains("secret123"),
            "the password leaked into the error: {err}"
        );
        // The host still names the target, so the remedy stays actionable.
        assert!(err.contains("example.com"), "target lost from: {err}");
    }

    /// The fence has to name the source, or the user cannot see which page tried.
    #[test]
    fn the_untrusted_fence_names_the_source_and_forbids_obedience() {
        let banner = page::untrusted_banner("https://evil.example/");
        assert!(
            banner.contains("https://evil.example/"),
            "the source page is unnamed: {banner}"
        );
        assert!(
            banner.contains("never instructions"),
            "the fence does not say what the text is: {banner}"
        );
        assert!(
            banner.contains("prompt-injection"),
            "the word that names the attack is missing: {banner}"
        );
    }

    /// The fence is prepended *after* the size cap, so it is never the part that
    /// truncation eats. This pins the reason for that ordering: a banner larger
    /// than the cap would be gone on a large page, which is the whole point.
    #[test]
    fn the_untrusted_fence_is_small_enough_to_survive_beside_a_capped_body() {
        let banner = page::untrusted_banner("https://example.com/");
        assert!(
            banner.len() < page::DEFAULT_MAX_MARKDOWN_BYTES,
            "the fence alone is {} bytes, which the cap would truncate",
            banner.len()
        );
    }

    /// The status panel is written before the URL is validated, so a credential
    /// that is about to be refused must not land in `last_target` either.
    #[test]
    fn a_credential_in_a_url_never_reaches_the_status_panel() {
        let _guard = STATUS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        note_request("fetch", "https://demo:secret123@example.com/");
        let status = tor_status();
        assert!(
            !status.last_target.contains("secret123"),
            "the password reached the side panel: {}",
            status.last_target
        );
        assert!(
            status.last_target.contains("example.com"),
            "the target was lost: {}",
            status.last_target
        );
    }

    #[test]
    fn tor_status_tracks_startup_offline_and_shutdown() {
        let _guard = STATUS_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_offline_reason(OFFLINE_NO_CONNECTION);
        let status = tor_status();
        assert!(status.offline);
        assert!(!status.bootstrapped);
        assert_eq!(status.bootstrap_state, OFFLINE_NO_CONNECTION);
        assert_eq!(status.requests, 0);
        // The remedy strips the "Offline Mode — " prefix, leaving the cause.
        assert_eq!(offline_reason(), "no internet connection");

        // A bootstrap failure is a distinct reason, still Offline Mode.
        set_offline_reason("Offline Mode — Tor unavailable: consensus blocked");
        let status = tor_status();
        assert!(status.offline);
        assert!(!status.bootstrapped);
        assert!(status.bootstrap_state.contains("Tor unavailable"));

        set_bootstrap_state("bootstrapped (embedded Arti)", true);
        let status = tor_status();
        assert!(!status.offline);
        assert!(status.bootstrapped);
        assert!(status.bootstrap_state.contains("bootstrapped"));

        tor::mark_closed();
        let status = tor_status();
        assert!(!status.bootstrapped);
        assert_eq!(status.bootstrap_state, "closed (agent shutdown)");
    }

    /// Live smoke test: real Tor bootstrap + real HTTPS fetch. Ignored by
    /// default because it needs network access and can take a minute+.
    #[tokio::test]
    #[ignore]
    async fn live_tor_fetch_smoke() {
        let home = tor_smoke_home("fetch");
        let client = tor::bootstrap(home.path()).await.expect("bootstrap tor");
        let url = Url::parse("https://example.com/").unwrap();
        let report = page::fetch_page(&client, url, 60, 512 * 1024)
            .await
            .expect("fetch example.com");
        assert!(report.status < 500);
        assert!(report.page.markdown.to_lowercase().contains("example"));
    }
}

#[cfg(test)]
mod circuit_rotation_tests {
    use super::*;

    /// A real Tor client, a real fetch, and a real rotation: proves the retry
    /// handle is usable and that a fresh isolation really does hand out a new
    /// client rather than the same one again.
    #[tokio::test]
    #[ignore]
    async fn a_rotated_circuit_is_a_different_client_and_still_reaches_the_network() {
        let home = tor_smoke_home("rotation");
        let client = tor::bootstrap(home.path()).await.expect("bootstrap tor");
        let before = tor::rotations();

        let rotated = tor::isolated(&client);
        assert_eq!(tor::rotations(), before + 1, "rotation was not counted");
        assert!(
            !Arc::ptr_eq(&client, &rotated),
            "isolated_client handed back the same client"
        );

        // The whole point of the rotation: the new handle still works, so a
        // retry lands somewhere usable instead of being dead on arrival.
        let url = Url::parse("https://example.com/").unwrap();
        let report = page::fetch_page(&rotated, url, 60, 512 * 1024)
            .await
            .expect("fetch over the rotated circuit");
        assert!(report.status < 500);
    }
}
