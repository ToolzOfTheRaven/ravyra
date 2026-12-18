//! Startup internet-availability probe.
//!
//! Run before the embedded Tor client is created: a plain TCP connect to a
//! few public endpoints answers "is the machine online at all?" without
//! depending on Tor. A short deadline keeps offline startups quick, and the
//! probes run concurrently so the wrapper timeout bounds the whole check.

use std::time::Duration;

/// Public resolvers (Cloudflare, Google, OpenDNS) on their TLS ports.
const PROBE_ENDPOINTS: [(&str, u16); 3] =
    [("1.1.1.1", 443), ("8.8.8.8", 443), ("208.67.222.222", 443)];

/// Total budget for the check, shared by all probes.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// True when at least one public endpoint accepted a TCP connection.
///
/// This is a reachability check, not an HTTP request: it deliberately avoids
/// TLS, DNS and the Tor client so it cannot hang behind a slow bootstrap.
pub async fn internet_available() -> bool {
    let probes = PROBE_ENDPOINTS.map(|(host, port)| {
        tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect((host, port)))
    });
    let results = futures_util::future::join_all(probes).await;
    results.iter().any(|result| matches!(result, Ok(Ok(_))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_endpoints_are_public_tls_ports() {
        assert_eq!(PROBE_ENDPOINTS.len(), 3);
        for (host, port) in PROBE_ENDPOINTS {
            assert_eq!(port, 443);
            assert!(
                host.parse::<std::net::IpAddr>().is_ok(),
                "{host} must be an IP literal"
            );
        }
        assert_eq!(PROBE_TIMEOUT, Duration::from_secs(2));
    }

    /// Needs real outbound access; ignored by default (like the Tor smoke test).
    #[tokio::test]
    #[ignore]
    async fn live_probe_reports_connectivity() {
        assert!(internet_available().await);
    }
}
