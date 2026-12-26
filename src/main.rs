mod agent;
mod compaction;
mod config;
mod journal;
mod llm;
mod mcp;
mod memory;
mod models;
mod net;
mod notify;
mod persona;
mod plan;
mod prompt;
mod session;
mod settings;
mod skills;
mod tokens;
mod tools;
mod tui;
mod update;

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser};
use std::path::PathBuf;

/// Ravyra's own agent harness — run independently of pi-agent.
#[derive(Parser, Debug)]
#[command(
    version,
    about,
    after_help = "SUBCOMMANDS\n  update  Install the newest published release over this binary, then start\n          over as it. Uses the same download and checksum path as\n          install.sh, and talks to github.com directly rather than\n          through Tor.\n  mcp     Install and manage MCP servers (`ravyra mcp --help`). Also\n          available in the TUI as /mcp."
)]
struct Cli {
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

    /// Initial user message; omit for interactive REPL mode
    ///
    /// The bare word `update` as the first argument is reserved for the
    /// self-update subcommand. Shell quoting does not change that — the shell
    /// strips the quotes before we ever see the argument — so phrase the prompt
    /// differently (`ravyra "update the readme"`) if you meant the model.
    message: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    // `ravyra update` is intercepted before clap ever sees the arguments.
    //
    // `Cli` carries a positional `message`, so the bare word `update` would
    // otherwise parse as the prompt "update" and boot the TUI asking the model
    // to update. Intercepting here keeps that prompt reachable as
    // `ravyra "update"` while the bare word does the useful thing.
    //
    // Off the runtime thread: updating downloads a release over the network and
    // can take a while, and this is the one command in the harness that talks to
    // github.com directly instead of through Tor (see `update`'s module docs).
    let args: Vec<String> = std::env::args().skip(1).collect();
    if update::is_update_request(&args) {
        return tokio::task::spawn_blocking(move || update::main_entry(&args))
            .await
            .context("the update task failed")?
            .context("update failed");
    }
    // `ravyra mcp ...` configures MCP servers directly, without booting the
    // inference client or Tor. Note this before clap sees `mcp` as `message`.
    if mcp::cli::is_mcp_request(&args) {
        return mcp::cli::main_entry(&args).await;
    }

    // Parse into `ArgMatches` first: the endpoint arguments need their clap
    // value source, which `Cli::parse()` throws away (m3).
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches)?;
    let config = config::Config::from_cli(cli, config::ArgSources::from_matches(&matches))?;
    tui::chrome::theme::configure();
    // m7: an unknown name used to be dropped with `let _ =`, so a typo in
    // `settings.yaml` silently left the default palette in place and the user
    // had no way to tell their setting was ignored. The fallback still happens
    // (a wrong theme name must not stop the program), but it is reported.
    if let Some(theme) = config.settings.theme.as_deref() {
        if tui::chrome::theme::set_theme_name(theme).is_none() {
            notify::note(format!(
                "Ignoring theme '{theme}' from settings.yaml — unknown name. Valid themes: {}.",
                tui::chrome::theme::all_names()
            ));
        }
    }
    tui::chrome::glyphs::configure();
    agent::run(config).await
}
