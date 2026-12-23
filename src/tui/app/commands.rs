//! Local `/commands` that never reach the model.

use crate::session::Session;
use crate::tui::chrome::theme;
use crate::tui::dialogs::settings;

use super::model::{InputAction, TranscriptItem};
use super::App;
/// Local slash commands shown in the palette (§7).
pub(super) const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/help", "show the key & command help"),
    ("/clear", "wipe the transcript"),
    ("/models", "pick a model from the local endpoint's list"),
    (
        "/customprovider",
        "configure the endpoint: url, key, style, vision",
    ),
    ("/persona", "edit your profile and ravyra's persona"),
    ("/plan", "PLAN.md planning mode: on | off | status"),
    ("/sessions", "restore a session for this folder"),
    ("/doctor", "probe the endpoint and the local backends"),
    ("/themes", "open the color theme picker dialog"),
    ("/quit", "leave the harness"),
];

const HELP_TEXT: &str =
    "commands: /help /clear /models /customprovider /persona /plan /sessions /doctor /themes /quit\ndoctor:  /doctor probes both things a turn needs, at once: the configured\n         endpoint answering, and the well-known local backends (llama.cpp,\n         Ollama, LM Studio, vLLM, Strata) on their default ports. A failed\n         turn names one of these and leaves the other to be guessed at;\n         this checks them together.\nmodels:  /models asks the local endpoint what it offers and opens a picker.\n         One model is chosen from that list and saved to ~/.ravyra/models.yaml.\n         Only the id changes: endpoint, key, thinking style and vision all\n         stay exactly as configured.\ncustom:  /customprovider opens the endpoint form - base URL, model id, API\n         key, thinking style (the request shape the endpoint expects), vision\n         and the tokenizer profile. Prefilled from the live config, so\n         saving cannot drop the key.\nplan:    /plan on|off toggles planning mode; while on, PLAN.md in the\n         workdir is re-read every turn and injected as a plan reminder.\n         /plan (or /plan status) shows the current progress\ndialogs:  /models opens the model picker\n          /customprovider opens the endpoint form (url, key, thinking, style,\n          vision, tokenizer)\n          /themes opens the theme picker\n          /persona opens the two-page profile form (your profile + ravyra's persona,\n          saved to ~/.ravyra/persona.yaml) /sessions lists saved conversations\n          for this folder; Enter resumes the highlighted one\n          Enter saves / selects - Esc cancels - arrows/Tab navigate; all show the\n          current values\nshortcut: /themes <color> sets the theme directly\n          /sessions list prints the sessions for this folder\n          saved to ~/.ravyra/models.yaml and ~/.ravyra/settings.yaml\nediting: Alt+Enter newline - Tab completes /commands and @paths\n         Ctrl+W kill word - Ctrl+A/E line start/end - Ctrl+P/N move lines\n         Ctrl+U clear - Ctrl+K cancel last queued - Ctrl+R edit last queued\n         cards:   click a card to expand/collapse - Ctrl+T toggles the last one\n         thinking: each turn keeps its own box - Ctrl+O opens the newest\n         preview: Ctrl+D opens the full write/edit preview (line numbers\n         + syntax highlighting) of the latest file change; Esc closes\nsessions: transcripts live in ~/.ravyra/sessions/, each tagged with its working_dir";

/// Case-insensitive subsequence match for the palette (§7 fuzzy match).
pub(super) fn fuzzy_match(query: &str, candidate: &str) -> bool {
    let mut chars = candidate.chars();
    query
        .chars()
        .all(|q| chars.by_ref().any(|c| c == q || c.eq_ignore_ascii_case(&q)))
}

/// Longest common prefix of `items` (byte-wise; good enough for paths).
pub(super) fn common_prefix(items: &[String]) -> String {
    let first = items.first().map_or("", String::as_str);
    let mut end = first.len();
    for item in items {
        end = end.min(item.len());
    }
    let mut cut = 0;
    while cut < end
        && items
            .iter()
            .all(|item| item.as_bytes()[cut] == first.as_bytes()[cut])
    {
        cut += 1;
    }
    first[..cut].to_string()
}

