//! Infrastructure adapters for the Ravyra harness.
//!
//! Every cross-cutting technical concern lives here: JSONL/YAML persistence,
//! the scoville LLM transport, host processes, the Arti Tor stack, MCP clients,
//! diagnostics routing, and the adapters implementing [`ravyra_domain::ports`].
//! Presentation (`ravyra`) and use cases (`ravyra-application`) never reach into
//! a concrete adapter except at the composition root.

pub mod adapters;
pub mod compaction;
pub mod config;
pub mod context;
pub mod journal;
pub mod llm;
pub mod loop_guard;
pub mod mcp;
pub mod memory;
pub mod models;
pub mod net;
pub mod network;
pub mod notify;
pub mod persona;
pub mod plan;
pub mod prompt;
pub mod session;
pub mod settings;
pub mod skills;
pub mod tokens;
pub mod tools;
pub mod update;
