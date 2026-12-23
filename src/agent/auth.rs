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

/// What a `/logout` actually achieved.
///
/// Logging out is only ever a *state change*, not a command that can fail: a
/// provider with no stored credential is already logged out, and a vendor CLI
/// that is missing or refuses is a detail on top of that change. Reporting
/// either as an error tells the user their sign-out broke when it succeeded.
#[derive(Debug)]
pub(super) enum LogoutReport {
    /// Credentials were cleared and the vendor CLI agreed.
    Cleared,
    /// Nothing was stored to begin with — no sign-out was needed.
    AlreadyClear,
    /// The local credential is gone, but the vendor CLI step failed or is absent.
    ClearedLocally { reason: String },
}

/// Classify a logout attempt against the provider's state before it ran.
///
/// `before` is read first so "already signed out" is decided without running a
/// vendor CLI that would only fail: there is nothing to hand to `claude auth
/// logout`. A provider that was signed in and then errors is still `ClearedLocally`
/// — scoville drops the runtime credential before it spawns the CLI, so the
/// sign-out happened and only the CLI's own store may still hold a token.
pub(super) fn classify_logout(
    before: Option<AuthState>,
    result: std::result::Result<(), anyhow::Error>,
) -> LogoutReport {
    if before == Some(AuthState::LoggedOut) {
        return LogoutReport::AlreadyClear;
    }
    match result {
        Ok(()) => LogoutReport::Cleared,
        Err(error) => LogoutReport::ClearedLocally {
            reason: error.to_string(),
        },
    }
}

/// Plain-language line for a logout outcome.
pub(super) fn format_logout_report(report: &LogoutReport) -> String {
    match report {
        LogoutReport::Cleared => "logged out".to_string(),
        LogoutReport::AlreadyClear => "already signed out — nothing to clear".to_string(),
        LogoutReport::ClearedLocally { reason } => {
            format!("credentials cleared locally; the vendor CLI step did not run ({reason})")
        }
    }
}

/// Options for a login started from the TUI.
///
/// The two flags answer different questions, and the TUI wants opposite answers.
///
/// `interactive` is about the *child process*: scoville hands it the harness's
/// stdin, and the TUI holds the terminal in raw mode — a vendor CLI reading a
/// prompt there would fight the input editor for every keystroke. So it stays
/// false.
///
/// `human_present` is about the *user*, and it is true: someone is at the
/// keyboard and can open a URL. The browser and device-code flows spawn no child
/// and read no stdin, so gating them on `interactive` was what left a `/login`
/// with no URL to show.
pub(super) fn login_options() -> LoginOptions {
    LoginOptions {
        interactive: false,
        human_present: true,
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
    fn logging_out_of_a_provider_that_was_never_signed_in_is_not_a_failure() {
        // The bug this pins: `/logout` on an unsigned-in provider with no vendor
        // CLI returned `Unsupported`, which the worker rendered as an error even
        // though the sign-out had already happened.
        let report = classify_logout(
            Some(AuthState::LoggedOut),
            Err(anyhow::anyhow!("logout failed for 'anthropic'")),
        );
        assert!(matches!(report, LogoutReport::AlreadyClear));
        assert_eq!(
            format_logout_report(&report),
            "already signed out — nothing to clear"
        );
    }

    #[test]
    fn a_missing_vendor_cli_is_a_detail_not_a_failed_logout() {
        let report = classify_logout(
            Some(AuthState::LoggedIn),
            Err(anyhow::anyhow!("Claude Code CLI not found")),
        );
        match report {
            LogoutReport::ClearedLocally { reason } => {
                assert!(reason.contains("Claude Code CLI not found"));
            }
            other => panic!("expected a local clear, got {other:?}"),
        }
    }

    #[test]
    fn a_clean_logout_reads_as_logged_out() {
        let report = classify_logout(Some(AuthState::LoggedIn), Ok(()));
        assert!(matches!(report, LogoutReport::Cleared));
        assert_eq!(format_logout_report(&report), "logged out");
    }

    #[test]
    fn tui_login_never_inherits_stdin() {
        // Raw-mode TUI + inherited stdin = the vendor CLI stealing keystrokes.
        assert!(!login_options().interactive);
    }

    #[test]
    fn tui_login_still_offers_a_url_to_a_human() {
        // The bug this pins: gating the browser flow on `interactive` meant a
        // TUI login returned an instruction instead of a verification URL.
        assert!(login_options().human_present);
    }
}
