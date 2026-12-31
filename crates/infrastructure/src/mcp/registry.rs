//! Process-wide snapshot of MCP tool names and schemas.
//!
//! `tools::dispatch` has a `ToolContext`, but `llm.rs::is_tool_call` does not:
//! the tool-block extractor is a pure function that must decide whether a
//! ```tool fence names a real tool before the worker has even begun a turn.
//! A process-wide registry of the *names and schemas* currently published by
//! live MCP servers (not their process state, which lives in `McpManager`) lets
//! the extractor, the system prompt and dispatch agree on one set of tool names.
//! It is republished on every install/remove/enable/disable.

use std::sync::{OnceLock, RwLock};

use serde_json::Value;

use super::manager::McpToolInfo;

/// The live MCP tool list, published by `McpManager` at startup and on changes.
static TOOLS: OnceLock<RwLock<Vec<McpToolInfo>>> = OnceLock::new();

fn registry() -> &'static RwLock<Vec<McpToolInfo>> {
    TOOLS.get_or_init(|| RwLock::new(Vec::new()))
}

/// Replace the published MCP tool list. Called only from the agent worker.
pub(crate) fn publish(tools: Vec<McpToolInfo>) {
    *registry().write().unwrap_or_else(|p| p.into_inner()) = tools;
}

/// True when `name` is a currently callable MCP tool (`mcp__<server>__<tool>`).
pub fn contains(name: &str) -> bool {
    registry()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|tool| tool.name == name)
}

/// True when no MCP server has published tools.
///
/// The prompt uses this to decide whether the MCP rule may render: naming a
/// tool namespace with nothing behind it invites a call that cannot dispatch.
pub fn is_empty() -> bool {
    registry()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .is_empty()
}

/// All currently published MCP tool names, for unknown-tool remedies.
pub fn names() -> Vec<String> {
    registry()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

/// Schema entries for the system prompt, in `tool_schemas` format.
pub fn schemas() -> Vec<Value> {
    registry()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .map(McpToolInfo::schema)
        .collect()
}

/// Serializes async tests that publish into the process-wide registry.
#[cfg(test)]
pub(crate) static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
