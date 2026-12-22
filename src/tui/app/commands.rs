//! Local `/commands` that never reach the model.

use crate::models::is_local_base_url;
use crate::models::normalize_base_url;
use crate::models::ModelConfig;
use crate::models::ThinkingMode;
use crate::models::ThinkingStyle;
use crate::session::Session;
use crate::tui::chrome::theme;
use crate::tui::dialogs::settings;

use super::model::{InputAction, TranscriptItem};
use super::App;
/// Local slash commands shown in the palette (§7).
pub(super) const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/help", "show the key & command help"),
    ("/clear", "wipe the transcript"),
    ("/model", "open the local model settings dialog"),
    ("/persona", "edit your profile and ravyra's persona"),
    ("/plan", "PLAN.md planning mode: on | off | status"),
    ("/sessions", "restore a session for this folder"),
    ("/auth", "show the active provider's sign-in state"),
    (
        "/login",
        "sign in to the active provider (CLI or device flow)",
    ),
    ("/logout", "clear the active provider's credentials"),
    (
        "/doctor",
        "probe the endpoint, local backends and vendor CLI",
    ),
    ("/themes", "open the color theme picker dialog"),
    ("/quit", "leave the harness"),
];

const HELP_TEXT: &str =
    "commands: /help /clear /model /persona /plan /sessions /auth /login /logout /doctor /themes /quit\n\
auth:    /auth shows the active provider's credential state (signed in, expired,\n\
         logged out) and where the credential came from - api key, env var, or the\n\
         vendor CLI's own store. An expired subscription stops looking like a\n\
         broken endpoint.\n\
         /login runs that provider's sign-in: it launches the vendor CLI (claude\n\
         auth login, copilot) or prints a device-code URL to open in a browser.\n\
         Esc abandons the flow. /logout clears the stored credentials.\n\
         Both act on the provider selected in /model - switch provider first if\n\
         you want to sign in somewhere else.\n\
doctor:  /doctor probes all three things a turn needs, at once: the configured\n\
         endpoint answering, the well-known local backends (llama.cpp, Ollama,\n\
         LM Studio, vLLM, Strata) on their default ports, and the vendor CLI when\n\
         the active provider shells out to one. A failed turn names one of these\n\
         and leaves the other two to be guessed at; this checks them together.\n\
model:   /model thinking <off|low|medium|high|extra_high> sets the reasoning level;\n\
         /model style <none|openai|nested|chat_template> sets the request shape the\n\
         endpoint expects. One shape per request - `none` sends no reasoning field,\n\
         which every OpenAI-compatible server accepts.\n\
plan:    /plan on|off toggles planning mode; while on, PLAN.md in the\n\
         workdir is re-read every turn and injected as a plan reminder.\n\
         /plan (or /plan status) shows the current progress\n\
dialogs:  /model opens the local-model form (url, name, thinking, style)\n\
          · /themes opens the theme picker\n\
          /persona opens the two-page profile form (your profile + ravyra's persona,\n\
          saved to ~/.ravyra/persona.yaml) · /sessions lists saved conversations\n\
          for this folder; Enter resumes the highlighted one\n\
          Enter saves · Esc cancels · arrows/Tab navigate; all show the current values\n\
shortcut: /model list · /model set <name> · /model url <local-url> · /themes <color>\n\
          /sessions list prints the sessions for this folder\n\
          saved to ~/.ravyra/models.yaml and ~/.ravyra/settings.yaml\n\
editing: Alt+Enter newline · Tab completes /commands and @paths\n\
         Ctrl+W kill word · Ctrl+A/E line start/end · Ctrl+P/N move lines\n\
         Ctrl+U clear · Ctrl+K cancel last queued · Ctrl+R edit last queued\n\
         cards:   click a card to expand/collapse · Ctrl+T toggles the last one\n\
         thinking: each turn keeps its own box · Ctrl+O opens the newest\n\
         preview: Ctrl+D opens the full write/edit preview (line numbers\n\
         + syntax highlighting) of the latest file change; Esc closes\n\
sessions: transcripts live in ~/.ravyra/sessions/, each tagged with its working_dir";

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
                // No note here on purpose: the worker announces the flow with
                // its own "Esc to abandon" line, and a second one would just
                // duplicate it in the transcript.
                Some(InputAction::Login)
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
            "/model" => {
                if arg.is_empty() {
                    let cfg = ModelConfig::new(
                        self.base_url
                            .clone()
                            .unwrap_or_else(|| "http://127.0.0.1:8080/v1".to_string()),
                        self.model.clone(),
                        self.thinking
                            .as_deref()
                            .and_then(ThinkingMode::from_name)
                            .unwrap_or(ThinkingMode::Off),
                    );
                    self.dialog = Some(settings::SettingsDialog::Model(
                        settings::ModelDialog::new(&cfg),
                    ));
                    return Some(InputAction::None);
                }
                if arg == "list" {
                    self.transcript.push(TranscriptItem::Note(
                        "requesting model list from local server…".to_string(),
                    ));
                    return Some(InputAction::ListModels);
                }
                let mut cfg = ModelConfig::new(
                    self.base_url
                        .clone()
                        .unwrap_or_else(|| "http://127.0.0.1:8080/v1".to_string()),
                    self.model.clone(),
                    self.thinking
                        .as_deref()
                        .and_then(ThinkingMode::from_name)
                        .unwrap_or(ThinkingMode::Off),
                );
                let mut changed = false;
                let parts: Vec<&str> = arg.split_whitespace().collect();
                let mut i = 0;
                while i < parts.len() {
                    match parts[i] {
                        "set" | "name" | "model" => {
                            if let Some(v) = parts.get(i + 1) {
                                cfg.model = (*v).to_string();
                                changed = true;
                                i += 2;
                                continue;
                            } else {
                                self.transcript.push(TranscriptItem::Error(
                                    "usage: /model set <model-name>".to_string(),
                                ));
                                return Some(InputAction::None);
                            }
                        }
                        "url" | "base" | "base_url" => {
                            if let Some(v) = parts.get(i + 1) {
                                let url = normalize_base_url(v);
                                if !is_local_base_url(&url) {
                                    self.transcript.push(TranscriptItem::Error(format!(
                                        "refusing non-local URL '{}'. /model supports local models only (http://127.0.0.1/... or http://localhost/...).",
                                        url
                                    )));
                                    return Some(InputAction::None);
                                }
                                cfg.base_url = url;
                                changed = true;
                                i += 2;
                                continue;
                            } else {
                                self.transcript.push(TranscriptItem::Error(
                                    "usage: /model url <http://127.0.0.1:8080/v1>".to_string(),
                                ));
                                return Some(InputAction::None);
                            }
                        }
                        "thinking" | "think" => {
                            if let Some(v) = parts.get(i + 1) {
                                if let Some(mode) = ThinkingMode::from_name(v) {
                                    cfg.thinking = mode;
                                    changed = true;
                                    i += 2;
                                    continue;
                                } else {
                                    self.transcript.push(TranscriptItem::Error(format!(
                                        "unknown thinking mode '{}'. use: off|low|medium|high|extra_high",
                                        v
                                    )));
                                    return Some(InputAction::None);
                                }
                            } else {
                                self.transcript.push(TranscriptItem::Error(
                                    "usage: /model thinking <off|low|medium|high|extra_high>"
                                        .to_string(),
                                ));
                                return Some(InputAction::None);
                            }
                        }
                        "style" | "shape" => {
                            // M10: which backend's reasoning request shape this
                            // endpoint expects. One shape per request, never all.
                            if let Some(v) = parts.get(i + 1) {
                                match ThinkingStyle::from_name(v) {
                                    Some(style) => {
                                        cfg.thinking_style = style;
                                        changed = true;
                                        i += 2;
                                        continue;
                                    }
                                    None => {
                                        self.transcript.push(TranscriptItem::Error(format!(
                                            "unknown thinking style '{}'. use: none|openai|nested|chat_template",
                                            v
                                        )));
                                        return Some(InputAction::None);
                                    }
                                }
                            } else {
                                self.transcript.push(TranscriptItem::Error(
                                    "usage: /model style <none|openai|nested|chat_template>"
                                        .to_string(),
                                ));
                                return Some(InputAction::None);
                            }
                        }
                        "use" => {
                            // /model use <url?> <name?> <thinking?> (best-effort parse)
                            i += 1;
                            continue;
                        }
                        v => {
                            if let Some(mode) = ThinkingMode::from_name(v) {
                                cfg.thinking = mode;
                                changed = true;
                            } else if v.starts_with("http://") || v.starts_with("https://") {
                                let url = normalize_base_url(v);
                                if !is_local_base_url(&url) {
                                    self.transcript.push(TranscriptItem::Error(format!(
                                        "refusing non-local URL '{}'. /model supports local models only (http://127.0.0.1/... or http://localhost/...).",
                                        url
                                    )));
                                    return Some(InputAction::None);
                                }
                                cfg.base_url = url;
                                changed = true;
                            } else {
                                // Treat as model name (allow slashes/colons).
                                cfg.model = v.to_string();
                                changed = true;
                            }
                        }
                    }
                    i += 1;
                }
                if !changed {
                    self.transcript.push(TranscriptItem::Error(
                        "could not parse /model arguments. try /model for help.".to_string(),
                    ));
                    return Some(InputAction::None);
                }
                self.transcript.push(TranscriptItem::Note(format!(
                    "applying model config: {}",
                    cfg.summary()
                )));
                Some(InputAction::SetModel(cfg))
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
        assert!(matches!(
            app.run_command("/auth"),
            Some(InputAction::AuthStatus)
        ));
        assert!(matches!(
            app.run_command("/login"),
            Some(InputAction::Login)
        ));
        assert!(matches!(
            app.run_command("/logout"),
            Some(InputAction::Logout)
        ));
    }

    #[test]
    fn auth_aliases_reach_the_same_action() {
        let mut app = auth_app("auth-aliases");
        for alias in ["/status", "/whoami"] {
            assert!(
                matches!(app.run_command(alias), Some(InputAction::AuthStatus)),
                "{alias} must report auth status"
            );
        }
        assert!(matches!(
            app.run_command("/signin"),
            Some(InputAction::Login)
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
