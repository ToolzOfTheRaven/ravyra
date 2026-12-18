//! The embedded Tor client behind the `internet` tool.
//!
//! pixy runs Arti in-process: the agent establishes one shared `TorClient`
//! at startup, hands it to the tool context, and drops it at shutdown. Every
//! `internet` call reuses that client — no external tor service, no SOCKS
//! proxy — which is what makes `internet` the only tool that can touch the
//! network.

use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use arti_client::config::TorClientConfigBuilder;
use arti_client::TorClient;
use tor_rtcompat::PreferredRuntime;

/// Bootstrap the one shared Tor client for this agent run.
///
/// Called before either mode starts; a failure aborts startup. The first
/// bootstrap downloads the network consensus and can take up to a minute;
/// later runs are faster because state persists under `home`. The returned
/// client is owned by `ToolContext` and closed via [`crate::tools::ToolContext::shutdown`].
pub async fn bootstrap(home: &Path) -> Result<Arc<TorClient<PreferredRuntime>>> {
    super::set_bootstrap_state("bootstrapping (downloading consensus)…", false);
    eprintln!("pixy: establishing Tor connection (first run can take ~1 minute)…");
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
    eprintln!("pixy: Tor connection established");
    Ok(client)
}

/// Mark the shared connection as closed at agent shutdown.
pub fn mark_closed() {
    super::set_bootstrap_state("closed (agent shutdown)", false);
}
