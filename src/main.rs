mod agent;
mod compaction;
mod config;
mod llm;
mod memory;
mod models;
mod persona;
mod plan;
mod prompt;
mod session;
mod settings;
mod tools;
mod tui;
mod ui;

use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

/// Pixy's own agent harness — run independently of pi-agent.
#[derive(Parser, Debug)]
#[command(version, about)]
struct Cli {
    /// Base URL of the OpenAI-compatible LLM server
    #[arg(
        long,
        env = "PIXY_BASE_URL",
        default_value = "http://127.0.0.1:8080/v1"
    )]
    base_url: String,

    /// Model id served by the backend
    #[arg(long, env = "PIXY_MODEL", default_value = "qwen4-35b-a3b-ud-iq4_xs")]
    model: String,

    /// Working directory the agent operates in
    #[arg(long, default_value = ".")]
    workdir: PathBuf,

    /// Directory for sessions and memory
    #[arg(long, env = "PIXY_HOME", default_value = "~/.pixy")]
    home: PathBuf,

    /// Initial user message; omit for interactive REPL mode
    message: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = config::Config::from_cli(cli)?;
    ui::theme::configure();
    if let Some(theme) = config.settings.theme.as_deref() {
        let _ = ui::theme::set_theme_name(theme);
    }
    ui::glyphs::configure();
    agent::run(config).await
}