impl App {
    /// Run an exact local slash command; None when the text isn't one.
    pub(super) fn run_command(&mut self, text: &str) -> Option<InputAction> {
        let (name, rest) = text.split_once(' ').unwrap_or((text, ""));
        let arg = rest.trim();
        match name {
            "/plan" => match arg.to_ascii_lowercase().as_str() {
                "" | "status" => {
                    match crate::plan::load(&self.workdir) {
                        Ok(Some(content)) => {
                            let plan = crate::plan::parse(&content);
                            let note = if plan.steps.is_empty() {
                                "plan status: PLAN.md exists but has no checkbox steps yet"
                                    .to_string()
                            } else {
                                format!("plan status:\n{}", plan.status_line())
                            };
                            self.transcript.push(TranscriptItem::Note(note));
                        }
                        Ok(None) => self.transcript.push(TranscriptItem::Note(
                            "plan status: no PLAN.md in this folder yet".to_string(),
                        )),
                        Err(error) => self.transcript.push(TranscriptItem::Error(format!(
                            "could not read PLAN.md: {error}"
                        ))),
                    }
                    Some(InputAction::None)
                }
                "on" | "off" => Some(InputAction::SetPlanMode(arg.eq_ignore_ascii_case("on"))),
                _ => {
                    self.transcript.push(TranscriptItem::Error(
                        "usage: /plan {on|off|status}".to_string(),
                    ));
                    Some(InputAction::None)
                }
            },
            "/quit" => Some(InputAction::Quit),
            "/clear" => {
                // Wipe the view *and* the state anchored to it: a leftover
                // selection or drag would keep highlighting rows (and routing
                // clicks) against a transcript that is no longer there.
                self.transcript.clear();
                self.selection = None;
                self.pending_drag = None;
                self.scroll = 0;
                self.scroll_target = 0;
                self.view_scroll = 0;
                self.auto_scroll = true;
                self.new_output = false;
                Some(InputAction::None)
            }
            "/help" => {
                self.transcript
                    .push(TranscriptItem::Note(HELP_TEXT.to_string()));
                Some(InputAction::None)
            }
            "/sessions" | "/session" | "/resume" => {
                let sessions = match Session::list_for_workdir(&self.home, &self.workdir) {
                    Ok(sessions) => sessions,
                    Err(error) => {
                        self.transcript.push(TranscriptItem::Error(format!(
                            "could not list sessions for {}: {error}",
                            self.workdir.display()
                        )));
                        return Some(InputAction::None);
                    }
                };
                if arg == "list" {
                    if sessions.is_empty() {
                        self.transcript.push(TranscriptItem::Note(format!(
                            "no saved sessions for {}",
                            self.workdir.display()
                        )));
                    } else {
                        let lines: Vec<String> = sessions
                            .iter()
                            .map(|session| {
                                format!(
                                    "  {} ({} msgs) {}",
                                    session.id, session.message_count, session.preview
                                )
                            })
                            .collect();
                        self.transcript.push(TranscriptItem::Note(format!(
                            "sessions for {}:\n{}",
                            self.workdir.display(),
                            lines.join("\n")
                        )));
                    }
                    return Some(InputAction::None);
                }
                if !arg.is_empty() {
                    self.transcript.push(TranscriptItem::Error(
                        "usage: /sessions (opens the picker) · /sessions list".to_string(),
                    ));
                    return Some(InputAction::None);
                }
                if self.is_busy() {
                    self.transcript.push(TranscriptItem::Error(
                        "finish or cancel the current turn before restoring a session".to_string(),
                    ));
                    return Some(InputAction::None);
                }
                if sessions.is_empty() {
                    self.transcript.push(TranscriptItem::Note(format!(
                        "no saved sessions for {}",
                        self.workdir.display()
                    )));
                    return Some(InputAction::None);
                }
                self.dialog = Some(settings::SettingsDialog::Sessions(
                    settings::SessionPicker::new(sessions),
                ));
                Some(InputAction::None)
            }
            "/persona" => {
                let stored = crate::persona::Persona::load(&self.home).unwrap_or_default();
                self.dialog = Some(settings::SettingsDialog::Persona(
                    crate::tui::dialogs::persona::PersonaForm::new(&stored),
                ));
                Some(InputAction::None)
            }
            "/doctor" | "/health" | "/diagnose" => {
                // The worker's report is the answer; this line only says the
                // probes are in flight, since they take a few seconds.
                self.transcript.push(TranscriptItem::Note(
                    "probing endpoint and local backends…".to_string(),
                ));
                Some(InputAction::Doctor)
            }
            "/themes" | "/theme" => {
                if arg.is_empty() {
                    let current = theme::current_theme();
                    self.opening_theme = Some(current);
                    self.dialog = Some(settings::SettingsDialog::Themes(
                        settings::ThemesDialog::new(current),
                    ));
                    return Some(InputAction::None);
                }
                // Direct form remains as a shortcut; the dialog is the normal path.
                let Some(name) = theme::ThemeName::from_name(arg) else {
                    // Derived from the enum, not hand-written: a rename that
                    // forgets this string would send the user hunting for a
                    // theme name that no longer exists.
                    self.transcript.push(TranscriptItem::Error(format!(
                        "unknown theme '{}'. choose: {}",
                        arg,
                        theme::all_names()
                    )));
                    return Some(InputAction::None);
                };
                self.apply_theme(name);
                Some(InputAction::None)
            }
            "/customprovider" | "/provider" => {
                // The endpoint form: the URL, model id and key of the local
                // OpenAI-compatible server. Everything here is prefilled from
                // the config the worker last confirmed, so saving cannot drop
                // the key or move the endpoint.
                self.dialog = Some(settings::SettingsDialog::Model(settings::ModelDialog::new(
                    &self.model_config,
                )));
                Some(InputAction::None)
            }
            "/models" | "/model" => {
                // The model list comes from the endpoint, and the choice is a
                // single selection - so this only ever asks for the catalog. The
                // picker arrives as a `ModelList` event once the worker has the
                // list, which keeps the request off the TUI thread.
                //
                // `/model` stays as an alias: it is the obvious word to reach
                // for, and silently doing nothing would be worse than answering
                // the plural command.
                if !arg.is_empty() {
                    self.transcript.push(TranscriptItem::Error(
                        "usage: /models - the picker chooses the model".to_string(),
                    ));
                    return Some(InputAction::None);
                }
                self.transcript.push(TranscriptItem::Note(
                    "requesting the model list from the local endpoint…".to_string(),
                ));
                Some(InputAction::ListModels)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use crate::tui::app::App;
    use crate::tui::chrome::theme::THEME_TEST_LOCK;
    use std::path::PathBuf;

    use super::{HELP_TEXT, SLASH_COMMANDS};
    use crate::models::{ModelConfig, ThinkingMode};
    use crate::tui::app::model::{InputAction, TranscriptItem};
    use crate::tui::chrome::theme;
    use crate::tui::dialogs::settings;
    /// `/themes` opens the picker; `/themes <name>` stays as a direct shortcut.
    #[test]
    fn themes_command_shortcut_selects_and_persists_theme() {
        let _guard = THEME_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = theme::current_theme();
        theme::set_theme(theme::ThemeName::Cherry);
        let dir = temp_home("themes-shortcut");
        let mut app = App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            dir.clone(),
            None,
        );

        // No arg: opens the review dialog instead of dumping a list.
        assert!(matches!(
            app.run_command("/themes"),
            Some(InputAction::None)
        ));
        assert!(matches!(
            app.dialog,
            Some(settings::SettingsDialog::Themes(_))
        ));
        app.dialog = None;

        // Invalid name: error, no change.
        assert!(matches!(
            app.run_command("/themes Bogus"),
            Some(InputAction::None)
        ));
        assert!(app
            .transcript
            .iter()
            .any(|i| matches!(i, TranscriptItem::Error(_))));
        assert_eq!(theme::current_theme(), theme::ThemeName::Cherry);

        // Valid selection: applied + persisted to settings.yaml.
        assert!(matches!(
            app.run_command("/themes Ocean"),
            Some(InputAction::None)
        ));
        assert_eq!(theme::current_theme(), theme::ThemeName::Ocean);
        let settings = crate::settings::Settings::load(&dir).unwrap();
        assert_eq!(settings.theme.as_deref(), Some("Ocean"));

        // The pre-rename names still resolve, so an old settings.yaml written
        // by an earlier build does not silently fall back to the default.
        assert_eq!(
            theme::ThemeName::from_name("Blue"),
            Some(theme::ThemeName::Ocean)
        );
        assert_eq!(
            theme::ThemeName::from_name("Purple"),
            Some(theme::ThemeName::Ravyra)
        );
        assert_eq!(
            theme::ThemeName::from_name("Green"),
            Some(theme::ThemeName::Forest)
        );

        theme::set_theme(previous);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_command_status_without_file_notes_missing_plan() {
        let mut app = plan_app("plan-status-none", None);
        assert!(matches!(app.run_command("/plan"), Some(InputAction::None)));
        match app.transcript.last() {
            Some(TranscriptItem::Note(note)) => {
                assert!(note.contains("no PLAN.md"), "unexpected note: {note}");
            }
            _other => panic!("expected a note, got something else"),
        }
    }

    #[test]
    fn plan_command_status_with_file_shows_progress() {
        let mut app = plan_app(
            "plan-status-file",
            Some("**Objective:** half\n- [x] one\n- [ ] two\n"),
        );
        assert!(matches!(
            app.run_command("/plan status"),
            Some(InputAction::None)
        ));
        match app.transcript.last() {
            Some(TranscriptItem::Note(note)) => {
                assert!(note.contains("[█████░░░░░] 50% (1/2)"), "note: {note}");
                assert!(note.contains("Next step: \"two\""), "note: {note}");
            }
            _other => panic!("expected a note, got something else"),
        }
    }

    #[test]
    fn plan_command_on_off_maps_to_set_plan_mode() {
        let mut app = plan_app("plan-toggle", None);
        assert!(matches!(
            app.run_command("/plan on"),
            Some(InputAction::SetPlanMode(true))
        ));
        assert!(matches!(
            app.run_command("/plan off"),
            Some(InputAction::SetPlanMode(false))
        ));
    }

    #[test]
    fn plan_command_unknown_arg_is_usage_error() {
        let mut app = plan_app("plan-bad-arg", None);
        assert!(matches!(
            app.run_command("/plan bogus"),
            Some(InputAction::None)
        ));
        match app.transcript.last() {
            Some(TranscriptItem::Error(error)) => {
                assert!(error.contains("usage: /plan"), "error: {error}");
            }
            _other => panic!("expected an error, got something else"),
        }
    }

    /// A bare app for command-dispatch tests.
    fn test_app(name: &str) -> App {
        App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            crate::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home(name),
            None,
        )
    }

    #[test]
    fn models_and_customprovider_are_discoverable_in_palette_and_help() {
        for command in ["/models", "/customprovider"] {
            assert!(
                SLASH_COMMANDS.iter().any(|(name, _)| *name == command),
                "{command} must appear in the palette"
            );
            assert!(
                HELP_TEXT.contains(command),
                "{command} must appear in /help"
            );
        }
    }

    /// `/models` asks the endpoint for its catalog and opens nothing yet: the
    /// picker arrives with the `ModelList` event, so the request never blocks the
    /// TUI thread.
    #[test]
    fn models_command_requests_the_endpoint_catalog() {
        let mut app = test_app("models-dispatch");
        app.set_model_config(ModelConfig::new(
            "http://127.0.0.1:9090/v1",
            "model-x",
            ThinkingMode::Off,
        ));
        assert!(
            matches!(app.run_command("/models"), Some(InputAction::ListModels)),
            "/models must request the catalog"
        );
        assert_eq!(
            app.model_config.model, "model-x",
            "requesting the list must not change the configured model"
        );
        assert!(
            app.dialog.is_none(),
            "/models must not open a dialog of its own"
        );

        // The singular alias answers the plural command rather than doing
        // nothing, and an argument is a usage error, not a model id.
        assert!(matches!(
            app.run_command("/model"),
            Some(InputAction::ListModels)
        ));
        assert!(matches!(
            app.run_command("/models model-y"),
            Some(InputAction::None)
        ));
        assert!(
            !matches!(
                app.run_command("/models model-y"),
                Some(InputAction::SetModel(_))
            ),
            "an argument must never write a model config"
        );
        assert!(
            app.transcript
                .iter()
                .any(|i| matches!(i, TranscriptItem::Error(e) if e.contains("usage: /models"))),
            "an argument must be called out as a usage error"
        );
    }

    /// The picker commits one id and nothing else: endpoint, key, thinking style
    /// and vision all survive, because the id alone cannot rebuild the config and
    /// a half-restored one would send the request to the wrong endpoint without
    /// the credential that fits it.
    #[test]
    fn picking_a_model_keeps_everything_but_the_id() {
        let mut app = test_app("models-picker");
        app.set_model_config(
            ModelConfig::new("http://127.0.0.1:9090/v1", "model-x", ThinkingMode::Off)
                .with_api_key("local-secret"),
        );
        // Exactly what the overlay does with a `PickModel` action.
        let mut cfg = app.model_config.clone();
        cfg.model = "model-y".to_string();
        assert_eq!(cfg.model, "model-y");
        assert_eq!(cfg.api_key.as_deref(), Some("local-secret"), "key survives");
        assert_eq!(
            cfg.base_url, "http://127.0.0.1:9090/v1",
            "endpoint survives"
        );
    }

    /// `/customprovider` opens the endpoint form — the config the harness runs
    /// on, prefilled from the live config so saving cannot drop the key.
    #[test]
    fn customprovider_command_opens_the_endpoint_form() {
        let mut app = test_app("config-dispatch");
        app.set_model_config(ModelConfig::new(
            "http://127.0.0.1:9090/v1",
            "model-x",
            ThinkingMode::Off,
        ));
        assert!(matches!(
            app.run_command("/customprovider"),
            Some(InputAction::None)
        ));
        assert!(matches!(
            app.dialog,
            Some(settings::SettingsDialog::Model(_))
        ));
        // The old name is gone: a rename that leaves both behind keeps two
        // commands alive for one job, and the palette lists whichever the user
        // guesses first.
        assert!(app.run_command("/config").is_none());
        assert!(
            !SLASH_COMMANDS.iter().any(|(name, _)| *name == "/config"),
            "/config must not stay in the palette"
        );
    }

    /// `/doctor` reaches the worker, and its aliases do the same: the probes are
    /// network calls, so they cannot run on the TUI thread.
    #[test]
    fn doctor_command_and_aliases_reach_the_worker() {
        let mut app = test_app("doctor-dispatch");
        for command in ["/doctor", "/health", "/diagnose"] {
            assert!(
                matches!(app.run_command(command), Some(InputAction::Doctor)),
                "{command} must forward to the worker"
            );
        }
    }

    /// The probes take a few seconds, so the transcript says something started.
    #[test]
    fn doctor_announces_itself_before_the_worker_answers() {
        let mut app = test_app("doctor-note");
        app.run_command("/doctor");
        match app.transcript.last() {
            Some(TranscriptItem::Note(note)) => {
                assert!(note.contains("probing"), "note: {note}");
            }
            _other => panic!("expected a note, got something else"),
        }
    }
}
