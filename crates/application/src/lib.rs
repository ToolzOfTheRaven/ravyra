//! Use cases orchestrating the domain through dependency-inverted ports.
//!
//! Application code depends on `ravyra-domain` alone; concrete adapters are
//! injected by the composition root in the `ravyra` binary crate.

#![forbid(unsafe_code)]

pub mod compact_context;
pub mod error;
pub mod run_turn;

#[cfg(test)]
mod testutil;
