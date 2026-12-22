//! Authentication reporting for the `/auth`, `/login` and `/logout` commands.
//!
//! The formatting lives here rather than inline in the worker because it is the
//! part worth testing: scoville hands back a rich `AuthStatus` and `LoginAction`,
//! and a flat transcript line has to carry the state, the account, and — for a
//! device-code flow — the URL and code the user actually needs to act on.

use scoville::{AuthState, AuthStatus, LoginAction, LoginOptions};
use std::collections::BTreeMap;

/// Plain-language state word.
///
/// Never encoded in color alone, matching the rest of the transcript.
pub(super) fn state_label(state: &AuthState) -> &'static str {
    match state {
        AuthState::LoggedIn => "signed in",
        AuthState::LoggedOut => "not signed in",
        AuthState::Expired => "expired",
        AuthState::NotRequired => "no sign-in needed",
        AuthState::Unknown => "unknown",
    }
}

/// Render a JSON detail value without quoting strings.
fn format_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => "none".to_string(),
        other => other.to_string(),
    }
}

/// One readable block for the transcript.
///
/// The details are not decoration: `credential_source` and `cli_available` are
/// exactly what tells a user whether to run a CLI login, export an env var, or
/// wait for a token to refresh.
pub(super) fn format_auth_status(status: &AuthStatus) -> String {
    let mut out = format!("{}: {}", status.provider, state_label(&status.state));
    if let Some(user) = &status.user {
        out.push_str(&format!(" as {user}"));
    }
    if let Some(message) = &status.message {
        out.push_str("\n  ");
        out.push_str(message);
    }
    for (key, value) in &status.details {
        out.push_str(&format!("\n  {key}: {}", format_value(value)));
    }
    out
}

/// Render the outcome of a login attempt.
///
/// A device-code flow is the one case where the user must *do* something, so
/// its URL and code are spelled out rather than summarized.
pub(super) fn format_login_action(action: &LoginAction) -> String {
    match action {
        LoginAction::None { message } => message.clone(),
        LoginAction::Instruction { message } => message.clone(),
        LoginAction::External { message } => message.clone(),
        LoginAction::DeviceCode {
            message,
            verification_url,
            user_code,
            ..
        } => {
            let mut out = format!("{message}\n  open: {verification_url}");
            if let Some(code) = user_code {
                out.push_str(&format!("\n  code: {code}"));
            }
            out
        }
    }
}

/// Options for a login started from the TUI.
///
/// `interactive` stays false on purpose. scoville's interactive mode hands the
/// child process the harness's stdin, and the TUI holds the terminal in raw
/// mode — a vendor CLI reading a prompt there would fight the input editor for
/// every keystroke. The device-code path needs no stdin: it prints a URL the
/// user opens in a browser, and scoville polls the credential store meanwhile.
pub(super) fn login_options() -> LoginOptions {
    LoginOptions {
        interactive: false,
        extra: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(state: AuthState) -> AuthStatus {
        AuthStatus {
            provider: "anthropic".to_string(),
            state,
            user: None,
            message: None,
            details: BTreeMap::new(),
        }
    }

    #[test]
    fn logged_in_reads_as_signed_in_without_color() {
        let mut s = status(AuthState::LoggedIn);
        s.user = Some("mike".to_string());
        assert_eq!(format_auth_status(&s), "anthropic: signed in as mike");
    }

    #[test]
    fn every_state_has_a_distinct_word() {
        let words = [
            state_label(&AuthState::LoggedIn),
            state_label(&AuthState::LoggedOut),
            state_label(&AuthState::Expired),
            state_label(&AuthState::NotRequired),
            state_label(&AuthState::Unknown),
        ];
        let mut unique = words.to_vec();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), words.len(), "states must not share a word");
    }

    #[test]
    fn message_and_details_are_indented_on_their_own_lines() {
        let mut s = status(AuthState::Expired);
        s.message = Some("token expired".to_string());
        s.details.insert("cli_available".to_string(), json!(true));
        s.details
            .insert("credential_source".to_string(), json!("keychain"));
        let out = format_auth_status(&s);
        assert!(out.starts_with("anthropic: expired"));
        assert!(out.contains("\n  token expired"));
        assert!(out.contains("\n  cli_available: true"));
        // Strings are rendered bare, not JSON-quoted.
        assert!(out.contains("\n  credential_source: keychain"));
        assert!(!out.contains("\"keychain\""));
    }

    #[test]
    fn null_detail_reads_as_none() {
        let mut s = status(AuthState::Unknown);
        s.details.insert("user".to_string(), json!(null));
        assert!(format_auth_status(&s).contains("\n  user: none"));
    }

    #[test]
    fn device_code_spells_out_url_and_code() {
        let action = LoginAction::DeviceCode {
            message: "visit to continue".to_string(),
            verification_url: "https://github.com/login/device".to_string(),
            user_code: Some("WXYZ-1234".to_string()),
            details: BTreeMap::new(),
        };
        let out = format_login_action(&action);
        assert!(out.contains("https://github.com/login/device"));
        assert!(out.contains("code: WXYZ-1234"));
    }

    #[test]
    fn device_code_without_a_code_omits_the_line() {
        let action = LoginAction::DeviceCode {
            message: "visit to continue".to_string(),
            verification_url: "https://example.com".to_string(),
            user_code: None,
            details: BTreeMap::new(),
        };
        assert!(!format_login_action(&action).contains("code:"));
    }

    #[test]
    fn instruction_and_external_pass_their_message_through() {
        for action in [
            LoginAction::Instruction {
                message: "set ANTHROPIC_API_KEY".to_string(),
            },
            LoginAction::External {
                message: "signed in via CLI".to_string(),
            },
            LoginAction::None {
                message: "nothing to do".to_string(),
            },
        ] {
            assert!(!format_login_action(&action).is_empty());
        }
    }

    #[test]
    fn tui_login_never_inherits_stdin() {
        // Raw-mode TUI + inherited stdin = the vendor CLI stealing keystrokes.
        assert!(!login_options().interactive);
    }
}
