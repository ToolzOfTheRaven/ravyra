//! Live MCP server manager: process lifecycle, tool discovery, tool calls.
//!
//! One manager lives in `ToolContext` for the agent's lifetime (like the Tor
//! client), so enabled servers start once at boot and every turn can call their
//! tools without re-spawning. Startup failures are non-fatal: a broken server
//! degrades to a warning and the rest of the harness keeps working.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::path::Path;

use crate::tools::compose_prompt_output;

use super::client::McpClient;
use super::config::{McpConfig, McpServerConfig};
use super::registry;

/// Maximum description length for one MCP tool in the system prompt (chars).
const MAX_DESCRIPTION_CHARS: usize = 1000;

/// One MCP tool exposed through the harness's ```tool protocol.
#[derive(Clone, Debug)]
pub struct McpToolInfo {
    /// Namespaced name the model emits: `mcp__<server>__<tool>`.
    pub name: String,
    /// Installed server name (the middle segment of `name`).
    pub server: String,
    /// Original tool name on the MCP server.
    pub tool: String,
    /// Human-readable description from `tools/list`.
    pub description: String,
    /// JSON Schema object from `tools/list`.
    pub input_schema: Value,
}

impl McpToolInfo {
    /// Build a schema entry compatible with `tools::tool_schemas`.
    ///
    /// MCP servers describe parameters with JSON Schema, while ravyra's other
    /// tool descriptions are prose maps. Rendering the properties into the same
    /// shape keeps the model's one interface consistent across built-in and
    /// external tools without making it parse nested JSON Schema by hand.
    pub fn schema(&self) -> Value {
        let (params, args_note) = describe_schema(&self.input_schema);
        let description = truncate_chars(
            &format!(
                "[MCP server '{}'] {}{}",
                self.server, self.description, args_note
            ),
            MAX_DESCRIPTION_CHARS,
        );
        json!({
            "tool": self.name,
            "description": description,
            "parameters": params
        })
    }
}

