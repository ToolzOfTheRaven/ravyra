//! Slash-command palette and `@path` completion.

use super::commands::{common_prefix, fuzzy_match, SLASH_COMMANDS};
use super::App;
impl App {
    /// True while the user is typing a `/command` (no space yet).
    pub(super) fn palette_active(&self) -> bool {
        self.input.starts_with('/') && !self.input.contains(' ')
    }

    /// Fuzzy-ranked commands for the current `/query` (§7).
    pub(super) fn palette_candidates(&self) -> Vec<(&'static str, &'static str)> {
        if !self.palette_active() {
            return Vec::new();
        }
        let query = &self.input[1..];
        let mut matches: Vec<(&'static str, &'static str)> = SLASH_COMMANDS
            .iter()
            .copied()
            .filter(|(name, _)| query.is_empty() || fuzzy_match(query, name))
            .collect();
        matches.sort_by(|a, b| {
            b.0.starts_with(query)
                .cmp(&a.0.starts_with(query))
                .then_with(|| a.0.cmp(b.0))
        });
        matches
    }

    pub(super) fn palette_move(&mut self, dir: i32) {
        let count = self.palette_candidates().len();
        if count == 0 {
            return;
        }
        let last = count - 1;
        self.palette_sel = if dir < 0 {
            if self.palette_sel == 0 {
                last
            } else {
                self.palette_sel - 1
            }
        } else {
            (self.palette_sel + 1).min(last)
        };
    }

    /// Tab: complete the slash command, else an `@path` token (§7).
    pub(super) fn complete_token(&mut self) {
        let candidates = self.palette_candidates();
        if !candidates.is_empty() {
            let sel = self.palette_sel.min(candidates.len() - 1);
            let (name, _) = candidates[sel];
            self.input = name.to_string();
            self.cursor = self.input.len();
            self.palette_sel = 0;
            return;
        }
        self.complete_at_path();
    }

    /// Complete the `@path` token under the cursor with filesystem matches.
    fn complete_at_path(&mut self) {
        let Some(at) = self.input[..self.cursor].rfind('@') else {
            return;
        };
        let partial = &self.input[at + 1..self.cursor];
        if partial.contains([' ', '\t', '\n']) {
            return;
        }
        let (dir, stem) = match partial.rfind('/') {
            Some(i) => (&partial[..i], &partial[i + 1..]),
            None => ("", partial),
        };
        let dir_path = if dir.is_empty() { "." } else { dir };
        let Ok(entries) = std::fs::read_dir(dir_path) else {
            return;
        };
        let dir_prefix = &partial[..partial.rfind('/').map_or(0, |i| i + 1)];
        let mut hits: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                if !name.starts_with(stem) {
                    return None;
                }
                let slash = if entry.path().is_dir() { "/" } else { "" };
                Some(format!("@{dir_prefix}{name}{slash}"))
            })
            .collect();
        if hits.is_empty() {
            return;
        }
        hits.sort();
        let completion = match hits.as_slice() {
            [only] => only.clone(),
            _ => common_prefix(&hits),
        };
        if completion == self.input[at..self.cursor] {
            return;
        }
        self.input.replace_range(at..self.cursor, &completion);
        self.cursor = at + completion.len();
        self.palette_sel = 0;
    }
}

#[cfg(test)]
mod tests {

    use crate::tui::app::testkit::*;
    use crossterm::event::KeyCode;

    use crate::tui::app::commands::SLASH_COMMANDS;
    use crate::tui::app::model::InputAction;
    use crate::tui::dialogs::settings;

    /// Position of `name` in the palette's ordering.
    ///
    /// Derived rather than written down: with an empty query the palette sorts
    /// purely alphabetically, so every added command shifts every index. A
    /// literal here breaks on the next addition — which is exactly what /auth
    /// did to both of these tests.
    fn palette_index(name: &str) -> usize {
        let mut names: Vec<&str> = SLASH_COMMANDS.iter().map(|(n, _)| *n).collect();
        names.sort();
        names
            .iter()
            .position(|n| *n == name)
            .expect("command must be listed in the palette")
    }

    #[test]
    fn slash_palette_enter_runs_highlighted_command() {
        let mut app = palette_app("palette-enter");
        app.input = "/".to_string();
        app.cursor = 1;
        assert_eq!(app.palette_candidates().len(), SLASH_COMMANDS.len());

        let target = palette_index("/customprovider");
        for _ in 0..target {
            app.handle_key(key(KeyCode::Down));
        }
        assert_eq!(app.palette_sel, target);

        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::None
        ));
        assert!(
            matches!(app.dialog, Some(settings::SettingsDialog::Model(_))),
            "Enter must run the highlighted command, not send the literal '/'"
        );
        assert!(app.input.is_empty());
        assert_eq!(app.palette_sel, 0);
    }

    #[test]
    fn slash_palette_enter_with_partial_query_runs_the_match() {
        let mut app = palette_app("palette-partial");
        app.input = "/qu".to_string();
        app.cursor = app.input.len();
        assert_eq!(app.palette_candidates()[0].0, "/quit");

        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::Quit
        ));
        assert!(app.input.is_empty());
    }

    #[test]
    fn slash_palette_enter_with_no_match_still_sends_literal_text() {
        let mut app = palette_app("palette-nomatch");
        app.input = "/nope".to_string();
        app.cursor = app.input.len();
        assert!(app.palette_candidates().is_empty());

        assert!(matches!(
            app.handle_key(key(KeyCode::Enter)),
            InputAction::Send(text) if text == "/nope"
        ));
    }

    #[test]
    fn slash_palette_tab_completes_without_running() {
        let mut app = palette_app("palette-tab");
        app.input = "/".to_string();
        app.cursor = 1;
        let target = palette_index("/themes");
        for _ in 0..target {
            app.handle_key(key(KeyCode::Down));
        }
        assert_eq!(app.palette_sel, target);

        assert!(matches!(
            app.handle_key(key(KeyCode::Tab)),
            InputAction::None
        ));
        assert_eq!(app.input, "/themes");
        assert!(app.dialog.is_none(), "Tab must only complete, not execute");
    }
}
