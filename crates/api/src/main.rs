//! Composition root and presentation layer (clap CLI + ratatui TUI).

mod agent;
mod cli;
mod mcp_cli;
mod tui;

use anyhow::{Context, Result};
use cli::Cli;
use ravyra_infrastructure::{config, notify, update};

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
    if mcp_cli::is_mcp_request(&args) {
        return mcp_cli::main_entry(&args).await;
    }

    // Parse into `ArgMatches` first: the endpoint arguments need their clap
    // value source, which `Cli::parse()` throws away (m3).
    let (cli, sources) = Cli::parse_with_sources()?;
    let config = config::Config::from_cli(cli, sources)?;
    tui::chrome::theme::configure();
    // m7: an unknown name used to be dropped with `let _ =`, so a typo in
    // `settings.yaml` silently left the default palette in place and the user
    // had no way to tell their setting was ignored. The fallback still happens
    // (a wrong theme name must not stop the program), but it is reported.
    if let Some(theme) = config.settings.theme.as_deref()
        && tui::chrome::theme::set_theme_name(theme).is_none()
    {
        notify::note(format!(
            "Ignoring theme '{theme}' from settings.yaml — unknown name. Valid themes: {}.",
            tui::chrome::theme::all_names()
        ));
    }
    tui::chrome::glyphs::configure();
    agent::run(config).await
}