/// Turn a JSON Schema `properties` object into ravyra's `parameters` map and a
/// one-line argument summary appended to the description.
fn describe_schema(schema: &Value) -> (BTreeMap<String, String>, String) {
    let mut params = BTreeMap::new();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return (params, String::new());
    };
    let required = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .collect::<std::collections::HashSet<_>>()
        })
        .unwrap_or_default();
    for (name, prop) in properties {
        let kind = prop["type"].as_str().unwrap_or("value");
        let req = if required.contains(name.as_str()) {
            "required"
        } else {
            "optional"
        };
        let detail = prop["description"].as_str().unwrap_or("").trim();
        let mut text = format!("{kind}, {req}");
        if !detail.is_empty() {
            text.push_str(" — ");
            text.push_str(detail);
        }
        params.insert(name.clone(), truncate_chars(&text, 240));
    }
    let note = if params.is_empty() {
        String::new()
    } else {
        format!(
            "\nArguments: {}.",
            params
                .keys()
                .map(|k| {
                    if required.contains(k.as_str()) {
                        format!("{k} (required)")
                    } else {
                        k.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    (params, note)
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{prefix}…")
}

/// One running server plus the tools it advertised at startup.
struct ServerState {
    client: Arc<McpClient>,
    tools: Vec<McpToolInfo>,
}

/// The live set of MCP servers and their tools, owned by `ToolContext`.
pub struct McpManager {
    config: McpConfig,
    servers: HashMap<String, ServerState>,
    /// Startup failures, kept so `/mcp list` can explain a silent server.
    warnings: Vec<String>,
}

impl McpManager {
    /// An empty manager for contexts that have not started MCP servers
    /// (unit tests, early startup).
    pub fn empty() -> Self {
        Self {
            config: McpConfig::default(),
            servers: HashMap::new(),
            warnings: Vec::new(),
        }
    }

    /// Start every enabled server in `config`, concurrently and without
    /// letting one broken server abort the rest.
    pub async fn start_all(config: McpConfig) -> Self {
        let launches: Vec<_> = config
            .servers
            .iter()
            .filter(|(_, cfg)| cfg.enabled)
            .map(|(name, cfg)| async move {
                let outcome = start_server(name, cfg).await;
                (name.clone(), outcome)
            })
            .collect();
        let mut servers = HashMap::new();
        let mut warnings = Vec::new();
        for (name, outcome) in join_all(launches).await {
            match outcome {
                Ok(state) => {
                    servers.insert(name, state);
                }
                Err(error) => {
                    warnings.push(format!("MCP server '{name}' could not start: {error}"))
                }
            }
        }
        let manager = Self {
            config,
            servers,
            warnings,
        };
        manager.publish();
        manager
    }

    /// Republish the flattened tool list so `llm.rs` and `tool_schemas` agree
    /// with what is actually callable right now.
    fn publish(&self) {
        registry::publish(self.tool_infos());
    }

    /// All live tools, in deterministic server order.
    fn tool_infos(&self) -> Vec<McpToolInfo> {
        let mut tools: Vec<McpToolInfo> = self
            .servers
            .values()
            .flat_map(|state| state.tools.iter().cloned())
            .collect();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        tools
    }

    /// Startup failures, so the caller can surface them once at boot.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Call a namespaced MCP tool and convert its content blocks into a
    /// harness tool result (`{"ok": bool, "content": "..."}`).
    pub async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        let tool = self
            .tool_infos()
            .into_iter()
            .find(|tool| tool.name == name)
            .with_context(|| format!("unknown MCP tool '{name}'"))?;
        let state = self
            .servers
            .get(&tool.server)
            .context("MCP server stopped")?;
        if let Some(args) = arguments.as_object() {
            let required = tool.input_schema["required"].as_array();
            let missing: Vec<&str> = required
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .filter(|key| !args.contains_key(*key))
                        .collect()
                })
                .unwrap_or_default();
            if !missing.is_empty() {
                let params = describe_schema(&tool.input_schema).0;
                let hints: Vec<String> = missing
                    .iter()
                    .map(|k| {
                        format!(
                            "{k} ({})",
                            params.get(*k).map(String::as_str).unwrap_or("required")
                        )
                    })
                    .collect();
                bail!(
                    "MCP tool '{name}' is missing required argument(s): {}. Pass: {}",
                    missing.join(", "),
                    hints.join("; ")
                );
            }
        }
        let result = state.client.call_tool(&tool.tool, arguments).await?;
        Ok(convert_result(name, &result))
    }

    /// Apply a user-facing MCP management action and return the report text.
    /// Errors here are user errors (bad name, missing server) rather than
    /// background failures, so the worker can show them in the transcript.
    pub async fn apply(&mut self, home: &Path, action: McpAction) -> Result<String> {
        match action {
            McpAction::List => Ok(self.report()),
            McpAction::Install {
                name,
                command,
                args,
                env,
            } => {
                let cfg = McpServerConfig {
                    command,
                    args,
                    env,
                    enabled: true,
                };
                self.config.install(home, &name, cfg.clone())?;
                // Replace an existing server of the same name before starting.
                if let Some(old) = self.servers.remove(&name) {
                    old.client.shutdown().await;
                }
                let mut report = format!("installed MCP server '{name}': {}", cfg.summary());
                match start_server(&name, &cfg).await {
                    Ok(state) => {
                        let count = state.tools.len();
                        report.push_str(&format!(" · {count} tools ready"));
                        self.servers.insert(name.clone(), state);
                    }
                    Err(error) => {
                        report.push_str(&format!(
                            "\nserver saved but failed to start: {error}\n\
                             Fix the command in {} or remove it with `/mcp remove {name}`.",
                            super::config::MCP_FILE
                        ));
                    }
                }
                self.warnings.retain(|w| !w.contains(&format!("'{name}'")));
                self.publish();
                Ok(report)
            }
            McpAction::Remove(name) => {
                if !self.config.servers.contains_key(&name) {
                    bail!(
                        "no MCP server named '{name}'. Installed: {}",
                        self.config.names_line()
                    );
                }
                self.config.remove(home, &name)?;
                if let Some(state) = self.servers.remove(&name) {
                    state.client.shutdown().await;
                }
                self.warnings.retain(|w| !w.contains(&format!("'{name}'")));
                self.publish();
                Ok(format!("removed MCP server '{name}' and its tools"))
            }
            McpAction::SetEnabled { name, enabled } => {
                self.config.set_enabled(home, &name, enabled)?;
                let word = if enabled { "enabled" } else { "disabled" };
                if enabled {
                    if let Some(state) = self.servers.remove(&name) {
                        state.client.shutdown().await;
                    }
                    let cfg = self.config.servers[&name].clone();
                    match start_server(&name, &cfg).await {
                        Ok(state) => {
                            let count = state.tools.len();
                            self.servers.insert(name.clone(), state);
                            self.warnings.retain(|w| !w.contains(&format!("'{name}'")));
                            self.publish();
                            return Ok(format!("{word} MCP server '{name}' · {count} tools ready"));
                        }
                        Err(error) => {
                            self.publish();
                            return Ok(format!(
                                "{word} MCP server '{name}', but it failed to start: {error}"
                            ));
                        }
                    }
                }
                if let Some(state) = self.servers.remove(&name) {
                    state.client.shutdown().await;
                }
                self.publish();
                Ok(format!("{word} MCP server '{name}'"))
            }
        }
    }

    /// Human-readable snapshot of installed servers, live tools and warnings.
    pub fn report_text(&self) -> String {
        self.report()
    }

    fn report(&self) -> String {
        let mut lines = Vec::new();
        if self.config.servers.is_empty() {
            lines.push("no MCP servers installed".to_string());
            lines.push(
                "install one with `ravyra mcp install <name> --command <cmd>` or `/mcp install <name> <cmd> [args...]`"
                    .to_string(),
            );
        } else {
            lines.push("MCP servers:".to_string());
            for (name, cfg) in &self.config.servers {
                let tool_count = self
                    .servers
                    .get(name)
                    .map(|state| format!("{} tools live", state.tools.len()))
                    .unwrap_or_else(|| "not running".to_string());
                lines.push(format!("  {name} — {} · {tool_count}", cfg.summary()));
            }
        }
        let tools = self.tool_infos();
        if !tools.is_empty() {
            lines.push(format!("\n{} MCP tools available:", tools.len()));
            for tool in &tools {
                lines.push(format!(
                    "  {} — {}",
                    tool.name,
                    truncate_chars(&tool.description, 90)
                ));
            }
        }
        for warning in &self.warnings {
            lines.push(format!("\n{warning}"));
        }
        lines.join("\n")
    }

    /// Terminate every running server and clear the published tool list.
    ///
    /// A manager that never held a server leaves the registry alone, so an
    /// unrelated context's teardown cannot erase another manager's tools.
    pub async fn shutdown(&mut self) {
        if self.servers.is_empty() {
            return;
        }
        for (_, state) in self.servers.drain() {
            state.client.shutdown().await;
        }
        registry::publish(Vec::new());
    }
}

/// An MCP management request from the CLI or the TUI `/mcp` command.
#[derive(Clone, Debug)]
pub enum McpAction {
    /// Show installed servers, live tools and startup warnings.
    List,
    /// Install or replace a server's launch recipe and start it.
    Install {
        name: String,
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    /// Uninstall a server and stop its process.
    Remove(String),
    /// Enable or disable an installed server without uninstalling it.
    SetEnabled { name: String, enabled: bool },
}

/// Spawn one server and discover its tools.
async fn start_server(name: &str, cfg: &McpServerConfig) -> Result<ServerState> {
    let client = McpClient::spawn(name, cfg).await?;
    let raw_tools = match client.list_tools().await {
        Ok(tools) => tools,
        Err(error) => {
            client.shutdown().await;
            return Err(error);
        }
    };
    let tools = raw_tools
        .into_iter()
        .filter_map(|value| {
            let tool = value["name"].as_str()?.to_string();
            if tool.is_empty() {
                return None;
            }
            Some(McpToolInfo {
                name: format!("mcp__{name}__{tool}"),
                server: name.to_string(),
                tool,
                description: value["description"]
                    .as_str()
                    .unwrap_or("(no description from server)")
                    .to_string(),
                input_schema: value
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            })
        })
        .collect();
    Ok(ServerState { client, tools })
}

/// Convert an MCP `tools/call` result into ravyra's tool-result shape.
///
/// MCP returns structured content blocks (text, image, audio, embedded
/// resources). Text blocks are joined; a single PNG image is handed to the
/// same `image` channel `view_image` uses so vision-capable models can see it.
/// Every other block becomes a compact receipt rather than a base64 dump.
fn convert_result(tool_name: &str, result: &Value) -> Value {
    let is_error = result["isError"].as_bool().unwrap_or(false);
    let blocks = result["content"].as_array();
    let mut parts: Vec<String> = Vec::new();
    let mut image: Option<String> = None;
    if let Some(blocks) = blocks {
        let images = blocks.iter().filter(|b| b["type"] == "image").count();
        for block in blocks {
            match block["type"].as_str().unwrap_or("") {
                "text" => parts.push(block["text"].as_str().unwrap_or("").to_string()),
                "image" => {
                    let mime = block["mimeType"].as_str().unwrap_or("unknown");
                    let data = block["data"].as_str().unwrap_or("");
                    if images == 1 && mime == "image/png" && data.len() <= 8 * 1024 * 1024 {
                        image = Some(data.to_string());
                        parts.push("[image attached]".to_string());
                    } else {
                        parts.push(format!("[image: {mime}, {} bytes]", data.len()));
                    }
                }
                "resource" => {
                    let uri = block["resource"]["uri"].as_str().unwrap_or("?");
                    parts.push(format!("[resource: {uri}]"));
                    if let Some(text) = block["resource"]["text"].as_str() {
                        parts.push(text.to_string());
                    }
                }
                "audio" => {
                    let mime = block["mimeType"].as_str().unwrap_or("unknown");
                    parts.push(format!(
                        "[audio: {mime}, {} bytes]",
                        block["data"].as_str().unwrap_or("").len()
                    ));
                }
                other => parts.push(format!("[{other} content]")),
            }
        }
    } else if !is_error {
        parts.push("(no content returned)".to_string());
    }
    let body = parts.join("\n");
    // Same prompt ceiling as every other tool: a verbose MCP server must not
    // be able to blow out the model's context window in one call.
    let (body, _) = compose_prompt_output(&body, &[], "");
    let mut out = json!({"ok": !is_error, "tool": tool_name, "content": body});
    if is_error {
        out["error"] = json!(body);
    }
    if let Some(data) = image {
        out["image"] = json!(data);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_json_schema_parameters() {
        let schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to read"},
                "limit": {"type": "integer", "description": "Max lines"}
            },
            "required": ["path"]
        });
        let (params, note) = describe_schema(&schema);
        assert_eq!(params["path"], "string, required — File to read");
        assert_eq!(params["limit"], "integer, optional — Max lines");
        assert!(note.contains("path (required)"));
        assert!(note.contains("limit"));
    }

    #[test]
    fn builds_namespaced_schema() {
        let info = McpToolInfo {
            name: "mcp__files__read_file".into(),
            server: "files".into(),
            tool: "read_file".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        };
        let schema = info.schema();
        assert_eq!(schema["tool"], "mcp__files__read_file");
        assert!(
            schema["description"]
                .as_str()
                .unwrap()
                .contains("[MCP server 'files'] Read a file")
        );
        assert_eq!(schema["parameters"]["path"], "string, required");
    }

    #[test]
    fn converts_text_and_error_results() {
        let ok = convert_result(
            "mcp__x__y",
            &json!({"content": [{"type": "text", "text": "alice"}]}),
        );
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["content"], "alice");
        let err = convert_result(
            "mcp__x__y",
            &json!({"isError": true, "content": [{"type": "text", "text": "boom"}]}),
        );
        assert_eq!(err["ok"], false);
        assert_eq!(err["error"], "boom");
    }

    #[tokio::test]
    async fn manages_a_live_server_and_publishes_its_tools() {
        let _guard = registry::TEST_LOCK.lock().await;
        let home = std::env::temp_dir().join(format!("ravyra-mcp-mgr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("id") is None:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "demo", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}]}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": msg["params"]["arguments"]["text"]}]}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}) + "\n")
    sys.stdout.flush()
