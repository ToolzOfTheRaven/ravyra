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
    /// Base URL of the OpenAI-compatible LLM server
    #[arg(
        long,
        env = "RAVYRA_BASE_URL",
        default_value = "http://127.0.0.1:8080/v1"
    )]
    base_url: String,

    /// Model id served by the backend
    #[arg(long, env = "RAVYRA_MODEL", default_value = "qwen4-35b-a3b-ud-iq4_xs")]
    model: String,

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
