mod agent;
mod compaction;
mod config;
mod journal;
mod llm;
mod memory;
mod models;
mod net;
mod notify;
mod persona;
mod plan;
mod prompt;
mod session;
mod settings;
mod tokens;
mod tools;
mod tui;

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches, Parser};
use std::path::PathBuf;

/// Ravyra's own agent harness — run independently of pi-agent.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Cli {
    /// Base URL of the inference endpoint.
    ///
    /// Omit it to use the default endpoint of the selected `--provider`
    /// (`http://127.0.0.1:8080/v1` locally, the vendor URL when hosted).
    // Optional, not defaulted: a `String` field without `default_value` is a
    // *required* argument to clap, and an absent one has to stay distinguishable
    // from "the user typed the default" so `models.yaml` can still win. The
    // rationale is a comment, not doc text — this reaches `--help`, and a user
    // reading it wants the behaviour, not the clap mechanics.
    #[arg(long, env = "RAVYRA_BASE_URL", value_name = "URL")]
    base_url: Option<String>,

    /// Model id served by the backend
    #[arg(long, env = "RAVYRA_MODEL", default_value = "qwen4-35b-a3b-ud-iq4_xs")]
    model: String,

    /// Inference provider: openai_compatible | anthropic | openrouter | copilot
    #[arg(long, env = "RAVYRA_PROVIDER", value_name = "PROVIDER")]
    provider: Option<String>,

    /// API key for a hosted provider.
    ///
    /// Prefer the vendor's own variable (`ANTHROPIC_API_KEY`,
    /// `OPENROUTER_API_KEY`, `GH_TOKEN`) — those are read automatically, and
    /// this flag would otherwise end up in your shell history.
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
    message: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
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
