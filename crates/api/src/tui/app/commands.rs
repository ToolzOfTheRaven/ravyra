//! Local `/commands` that never reach the model.

use crate::tui::chrome::theme;
use crate::tui::dialogs::settings;
use ravyra_infrastructure::session::Session;

use super::model::{InputAction, TranscriptItem};
use super::{App, recall};
/// Local slash commands shown in the palette (§7).
pub(super) const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/help", "show the key & command help"),
    ("/clear", "clear the context and start over"),
    ("/forget", "clear the journal and memory stores"),
    ("/models", "pick a model from the local endpoint's list"),
    (
        "/customprovider",
        "configure the endpoint: url, key, style, vision",
    ),
    ("/persona", "edit your profile and ravyra's persona"),
    ("/plan", "PLAN.md planning mode: on | off | status"),
    ("/sessions", "restore a session for this folder"),
    ("/skills", "list the skills installed in ~/.ravyra/skills"),
    // No generic "/skill:" row here: every installed skill contributes its
    // own concrete "/skill:<name>" command from the dynamic cache (see
    // `skill_palette_entries`), so the palette lists what actually exists.
    ("/mcp", "install and manage MCP servers"),
    ("/doctor", "probe the endpoint and the local backends"),
    ("/themes", "open the color theme picker dialog"),
    ("/quit", "leave the harness"),
];

const HELP_TEXT: &str = r#"# ✦ ravyra

Everything below is answered locally — nothing here is sent to the model.
Type `/` and press Tab to complete a command.

## Commands

| Command | What it does |
| --- | --- |
| `/help` | this page |
| `/clear` | clear the context — the old transcript stays restorable |
| `/forget` | clear the journal and memory stores |
| `/models` | pick a model from the endpoint's list |
| `/customprovider` | endpoint form: url, key, style, vision |
| `/persona` | your profile and ravyra's persona |
| `/plan` | `on` · `off` · `status` — PLAN.md mode |
| `/sessions` | restore a session for this folder |
| `/skills` | list the skills installed in `~/.ravyra/skills/` |
| `/skill:<name>` | force-load a skill — every installed skill gets its own palette entry |
| `/mcp` | install and manage MCP servers (`list` · `install` · `remove` · `enable` · `disable`) |
| `/doctor` | probe the endpoint and local backends |
| `/themes` | open the theme picker |
| `/quit` | leave the harness |

Aliases: `/model` · `/provider` · `/session` · `/resume` · `/theme` · `/health` · `/diagnose`

## Keys

| Key | What it does |
| --- | --- |
| `Alt`+`Enter` | newline |
| `Tab` | complete `/commands` and `@paths` |
| `Ctrl`+`W` | kill word |
| `Ctrl`+`A` / `E` | line start / end |
| `Ctrl`+`P` / `N` | move between lines |
| `Ctrl`+`U` | clear the line |
| `Ctrl`+`K` | cancel the last queued message |
| `Ctrl`+`R` | edit the last queued message |
| `Ctrl`+`T` | toggle the last tool card |
| `Ctrl`+`O` | open the newest thinking box |
| `Ctrl`+`D` | full preview of the latest change |
| `Esc` | cancel the turn, or close a dialog |

## Cards & thinking

Click a card to expand or collapse it.

Each turn keeps its **own** thinking box, so a long session reads as a stack of boxes rather than one that mutates in place — `Ctrl`+`O` opens the newest and the rest stay folded.

`Ctrl`+`D` opens the write/edit preview with line numbers and syntax highlighting; `Esc` closes it again.

## Diagnostics

- **`/doctor`** probes both things a turn needs at once: the configured endpoint answering, and the well-known local backends (llama.cpp, Ollama, LM Studio, vLLM, Strata) on their default ports. A failed turn names one of these and leaves the other to be guessed at — this checks them together.
- **`/models`** asks the endpoint what it offers and opens a picker. Only the id changes: endpoint, key, thinking style and vision all stay as configured.
- **`/customprovider`** is prefilled from the live config, so saving cannot drop the key.

## Where things live

