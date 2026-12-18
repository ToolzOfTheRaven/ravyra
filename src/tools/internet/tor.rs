//! The embedded Tor client behind the `internet` tool.
//!
//! pixy runs Arti in-process: the first `internet` call bootstraps one shared
//! `TorClient` (state cached under the pixy home dir), and every later call
//! reuses it. No external tor service, no SOCKS proxy — the harness *is* the
//! Tor client, which is what makes `internet` the only tool that can touch
//! the network.

use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use arti_client::config::TorClientConfigBuilder;
use arti_client::TorClient;
use tokio::sync::OnceCell;
use tor_rtcompat::PreferredRuntime;

/// The one shared client for the whole process. Arti clients are designed to
/// live for the process lifetime; bootstrapping lazily keeps the first-run
/// cost out of pixy's startup.
static SHARED_CLIENT: OnceCell<Arc<TorClient<PreferredRuntime>>> = OnceCell::const_new();

/// Returns the shared Tor client, bootstrapping it on first use.
///
/// The first bootstrap downloads the network consensus and can take up to a
/// minute; later runs are faster because state persists under `home`.
pub async fn shared_client(home: &Path) -> Result<Arc<TorClient<PreferredRuntime>>> {
    SHARED_CLIENT
        .get_or_try_init(|| bootstrap(home))
        .await
        .map(Arc::clone)
}

/// Creates the client with pixy-owned state/cache dirs and waits until
/// bootstrap finishes.
async fn bootstrap(home: &Path) -> Result<Arc<TorClient<PreferredRuntime>>> {
    super::set_bootstrap_state("bootstrapping (downloading consensus)…", false);
    let state_dir = home.join("tor-state");
    let cache_dir = home.join("tor-cache");
    std::fs::create_dir_all(&state_dir).context("creating the Tor state directory")?;
    std::fs::create_dir_all(&cache_dir).context("creating the Tor cache directory")?;
    let config = TorClientConfigBuilder::from_directories(&state_dir, &cache_dir)
        .build()
        .map_err(|e| anyhow!("building the Tor client configuration: {e}"))?;
    let client = TorClient::create_bootstrapped(config).await.context(
        "bootstrapping the embedded Tor client — the first run downloads the \
             network consensus and can take up to a minute; retry if this was a timeout",
    )?;
    super::set_bootstrap_state("bootstrapped (embedded Arti)", true);
    Ok(client)
}
