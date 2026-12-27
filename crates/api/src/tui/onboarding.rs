//! First-run gate: the two-page persona form shown before the chat opens.
//!
//! Popped whenever the user name or Ravyra's own persona profile is missing. The
//! completed profile is persisted to `persona.yaml` and adopted into the config
//! before the loop starts, so the worker never boots without one. Skipping
//! (Esc) leaves the stored personas untouched, so the form reappears next start.

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyEventKind};

use crate::tui::dialogs::persona::{self, PersonaForm, PersonaFormAction};
use ravyra_infrastructure::config::Config;
use ravyra_infrastructure::persona::Persona;

use super::POLL_INTERVAL;
use super::terminal::Screen;

/// Load the stored profiles into the config, then gate on them: draw the form,
/// pump terminal events until it is submitted or skipped.
pub fn ensure_user_profile(terminal: &mut Screen, config: &mut Config) -> Result<()> {
    let stored = Persona::load(&config.home).context("loading personas")?;
    config.persona = stored.clone();
    if stored.user_name.is_some() && stored.setup_done {
        return Ok(());
    }
    let mut form = PersonaForm::new(&stored);
    loop {
        terminal
            .draw(|frame| persona::draw(frame, frame.area(), &form))
            .context("drawing the persona form")?;
        if !event::poll(POLL_INTERVAL).context("polling terminal events")? {
            continue;
        }
        let Event::Key(key) = event::read().context("reading terminal events")? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match form.handle_key(key.code) {
            PersonaFormAction::Continue => {}
            PersonaFormAction::Skipped => return Ok(()),
            PersonaFormAction::Submitted(persona) => {
                persona.save(&config.home).context("saving personas")?;
                config.persona = *persona;
                return Ok(());
            }
        }
    }
}
