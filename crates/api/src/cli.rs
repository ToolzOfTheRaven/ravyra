//! Clap argument parsing and the mapping to the infrastructure's plain `CliInput`.
//!
//! `ArgSources` records the clap value origin for the endpoint arguments:
//! `Cli::parse()` discards it, so the `ArgMatches` are inspected before
//! constructing `Cli`. This lives in `api` because clap is a presentation concern.

use clap::{CommandFactory, FromArgMatches, Parser};
use ravyra_infrastructure::{
    config::{ArgSources, CliInput},
    models,
};
use std::path::PathBuf;

/// Ravyra's own agent harness — run independently of pi-agent.
#[derive(Parser, Debug)]
#[command(
    version,
    about,
    after_help = "SUBCOMMANDS\n  update  Install the newest published release over this binary, then start\n          over as it. Uses the same download and checksum path as\n          install.sh, and talks to github.com directly rather than\n          through Tor.\n  mcp     Install and manage MCP servers (`ravyra mcp --help`). Also\n          available in the TUI as /mcp."
)]
pub struct Cli {
    /// Base URL of the local inference endpoint.
    ///
    /// Omit it to use the default local endpoint (`http://127.0.0.1:8080/v1`).
    // Optional, not defaulted: a `String` field without `default_value` is a
    // *required* argument to clap, and an absent one has to stay distinguishable
    // from "the user typed the default" so `models.yaml` can still win. The
    // rationale is a comment, not doc text — this reaches `--help`, and a user
    // reading it wants the behaviour, not the clap mechanics.
    #[arg(long, env = "RAVYRA_BASE_URL", value_name = "URL")]
    base_url: Option<String>,

    /// Model id served by the backend
    #[arg(long, env = "RAVYRA_MODEL", default_value = models::DEFAULT_MODEL)]
    model: String,

    /// API key for the local endpoint, when it wants one.
    ///
    /// Most local servers do not need a key; prefer an environment variable
    /// when one does — this flag would otherwise end up in your shell history.
    #[arg(long, env = "RAVYRA_API_KEY", value_name = "KEY")]
    api_key: Option<String>,

    /// Working directory the agent operates in
    #[arg(long, default_value = ".")]
    workdir: PathBuf,

    /// Directory for sessions and memory
    #[arg(long, env = "RAVYRA_HOME", default_value = "~/.ravyra")]
    home: PathBuf,

    /// Skip the internet probe and Tor entirely (Offline Mode)
    #[arg(
        long,
        env = "RAVYRA_OFFLINE",
        // A flag, not a valued option: `--no-internet` needs no argument and
        // must not swallow the next token (the message), while
        // `RAVYRA_OFFLINE=true` (and `=false`) still work for scripting.
        // `require_equals` is what makes `--no-internet "hi"` parse: the flag
        // takes no positional value unless written `--no-internet=true`.
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
        action = clap::ArgAction::Set,
        default_value_t = false,
        value_name = "WHETHER",
        help = "Skip the internet probe and Tor; every tool except `internet` works"
    )]
    no_internet: bool,

    /// Ignore robots.txt for this session
    ///
    /// A user control on purpose: it is read at startup and is not a tool
    /// argument, so the model cannot lift a restriction it is meant to respect.
    /// Leave it off unless you own the target or have permission.
    #[arg(
        long,
        env = "RAVYRA_IGNORE_ROBOTS",
        num_args = 0..=1,
        default_missing_value = "true",
        require_equals = true,
        action = clap::ArgAction::Set,
        default_value_t = false,
        value_name = "WHETHER",
        help = "Skip the robots.txt check; `internet` honours it by default"
    )]
    ignore_robots: bool,

    /// Initial user message; omit for interactive REPL mode
    ///
    /// The bare word `update` as the first argument is reserved for the
    /// self-update subcommand. Shell quoting does not change that — the shell
    /// strips the quotes before we ever see the argument — so phrase the prompt
    /// differently (`ravyra "update the readme"`) if you meant the model.
    message: Option<String>,
}

impl Cli {
    /// Parse argv into `ArgMatches` first so the endpoint value sources survive,
    /// then build both the clap struct and the framework-free input DTO.
    pub fn parse_with_sources() -> anyhow::Result<(CliInput, ArgSources)> {
        let matches = Self::command().get_matches();
        let cli = Self::from_arg_matches(&matches)?;
        Ok((cli.into_input(), arg_sources_from_matches(&matches)))
    }

    fn into_input(self) -> CliInput {
        CliInput {
            base_url: self.base_url,
            model: self.model,
            api_key: self.api_key,
            workdir: self.workdir,
            home: self.home,
            no_internet: self.no_internet,
            ignore_robots: self.ignore_robots,
            message: self.message,
        }
    }
}

fn arg_sources_from_matches(matches: &clap::ArgMatches) -> ArgSources {
    let explicit = |id: &str| {
        matches
            .value_source(id)
            .is_some_and(|source| source != clap::parser::ValueSource::DefaultValue)
    };
    ArgSources::new(explicit("base_url"), explicit("model"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravyra_infrastructure::config::Config;

    /// m3: an endpoint passed explicitly beats the saved `models.yaml` even
    /// when it is byte-identical to the built-in default, while omitting the
    /// flags still lets the saved config win.
    #[test]
    fn explicit_default_cli_value_overrides_models_yaml() {
        // The env vars would otherwise be read as an explicit source.
        for var in ["RAVYRA_BASE_URL", "RAVYRA_MODEL"] {
            unsafe { std::env::remove_var(var) };
        }
        let root = std::env::temp_dir().join(format!("ravyra-cfg-m3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("models.yaml"),
            "base_url: http://127.0.0.1:9999/v1\nmodel: saved-model\n",
        )
        .unwrap();

        // `--home` points at the fixture, so a stray real `~/.ravyra/models.yaml`
        // cannot be what the assertions read.
        let resolve = |argv: &[&str]| -> Config {
            let mut full: Vec<&str> = vec!["ravyra", "--home", home.to_str().unwrap()];
            full.extend_from_slice(argv);
            let matches = Cli::command().try_get_matches_from(full).unwrap();
            let cli = Cli::from_arg_matches(&matches).unwrap();
            Config::from_cli(cli.into_input(), arg_sources_from_matches(&matches)).unwrap()
        };

        // No flags: the saved endpoint wins.
        let config = resolve(&[]);
        assert_eq!(config.base_url, "http://127.0.0.1:9999/v1");
        assert_eq!(config.model, "saved-model");

        // The same values passed explicitly: the CLI wins, even though they are
        // identical to the defaults clap would have filled in.
        let config = resolve(&[
            "--base-url",
            "http://127.0.0.1:8080/v1",
            "--model",
            "qwen4-35b-a3b-ud-iq4_xs",
        ]);
        assert_eq!(config.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(config.model, "qwen4-35b-a3b-ud-iq4_xs");

        let _ = std::fs::remove_dir_all(&root);
    }
}
