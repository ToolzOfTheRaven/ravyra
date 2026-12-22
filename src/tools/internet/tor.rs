//! The embedded Tor client behind the `internet` tool.
//!
//! ravyra runs Arti in-process: the agent establishes one shared `TorClient`
//! at startup, hands it to the tool context, and drops it at shutdown. Every
//! `internet` call reuses that client — no external tor service, no SOCKS
//! proxy — which is what makes `internet` the only tool that can touch the
//! network.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use arti_client::config::TorClientConfigBuilder;
use arti_client::TorClient;
use tor_rtcompat::PreferredRuntime;

/// How many times this process has thrown a circuit away and built a new one.
static CIRCUIT_ROTATIONS: AtomicU64 = AtomicU64::new(0);
/// Serialises rotations, so two concurrent retries cannot race the counter.
static ROTATION_LOCK: Mutex<()> = Mutex::new(());

/// What the live client can tell us that the startup string cannot.
///
/// `bootstrap_state` is a sentence frozen at the moment bootstrapping ended;
/// everything here is sampled from the client on demand, so it keeps moving
/// while the process runs (a consensus can expire, a connection can drop).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveTorInfo {
    /// Arti's own readiness estimate: 0.0 just started, 1.0 ready for traffic.
    pub progress_frac: f32,
    /// True when Arti believes it can act on a request immediately.
    pub ready: bool,
    /// Why Arti is stuck, if it is stuck — the real diagnostic, not a guess.
    pub blocked: String,
}

/// A sampled snapshot plus the moment it was taken.
struct LiveCache {
    sampled_at: Instant,
    info: LiveTorInfo,
}

/// Last sampled snapshot, so the panel does not re-poll the client every frame.
static LIVE_CACHE: Mutex<Option<LiveCache>> = Mutex::new(None);

/// How long a sampled snapshot stays fresh. The panel redraws at ~30 fps;
/// Tor's own state moves on the order of seconds, so this is plenty.
const LIVE_TTL: Duration = Duration::from_secs(1);

fn client_cell() -> &'static Mutex<Option<Arc<TorClient<PreferredRuntime>>>> {
    static CELL: OnceLock<Mutex<Option<Arc<TorClient<PreferredRuntime>>>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(None))
}

/// Remember the shared client so the side panel can sample its live state.
///
/// Called by whoever *owns* the client ([`crate::tools::ToolContext::set_tor`]),
/// never by [`bootstrap`]: a client that merely exists must not be able to
/// hijack the panel, which is what let two Tor smoke tests clobber each other's
/// route through process-wide state.
pub(crate) fn register(client: &Arc<TorClient<PreferredRuntime>>) {
    let mut guard = client_cell().lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(client.clone());
    // The cache is a sample *of* the cell, so changing the cell invalidates it.
    // `unregister` already did this; leaving it out here would let a second
    // registration path serve the previous client's snapshot for one TTL.
    let mut cache = LIVE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *cache = None;
}

/// Forget the shared client. Called when the owner lets go of it
/// ([`crate::tools::ToolContext::take_tor`]), so a late frame cannot sample a
/// client the agent has already dropped.
pub(crate) fn unregister() {
    let mut guard = client_cell().lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
    let mut cache = LIVE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *cache = None;
}

/// Sample the live client's state, reusing a snapshot younger than [`LIVE_TTL`].
///
/// `None` when there is no client (offline, or already shut down) — the caller
/// then leaves its cached fields alone rather than inventing values.
pub fn live_info() -> Option<LiveTorInfo> {
    let client = {
        let guard = client_cell().lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref()?.clone()
    };
    {
        let mut cache = LIVE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.as_mut() {
            if entry.sampled_at.elapsed() < LIVE_TTL {
                return Some(entry.info.clone());
            }
        }
    }
    let info = sample(&client)?;
    let mut cache = LIVE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *cache = Some(LiveCache {
        sampled_at: Instant::now(),
        info: info.clone(),
    });
    Some(info)
}

/// Read the client's bootstrap status once. Never fails: an error here means
/// the client is unusable, and the panel has nothing better to show.
fn sample(client: &Arc<TorClient<PreferredRuntime>>) -> Option<LiveTorInfo> {
    let status = client.bootstrap_status();
    Some(LiveTorInfo {
        progress_frac: status.as_frac().clamp(0.0, 1.0),
        ready: status.ready_for_traffic(),
        blocked: status
            .blocked()
            .map(|b| format!("{} — {}", b.kind(), b.message()))
            .unwrap_or_default(),
    })
}

