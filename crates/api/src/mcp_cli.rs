//! CLI surface for installing and managing MCP servers (`ravyra mcp ...`).
//!
//! The TUI's `/mcp` command manages the same `mcp.yaml` through the live
//! worker, so a user can install servers from either place. This CLI path
//! operates directly on the config file and can verify a launch without
//! starting the whole agent or inference client.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use ravyra_infrastructure::config;
use ravyra_infrastructure::mcp::{McpConfig, McpManager, config::McpServerConfig};

/// Ravyra's MCP server manager.
#[derive(Parser, Debug)]
#[command(name = "ravyra mcp", about = "Install and manage MCP servers")]
struct McpCli {
    /// Directory for ravyra's configuration (`mcp.yaml`)
    #[arg(long, env = "RAVYRA_HOME", default_value = "~/.ravyra", global = true)]
    home: PathBuf,

    #[command(subcommand)]
    command: McpCommand,
}

#[derive(Subcommand, Debug)]
enum McpCommand {
    /// List installed servers and the tools they expose
    List,
    /// Install (or replace) a server's launch recipe
    Install {
        /// Short server name (letters, digits, '_' and '-')
        name: String,
        /// Executable to spawn
        #[arg(long)]
        command: String,
        /// Repeatable argument passed to the executable, verbatim
        #[arg(long = "arg", allow_hyphen_values = true)]
        args: Vec<String>,
        /// Repeatable environment variable as KEY=VALUE
        #[arg(long = "env", allow_hyphen_values = true)]
        env: Vec<String>,
    },
    /// Uninstall a server and stop its process
    Remove {
        /// Installed server name
        name: String,
    },
    /// Enable an installed server so its tools are exposed
    Enable {
        /// Installed server name
        name: String,
    },
    /// Disable an installed server without uninstalling it
    Disable {
        /// Installed server name
        name: String,
    },
}

/// True when argv begins with the `mcp` management subcommand.
pub fn is_mcp_request(args: &[String]) -> bool {
    args.first().map(String::as_str) == Some("mcp")
}

/// Run the CLI management path. `args` is the full argv after the binary.
pub async fn main_entry(args: &[String]) -> Result<()> {
    // `ravyra mcp ...`: drop the leading `mcp` so clap sees the subcommands.
    let cli = McpCli::try_parse_from(
        std::iter::once("ravyra mcp".to_string()).chain(args.iter().skip(1).cloned()),
    )
    // clap's own exit path prints usage/help and chooses the exit code.
    .unwrap_or_else(|error| error.exit());
    let home = config::expand_tilde(&cli.home).context("resolving home directory")?;
    let mut config = McpConfig::load(&home)?;

    match cli.command {
        McpCommand::List => {
            let mut manager = McpManager::start_all(config).await;
            println!("{}", manager.report_text());
            manager.shutdown().await;
        }
        McpCommand::Install {
            name,
            command,
            args,
            env,
        } => {
            let env = parse_env(&env)?;
            let cfg = McpServerConfig {
                command,
                args,
                env,
                enabled: true,
            };
            config.install(&home, &name, cfg.clone())?;
            println!("installed MCP server '{name}': {}", cfg.summary());
            // Verify the launch and count tools, but keep the config on failure
            // so the user can fix the command or remove it cleanly.
            match ravyra_infrastructure::mcp::client::McpClient::spawn(&name, &cfg).await {
                Ok(client) => {
                    match client.list_tools().await {
                        Ok(tools) => {
                            println!("{} tools ready", tools.len());
                            for tool in tools {
                                if let Some(tool_name) = tool["name"].as_str() {
                                    let desc = tool["description"].as_str().unwrap_or("");
                                    println!("  mcp__{name}__{tool_name} — {desc}");
                                }
                            }
                        }
                        Err(error) => {
                            println!("server saved but failed to list tools: {error:#}");
                        }
                    }
                    client.shutdown().await;
                }
                Err(error) => println!("server saved but failed to start: {error:#}"),
            }
        }
        McpCommand::Remove { name } => {
            if !config.remove(&home, &name)? {
                bail!(
                    "no MCP server named '{name}'. Installed: {}",
                    config.names_line()
                );
            }
            println!("removed MCP server '{name}' (restart ravyra to stop its process)");
        }
        McpCommand::Enable { name } => {
            config.set_enabled(&home, &name, true)?;
            println!("enabled MCP server '{name}' (restart ravyra to load its tools)");
        }
        McpCommand::Disable { name } => {
            config.set_enabled(&home, &name, false)?;
            println!("disabled MCP server '{name}' (restart ravyra to stop its process)");
        }
    }
    Ok(())
}

/// Parse `KEY=VALUE` env pairs into a map, failing closed on a malformed pair.
fn parse_env(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    for pair in pairs {
        let (key, value) = pair
            .split_once('=')
            .with_context(|| format!("invalid --env '{pair}' — expected KEY=VALUE"))?;
        env.insert(key.to_string(), value.to_string());
    }
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_mcp_requests() {
        assert!(is_mcp_request(&["mcp".into(), "list".into()]));
        assert!(!is_mcp_request(&["update".into()]));
        assert!(!is_mcp_request(&["hello".into()]));
    }

    #[test]
    fn parses_install_flags() {
        let cli = McpCli::try_parse_from([
            "ravyra mcp",
            "--home",
            "/tmp/h",
            "install",
            "files",
            "--command",
            "npx",
            "--arg",
            "-y",
            "--arg",
            "@modelcontextprotocol/server-filesystem",
            "--env",
            "TOKEN=abc",
        ])
        .unwrap();
        assert_eq!(cli.home, PathBuf::from("/tmp/h"));
        match cli.command {
            McpCommand::Install {
                name,
                command,
                args,
                env,
            } => {
                assert_eq!(name, "files");
                assert_eq!(command, "npx");
                assert_eq!(args, vec!["-y", "@modelcontextprotocol/server-filesystem"]);
                assert_eq!(parse_env(&env).unwrap()["TOKEN"], "abc");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn accepts_global_home_after_the_subcommand() {
        let cli = McpCli::try_parse_from(["ravyra mcp", "list", "--home", "/tmp/other"]).unwrap();
        assert_eq!(cli.home, PathBuf::from("/tmp/other"));
    }

    #[test]
    fn rejects_malformed_env() {
        assert!(parse_env(&["NO_EQUALS".into()]).is_err());
    }
}
