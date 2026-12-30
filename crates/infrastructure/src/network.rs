//! Internet reachability: one startup probe, one verdict, one policy text.
//!
//! The harness used to assert a hard fact it could not know — "ravyra has no
//! network access" — in the system prompt, whether or not the machine had a
//! route out. That is a guess dressed as a rule, and it costs real work: a
//! `git push` or a `curl` that would have succeeded gets refused on paper.
//!
//! So the claim is now measured instead of assumed. [`probe`] opens a TCP
//! connection to a public resolver before the session is seeded, and the
//! verdict travels on [`crate::config::Config`] into the system message, which
//! renders the matching policy. The prompt states what is true of *this*
//! machine at *this* startup, not what was true when the rule was written.
//!
//! Two deliberate choices:
//!
//! - **Hostnames, not raw IPs.** A connect to `1.1.1.1` proves routing and
//!   nothing else; `curl` and `git` also need resolution. Probing a hostname
//!   covers both, because that is the pair of things the policy is about.
//! - **A verdict, never a panic.** [`NetworkState::Unknown`] exists for the
//!   case where nothing probed — a test, a probe that never ran — and it asks
//!   for caution instead of claiming either answer. Guessing "offline" is what
//!   this module exists to stop; guessing "online" would be the same error
//!   pointed the other way.

use std::time::Duration;

use tokio::net::TcpStream;

/// Public DNS resolvers, probed by hostname so resolution is part of the test.
///
/// Any single success means "online": the targets are independent networks, so
/// one being down says nothing about the machine. Two of them, because a single
/// target turns one provider's outage into a false "offline".
const PROBE_TARGETS: [(&str, u16); 2] = [("one.one.one.one", 53), ("dns.google", 53)];

/// Budget for the whole probe, not per target.
///
/// This runs before the first frame is drawn, so it is on the critical path of
/// startup. Two seconds is enough for a connection that would have succeeded;
/// anything slower is indistinguishable from offline as far as the policy goes.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// What the startup probe found about this machine's internet access.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkState {
    /// A probe connected. Fetching, installing and pushing are allowed.
    Online,
    /// Every probe target refused or timed out. There is no route out.
    Offline,
    /// Nothing probed: a test harness, or a probe that never ran.
    ///
    /// The default, because an unprobed session must not claim a capability it
    /// never checked for.
    #[default]
    Unknown,
}

impl NetworkState {
    /// The tool rule for this state, rendered into the system message.
    ///
    /// Every arm names its own evidence and its own failure direction. The
    /// online rule is not just permission — it also forbids inventing output,
    /// which is the failure a networked agent is most likely to commit.
    pub fn policy(self) -> &'static str {
        match self {
            NetworkState::Online => {
                "- NETWORK POLICY: this machine has working internet access, \
verified by a startup probe. Fetching, downloading, installing packages and \
`git clone/fetch/pull/push` against remotes are all allowed — use them when the \
task needs them instead of asking for a copy. Report what a command actually \
printed and never invent output you did not see. Do not send credentials, \
tokens or private files to a remote, and ask before pushing anywhere new."
            }
            NetworkState::Offline => {
                "- NETWORK POLICY: a startup probe found no route out, so no \
tool reaches the internet — nothing fetches, downloads, or installs packages \
from a remote, and `bash` must not be used to work around that (no curl, wget, \
ssh, nc, ping, git clone/fetch/pull from remotes). If a task genuinely needs \
something from the web, say so plainly and ask {user_name} for it; he may add \
an MCP server that provides it. Never invent a result you could not fetch."
            }
            NetworkState::Unknown => {
                "- NETWORK POLICY: internet access was not probed in this \
session, so it is unknown — do not assume a route out either way. If the task \
needs the network, try one command and report exactly what it printed; if it \
fails, say so plainly instead of guessing at the result."
            }
        }
    }

    /// Short phrase for a status line or a doctor report.
    pub fn label(self) -> &'static str {
        match self {
            NetworkState::Online => "online",
            NetworkState::Offline => "offline",
            NetworkState::Unknown => "unprobed",
        }
    }
}

/// Probe the internet once, within a bounded budget.
///
/// Best-effort by design: a machine with no route out is a normal state, not an
/// error, so this returns a verdict instead of a `Result`. Startup must not
/// fail because the probe did.
pub async fn probe() -> NetworkState {
    probe_targets(&PROBE_TARGETS).await
}

