//! Persisted MCP server definitions (`~/.ravyra/mcp.yaml`).
//!
//! MCP servers are external processes that speak JSON-RPC over stdio. Keeping
//! their launch recipe in one YAML file — the same pattern as `models.yaml` —
//! makes installing a server a config change plus a process start, with no
//! hidden state in the transcript or the shell. A server name is also part of
//! every tool name the model sees (`mcp__<server>__<tool>`), so names are
//! validated to a safe identifier alphabet.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Name of the MCP config file inside the ravyra home dir.
pub const MCP_FILE: &str = "mcp.yaml";

/// True when `key` is a valid `UPPER_SNAKE_CASE` environment variable name.
///
/// Also used by the `/mcp install` parser to tell `KEY=VALUE` env tokens apart
/// from positional arguments that happen to contain `=`.
pub fn is_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_uppercase() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// One installed MCP server's launch recipe.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Executable to spawn (resolved through `PATH` by the OS).
    pub command: String,
    /// Arguments passed verbatim, with no shell interpolation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Extra environment variables laid over the inherited environment.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Disabled servers stay installed but are not started.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_enabled() -> bool {
    true
}

/// All installed MCP servers, keyed by name.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerConfig>,
}

/// Absolute path of the MCP config file for a given ravyra home dir.
pub fn mcp_path(home: &Path) -> PathBuf {
    home.join(MCP_FILE)
}

/// Validate a server name: it becomes a tool-name prefix, so it must be safe
/// in JSON, prompts and filenames alike.
pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("MCP server name is empty — pass a short name like `filesystem`");
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!(
            "invalid MCP server name '{name}' — use only letters, digits, '_' and '-' \
             (it becomes the `mcp__<server>__<tool>` tool-name prefix)"
        );
    }
    Ok(())
}

impl McpServerConfig {
    /// Check the launch recipe before saving or spawning it.
    pub fn validate(&self) -> Result<()> {
        if self.command.trim().is_empty() {
            bail!("MCP server command is empty — pass the executable to run");
        }
        for key in self.env.keys() {
            if !is_env_key(key) {
                bail!("invalid MCP env variable name '{key}' — use UPPER_SNAKE_CASE");
            }
        }
        Ok(())
    }

    /// One-line human-readable description of the launch recipe.
    pub fn summary(&self) -> String {
        let mut parts = vec![self.command.clone()];
        parts.extend(self.args.iter().cloned());
        let state = if self.enabled { "enabled" } else { "disabled" };
        format!("{state} · {}", parts.join(" "))
    }
}

impl McpConfig {
    /// Load installed servers from the ravyra home dir. A missing file is not
    /// an error — no MCP servers are installed yet.
    pub fn load(home: &Path) -> Result<Self> {
        let path = mcp_path(home);
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let config: McpConfig = serde_yaml::from_str(&text)
            .with_context(|| format!("parsing {} as YAML", path.display()))?;
        for (name, server) in &config.servers {
            validate_name(name)?;
            server.validate()?;
        }
        Ok(config)
    }

    /// Persist the config using the same atomic temp-file + rename pattern as
    /// other durable stores, so a crash mid-save cannot lose the whole file.
    pub fn save(&self, home: &Path) -> Result<()> {
        let path = mcp_path(home);
        let text = serde_yaml::to_string(self).context("serializing MCP config as YAML")?;
        std::fs::create_dir_all(home).with_context(|| format!("creating {}", home.display()))?;
        crate::tools::atomic_write(&path, text.as_bytes())
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Install or replace one server, validating before touching the file.
    pub fn install(&mut self, home: &Path, name: &str, server: McpServerConfig) -> Result<()> {
        validate_name(name)?;
        server.validate()?;
        self.servers.insert(name.to_string(), server);
        self.save(home)
    }

    /// Remove one installed server. Returns `false` when it was not installed.
    pub fn remove(&mut self, home: &Path, name: &str) -> Result<bool> {
        if self.servers.remove(name).is_none() {
            return Ok(false);
        }
        self.save(home)?;
        Ok(true)
    }

    /// Flip the enabled flag of an installed server.
    pub fn set_enabled(&mut self, home: &Path, name: &str, enabled: bool) -> Result<()> {
        let names = self.names_line();
        let server = self
            .servers
            .get_mut(name)
            .with_context(|| format!("no MCP server named '{name}'. Installed: {names}."))?;
        server.enabled = enabled;
        self.save(home)
    }

    /// Comma-separated installed names, for error remedies.
    pub fn names_line(&self) -> String {
        if self.servers.is_empty() {
            "none (use `ravyra mcp install` or `/mcp install`)".to_string()
        } else {
            self.servers.keys().cloned().collect::<Vec<_>>().join(", ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ravyra-mcp-config-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample() -> McpServerConfig {
        McpServerConfig {
            command: "npx".into(),
            args: vec![
                "-y".into(),
                "@modelcontextprotocol/server-filesystem".into(),
            ],
            env: BTreeMap::new(),
            enabled: true,
        }
    }

    #[test]
    fn missing_file_yields_no_servers() {
        let dir = temp_home("miss");
        assert!(McpConfig::load(&dir).unwrap().servers.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_remove_and_enable_roundtrip() {
        let dir = temp_home("roundtrip");
        let mut cfg = McpConfig::default();
        cfg.install(&dir, "filesystem", sample()).unwrap();
        let mut loaded = McpConfig::load(&dir).unwrap();
        assert_eq!(loaded.servers["filesystem"].args.len(), 2);
        loaded.set_enabled(&dir, "filesystem", false).unwrap();
        assert!(!McpConfig::load(&dir).unwrap().servers["filesystem"].enabled);
        assert!(loaded.remove(&dir, "filesystem").unwrap());
        assert!(!loaded.remove(&dir, "filesystem").unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_unsafe_names_and_commands() {
        assert!(validate_name("bad/name").is_err());
        assert!(validate_name("").is_err());
        assert!(validate_name("mcp__filesystem").is_ok());
        let mut bad = sample();
        bad.command = "  ".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn rejects_invalid_env_keys() {
        let mut bad = sample();
        bad.env.insert("BAD-KEY".into(), "x".into());
        assert!(bad.validate().is_err());
        bad.env.clear();
        bad.env.insert("lower_key".into(), "x".into());
        assert!(bad.validate().is_err());
        bad.env.clear();
        bad.env.insert("GOOD_KEY".into(), "x".into());
        assert!(bad.validate().is_ok());
    }
}
