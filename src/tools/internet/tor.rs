//! The embedded Tor client behind the `internet` tool.
//!
//! pixy runs Arti in-process: the agent establishes one shared `TorClient`
//! at startup, hands it to the tool context, and drops it at shutdown. Every
//! `internet` call reuses that client — no external tor service, no SOCKS
//! proxy — which is what makes `internet` the only tool that can touch the
//! network.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use arti_client::config::TorClientConfigBuilder;
use arti_client::TorClient;
use tor_rtcompat::PreferredRuntime;

/// How many times this process has thrown a circuit away and built a new one.
static CIRCUIT_ROTATIONS: AtomicU64 = AtomicU64::new(0);
/// Serialises rotations, so two concurrent retries cannot race the counter.
static ROTATION_LOCK: Mutex<()> = Mutex::new(());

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
    crate::notify::note("pixy: establishing Tor connection (first run can take ~1 minute)…");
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
            let error = anyhow::Error::new(error).context(
                "bootstrapping the embedded Tor client — the first run downloads the \
                 network consensus and can take up to a minute; retry if this was a timeout",
            );
            super::set_bootstrap_state(format!("error: {error:#}"), false);
            return Err(error);
        }
    };
    super::set_bootstrap_state("bootstrapped (embedded Arti)", true);
    crate::notify::note("pixy: Tor connection established");
    Ok(client)
}

/// Mark the shared connection as closed at agent shutdown.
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
    crate::notify::note("pixy: rotating Tor circuit — new isolation, fresh path");
    rotated
}

/// How many circuit rotations this process has performed, for the side panel.
pub fn rotations() -> u64 {
    CIRCUIT_ROTATIONS.load(Ordering::Relaxed)
}
