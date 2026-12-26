//! Model Context Protocol (MCP) integration.
//!
//! MCP servers are external processes that expose tools over stdio JSON-RPC.
//! This module owns their persisted launch recipes ([`config`]), the client
//! transport ([`client`]), the live server/tool set ([`manager`]) and the
//! process-wide tool-name registry ([`registry`]) that lets the pure
//! tool-block parser recognize MCP tool calls.
//!
//! MCP tools are namespaced `mcp__<server>__<tool>` so they can never collide
//! with ravyra's built-in tools, and the model sees them alongside built-ins
//! in the system prompt through the same ```tool protocol.

pub mod cli;
pub mod client;
pub mod config;
pub mod manager;
pub mod registry;

pub use config::McpConfig;
pub use manager::{McpAction, McpManager};