| File | Holds |
| --- | --- |
| `~/.ravyra/models.yaml` | endpoint, model id, key |
| `~/.ravyra/settings.yaml` | theme and settings |
| `~/.ravyra/mcp.yaml` | installed MCP server launch recipes |
| `~/.ravyra/persona.yaml` | your profile and ravyra's persona |
| `~/.ravyra/sessions/` | transcripts, tagged by working directory |
| `~/.ravyra/skills/` | one folder per skill, each with a `SKILL.md` |
| `PLAN.md` | the plan `/plan on` re-reads every turn |
| `~/.ravyra/journal.md` | ravyra's own journal |
| `~/.ravyra/memory.jsonl` | stored facts and episodes |

`/forget` deletes the last two outright — no trash, no undo. The running session keeps what its prompt was already built from; a new session starts empty."#;

/// One `("/skill:<name>", description)` palette entry per installed skill.
///
/// The generic `/skill:` command is gone; these dynamic rows are how a skill
/// is invoked from the palette, so each row names a skill that really exists.
fn skill_palette_entries(set: &ravyra_infrastructure::skills::SkillSet) -> Vec<(String, String)> {
    set.skills
        .iter()
        .map(|skill| (format!("/skill:{}", skill.name), skill.description.clone()))
        .collect()
}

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
    /// Expand `/skill:<name> [args]` into the message that force-loads a
    /// skill: its full instructions plus the user's arguments. An unknown
    /// name fails with the installed list, so recovery is one keystroke.
    pub(super) fn expand_skill_invocation(&self, text: &str) -> Result<String, String> {
        let rest = text
            .strip_prefix("/skill:")
            .ok_or_else(|| "usage: /skill:<name> [args]".to_string())?;
        let (name, args) = match rest.split_once(' ') {
            Some((name, args)) => (name.trim(), args.trim()),
            None => (rest.trim(), ""),
        };
        if name.is_empty() {
            return Err("usage: /skill:<name> [args]".to_string());
        }
        // Re-discovered on every invocation: skills installed since startup
        // are usable immediately.
        let set = ravyra_infrastructure::skills::discover(&self.home);
        let skill = set.get(name).ok_or_else(|| {
            let installed: Vec<&str> = set.skills.iter().map(|s| s.name.as_str()).collect();
            let available = if installed.is_empty() {
                "none yet — put folders with a SKILL.md into ~/.ravyra/skills".to_string()
            } else {
                installed.join(", ")
            };
            format!("no skill `{name}` installed — available: {available}")
        })?;
        Ok(ravyra_infrastructure::skills::build_force_load_message(
            &skill.name,
            &skill.dir,
            &skill.instructions()?,
            args,
        ))
    }

    /// Rebuild the palette's dynamic per-skill entries from the disk (§7).
    ///
    /// Called while the palette is open and after `/skills`, so a skill copied
    /// into the folder mid-session appears as its own `/skill:<name>` command
    /// without a restart.
    pub(super) fn refresh_skill_commands(&mut self) {
        self.skill_commands =
            skill_palette_entries(&ravyra_infrastructure::skills::discover(&self.home));
    }

    pub(super) fn run_command(&mut self, text: &str) -> Option<InputAction> {
        let (name, rest) = text.split_once(' ').unwrap_or((text, ""));
        let arg = rest.trim();
        match name {
            "/plan" => match arg.to_ascii_lowercase().as_str() {
                "" | "status" => {
                    match ravyra_infrastructure::plan::load(&self.workdir) {
                        Ok(Some(content)) => {
                            let plan = ravyra_infrastructure::plan::parse(&content);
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
            "/mcp" => Some(parse_mcp_command(arg, &mut self.transcript)),
            "/quit" => Some(InputAction::Quit),
            "/clear" => {
                // The message list lives on the worker, so the context is rotated
                // by `WorkerCommand::Clear`; this only wipes the view. Doing one
                // without the other was the bug: an empty screen sitting on top of
                // a history the next request still carried in full.
                //
                // Refused mid-turn for the same reason `/sessions` is refused: a
                // turn in flight keeps appending to the transcript being abandoned,
                // and the command channel is only drained once it has finished.
                if self.is_busy() {
                    self.transcript.push(TranscriptItem::Error(
                        "finish or cancel the current turn before clearing the context".to_string(),
                    ));
                    return Some(InputAction::None);
                }
                // Wipe the view *and* the state anchored to it: a leftover
                // selection or drag would keep highlighting rows (and routing
                // clicks) against a transcript that is no longer there.
                self.transcript.clear();
                self.selection = None;
                self.pending_drag = None;
                self.pending_scrollbar_drag = None;
                self.scroll = 0;
                self.scroll_target = 0;
                self.view_scroll = 0;
                self.auto_scroll = true;
                self.new_output = false;
                Some(InputAction::Clear)
            }
            "/help" => {
                self.transcript
                    .push(TranscriptItem::Markdown(HELP_TEXT.to_string()));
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
            "/skills" => {
                // Re-discovered on every call: skills added or fixed since
                // startup show up without a restart, and the folder itself is
                // created here if it does not exist yet.
                let set = ravyra_infrastructure::skills::discover(&self.home);
                // The palette's dynamic rows mirror this listing: refresh them
                // from the same scan instead of discovering a second time.
                self.skill_commands = skill_palette_entries(&set);
                let root = self.home.join("skills");
                let mut lines: Vec<String> = Vec::new();
                for skill in &set.skills {
                    let mode = if skill.disable_model_invocation {
                        "manual only"
                    } else {
                        "model-invocable"
                    };
                    lines.push(format!(
                        "  {} — {} [{mode}]\n    {}",
                        skill.name,
                        skill.description,
                        skill.dir.display()
                    ));
                }
                for warning in &set.warnings {
                    lines.push(format!("  ! {warning}"));
                }
                if lines.is_empty() {
                    lines.push(format!(
                        "no skills yet — each skill is a folder under {} with a SKILL.md",
                        root.display()
                    ));
                }
                self.transcript.push(TranscriptItem::Note(format!(
                    "skills in {}:\n{}",
                    root.display(),
                    lines.join("\n")
                )));
                Some(InputAction::None)
            }
            "/persona" => {
                let stored =
                    ravyra_infrastructure::persona::Persona::load(&self.home).unwrap_or_default();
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
            "/forget" => {
                // Recall is the only thing here that outlives the session, and
                // deleting it has no undo — so the store has to be named. A bare
                // `/forget` reports what is held instead of guessing, because
                // picking a file to remove on the user's behalf is how data dies.
                match recall::Target::parse(arg) {
                    // No target: report what is held. Nothing is removed, because
                    // picking a file to delete on the user's behalf is how data
                    // dies — the store has to be named.
                    None if arg.is_empty() => {
                        let held = recall::read(&self.home);
                        self.transcript.push(TranscriptItem::Note(format!(
                            "recall holds {} · {} · {}.\n\
                             usage: /forget journal | /forget memory | /forget all",
                            count_phrase(held.journal, "journal entry", "journal entries"),
                            count_phrase(held.memory.facts, "fact", "facts"),
                            count_phrase(held.memory.episodes, "episode", "episodes"),
                        )));
                    }
                    // A target that names no store is an error, not a report:
                    // `/forget everything` was meant as a wipe, and answering it
                    // with a count would look like it worked.
                    None => self.transcript.push(TranscriptItem::Error(format!(
                        "usage: /forget {{journal|memory|all}} — got '{arg}'"
                    ))),
                    Some(target) => match recall::clear(&self.home, target) {
                        Ok(cleared) => {
                            // The panel is read at the turn boundary, so it would
                            // keep showing the pre-clear figures until the next
                            // message. Re-read here: a count for entries that no
                            // longer exist is a small lie on screen.
                            self.recall = recall::read(&self.home);
                            self.transcript.push(TranscriptItem::Note(format!(
                                "{}\n\
                                 The running session keeps what its prompt was already \
                                 built from; a new session starts empty.",
                                cleared_text(&cleared),
                            )));
                        }
                        Err(error) => self.transcript.push(TranscriptItem::Error(format!(
                            "could not clear recall: {error}"
                        ))),
                    },
                }
                Some(InputAction::None)
            }
            _ => None,
        }
    }
}

/// Parse `/mcp` arguments into a worker action, or push a usage error.
///
/// No shell interpolation: tokens are split on whitespace and handed verbatim
/// to the server process. On `install`, `UPPER_SNAKE=value` tokens become
/// environment variables; all other tokens become arguments.
fn parse_mcp_command(arg: &str, transcript: &mut Vec<TranscriptItem>) -> InputAction {
    use ravyra_infrastructure::mcp::McpAction;
    let tokens: Vec<&str> = arg.split_whitespace().collect();
    let usage = || {
        "usage: /mcp [list] | /mcp install <name> <command> [args or KEY=VALUE...] \
         | /mcp remove <name> | /mcp enable <name> | /mcp disable <name>"
            .to_string()
    };
    let action = match tokens.as_slice() {
        [] | ["list"] => McpAction::List,
        ["install", name, command, rest @ ..] => {
            let mut args = Vec::new();
            let mut env = std::collections::BTreeMap::new();
            for token in rest {
                if let Some((key, value)) = token.split_once('=')
                    && ravyra_infrastructure::mcp::config::is_env_key(key)
                {
                    env.insert(key.to_string(), value.to_string());
                    continue;
                }
                args.push((*token).to_string());
            }
            McpAction::Install {
                name: (*name).to_string(),
                command: (*command).to_string(),
                args,
                env,
            }
        }
        ["remove", name] => McpAction::Remove((*name).to_string()),
        ["enable", name] => McpAction::SetEnabled {
            name: (*name).to_string(),
            enabled: true,
        },
        ["disable", name] => McpAction::SetEnabled {
            name: (*name).to_string(),
            enabled: false,
        },
        _ => {
            transcript.push(TranscriptItem::Error(usage()));
            return InputAction::None;
        }
    };
    InputAction::Mcp(action)
}

/// "1 fact" / "3 facts": a readout should read as English, not as a format.
fn count_phrase(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("{count} {one}")
    } else {
        format!("{count} {many}")
    }
}

/// What a cleared set of stores held, in words.
///
/// "Cleared 0 entries" is true and useless, so a wipe that found nothing says so
/// plainly instead of counting zero things.
fn cleared_text(cleared: &recall::RecallCounts) -> String {
    let mut parts: Vec<String> = Vec::new();
    if cleared.journal > 0 {
        parts.push(count_phrase(
            cleared.journal,
            "journal entry",
            "journal entries",
        ));
    }
    if cleared.memory.facts > 0 {
        parts.push(count_phrase(cleared.memory.facts, "fact", "facts"));
    }
    if cleared.memory.episodes > 0 {
        parts.push(count_phrase(cleared.memory.episodes, "episode", "episodes"));
    }
    if parts.is_empty() {
        "recall was already empty".to_string()
    } else {
        format!("cleared {}", parts.join(", "))
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::App;
    use crate::tui::app::testkit::*;
    use crate::tui::chrome::theme::THEME_TEST_LOCK;
    use std::path::PathBuf;

    use crossterm::event::KeyCode;

    use super::{HELP_TEXT, SLASH_COMMANDS, parse_mcp_command};
    use crate::tui::app::model::{InputAction, TranscriptItem};
    use crate::tui::chrome::theme;
    use crate::tui::dialogs::settings;
    use ravyra_infrastructure::models::{ModelConfig, ThinkingMode};
    #[test]
    fn mcp_command_parses_actions_and_rejects_bad_usage() {
        use ravyra_infrastructure::mcp::McpAction;
        let mut notes = Vec::new();
        assert!(matches!(
            parse_mcp_command("", &mut notes),
            InputAction::Mcp(McpAction::List)
        ));
        match parse_mcp_command(
            "install files npx -y @modelcontextprotocol/server-filesystem TOKEN=abc",
            &mut notes,
        ) {
            InputAction::Mcp(McpAction::Install {
                name,
                command,
                args,
                env,
            }) => {
                assert_eq!(name, "files");
                assert_eq!(command, "npx");
                assert_eq!(args, vec!["-y", "@modelcontextprotocol/server-filesystem"]);
                assert_eq!(env["TOKEN"], "abc");
            }
            _ => panic!("unexpected action"),
        }
        match parse_mcp_command("install files npx -- flag=value", &mut notes) {
            InputAction::Mcp(McpAction::Install { args, env, .. }) => {
                assert_eq!(args, vec!["--", "flag=value"]);
                assert!(env.is_empty());
            }
            _ => panic!("unexpected action"),
        }
        assert!(matches!(
            parse_mcp_command("disable files", &mut notes),
            InputAction::Mcp(McpAction::SetEnabled { name, enabled: false }) if name == "files"
        ));
        assert!(matches!(
            parse_mcp_command("install only-a-name", &mut notes),
            InputAction::None
        ));
        assert!(notes.iter().any(|n| matches!(n, TranscriptItem::Error(_))));
    }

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
            ravyra_infrastructure::models::ThinkingMode::Off,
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
        assert!(
            app.transcript
                .iter()
                .any(|i| matches!(i, TranscriptItem::Error(_)))
        );
        assert_eq!(theme::current_theme(), theme::ThemeName::Cherry);

        // Valid selection: applied + persisted to settings.yaml.
        assert!(matches!(
            app.run_command("/themes Ocean"),
            Some(InputAction::None)
        ));
        assert_eq!(theme::current_theme(), theme::ThemeName::Ocean);
        let settings = ravyra_infrastructure::settings::Settings::load(&dir).unwrap();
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
            ravyra_infrastructure::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            temp_home(name),
            None,
        )
    }

    /// Every palette command must also be documented on the help page. This
    /// loops the palette instead of naming commands: a new command that nobody
    /// remembered to document is exactly the drift worth failing on.
    #[test]
    fn every_palette_command_is_documented_on_the_help_page() {
        for (name, _) in SLASH_COMMANDS {
            assert!(
                HELP_TEXT.contains(name),
                "{name} is in the palette but missing from /help"
            );
        }
    }

    /// `/help` lands as markdown, and that markdown really renders: headings,
    /// tables and inline code become styled lines rather than one flat string.
    /// The raw syntax must not survive into the transcript.
    #[test]
    fn the_help_page_renders_as_markdown_not_a_flat_blob() {
        let mut app = test_app("help-render");
        assert!(matches!(app.run_command("/help"), Some(InputAction::None)));
        match app.transcript.last() {
            Some(TranscriptItem::Markdown(text)) => {
                let lines: Vec<String> = crate::tui::render::markdown::render(text)
                    .iter()
                    .map(|rendered| {
                        rendered
                            .line
                            .spans
                            .iter()
                            .map(|span| span.content.as_ref())
                            .collect::<String>()
                    })
                    .collect();
                assert!(
                    !lines.iter().any(|line| line.contains("##")),
                    "raw heading markers leaked into the transcript: {lines:?}"
                );
                assert!(
                    !lines.iter().any(|line| line.trim_start().starts_with('|')),
                    "raw table pipes leaked into the transcript: {lines:?}"
                );
                assert!(
                    lines.iter().any(|line| line.contains("Commands")),
                    "the Commands section did not render: {lines:?}"
                );
                assert!(
                    lines.iter().any(|line| line.contains("Where things live")),
                    "the last section did not render: {lines:?}"
                );
                assert!(
                    lines.iter().any(|line| line.contains('│')),
                    "table rows lost their column separator: {lines:?}"
                );
            }
            _other => panic!("/help must push a markdown item, not a plain note"),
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

    /// `/clear` must reach the worker, not only empty the screen.
    ///
    /// The bug this pins: the view was cleared while `session.messages` survived,
    /// so the next turn still shipped the whole history the user had just asked
    /// to drop — and paid for it.
    #[test]
    fn clear_command_forwards_to_the_worker_and_wipes_the_view() {
        let mut app = test_app("clear-dispatch");
        app.transcript
            .push(TranscriptItem::Note("a turn worth clearing".to_string()));
        assert!(
            matches!(app.run_command("/clear"), Some(InputAction::Clear)),
            "/clear must rotate the worker's context, not just the view"
        );
        assert!(app.transcript.is_empty(), "the view is wiped");
    }

    /// A clear mid-turn is refused, exactly like `/sessions`: the running turn
    /// keeps appending to the transcript being abandoned, and the command
    /// channel is only drained once that turn has finished.
    #[test]
    fn clear_is_refused_while_a_turn_is_running() {
        let mut app = test_app("clear-busy");
        app.begin_turn();
        assert!(app.is_busy(), "the test needs a running turn");
        assert!(
            matches!(app.run_command("/clear"), Some(InputAction::None)),
            "a mid-turn clear must not claim to have cleared anything"
        );
        assert!(
            !app.transcript.is_empty(),
            "a refused clear must leave the transcript alone"
        );
        let errors: Vec<&str> = app
            .transcript
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::Error(message) => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            errors.iter().any(|message| message.contains("cancel")),
            "the refusal must say what to do instead: {errors:?}"
        );
    }

    /// An app whose home is `dir`, for the tests that seed files first.
    fn forget_app(dir: PathBuf) -> App {
        App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ravyra_infrastructure::models::ThinkingMode::Off,
            PathBuf::from("/tmp"),
            dir,
            None,
        )
    }

    /// A bare `/forget` reports what is stored and deletes nothing: the word
    /// names no store, and guessing which file to remove is how data is lost.
    #[test]
    fn a_bare_forget_reports_the_stores_and_deletes_nothing() {
        let dir = temp_home("forget-report");
        ravyra_infrastructure::journal::append(&dir, "## Today\nA thought.").unwrap();
        std::fs::write(dir.join("memory.jsonl"), "{\"fact\":\"a\"}\n").unwrap();
        let mut app = forget_app(dir.clone());

        assert!(matches!(
            app.run_command("/forget"),
            Some(InputAction::None)
        ));
        match app.transcript.last() {
            Some(TranscriptItem::Note(note)) => {
                assert!(note.contains("1 journal entry"), "{note}");
                assert!(note.contains("1 fact"), "{note}");
                assert!(note.contains("/forget all"), "{note}");
            }
            _other => panic!("expected a note, got something else"),
        }
        assert!(dir.join("journal.md").exists(), "nothing was deleted");
        assert!(dir.join("memory.jsonl").exists(), "nothing was deleted");
    }

    /// `/forget all` empties both stores, says what it held, and refreshes the
    /// panel — the figure on screen must not still claim entries that are gone.
    #[test]
    fn forget_all_empties_both_stores_and_refreshes_the_panel() {
        let dir = temp_home("forget-all");
        ravyra_infrastructure::journal::append(&dir, "## Today\nA thought.").unwrap();
        std::fs::write(
            dir.join("memory.jsonl"),
            "{\"fact\":\"a\"}\n{\"kind\":\"episode\",\"summary\":\"b\"}\n",
        )
        .unwrap();
        let mut app = forget_app(dir.clone());

        assert!(matches!(
            app.run_command("/forget all"),
            Some(InputAction::None)
        ));
        match app.transcript.last() {
            Some(TranscriptItem::Note(note)) => {
                assert!(note.contains("1 journal entry"), "{note}");
                assert!(note.contains("1 fact"), "{note}");
                assert!(note.contains("1 episode"), "{note}");
            }
            _other => panic!("expected a note, got something else"),
        }
        assert!(!dir.join("journal.md").exists(), "journal is gone");
        assert!(!dir.join("memory.jsonl").exists(), "memory is gone");
        assert_eq!(app.recall.journal, 0, "the panel stops claiming entries");
        assert_eq!(app.recall.memory.facts, 0);
    }

    /// Naming one store clears only that one.
    #[test]
    fn forget_journal_leaves_memory_alone() {
        let dir = temp_home("forget-journal");
        ravyra_infrastructure::journal::append(&dir, "## Today\nA thought.").unwrap();
        std::fs::write(dir.join("memory.jsonl"), "{\"fact\":\"a\"}\n").unwrap();
        let mut app = forget_app(dir.clone());

        app.run_command("/forget journal");

        assert!(!dir.join("journal.md").exists(), "journal is gone");
        assert!(dir.join("memory.jsonl").exists(), "memory survived");
        assert_eq!(app.recall.memory.facts, 1);
    }

    /// An unknown target is a usage error, and it must not fall back to clearing
    /// everything — the destructive reading of a typo is the worst one.
    #[test]
    fn forget_with_an_unknown_target_is_a_usage_error() {
        let dir = temp_home("forget-bad");
        ravyra_infrastructure::journal::append(&dir, "## Today\nA thought.").unwrap();
        let mut app = forget_app(dir.clone());

        assert!(matches!(
            app.run_command("/forget everything"),
            Some(InputAction::None)
        ));
        match app.transcript.last() {
            Some(TranscriptItem::Error(error)) => {
                assert!(error.contains("usage: /forget"), "{error}");
            }
            _other => panic!("expected a usage error, got something else"),
        }
        assert!(dir.join("journal.md").exists(), "nothing was deleted");
    }

    /// A first-run session has nothing stored. Clearing it is still a success,
    /// and says so plainly instead of claiming zero things were removed.
    #[test]
    fn forgetting_an_empty_recall_reports_that_it_was_already_empty() {
        let dir = temp_home("forget-empty");
        let mut app = forget_app(dir.clone());

        app.run_command("/forget all");

        match app.transcript.last() {
            Some(TranscriptItem::Note(note)) => {
                assert!(note.contains("already empty"), "{note}");
            }
            _other => panic!("expected a note, got something else"),
        }
    }

    /// Write a minimal valid skill into `<home>/skills/<name>/SKILL.md`.
    fn write_skill(home: &std::path::Path, name: &str, body: &str) {
        let dir = home.join("skills").join(name);
        std::fs::create_dir_all(&dir).expect("create skill dir");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: does {name} things\n---\n\n{body}\n"),
        )
        .expect("write SKILL.md");
    }

    fn skill_test_app(home: std::path::PathBuf) -> App {
        App::new(
            "test-model".to_string(),
            "http://127.0.0.1:8080/v1".to_string(),
            ThinkingMode::Off,
            std::path::PathBuf::from("/tmp"),
            home,
            None,
        )
    }

    #[test]
    fn skill_invocation_expands_to_instructions_plus_args() {
        let home = temp_home("skill-expand");
        write_skill(&home, "pdf-tools", "# PDF tools\n\nUse pdftk.");
        let app = skill_test_app(home.clone());

        let message = app
            .expand_skill_invocation("/skill:pdf-tools merge these three files")
            .expect("expands");
        assert!(message.contains("# PDF tools"), "body included: {message}");
        assert!(
            message.contains("Arguments for this skill: merge these three files"),
            "args appended: {message}"
        );
        assert!(
            !message.contains("description:"),
            "frontmatter stripped: {message}"
        );

        let bare = app
            .expand_skill_invocation("/skill:pdf-tools")
            .expect("expands without args");
        assert!(
            !bare.contains("Arguments for this skill"),
            "no args, no args section: {bare}"
        );
        std::fs::remove_dir_all(&home).ok();
    }

    /// Every installed skill is offered as its own concrete palette command,
    /// and the generic `/skill:` row stays gone. A skill command may only be
    /// offered when that skill exists on disk — a generic row would hand the
    /// user a command that fails until they happen to know the syntax.
    #[test]
    fn every_installed_skill_gets_its_own_palette_command() {
        let home = temp_home("skill-palette");
        write_skill(&home, "godot", "# Godot\n\nRun the editor.");
        let mut app = skill_test_app(home.clone());

        // Through the real key path: inserting "/" opens the palette, and
        // opening it is what fills the cached skill commands.
        app.handle_key(key(KeyCode::Char('/')));

        let candidates = app.palette_candidates();
        let names: Vec<&str> = candidates.iter().map(|(name, _)| name.as_str()).collect();
        assert!(
            names.contains(&"/skill:godot"),
            "the installed skill is offered as its own command: {names:?}"
        );
        assert!(
            !names.contains(&"/skill:"),
            "the generic entry must stay gone: {names:?}"
        );
        let godot = candidates
            .iter()
            .find(|(name, _)| name == "/skill:godot")
            .expect("the godot row");
        assert_eq!(
            godot.1, "does godot things",
            "the description comes from the skill frontmatter"
        );
        // The static table must not resurrect the generic command either.
        assert!(
            !SLASH_COMMANDS.iter().any(|(name, _)| *name == "/skill:"),
            "the generic /skill: row must not return to SLASH_COMMANDS"
        );
        std::fs::remove_dir_all(&home).ok();
    }

    /// A skill installed mid-session shows up on the next keystroke — the
    /// palette does not need a restart to see new skills.
    #[test]
    fn a_skill_added_mid_session_shows_up_on_the_next_keystroke() {
        let home = temp_home("skill-palette-live");
        let mut app = skill_test_app(home.clone());

        app.handle_key(key(KeyCode::Char('/')));
        assert!(
            !app.palette_candidates()
                .iter()
                .any(|(name, _)| name.starts_with("/skill:")),
            "nothing to offer before the skill exists"
        );

        write_skill(&home, "godot", "# Godot");
        app.handle_key(key(KeyCode::Char('g')));

        let candidates = app.palette_candidates();
        let names: Vec<&str> = candidates.iter().map(|(name, _)| name.as_str()).collect();
        assert!(
            names.contains(&"/skill:godot"),
            "the mid-session skill appears without a restart: {names:?}"
        );
        std::fs::remove_dir_all(&home).ok();
    }

    /// Enter on a highlighted `/skill:<name>` row flows through the existing
    /// expansion path: the palette hands `handle_enter` the row's text, and
    /// the `/skill:` prefix branch turns it into the force-load message.
    #[test]
    fn enter_on_a_highlighted_skill_command_expands_the_skill() {
        let home = temp_home("skill-palette-enter");
        write_skill(&home, "godot", "# Godot\n\nRun the editor.");
        let mut app = skill_test_app(home.clone());
        app.input = "/skill:godot".to_string();
        app.cursor = app.input.len();

        match app.handle_key(key(KeyCode::Enter)) {
            InputAction::Send(message) => {
                assert!(
                    message.contains("force-loaded the skill `godot`"),
                    "the expansion ran: {message}"
                );
                assert!(
                    message.contains("Run the editor."),
                    "the skill body is included: {message}"
                );
            }
            _ => panic!("expected a send, got something else"),
        }
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn unknown_skill_names_the_installed_set() {
        let home = temp_home("skill-unknown");
        write_skill(&home, "pdf-tools", "body");
        let app = skill_test_app(home.clone());

        let error = app
            .expand_skill_invocation("/skill:nope")
            .expect_err("unknown skill must fail");
        assert!(error.contains("no skill `nope`"), "names the miss: {error}");
        assert!(error.contains("pdf-tools"), "lists installed: {error}");
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn empty_skill_name_is_a_usage_error() {
        let home = temp_home("skill-empty-name");
        let app = skill_test_app(home.clone());
        let error = app
            .expand_skill_invocation("/skill:")
            .expect_err("usage error");
        assert!(error.contains("usage"), "{error}");
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn skills_command_lists_every_skill_with_its_mode() {
        let home = temp_home("skills-list");
        write_skill(&home, "pdf-tools", "body");
        // A manual-only skill shows up here but stays out of the prompt.
        let manual_dir = home.join("skills").join("deploy");
        std::fs::create_dir_all(&manual_dir).expect("create manual dir");
        std::fs::write(
            manual_dir.join("SKILL.md"),
            "---\nname: deploy\ndescription: ships it\ndisable-model-invocation: true\n---\n\nbody\n",
        )
        .expect("write manual SKILL.md");

        let mut app = skill_test_app(home.clone());
        let action = app.run_command("/skills");
        assert!(matches!(action, Some(InputAction::None)));

        let listing: String = app
            .transcript
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::Note(text) => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<String>>()
            .join("\n");
        assert!(listing.contains("pdf-tools"), "{listing}");
        assert!(listing.contains("model-invocable"), "{listing}");
        assert!(listing.contains("deploy"), "{listing}");
        assert!(listing.contains("manual only"), "{listing}");
        std::fs::remove_dir_all(&home).ok();
    }
}
