//! Shared HTTP policy for the two transports the harness speaks.
//!
//! M12: ravyra keeps two HTTP stacks on purpose. The `internet` tool
//! hand-rolls HTTP/1.1 over Arti `DataStream`s — an Arti stream is not a
//! reqwest transport, so it cannot be merged into an ordinary client. What *can*
//! be shared is the policy, and that is what this module is for: status
//! verdicts, timeouts and body caps live here, so a change to one stack cannot
//! silently leave the other behind.
//!
//! The model endpoint no longer belongs to this module — it is served by
//! `scoville`, which builds its own reqwest client. Since scoville 0.1.0-alpha.3
//! that client bounds the connect phase (10s), checks the HTTP status before
//! parsing an error body, and caps that body at 64 KiB; alpha.4 added a redirect
//! budget, which `llm` sets from [`MAX_REDIRECTS`]. So the policy constants live
//! here and are *read by* both stacks rather than duplicated — the constants
//! scoville owns outright are removed from here instead of being left behind as
//! dead code implying otherwise.
//!
//! The TLS trust decisions deliberately stay separate: the model endpoint is
//! usually plain HTTP to a local server, while `internet` verifies against the
//! Mozilla root set through Tor. That difference is the *reason* for two
//! stacks, not an accident to paper over.

use std::time::Duration;

/// Hard cap on redirects followed before a request fails loudly.
///
/// Both stacks read this one number: the Tor stack follows it directly, and the
/// model endpoint passes it to scoville's `with_max_redirects` (since alpha.4).
/// Before that scoville followed reqwest's default of 10, so the same looping
/// URL was refused here as "gives up" and kept being followed there as "works".
pub const MAX_REDIRECTS: usize = 5;

/// Upper bound on waiting for response headers after the request is sent.
///
/// Covers "server accepted the connection but never answered". Body streaming
/// is governed by [`STREAM_IDLE_TIMEOUT`] instead.
pub const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum silence tolerated between SSE chunks.
///
/// A live server always makes progress eventually; minutes of total silence
/// mean the socket is dead (half-open TCP, wedged server). Esc cancels long
/// before this fires — this is the no-one-pressed-anything backstop.
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Budget for the best-effort `/models` metadata probes (context window,
/// vision capability, model list).
///
/// These are advisory: a slow or absent server must not stall startup, so they
/// get one short shared budget instead of a private constant per probe.
pub const METADATA_TIMEOUT: Duration = Duration::from_secs(5);

/// A response head larger than this is hostile or broken — refuse to parse it.
pub const MAX_HEAD_BYTES: usize = 64 * 1024;

/// Gzip of HTML rarely beats ~16:1, so bound a compressed read by this much of
/// the decoded cap; a zip bomb cannot run away.
pub const GZIP_RAW_MULTIPLIER: usize = 16;

/// Raw-byte ceiling for one compressed body, given the decoded cap.
///
/// The single place the zip-bomb rule is expressed, so the `internet` stack
/// cannot invent a second, looser version of it.
pub fn compressed_body_limit(max_bytes: usize, gzip: bool) -> usize {
    if gzip {
        max_bytes.saturating_mul(GZIP_RAW_MULTIPLIER)
    } else {
        max_bytes
    }
}

/// True for the status codes that carry a `Location` to follow.
pub fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Replaces `user:password@` userinfo in a URL string with a redaction marker.
///
/// Both HTTP stacks echo URLs into error messages, the side panel and the tool
/// result, and the session transcript is append-only — so a credential in a URL
/// would be copied to disk with no way to take it back. This is deliberately
/// string-level rather than `Url`-level: it has to work on input that failed to
/// parse, which is exactly when the error message is built from the raw string.
///
/// Only the authority counts, so an `@` in a path or query (`/users/42@site`)
/// survives untouched. The last `@` is the delimiter, matching how `Url` reads it.
pub fn redact_userinfo(raw: &str) -> String {
    const SCHEME: &str = "://";
    let Some(offset) = raw.find(SCHEME).map(|i| i + SCHEME.len()) else {
        return raw.to_string();
    };
    let rest = &raw[offset..];
    // Userinfo only exists inside the authority, so the host ends at the first
    // '/', '?' or '#'.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    match authority.rfind('@') {
        Some(at) => format!(
            "{}[redacted]@{}{tail}",
            &raw[..offset],
            &authority[at + 1..]
        ),
        None => raw.to_string(),
    }
}

/// True for the statuses that blame the *endpoint* rather than the request:
/// a broken server, or one rate-limiting the whole address range. Both are
/// worth retrying somewhere else; a 4xx verdict about our request is not.
pub fn is_endpoint_failure(status: u16) -> bool {
    status >= 500 || status == 429
}

/// What a status code says about *whose* fault a failure is.
///
/// One vocabulary for both stacks. The Tor retry layer needs it to decide
/// whether a different circuit could help; the model client needs it to tell
/// the user "your server is broken" apart from "this request was refused".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusVerdict {
    /// Below 400: the request worked.
    Success,
    /// 5xx or 429: the endpoint is broken or busy — retrying may help.
    Endpoint,
    /// Other 4xx: the target refused *this* request; a retry changes nothing.
    Refused,
}

