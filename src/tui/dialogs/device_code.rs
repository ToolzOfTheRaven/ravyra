//! The device-code sign-in dialog.
//!
//! A device flow asks a human to open a URL and type a short code back. Doing
//! that from a transcript line is how codes get mangled: the URL wraps, the code
//! sits in the middle of prose, and there is no indication that the harness is
//! still waiting. This gives the two things that matter their own lines — the
//! URL and the code — and says out loud that the flow is live.
//!
//! The worker keeps polling while this is open, so dismissing it changes nothing
//! about the login: Esc closes the overlay, and the worker still reports the
//! outcome when the credential lands or the deadline passes.

use crate::tui::chrome::theme;
use crossterm::event::KeyCode;
use ratatui::text::{Line, Span};

use super::settings::DialogAction;

/// A pending device-code sign-in: where to go, and what to type there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceCodeDialog {
    /// The provider's own instruction line.
    message: String,
    /// Where the user goes to approve.
    verification_url: String,
    /// The code to type, when the flow has one.
    user_code: Option<String>,
    /// Set when the caller copied the URL to the clipboard, so the dialog can
    /// say so — a typed URL is the one thing that mangles, a pasted one is not.
    url_copied: bool,
}

impl DeviceCodeDialog {
    pub fn new(
        message: impl Into<String>,
        verification_url: impl Into<String>,
        user_code: Option<String>,
    ) -> Self {
        Self {
            message: message.into(),
            verification_url: verification_url.into(),
            user_code: user_code.filter(|code| !code.trim().is_empty()),
            url_copied: false,
        }
    }

    /// Record that the caller copied the URL to the clipboard.
    ///
    /// The dialog does not copy itself — side effects belong to the code that
    /// opens it — but it renders the hint, because the user needs to know the
    /// paste will work before alt-tabbing away.
    pub fn set_url_copied(&mut self, copied: bool) {
        self.url_copied = copied;
    }

    /// The URL, for callers that want to hand it to a browser or a clipboard.
    ///
    /// The event handler copies the raw field before constructing the dialog;
    /// this accessor stays for tests and any future caller that holds a dialog
    /// rather than the event payload.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn verification_url(&self) -> &str {
        &self.verification_url
    }

    /// Render the dialog's body.
    ///
    /// The code gets its own line with blank space around it, because a code
    /// buried in a sentence is the thing people misread. A flow without a code
    /// (some providers only use the URL) simply omits that pair.
    pub fn rows(&self) -> Vec<Line<'static>> {
        let mut rows = vec![
            Line::from(Span::styled(self.message.clone(), theme::body_text())),
            Line::from(""),
            Line::from(Span::styled("open this URL:", theme::reasoning_text())),
            Line::from(Span::styled(
                format!("  {}", self.verification_url),
                theme::body_text(),
            )),
        ];
        if self.url_copied {
            rows.push(Line::from(Span::styled(
                "(URL copied to your clipboard)",
                theme::reasoning_text(),
            )));
        }
        if let Some(code) = &self.user_code {
            rows.push(Line::from(""));
            rows.push(Line::from(Span::styled(
                "then enter this code:",
                theme::reasoning_text(),
            )));
            rows.push(Line::from(""));
            rows.push(Line::from(Span::styled(
                format!("    {code}"),
                theme::palette_selected(),
            )));
        }
        rows.push(Line::from(""));
        rows.push(Line::from(Span::styled(
            "waiting for you to finish — Esc to abandon",
            theme::reasoning_text(),
        )));
        rows
    }

    /// Keys this dialog owns.
    ///
    /// Only Escape acts: there is nothing to choose, and Enter that *did*
    /// something would imply the code had been submitted, which it has not.
    pub fn handle_key(&mut self, code: KeyCode) -> DialogAction {
        match code {
            KeyCode::Esc | KeyCode::Char('q') => DialogAction::Cancelled,
            _ => DialogAction::Continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(rows: &[Line<'static>]) -> String {
        rows.iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_url_and_the_code_each_get_their_own_line() {
        let dialog = DeviceCodeDialog::new(
            "sign in to continue",
            "https://github.com/login/device",
            Some("WJTQ-BDMZ".to_string()),
        );
        let rendered = text(&dialog.rows());
        // The code appears verbatim, on a line of its own.
        assert!(
            rendered.lines().any(|line| line.trim() == "WJTQ-BDMZ"),
            "the code must be alone on its line:\n{rendered}"
        );
        assert!(
            rendered
                .lines()
                .any(|line| line.trim() == "https://github.com/login/device"),
            "the URL must be alone on its line:\n{rendered}"
        );
    }

    #[test]
    fn it_says_the_flow_is_still_waiting() {
        let dialog = DeviceCodeDialog::new("m", "https://example.com", None);
        let rendered = text(&dialog.rows());
        assert!(
            rendered.contains("waiting"),
            "the user must know the harness is polling:\n{rendered}"
        );
    }

    /// Some providers hand back only a URL. The dialog must not invent an empty
    /// code line for them.
    #[test]
    fn a_flow_without_a_code_omits_the_code_pair() {
        let dialog = DeviceCodeDialog::new("m", "https://example.com/device", None);
        let rendered = text(&dialog.rows());
        assert!(!rendered.contains("enter this code"), "{rendered}");
        assert!(
            rendered.contains("https://example.com/device"),
            "{rendered}"
        );
    }

    /// A whitespace-only code is no code: scoville hands back `Option<String>`
    /// and an empty string would render as a blank line the user waits on.
    #[test]
    fn a_blank_code_is_treated_as_absent() {
        let dialog = DeviceCodeDialog::new("m", "https://example.com", Some("   ".into()));
        assert_eq!(dialog.user_code, None);
        assert!(!text(&dialog.rows()).contains("enter this code"));
    }

    #[test]
    fn escape_closes_it_without_claiming_the_login_succeeded() {
        let mut dialog = DeviceCodeDialog::new("m", "https://example.com", Some("ABCD".into()));
        assert_eq!(dialog.handle_key(KeyCode::Esc), DialogAction::Cancelled);
        // Enter does nothing: nothing has been submitted yet.
        assert_eq!(dialog.handle_key(KeyCode::Enter), DialogAction::Continue);
    }

    #[test]
    fn it_says_the_url_is_in_the_clipboard_when_it_was_copied() {
        let mut dialog = DeviceCodeDialog::new("m", "https://example.com/x", None);
        assert!(
            !text(&dialog.rows()).contains("clipboard"),
            "no hint before a copy happened"
        );
        dialog.set_url_copied(true);
        assert!(text(&dialog.rows()).contains("clipboard"));
        // A failed copy must not promise a paste that would fail.
        dialog.set_url_copied(false);
        assert!(!text(&dialog.rows()).contains("clipboard"));
    }

    #[test]
    fn it_exposes_the_url_for_callers() {
        let dialog = DeviceCodeDialog::new("m", "https://example.com/x", None);
        assert_eq!(dialog.verification_url(), "https://example.com/x");
    }
}