/// Bootstrap the one shared Tor client for this agent run.
///
/// Called before either mode starts; a failure aborts startup. The first
/// bootstrap downloads the network consensus and can take up to a minute;
/// later runs are faster because state persists under `home`. The returned
/// client is owned by `ToolContext` and closed via [`crate::tools::ToolContext::shutdown`].
pub async fn bootstrap(home: &Path) -> Result<Arc<TorClient<PreferredRuntime>>> {
    super::set_bootstrap_state("bootstrapping (downloading consensus)…", false);
    // m2: through the sink. Pre-TUI this is stderr as before; if a run ever
    // bootstraps later, it becomes a transcript note instead of frame garbage.
    crate::notify::note("ravyra: establishing Tor connection (first run can take ~1 minute)…");
    let state_dir = home.join("tor-state");
    let cache_dir = home.join("tor-cache");
    std::fs::create_dir_all(&state_dir).context("creating the Tor state directory")?;
    std::fs::create_dir_all(&cache_dir).context("creating the Tor cache directory")?;
    let config = TorClientConfigBuilder::from_directories(&state_dir, &cache_dir)
        .build()
        .map_err(|e| anyhow!("building the Tor client configuration: {e}"))?;
    let client = match TorClient::create_bootstrapped(config).await {
        Ok(client) => client,
        Err(error) => {
            // No state write here either: the caller folds this error into the
            // panel's Offline Mode reason (`agent::setup_internet`), so writing
            // one first would only be overwritten — and would imply this
            // function reports to the panel when it does not.
            return Err(anyhow::Error::new(error).context(
                "bootstrapping the embedded Tor client — the first run downloads the \
                 network consensus and can take up to a minute; retry if this was a timeout",
            ));
        }
    };
    // No `register` here on purpose: this function *builds* a client, it does
    // not own one. The owner installs it via `ToolContext::set_tor`, which is
    // what makes the side panel sample it.
    super::set_bootstrap_state("bootstrapped (embedded Arti)", true);
    crate::notify::note("ravyra: Tor connection established");
    Ok(client)
}

/// Mark the shared connection as closed at agent shutdown.
///
/// Only the reported state changes: dropping the client from the panel's view
/// is `take_tor`'s job, because that is where ownership actually ends.
pub fn mark_closed() {
    super::set_bootstrap_state("closed (agent shutdown)", false);
}

/// Build a client handle whose streams never share a circuit with any other.
///
/// This is Arti's own isolation mechanism rather than a workaround: `TorClient::
/// isolated_client` clones the configuration and the *internals* — same
/// consensus, same directory caches, same guard set — but installs a fresh
/// `IsolationToken`. Tor picks a circuit per isolation token, so every stream on
/// the returned handle travels a newly chosen path, and two handles can never
/// be observed sharing one.
///
/// That is exactly what a retry needs. A request that died with "the path
/// failed" died on one particular route through the network; asking the same
/// route again is not a fix, walking a different one is. Doing it this way is
/// cheap: the consensus is already downloaded, so the handle is bootstrapped by
/// construction and its first stream only pays the ordinary circuit-build
/// latency — no re-bootstrap, no second client, no extra process.
pub fn isolated(client: &Arc<TorClient<PreferredRuntime>>) -> Arc<TorClient<PreferredRuntime>> {
    let _guard = ROTATION_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rotated = client.isolated_client();
    CIRCUIT_ROTATIONS.fetch_add(1, Ordering::Relaxed);
    // m2: rotations happen mid-turn, from inside a retry — exactly when the UI
    // is drawing. stderr here would smudge the transcript.
    crate::notify::note("ravyra: rotating Tor circuit — new isolation, fresh path");
    rotated
}

/// How many circuit rotations this process has performed, for the side panel.
pub fn rotations() -> u64 {
    CIRCUIT_ROTATIONS.load(Ordering::Relaxed)
}

/// A Tor configuration over `home`, for tests that need real Arti structure.
///
/// Exists so ownership tests can build a client without reaching the network:
/// the same directories `bootstrap` uses, minus the consensus download.
#[cfg(test)]
pub(crate) fn tor_config_for_test(home: &Path) -> arti_client::config::TorClientConfig {
    TorClientConfigBuilder::from_directories(home, home)
        .build()
        .expect("a Tor configuration over a fresh directory")
}

#[cfg(test)]
mod cache_tests {
    use super::{live_info, register, tor_config_for_test, unregister, LIVE_CACHE, LIVE_TTL};
    use arti_client::TorClient;
    use std::sync::Arc;

    /// Whether a snapshot is currently being served from the cache.
    fn cached_sample_exists() -> bool {
        let cache = LIVE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .as_ref()
            .is_some_and(|entry| entry.sampled_at.elapsed() < LIVE_TTL)
    }

    /// Real Arti structure, zero network traffic.
    fn client(tag: &str) -> Arc<TorClient<tor_rtcompat::PreferredRuntime>> {
        let home =
            std::env::temp_dir().join(format!("ravyra-tor-cache-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let client = TorClient::builder()
            .config(tor_config_for_test(&home))
            .create_unbootstrapped()
            .expect("an unbootstrapped client needs no network");
        std::fs::remove_dir_all(&home).ok();
        client
    }

    /// The cache is a sample *of* the cell, so replacing the client has to drop
    /// the previous client's snapshot rather than serve it for one more TTL.
    ///
    /// Unreachable through today's single registration path — which is exactly
    /// why it needs a test: the symmetry is the guard, not the current caller.
    #[tokio::test]
    async fn registering_a_new_client_discards_the_previous_snapshot() {
        let _guard = crate::tools::internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        unregister();

        register(&client("first"));
        assert!(live_info().is_some(), "the first client must be sampleable");
        assert!(cached_sample_exists(), "sampling must fill the cache");

        register(&client("second"));
        assert!(
            !cached_sample_exists(),
            "the previous client's snapshot outlived its client"
        );

        unregister();
    }
}
