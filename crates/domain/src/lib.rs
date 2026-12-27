//! Pure Ravyra business rules: aggregates, value objects, domain events and ports.
//!
//! The domain is `#![no_std]` + `alloc` by construction: no I/O, no async
//! runtime, no JSON, no frameworks. Making `std` unavailable at the crate root
//! is what keeps `std::fs`, `std::env` and `std::process` out of business rules
//! mechanically rather than by convention.
//!
//! # Layers
//!
//! - [`model`], [`message`], [`session`], [`tokens`]: value objects and entities.
//! - [`compaction`], [`turn`]: pure policies and state machines.
//! - [`ports`]: dependency-inversion boundaries implemented by infrastructure.
//! - [`error`]: invariant violations, independent of I/O failures.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod compaction;
pub mod error;
pub mod message;
pub mod model;
pub mod ports;
pub mod session;
pub mod tokens;
pub mod turn;