"#;
        let command = "python3".to_string();
        let args = vec!["-c".to_string(), script.to_string()];

        let mut cfg = McpConfig::default();
        cfg.servers.insert(
            "demo".into(),
            McpServerConfig {
                command: command.clone(),
                args: args.clone(),
                env: Default::default(),
                enabled: true,
            },
        );
        cfg.save(&home).unwrap();
        let mut manager = McpManager::start_all(cfg).await;
        assert!(manager.warnings().is_empty());
        assert!(registry::contains("mcp__demo__echo"));
        assert!(manager.report_text().contains("1 MCP tools available"));

        let result = manager
            .call("mcp__demo__echo", json!({"text": "hello"}))
            .await
            .unwrap();
        assert_eq!(result["content"], "hello");

        // Missing required argument fails closed with the exact remedy.
        let error = manager
            .call("mcp__demo__echo", json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("text"));

        let report = manager
            .apply(
                &home,
                McpAction::SetEnabled {
                    name: "demo".into(),
                    enabled: false,
                },
            )
            .await
            .unwrap();
        assert!(report.contains("disabled"));
        assert!(!registry::contains("mcp__demo__echo"));
        assert!(!McpConfig::load(&home).unwrap().servers["demo"].enabled);

        let report = manager
            .apply(&home, McpAction::Remove("demo".into()))
            .await
            .unwrap();
        assert!(report.contains("removed"));
        manager.shutdown().await;
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn caps_oversized_mcp_results() {
        let huge = "x".repeat(crate::tools::MAX_PROMPT_OUTPUT_BYTES + 100);
        let result = convert_result(
            "mcp__x__y",
            &json!({"content": [{"type": "text", "text": huge}]}),
        );
        let text = result["content"].as_str().unwrap();
        assert!(text.contains("truncated"));
        assert!(text.len() < crate::tools::MAX_PROMPT_OUTPUT_BYTES + 500);
    }
}