/// Classify one status code into the shared verdict.
pub fn classify_status(status: u16) -> StatusVerdict {
    if status < 400 {
        StatusVerdict::Success
    } else if is_endpoint_failure(status) {
        StatusVerdict::Endpoint
    } else {
        StatusVerdict::Refused
    }
}

impl StatusVerdict {
    /// Whether another attempt could plausibly produce a different answer.
    ///
    /// Test-only today: the Tor retry layer decides on `FailureKind` instead,
    /// and the model client surfaces the verdict as a message rather than
    /// retrying. Kept because it is the shared vocabulary's natural question.
    #[cfg(test)]
    fn is_retryable(self) -> bool {
        matches!(self, StatusVerdict::Endpoint)
    }

    /// Short phrase for a user-facing error message.
    pub fn phrase(self) -> &'static str {
        match self {
            StatusVerdict::Success => "the request succeeded",
            StatusVerdict::Endpoint => "the endpoint answered badly",
            StatusVerdict::Refused => "the endpoint refused this request",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_broken_or_rate_limiting_status_codes_blame_the_endpoint() {
        for status in [500, 502, 503, 429] {
            assert!(
                is_endpoint_failure(status),
                "{status} must blame the endpoint"
            );
        }
        for status in [400, 401, 403, 404, 422, 200, 301] {
            assert!(!is_endpoint_failure(status), "{status} must not");
        }
    }

    #[test]
    fn the_status_verdicts_split_below_400_from_endpoint_from_refused() {
        assert_eq!(classify_status(200), StatusVerdict::Success);
        assert_eq!(classify_status(304), StatusVerdict::Success);
        assert_eq!(classify_status(500), StatusVerdict::Endpoint);
        assert_eq!(classify_status(429), StatusVerdict::Endpoint);
        assert_eq!(classify_status(404), StatusVerdict::Refused);
        assert_eq!(classify_status(413), StatusVerdict::Refused);
    }

    #[test]
    fn only_an_endpoint_failure_is_worth_retrying() {
        assert!(StatusVerdict::Endpoint.is_retryable());
        assert!(!StatusVerdict::Refused.is_retryable());
        assert!(!StatusVerdict::Success.is_retryable());
    }

    /// The redirect set and the endpoint-failure set must not overlap: a 3xx is
    /// never a failure to retry, and 301 is not a server error.
    #[test]
    fn redirects_and_endpoint_failures_are_disjoint() {
        for status in [301, 302, 303, 307, 308] {
            assert!(is_redirect(status));
            assert!(
                !is_endpoint_failure(status),
                "{status} is a redirect, not a failure"
            );
        }
    }

    #[test]
    fn the_compressed_body_cap_is_the_decoded_cap_times_the_multiplier() {
        assert_eq!(compressed_body_limit(1_000, true), 16_000);
        assert_eq!(compressed_body_limit(1_000, false), 1_000);
        // Saturating, never overflowing: a huge cap stays huge.
        assert_eq!(
            compressed_body_limit(usize::MAX, true),
            usize::MAX.saturating_mul(GZIP_RAW_MULTIPLIER)
        );
    }

    /// The two stacks must agree on the redirect budget — that agreement is the
    /// whole point of centralizing it, so pin the value both read. `llm` hands
    /// this same constant to scoville's provider; if it ever stops doing so, the
    /// two transports drift apart on exactly the rule this test names.
    #[test]
    fn the_shared_redirect_budget_is_one_number() {
        assert_eq!(MAX_REDIRECTS, 5);
    }

    /// Timeouts must stay ordered: headers < stream silence, or the outer bound
    /// fires before the inner one and the message misattributes the stall.
    ///
    /// The connect phase is no longer bounded here: scoville's provider sets its
    /// own 10s connect timeout, tighter than every bound in this module.
    #[test]
    fn the_timeouts_are_ordered_from_headers_to_stream_silence() {
        assert!(RESPONSE_HEADER_TIMEOUT < STREAM_IDLE_TIMEOUT);
        assert!(METADATA_TIMEOUT < RESPONSE_HEADER_TIMEOUT);
    }

    #[test]
    fn userinfo_is_redacted_from_a_url_string() {
        assert_eq!(
            redact_userinfo("https://demo:secret@example.com/"),
            "https://[redacted]@example.com/"
        );
        // A username with no password is still userinfo, and still redacted.
        assert_eq!(
            redact_userinfo("https://demo@example.com"),
            "https://[redacted]@example.com"
        );
    }

    #[test]
    fn redaction_leaves_urls_without_userinfo_alone() {
        for url in [
            "https://example.com/",
            "https://example.com/users/42@site",
            "https://example.com/?q=a@b",
            "https://example.com:8443/x",
            "example.com/no-scheme",
        ] {
            assert_eq!(redact_userinfo(url), url, "{url} was changed");
        }
    }

    /// The redactor has to work on text that never parsed, because that is the
    /// case where the error message is built from the raw string — and it must
    /// keep the host, or the remedy stops naming the target.
    #[test]
    fn redaction_works_on_unparseable_input_and_keeps_the_host() {
        assert_eq!(
            redact_userinfo("https://u:p@exa mple.com/\n"),
            "https://[redacted]@exa mple.com/\n"
        );
        assert_eq!(
            redact_userinfo("https://u:p@[::1]/"),
            "https://[redacted]@[::1]/"
        );
    }
}
