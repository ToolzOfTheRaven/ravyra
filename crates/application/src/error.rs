//! Application-layer errors: use-case invariants and port failures.
//!
//! Domain invariants are wrapped transparently; only orchestration-level
//! failures (a missing session, a cancelled turn, an exhausted loop guard) get
//! application-specific variants. Infrastructure adapters map their own I/O
//! errors into [`DomainError::Port`] at the boundary, so no `std::io::Error` or
//! `serde_json::Error` ever crosses into this crate.

use ravyra_domain::error::DomainError;
use ravyra_domain::session::SessionId;
use thiserror::Error;

/// Failure of one application use case.
#[derive(Debug, Error)]
pub enum ApplicationError {
    /// A domain invariant or port call failed.
    #[error(transparent)]
    Domain(#[from] DomainError),

    /// The requested session does not exist in this working directory.
    #[error("session '{0}' not found")]
    SessionNotFound(SessionId),

    /// Cooperative cancellation was requested by the presentation layer.
    #[error("cancelled")]
    Cancelled,

    /// A use-case input violates its contract.
    #[error("invalid request: {0}")]
    InvalidRequest(String),

    /// A turn stopped on loop protection or an unparsable tool loop.
    #[error("turn stopped: {0}")]
    TurnStopped(String),
}

impl ApplicationError {
    /// True when the failure is due to cancellation rather than a real error,
    /// so presentation can keep partial output and mark it interrupted.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled) || matches!(self, Self::Domain(DomainError::Cancelled))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_is_distinguished_from_other_errors() {
        assert!(ApplicationError::Cancelled.is_cancelled());
        assert!(ApplicationError::from(DomainError::Cancelled).is_cancelled());
        assert!(!ApplicationError::InvalidRequest("empty".into()).is_cancelled());
    }
}
