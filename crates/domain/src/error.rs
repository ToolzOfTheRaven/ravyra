//! Domain invariant errors.
//!
//! `thiserror` v2 builds on `core::error::Error`, so these types stay `#![no_std]`.
//! They describe *business-rule* violations only — no I/O, no HTTP status, no
//! serialization detail. Adapters map their own technical failures into
//! [`DomainError::Port`] at the boundary, and the application layer wraps both
//! in its own error type so callers can tell "the rule refused this" from "the
//! adapter could not do it".

use alloc::string::String;
use thiserror::Error;

/// Errors produced by domain invariants and domain-defined operations.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum DomainError {
    /// A base URL did not satisfy the loopback-only endpoint policy.
    #[error("refusing non-local model base URL '{url}'; only {allowed} are allowed")]
    NonLocalEndpoint { url: String, allowed: &'static str },

    /// A required string field was empty or whitespace-only.
    #[error("{field} must not be empty")]
    EmptyField { field: &'static str },

    /// A context window is too small for the hysteresis trigger to be meaningful.
    #[error("context window {window} is below the minimum {minimum}")]
    WindowTooSmall { window: usize, minimum: usize },

    /// A port failed while performing I/O, transport or tool execution.
    ///
    /// The message is adapter-authored and already carries the remedy; domain
    /// code never interprets its contents.
    #[error("port '{port}' failed: {reason}")]
    Port { port: &'static str, reason: String },

    /// The operation was cancelled through its [`crate::ports::CancelToken`].
    #[error("cancelled")]
    Cancelled,

    /// A session was not found by its identifier.
    #[error("session '{id}' not found")]
    SessionNotFound { id: String },
}

impl DomainError {
    /// Construct a port failure with a static port name and an owned reason.
    pub fn port(port: &'static str, reason: impl Into<String>) -> Self {
        Self::Port {
            port,
            reason: reason.into(),
        }
    }
}
