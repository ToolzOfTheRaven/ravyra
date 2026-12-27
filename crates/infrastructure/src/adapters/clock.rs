//! Host wall-clock adapter for [`ravyra_domain::ports::Clock`].
//!
//! Time-dependent decisions live in the domain/application; only the source
//! of "now" is technical.

use std::time::{SystemTime, UNIX_EPOCH};

use ravyra_domain::ports::Clock;

/// Whole seconds since the Unix epoch from the host clock (0 before epoch).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_returns_a_plausible_unix_timestamp() {
        let now = SystemClock.now_unix_secs();
        assert!(now > 1_700_000_000, "clock should be past 2023: {now}");
    }
}
