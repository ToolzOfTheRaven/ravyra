//! Ravyra's outer layer: composition root plus presentation (clap CLI, ratatui TUI).
//!
//! The library half exists so the composition root is a *real* surface rather
//! than a private module of the binary. `composition` wires every concrete
//! adapter into its port exactly once; anything that needs a use case asks it
//! for one instead of building adapters itself.
//!
//! The binary half (`main.rs`) stays the only entry point for now.

pub mod composition;
