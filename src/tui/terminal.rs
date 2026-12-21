//! Terminal lifecycle: alternate screen, raw mode, input capture, panic hook.
//!
//! Everything that touches the *terminal device* lives here, so the event loop
//! never has to know how a screen is entered or left. The pairing is strict:
//! every `setup()` is followed by exactly one `restore()` on the way out, and
//! the panic hook is the backstop that runs it when the loop unwinds.

use std::io;

use anyhow::{Context, Result};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use crossterm::{execute, terminal};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

/// The concrete terminal type used by the TUI (one alias keeps signatures sane).
pub type Screen = Terminal<CrosstermBackend<io::Stdout>>;

/// Alternate screen + raw mode + mouse capture (SGR 1006 via crossterm)
/// + bracketed paste, in that order.
pub fn setup() -> Result<Screen> {
    let mut stdout = io::stdout();
    execute!(
        stdout,
        terminal::EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )
    .context("entering alternate screen and enabling mouse/paste capture")?;
    terminal::enable_raw_mode().context("enabling raw mode")?;
    let mut terminal =
        Terminal::new(CrosstermBackend::new(stdout)).context("creating terminal backend")?;
    terminal.clear().context("clearing screen")?;
    Ok(terminal)
}

/// Leave the alternate screen and drop raw mode + capture. Never panics: a
/// teardown that can fail is a teardown that can leave the user's shell
/// unreadable, which is the one outcome we must not have.
pub fn restore() {
    let _ = execute!(
        io::stdout(),
        terminal::LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = terminal::disable_raw_mode();
}

/// Restore the terminal even if the app panics, then report the panic.
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        default_hook(info);
    }));
}
