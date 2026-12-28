//! Modal overlays: settings dialog and diff preview.

use crate::tui::chrome::theme;
use crate::tui::dialogs::settings;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use ravyra_infrastructure::persona::Persona;

use super::App;
use super::model::{InputAction, TranscriptItem};
impl App {
    /// Route a key to the open settings dialog and apply its result.
    pub(super) fn handle_dialog_key(&mut self, key: KeyEvent) -> InputAction {
        // Ctrl+C dismisses the dialog too, matching the layered-Esc contract.
        if key.code == KeyCode::Esc
            || (key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('c' | 'C')))
        {
            if let Some(settings::SettingsDialog::Themes(_)) = self.dialog {
                theme::set_theme(self.opening_theme.unwrap_or_default());
            }
            self.dialog = None;
            return InputAction::None;
        }
        let Some(mut dialog) = self.dialog.take() else {
            return InputAction::None;
        };
        match dialog.handle_key(key.code) {
            settings::DialogAction::Continue => {
                self.dialog = Some(dialog);
                InputAction::None
            }
            settings::DialogAction::Cancelled => {
                if let settings::SettingsDialog::Themes(_) = dialog {
                    theme::set_theme(self.opening_theme.unwrap_or_default());
                }
                InputAction::None
            }
            settings::DialogAction::Model(cfg) => {
                self.transcript.push(TranscriptItem::Note(format!(
                    "applying local model config: {}",
                    cfg.summary()
                )));
                InputAction::SetModel(cfg)
            }
            settings::DialogAction::Preview(name) => {
                theme::set_theme(name);
                self.dialog = Some(dialog);
                InputAction::None
            }
            settings::DialogAction::Theme(name) => {
                self.apply_theme(name);
                InputAction::None
            }
            settings::DialogAction::PickModel(model) => {
                // Only the id moves. Endpoint, key, thinking and vision stay
                // exactly as configured, and sending the whole config back is
                // what makes the worker persist it to `models.yaml` like any
                // other model change.
                let mut cfg = self.model_config.clone();
                cfg.model = model.clone();
                self.transcript
                    .push(TranscriptItem::Note(format!("switching model to {model}")));
                InputAction::SetModel(cfg)
            }
            settings::DialogAction::Restore(info) => self.restore_session(&info),
            settings::DialogAction::Persona(persona) => {
                self.dialog = None;
                self.save_persona(&persona)
            }
        }
    }

    /// Persist a submitted persona form to `~/.ravyra/persona.yaml`.
    fn save_persona(&mut self, persona: &Persona) -> InputAction {
        match persona.save(&self.home) {
            Ok(()) => {
                // The name labels the transcript and the input pane, so it
                // takes effect here rather than waiting for the next session.
                self.user_name = persona.display_name().to_string();
                self.transcript.push(TranscriptItem::Note(format!(
                    "persona saved to ~/.ravyra/persona.yaml (talking to {} from now on)",
                    self.user_name
                )));
            }
            Err(error) => self.transcript.push(TranscriptItem::Error(format!(
                "could not save persona: {error}"
            ))),
        }
        InputAction::None
    }

    /// Apply a theme immediately and persist it to ~/.ravyra/settings.yaml.
    pub(super) fn apply_theme(&mut self, name: theme::ThemeName) {
        theme::set_theme(name);
        self.opening_theme = Some(name);
        let mut settings =
            ravyra_infrastructure::settings::Settings::load(&self.home).unwrap_or_default();
        settings.theme = Some(name.label().to_string());
        match settings.save(&self.home) {
            Ok(()) => self.transcript.push(TranscriptItem::Note(format!(
                "theme set to {} (saved to ~/.ravyra/settings.yaml)",
                name.label()
            ))),
            Err(error) => self.transcript.push(TranscriptItem::Error(format!(
                "theme applied for this session but could not save: {error}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::App;
    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;
    use std::path::PathBuf;

    use crate::tui::chrome::theme::THEME_TEST_LOCK;

    use ravyra_infrastructure::models::ThinkingMode;
    use ravyra_infrastructure::models::ThinkingStyle;

    use crate::tui::app::model::InputAction;
    use crate::tui::chrome::theme;
    use crate::tui::dialogs::settings;
    #[test]
    fn config_command_opens_dialog_and_submits_config() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("model-dialog"),
            None,
        );
        type_command(&mut app, "/customprovider");
        assert!(matches!(
            app.dialog,
            Some(settings::SettingsDialog::Model(_))
        ));

        // Walk every field, then submit on the last one. The count comes from
        // the live dialog, so adding a field cannot desync this test.
        let fields = match &app.dialog {
            Some(settings::SettingsDialog::Model(dialog)) => dialog.field_count(),
            _ => panic!("/customprovider did not open the endpoint dialog"),
        };
        for _ in 0..fields - 1 {
            assert!(matches!(
                app.handle_key(key(KeyCode::Enter)),
                InputAction::None
            ));
        }
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::SetModel(cfg)
                if cfg.base_url == "http://127.0.0.1:8080/v1"
                    && cfg.model == "test-model"
                    && cfg.thinking == ThinkingMode::Off
                    && cfg.thinking_style == ThinkingStyle::None
        ));
        assert!(app.dialog.is_none());
    }

    #[test]
    fn model_dialog_cancel_keeps_editable_input_out_of_transcript() {
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home("model-cancel"),
            None,
        );
        type_command(&mut app, "/customprovider");
        assert!(matches!(
            app.handle_key(key(KeyCode::Esc)),
            InputAction::None
        ));
        assert!(app.dialog.is_none());
        assert!(app.input.is_empty(), "dialog keys must not leak into input");
    }

    #[test]
    fn persona_command_opens_dialog_and_saves_on_submit() {
        let home = temp_home("persona-save");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            home.clone(),
            None,
        );
        type_command(&mut app, "/persona");
        assert!(matches!(
            app.dialog,
            Some(settings::SettingsDialog::Persona(_))
        ));

        // Name the user, then Tab across the remaining 12 fields; Enter on
        // the last one submits the whole form.
        for c in "Friend".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        for _ in 0..12 {
            app.handle_key(key(KeyCode::Tab));
        }
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::None
        ));
        assert!(app.dialog.is_none());

        let persona = ravyra_infrastructure::persona::Persona::load(&home).expect("saved personas");
        assert_eq!(persona.user_name.as_deref(), Some("Friend"));
        assert!(persona.setup_done);

        // The name labels the transcript and the input pane, so saving the form
        // takes effect in this session instead of waiting for the next one.
        assert_eq!(app.user_name, "Friend");
    }

    #[test]
    fn persona_dialog_esc_cancels_without_saving() {
        let home = temp_home("persona-cancel");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            home.clone(),
            None,
        );
        type_command(&mut app, "/persona");
        assert!(matches!(
            app.dialog,
            Some(settings::SettingsDialog::Persona(_))
        ));
        for c in "Friend".chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
        assert!(matches!(
            app.handle_key(key(KeyCode::Esc)),
            InputAction::None
        ));
        assert!(app.dialog.is_none());
        assert!(
            !ravyra_infrastructure::persona::persona_path(&home).exists(),
            "Esc must not write persona.yaml"
        );
    }

    #[test]
    fn themes_command_opens_dialog_previews_and_saves() {
        let _guard = THEME_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = theme::current_theme();
        theme::set_theme(theme::ThemeName::Cherry);
        let home = temp_home("themes-save");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            home.clone(),
            None,
        );

        type_command(&mut app, "/themes");
        assert!(matches!(
            app.dialog,
            Some(settings::SettingsDialog::Themes(_))
        ));

        assert!(matches!(
            app.handle_key(key(KeyCode::Right)),
            InputAction::None
        ));
        assert_eq!(theme::current_theme(), theme::ThemeName::Forest);
        assert!(matches!(
            app.handle_key(key(KeyCode::Right)),
            InputAction::None
        ));
        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::None
        ));
        assert!(app.dialog.is_none());

        let settings =
            ravyra_infrastructure::settings::Settings::load(&home).expect("saved settings");
        assert_eq!(
            settings.theme.as_deref(),
            Some(theme::ThemeName::Ocean.label())
        );
        theme::set_theme(previous);
    }

    #[test]
    fn themes_dialog_cancel_restores_original_theme() {
        let _guard = THEME_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = theme::current_theme();
        theme::set_theme(theme::ThemeName::Cherry);
        let home = temp_home("themes-cancel");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            PathBuf::from("/tmp"),
            home.clone(),
            None,
        );

        type_command(&mut app, "/themes");
        app.handle_key(key(KeyCode::Right));
        assert_eq!(theme::current_theme(), theme::ThemeName::Forest);
        assert!(matches!(
            app.handle_key(key(KeyCode::Esc)),
            InputAction::None
        ));
        assert_eq!(theme::current_theme(), theme::ThemeName::Cherry);
        assert!(app.dialog.is_none());
        assert!(
            ravyra_infrastructure::settings::Settings::load(&home)
                .expect("settings load")
                .theme
                .is_none(),
            "cancel must not persist a theme"
        );
        theme::set_theme(previous);
    }
}
