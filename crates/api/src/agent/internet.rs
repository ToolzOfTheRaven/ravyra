//! Tor bootstrap and the online/offline decision for a session.
use anyhow::Result;

use ravyra_infrastructure::config::Config;
use ravyra_infrastructure::notify;
use ravyra_infrastructure::tools::{self, ToolContext};

/// Outcome of the startup internet decision.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InternetOutcome {
    /// Tor is up; the `internet` tool works.
    Ready,
    /// Tor is unavailable; the harness continues in Offline Mode with this
    /// reason shown in the side panel.
    Offline(String),
}

/// Decide what startup does about the internet. Pure so the degradation policy
/// is testable without a network: a blocked Tor network must never cost the
/// user the harness (Review B3).
pub(crate) fn classify_internet_start(
    offline_flag: bool,
    reachable: bool,
    bootstrap: Result<(), String>,
) -> InternetOutcome {
    if offline_flag {
        return InternetOutcome::Offline("Offline Mode — disabled by --no-internet".to_string());
    }
    if !reachable {
        // Shared with the side-panel state, so the startup log and the UI can
        // never disagree about why Tor is off.
        return InternetOutcome::Offline(tools::internet::OFFLINE_NO_CONNECTION.to_string());
    }
    match bootstrap {
        Ok(()) => InternetOutcome::Ready,
        Err(error) => InternetOutcome::Offline(format!(
            "Offline Mode — Tor unavailable: {error}. The `internet` tool is disabled; \
             restart ravyra to retry."
        )),
    }
}

/// Establish the shared Tor client, degrading to Offline Mode on any failure.
pub(crate) async fn setup_internet(config: &Config, ctx: &mut ToolContext) {
    // The robots.txt override is a user decision, so it is applied here rather
    // than inside the tool: the model must not be able to switch it off itself.
    tools::internet::etiquette::set_ignore_robots(config.ignore_robots);
    // Skip the probe entirely when the user asked for offline: no TCP connects,
    // no Tor bootstrap, no startup delay.
    let reachable = !config.offline && tools::internet::internet_available().await;
    // Only attempt bootstrap when the probe says the machine is online; the
    // result is folded into the same pure decision as the other cases.
    let bootstrap = if reachable {
        match tools::internet::tor::bootstrap(&config.home).await {
            Ok(client) => {
                ctx.set_tor(client);
                Ok(())
            }
            Err(error) => Err(error.to_string()),
        }
    } else {
        Ok(())
    };
    match classify_internet_start(config.offline, reachable, bootstrap) {
        InternetOutcome::Ready => {}
        InternetOutcome::Offline(reason) => {
            tools::internet::set_offline_reason(reason.clone());
            notify::note(format!("ravyra: {reason}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// B3: a reachable network plus a failed Tor bootstrap must degrade to
    /// Offline Mode, never abort startup — corporate and captive networks
    /// routinely allow ordinary TCP while blocking Tor directory traffic.
    #[test]
    fn tor_bootstrap_failure_degrades_to_offline_mode() {
        let outcome = classify_internet_start(
            false,
            true,
            Err("bootstrapping the embedded Tor client: consensus blocked".to_string()),
        );
        let InternetOutcome::Offline(reason) = outcome else {
            panic!("a bootstrap failure must degrade, not abort: {outcome:?}");
        };
        assert!(reason.contains("Offline Mode"), "{reason}");
        assert!(reason.contains("consensus blocked"), "{reason}");
        assert!(reason.contains("restart ravyra"), "{reason}");
    }

    /// Reachability is fine and Tor comes up: the `internet` tool works.
    #[test]
    fn a_successful_bootstrap_leaves_internet_ready() {
        assert_eq!(
            classify_internet_start(false, true, Ok(())),
            InternetOutcome::Ready
        );
    }

    /// No reachability: Offline Mode, harness still starts.
    #[test]
    fn no_reachability_is_offline_mode() {
        let InternetOutcome::Offline(reason) = classify_internet_start(false, false, Ok(())) else {
            panic!("unreachable network must be Offline Mode");
        };
        assert!(reason.contains("no internet connection"), "{reason}");
    }

    /// `--no-internet` / `RAVYRA_OFFLINE` wins over everything, with no probe.
    #[test]
    fn the_offline_override_skips_the_probe_and_reports_itself() {
        let InternetOutcome::Offline(reason) = classify_internet_start(true, true, Ok(())) else {
            panic!("--no-internet must force Offline Mode");
        };
        assert!(reason.contains("--no-internet"), "{reason}");
    }
}