/// Probe an explicit target list — the seam that makes [`probe`] testable
/// without touching the network.
async fn probe_targets(targets: &[(&str, u16)]) -> NetworkState {
    if targets.is_empty() {
        return NetworkState::Unknown;
    }
    let attempts = targets
        .iter()
        .copied()
        .map(reachable)
        // All targets at once: the budget is shared, so probing them in series
        // would multiply the worst case by the target count.
        .collect::<Vec<_>>();
    let results = futures_util::future::join_all(attempts).await;
    if results.into_iter().any(|reached| reached) {
        NetworkState::Online
    } else {
        NetworkState::Offline
    }
}

/// Whether one target accepted a connection inside the shared budget.
async fn reachable(target: (&str, u16)) -> bool {
    matches!(
        tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(target)).await,
        Ok(Ok(_))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// The probe's whole job: a target that answers means online. A local
    /// listener stands in for a resolver, so this needs no network.
    #[tokio::test]
    async fn a_target_that_accepts_a_connection_is_online() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = probe_targets(&[("127.0.0.1", addr.port())]).await;
        assert_eq!(state, NetworkState::Online);
    }

    /// A closed port is the offline case. Port 1 on loopback is refused
    /// immediately rather than dropped, so this does not wait out the budget.
    #[tokio::test]
    async fn a_target_that_refuses_is_offline() {
        let state = probe_targets(&[("127.0.0.1", 1)]).await;
        assert_eq!(state, NetworkState::Offline);
    }

    /// One dead target must not outvote a live one — that is why there are two,
    /// and why a single success is enough.
    #[tokio::test]
    async fn one_live_target_outvotes_a_dead_one() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = probe_targets(&[("127.0.0.1", 1), ("127.0.0.1", addr.port())]).await;
        assert_eq!(state, NetworkState::Online);
    }

    /// Nothing to probe is not "offline" — it is the absence of evidence, and
    /// the policy has to say so rather than invent a route.
    #[tokio::test]
    async fn no_targets_is_unknown_not_offline() {
        assert_eq!(probe_targets(&[]).await, NetworkState::Unknown);
    }

    /// An unprobed session must never claim a capability it did not check.
    #[test]
    fn the_default_state_claims_nothing() {
        assert_eq!(NetworkState::default(), NetworkState::Unknown);
    }

    /// Every state gets its own rule and its own label, and no two share text:
    /// a collapsed arm would hand the online permission to an offline machine.
    #[test]
    fn every_state_has_a_distinct_policy_and_label() {
        let states = [
            NetworkState::Online,
            NetworkState::Offline,
            NetworkState::Unknown,
        ];
        let policies = states
            .iter()
            .map(|state| state.policy())
            .collect::<Vec<_>>();
        let labels = states.iter().map(|state| state.label()).collect::<Vec<_>>();
        for (i, policy) in policies.iter().enumerate() {
            assert!(policy.starts_with("- NETWORK POLICY:"), "{policy}");
            for other in &policies[i + 1..] {
                assert_ne!(policy, other, "two states share a policy");
            }
        }
        for (i, label) in labels.iter().enumerate() {
            assert!(!label.is_empty());
            for other in &labels[i + 1..] {
                assert_ne!(label, other, "two states share a label");
            }
        }
    }

    /// The offline rule keeps naming the workarounds. An absent capability with
    /// no rule is an invitation to reach for `bash` instead, which is the exact
    /// failure the original wording existed to prevent.
    #[test]
    fn the_offline_rule_names_the_workarounds_it_forbids() {
        let policy = NetworkState::Offline.policy();
        assert!(policy.contains("must not be used to work around that"));
        assert!(policy.contains("git clone/fetch/pull from remotes"));
        assert!(policy.contains("add an MCP server"));
    }

    /// The online rule grants permission *and* bounds it: permission alone would
    /// read as licence to invent output or to push somewhere unasked.
    #[test]
    fn the_online_rule_permits_fetching_and_bounds_it() {
        let policy = NetworkState::Online.policy();
        assert!(policy.contains("git clone/fetch/pull/push"));
        assert!(
            policy.contains("never invent output you did not see"),
            "the honesty bound must travel with the permission"
        );
        assert!(policy.contains("ask before pushing anywhere new"));
    }

    /// The offline rule is the only one that addresses the user by placeholder,
    /// and it has to stay a placeholder so the caller can substitute a name.
    #[test]
    fn only_the_offline_rule_carries_the_user_placeholder() {
        assert!(NetworkState::Offline.policy().contains("{user_name}"));
        assert!(!NetworkState::Online.policy().contains("{user_name}"));
        assert!(!NetworkState::Unknown.policy().contains("{user_name}"));
    }
}
