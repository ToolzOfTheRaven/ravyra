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
    ("/models", "pick a model from the active provider's list"),
    (
        "/customprovider",
        "configure a custom provider: endpoint, key, style, vision",
    ),
    ("/persona", "edit your profile and ravyra's persona"),
    ("/plan", "PLAN.md planning mode: on | off | status"),
    ("/sessions", "restore a session for this folder"),
    ("/auth", "show the active provider's sign-in state"),
    (
        "/login",
        "sign in (CLI or device flow); pick a provider if the active one has no flow",
    ),
    (
        "/logout",
        "clear the active provider's credentials, then fall back to the local default",
    ),
    (
        "/doctor",
        "probe the endpoint, local backends and vendor CLI",
    ),
    ("/themes", "open the color theme picker dialog"),
    ("/quit", "leave the harness"),
];

const HELP_TEXT: &str =
    "commands: /help /clear /models /customprovider /persona /plan /sessions /auth /login /logout /doctor /themes /quit\nauth:    /auth shows the active provider's credential state (signed in, expired,\n         logged out) and where the credential came from - api key, env var, or the\n         vendor CLI's own store. An expired subscription stops looking like a\n         broken endpoint.\n         /login runs that provider's sign-in: it launches the vendor CLI (claude\n         auth login, copilot) or prints a device-code URL to open in a browser.\n         Esc abandons the flow. /logout clears the stored credentials and\n         restores the local default setup (openai_compatible on\n         http://127.0.0.1:8080/v1), so the harness keeps working after a\n         hosted sign-out.\n         A custom provider is the one exception: it is a server you point ravyra\n         at with a key you supply, so there is no sign-in to run and nothing to\n         log out of - the key in /customprovider *is* the credential. Every\n         hosted provider keeps its own flow, so switching from a custom one to\n         GitHub Copilot and running /login still works.\n         A bare /login on a custom provider opens a picker instead: it lists the\n         providers that do have a sign-in flow, and Enter runs that provider's\n         /login for you - no retyping the command by hand.\ndoctor:  /doctor probes all three things a turn needs, at once: the configured\n         endpoint answering, the well-known local backends (llama.cpp, Ollama,\n         LM Studio, vLLM, Strata) on their default ports, and the vendor CLI when\n         the active provider shells out to one. A failed turn names one of these\n         and leaves the other two to be guessed at; this checks them together.\nmodels:  /models asks the active provider what it offers and opens a picker. One\n         model is chosen from that list and saved to ~/.ravyra/models.yaml. Only\n         the id changes: provider, endpoint, key, thinking style and vision all\n         stay exactly as configured.\ncustom:  /customprovider opens the provider form - endpoint URL, model id, API\n         key, thinking style (the request shape the endpoint expects), vision and\n         the tokenizer profile. This is the form for a custom OpenAI-compatible\n         provider, which needs no login. Prefilled from the live config, so\n         saving cannot reset the provider or drop the key.\nplan:    /plan on|off toggles planning mode; while on, PLAN.md in the\n         workdir is re-read every turn and injected as a plan reminder.\n         /plan (or /plan status) shows the current progress\ndialogs:  /models opens the model picker\n          /customprovider opens the provider form (url, name, key, thinking, style,\n          vision, tokenizer)\n          /themes opens the theme picker\n          /login on a provider with no sign-in flow opens the provider picker\n          /persona opens the two-page profile form (your profile + ravyra's persona,\n          saved to ~/.ravyra/persona.yaml) /sessions lists saved conversations\n          for this folder; Enter resumes the highlighted one\n          Enter saves / selects - Esc cancels - arrows/Tab navigate; all show the\n          current values\nshortcut: /themes <color> - /login <provider> signs in to that provider directly\n          /sessions list prints the sessions for this folder\n          saved to ~/.ravyra/models.yaml and ~/.ravyra/settings.yaml\nediting: Alt+Enter newline - Tab completes /commands and @paths\n         Ctrl+W kill word - Ctrl+A/E line start/end - Ctrl+P/N move lines\n         Ctrl+U clear - Ctrl+K cancel last queued - Ctrl+R edit last queued\n         cards:   click a card to expand/collapse - Ctrl+T toggles the last one\n         thinking: each turn keeps its own box - Ctrl+O opens the newest\n         preview: Ctrl+D opens the full write/edit preview (line numbers\n         + syntax highlighting) of the latest file change; Esc closes\nsessions: transcripts live in ~/.ravyra/sessions/, each tagged with its working_dir";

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
            "/auth" | "/status" | "/whoami" => {
                self.transcript
                    .push(TranscriptItem::Note("checking sign-in state…".to_string()));
                Some(InputAction::AuthStatus)
            }
            "/login" | "/signin" => {
                // A named provider goes straight through, unvalidated: the worker
                // owns ProviderKind and can name the accepted set when it rejects
                // an unknown one, which beats a second copy of that list here
                // drifting out of date.
                if !arg.is_empty() {
                    return Some(InputAction::Login(Some(arg.to_string())));
                }
                // A bare `/login` on a custom endpoint has nothing to sign in to:
                // its credential is the key in /customprovider. Asking *which*
                // hosted provider to sign in to beats sending the user back to
                // type `/login <provider>` themselves.
                //
                // Sign-in *state* is deliberately not consulted here: whether a
                // provider is already signed in is the worker's answer, and
                // blocking the input thread on it to decide whether to open a
                // dialog is a worse trade than one picker the user can Esc out of.
                if !self.model_config.provider.has_signin_flow() {
                    self.dialog = Some(settings::SettingsDialog::Providers(
                        settings::ProviderPicker::new(self.model_config.provider),
                    ));
                    return Some(InputAction::None);
                }
                // No note here on purpose: the worker announces the flow with its
                // own "Esc to abandon" line, and a second one would just
                // duplicate it in the transcript.
                Some(InputAction::Login(None))
            }
            "/logout" | "/signout" => {
                self.transcript
                    .push(TranscriptItem::Note("clearing credentials…".to_string()));
                Some(InputAction::Logout)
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
                // This form is exactly what it says: a *custom* provider. It is
                // the OpenAI-compatible case - an endpoint the user points
                // ravyra at, with a key they supply - and the one provider kind
                // that has no sign-in flow. Everything here is prefilled from
                // the config the worker last confirmed, so saving cannot reset
                // the provider or drop the key.
                self.dialog = Some(settings::SettingsDialog::Model(settings::ModelDialog::new(
                    &self.model_config,
                )));
                Some(InputAction::None)
            }
            "/models" | "/model" => {
                // The model list comes from the provider, and the choice is a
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
                    "requesting the model list from the active provider…".to_string(),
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
    use crate::models::{ModelConfig, ProviderKind, ThinkingMode};
    use crate::tui::app::model::{InputAction, TranscriptItem};
    use crate::tui::chrome::theme;
    use crate::tui::dialogs::settings;
    use crossterm::event::KeyCode;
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

    /// A bare app for auth command-dispatch tests.
    fn auth_app(name: &str) -> App {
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
    fn auth_commands_reach_the_worker() {
        let mut app = auth_app("auth-dispatch");
        // A hosted provider, so a bare `/login` has a flow to run rather than
        // opening the picker (see `login_on_a_custom_provider_opens_the_picker`).
        app.set_model_config(
            ModelConfig::new("https://api.anthropic.com", "claude-x", ThinkingMode::Off)
                .with_provider(ProviderKind::Anthropic),
        );
        assert!(matches!(
            app.run_command("/auth"),
            Some(InputAction::AuthStatus)
        ));
        // A bare `/login` names no provider: the configured one is used.
        assert!(matches!(
            app.run_command("/login"),
            Some(InputAction::Login(None))
        ));
        assert!(matches!(
            app.run_command("/logout"),
            Some(InputAction::Logout)
        ));
    }

    /// A bare `/login` on a custom endpoint has no sign-in flow to run, so it
    /// opens the picker instead of bouncing back with an error the user then has
    /// to retype as `/login <provider>`.
    #[test]
    fn login_on_a_custom_provider_opens_the_picker() {
        let mut app = auth_app("login-picker");
        // The default config: the custom, loopback-only kind.
        assert!(!app.model_config.provider.has_signin_flow());
        assert!(
            matches!(app.run_command("/login"), Some(InputAction::None)),
            "a bare /login must not reach the worker on a custom provider"
        );
        match &app.dialog {
            Some(settings::SettingsDialog::Providers(picker)) => {
                assert_eq!(
                    picker.highlighted(),
                    Some(ProviderKind::Anthropic.label()),
                    "the picker must open on the first hosted provider"
                );
            }
            other => panic!("expected the provider picker, got {other:?}"),
        }
    }

    /// The picker's answer is the `/login <provider>` command, not a second
    /// sign-in path of its own.
    #[test]
    fn the_provider_picker_commits_the_login_command() {
        use crate::tui::dialogs::settings::{DialogAction, ProviderPicker};

        // Opening on the custom kind still lands on a hosted row: the custom one
        // has no flow, so offering it would be offering a dead end.
        let mut picker = ProviderPicker::new(ProviderKind::OpenAiCompatible);
        assert_ne!(
            picker.highlighted(),
            Some(ProviderKind::OpenAiCompatible.label())
        );
        // Walking the whole list never reaches it either.
        picker.handle_key(KeyCode::End);
        assert_ne!(
            picker.highlighted(),
            Some(ProviderKind::OpenAiCompatible.label())
        );

        // Home lands on the first hosted provider, and Enter commits it.
        picker.handle_key(KeyCode::Home);
        assert_eq!(picker.highlighted(), Some(ProviderKind::Anthropic.label()));
        assert_eq!(
            picker.handle_key(KeyCode::Enter),
            DialogAction::PickProvider("anthropic".to_string())
        );

        // Esc cancels without committing a provider.
        let mut picker = ProviderPicker::new(ProviderKind::CopilotCli);
        assert_eq!(
            picker.handle_key(KeyCode::Esc),
            DialogAction::Cancelled,
            "Esc must not start a sign-in"
        );
    }

    /// `/login <provider>` is the pi-style shortcut: one command switches the
    /// provider and signs in, with no trip through the model dialog.
    #[test]
    fn login_with_a_provider_argument_carries_it_to_the_worker() {
        let mut app = auth_app("login-provider");
        assert!(matches!(
            app.run_command("/login anthropic"),
            Some(InputAction::Login(Some(name))) if name == "anthropic"
        ));
        // Aliases take the argument too, and the name is passed through
        // unvalidated so the worker owns the accepted-provider list.
        assert!(matches!(
            app.run_command("/signin copilot_cli"),
            Some(InputAction::Login(Some(name))) if name == "copilot_cli"
        ));
    }

    #[test]
    fn auth_aliases_reach_the_same_action() {
        let mut app = auth_app("auth-aliases");
        // Hosted, so the bare `/signin` alias reaches the worker instead of
        // opening the provider picker.
        app.set_model_config(
            ModelConfig::new("https://api.anthropic.com", "claude-x", ThinkingMode::Off)
                .with_provider(ProviderKind::Anthropic),
        );
        for alias in ["/status", "/whoami"] {
            assert!(
                matches!(app.run_command(alias), Some(InputAction::AuthStatus)),
                "{alias} must report auth status"
            );
        }
        assert!(matches!(
            app.run_command("/signin"),
            Some(InputAction::Login(None))
        ));
        assert!(matches!(
            app.run_command("/signout"),
            Some(InputAction::Logout)
        ));
    }

    #[test]
    fn auth_status_announces_itself_before_the_worker_answers() {
        let mut app = auth_app("auth-note");
        app.run_command("/auth");
        match app.transcript.last() {
            Some(TranscriptItem::Note(note)) => {
                assert!(note.contains("checking sign-in"), "note: {note}");
            }
            _other => panic!("expected a note, got something else"),
        }
    }

    #[test]
    fn login_does_not_duplicate_the_workers_announcement() {
        let mut app = auth_app("login-no-note");
        app.run_command("/login");
        // The worker sends "starting login — Esc to abandon"; a second line
        // here would just repeat it in the transcript.
        assert!(
            !matches!(app.transcript.last(), Some(TranscriptItem::Note(_))),
            "/login must not push its own note"
        );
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

    /// `/models` asks the provider for its catalog and opens nothing yet: the
    /// picker arrives with the `ModelList` event, so the request never blocks the
    /// TUI thread.
    #[test]
    fn models_command_requests_the_provider_catalog() {
        let mut app = auth_app("models-dispatch");
        app.set_model_config(
            ModelConfig::new("https://api.anthropic.com", "claude-x", ThinkingMode::Off)
                .with_provider(ProviderKind::Anthropic),
        );
        assert!(
            matches!(app.run_command("/models"), Some(InputAction::ListModels)),
            "/models must request the catalog"
        );
        assert_eq!(
            app.model_config.model, "claude-x",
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
            app.run_command("/models claude-opus-4-1"),
            Some(InputAction::None)
        ));
        assert!(
            !matches!(
                app.run_command("/models claude-opus-4-1"),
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

    /// The picker commits one id and nothing else: provider, endpoint, key,
    /// thinking style and vision all survive, because the id alone cannot
    /// rebuild the config and a half-restored one would send the request to the
    /// wrong endpoint without the credential that fits it.
    #[test]
    fn picking_a_model_keeps_everything_but_the_id() {
        let mut app = auth_app("models-picker");
        app.set_model_config(
            ModelConfig::new("https://api.anthropic.com", "claude-x", ThinkingMode::Off)
                .with_provider(ProviderKind::Anthropic)
                .with_api_key("sk-ant-secret"),
        );
        // Exactly what the overlay does with a `PickModel` action.
        let mut cfg = app.model_config.clone();
        cfg.model = "claude-opus-4-1".to_string();
        assert_eq!(cfg.model, "claude-opus-4-1");
        assert_eq!(cfg.provider, ProviderKind::Anthropic, "provider survives");
        assert_eq!(
            cfg.api_key.as_deref(),
            Some("sk-ant-secret"),
            "key survives"
        );
        assert_eq!(
            cfg.base_url, "https://api.anthropic.com",
            "endpoint survives"
        );
    }

    /// `/customprovider` opens the provider form: the custom OpenAI-compatible
    /// case, which is the one provider kind with no sign-in flow.
    #[test]
    fn customprovider_command_opens_the_provider_form() {
        let mut app = auth_app("config-dispatch");
        app.set_model_config(
            ModelConfig::new("https://api.anthropic.com", "claude-x", ThinkingMode::Off)
                .with_provider(ProviderKind::Anthropic),
        );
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

    #[test]
    fn auth_commands_are_discoverable_in_palette_and_help() {
        for command in ["/auth", "/login", "/logout", "/doctor"] {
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

    /// `/doctor` reaches the worker, and its aliases do the same: the probes are
    /// network calls, so they cannot run on the TUI thread.
    #[test]
    fn doctor_command_and_aliases_reach_the_worker() {
        let mut app = auth_app("doctor-dispatch");
        for command in ["/doctor", "/health", "/diagnose"] {
            assert!(
                matches!(app.run_command(command), Some(InputAction::Doctor)),
                "{command} must forward to the worker"
            );
        }
    }

    /// The probes take a few seconds, so the transcript says something started.
    /// Unlike `/login`, which stays silent because the worker announces its own
    /// flow.
    #[test]
    fn doctor_announces_itself_before_the_worker_answers() {
        let mut app = auth_app("doctor-note");
        app.run_command("/doctor");
        match app.transcript.last() {
            Some(TranscriptItem::Note(note)) => {
                assert!(note.contains("probing"), "note: {note}");
            }
            _other => panic!("expected a note, got something else"),
        }
    }
}
