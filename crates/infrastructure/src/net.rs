//! Shared HTTP policy: the timeout ladder, the redirect budget, the status
//! vocabulary and URL redaction.
//!
//! This module outlived most of its callers. It was written when ravyra spoke
//! two HTTP dialects — `scoville` for the model endpoint, and a hand-rolled
//! HTTP/1.1 stack over Arti `DataStream`s for the `internet` tool — and the
//! point was to keep their *policy* in one place so a change to one could not
//! silently leave the other behind. The `internet` stack and its Tor transport
//! are gone; `llm` is the only consumer left, and it reads the timeouts,
//! [`MAX_REDIRECTS`] and [`classify_status`] from here.
//!
//! What remains still earns one owner instead of scattered constants:
//!
//! - the timeout ladder ([`METADATA_TIMEOUT`] < [`RESPONSE_HEADER_TIMEOUT`] <
//!   [`STREAM_IDLE_TIMEOUT`]), whose ordering is load-bearing — an outer bound
//!   that fires first misattributes the stall;
//! - the redirect budget, which `llm` hands to scoville's provider so a looping
//!   URL fails loudly rather than being followed;
//! - [`StatusVerdict`], which separates "your server is broken" from "this
//!   request was refused" from "slow down" — collapsing an arm would tell the
//!   user to retry a rate limit;
//! - [`redact_url`], the one definition of a URL that is safe to echo. Nothing
//!   calls it today because nothing echoes a URL any more; it stays because the
//!   transcript is append-only, and the next endpoint that prints one must not
//!   invent a second, looser redactor.
//!
//! The connect phase is bounded by scoville itself (10s), tighter than every
//! bound here, so it is deliberately not a constant in this module. The body
//! caps ([`MAX_HEAD_BYTES`], [`compressed_body_limit`]) came with the removed
//! stack and are unreferenced outside this module's own tests.

use std::time::Duration;

/// Hard cap on redirects followed before a request fails loudly.
///
/// The one number `llm` hands to scoville's `with_max_redirects`. Left unset,
/// scoville follows reqwest's default of 10, so the budget published here would
/// describe nothing the client actually did.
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

/// Query parameter names whose *value* is a credential.
///
/// Phase 1's known limitation, closed. A `?api_key=…` is echoed by every error
/// path just like userinfo was, and the transcript is append-only, so it needs
/// the same fail-closed treatment.
///
/// Matched on the name alone, case-insensitively and ignoring `-`/`_`, so
/// `apiKey`, `API_KEY` and `api-key` are one rule rather than three. The list
/// errs toward redacting: a name that looks secret but is not costs a marker in
/// a log line, while the reverse costs a credential on disk.
const SECRET_PARAM_NAMES: &[&str] = &[
    "key",
    "apikey",
    "token",
    "accesstoken",
    "refreshtoken",
    "authtoken",
    "secret",
    "clientsecret",
    "password",
    "passwd",
    "pass",
    "pwd",
    "auth",
    "authorization",
    "credentials",
    "credential",
    "sessionid",
    "sid",
    "signature",
    "sig",
    "otp",
    "privatekey",
    "privtoken",
    "bearer",
    "apikeyid",
];

/// The marker a redacted value is replaced with.
pub const REDACTED: &str = "[redacted]";

/// Redacts both userinfo and secret-bearing query parameters from a URL string.
///
/// The single entry point for echoing a URL anywhere it could be persisted:
/// error text, the side panel, the tool result. Parameter *names* survive, so a
/// log line still says which parameter was withheld and the remedy stays useful.
pub fn redact_url(raw: &str) -> String {
    let redacted = redact_userinfo(raw);
    // Split into (before '?'), query, and everything from the fragment onward.
    // The fragment is not part of the query, so redaction must stop at `#`.
    let Some(query_at) = redacted.find('?') else {
        return redacted;
    };
    let (head, after) = redacted.split_at(query_at);
    let fragment_at = after.find('#');
    let (query, fragment) = match fragment_at {
        Some(at) => (&after[..at], &after[at..]),
        None => (after, ""),
    };
    let mut out = String::with_capacity(redacted.len());
    out.push_str(head);
    // `split_at` consumed the delimiter, so it goes back before the query.
    out.push('?');
    out.push_str(&redact_query(query));
    out.push_str(fragment);
    out
}

/// Redact one `a=1&b=2` query string, leaving non-secret values alone.
fn redact_query(query: &str) -> String {
    let query = query.strip_prefix('?').unwrap_or(query);
    query
        .split('&')
        .map(|pair| {
            let Some((name, value)) = pair.split_once('=') else {
                return pair.to_string();
            };
            if is_secret_param(name) && !value.is_empty() {
                format!("{name}={REDACTED}")
            } else {
                pair.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Whether a parameter name asks for credential treatment.
fn is_secret_param(name: &str) -> bool {
    let normalised: String = name
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .flat_map(char::to_lowercase)
        .collect();
    SECRET_PARAM_NAMES.contains(&normalised.as_str())
}

/// True for the statuses that blame the *endpoint's* health rather than the
/// request: a server that is broken or overloaded. Worth retrying somewhere
/// else. A 429 is deliberately *not* one of these — see
/// [`StatusVerdict::RateLimited`], which is a statement about our behaviour
/// rather than about the server's.
pub fn is_endpoint_failure(status: u16) -> bool {
    status >= 500
}

/// What a status code says about *whose* fault a failure is.
///
/// One vocabulary for whose fault a failure is. The model client needs it to
/// tell the user "your server is broken" apart from "this request was refused".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusVerdict {
    /// Below 400: the request worked.
    Success,
    /// 5xx: the endpoint is broken — retrying may help.
    Endpoint,
    /// 429: the target is healthy and has asked us to slow down. Asking again
    /// from a different exit answers the same request louder, so this is not
    /// retryable — it is a request to be answered, not a fault to be routed
    /// around.
    RateLimited,
    /// Other 4xx: the target refused *this* request; a retry changes nothing.
    Refused,
}

/// Classify one status code into the shared verdict.
pub fn classify_status(status: u16) -> StatusVerdict {
    if status < 400 {
        StatusVerdict::Success
    } else if status == 429 {
        StatusVerdict::RateLimited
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
            StatusVerdict::RateLimited => "the endpoint asked us to slow down",
            StatusVerdict::Refused => "the endpoint refused this request",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 429 blames *us*, not the server's health: the server is up and has made
    /// a request of us. Folding it into `is_endpoint_failure` is what made a rate
    /// limit retryable on a fresh circuit — answering "slow down" by asking again
    /// louder from a different exit.
    #[test]
    fn only_broken_server_status_codes_blame_the_endpoint() {
        for status in [500, 502, 503] {
            assert!(
                is_endpoint_failure(status),
                "{status} must blame the endpoint"
            );
        }
        for status in [400, 401, 403, 404, 422, 429, 200, 301] {
            assert!(!is_endpoint_failure(status), "{status} must not");
        }
    }

    #[test]
    fn the_status_verdicts_split_success_from_endpoint_from_rate_limit_from_refused() {
        assert_eq!(classify_status(200), StatusVerdict::Success);
        assert_eq!(classify_status(304), StatusVerdict::Success);
        assert_eq!(classify_status(500), StatusVerdict::Endpoint);
        assert_eq!(classify_status(429), StatusVerdict::RateLimited);
        assert_eq!(classify_status(404), StatusVerdict::Refused);
        assert_eq!(classify_status(413), StatusVerdict::Refused);
    }

    /// Only a broken endpoint is worth another circuit. A rate limit is a request
    /// to stop, and a refusal is a verdict about this request specifically.
    #[test]
    fn only_an_endpoint_failure_is_worth_retrying() {
        assert!(StatusVerdict::Endpoint.is_retryable());
        assert!(!StatusVerdict::RateLimited.is_retryable());
        assert!(!StatusVerdict::Refused.is_retryable());
        assert!(!StatusVerdict::Success.is_retryable());
    }

    /// Every verdict needs a phrase of its own: the model client surfaces one
    /// verbatim, so a collapsed arm would tell Mike a rate limit is a broken
    /// server — the exact misattribution phase 4 exists to remove.
    #[test]
    fn every_verdict_has_a_distinct_phrase() {
        let phrases = [
            StatusVerdict::Success.phrase(),
            StatusVerdict::Endpoint.phrase(),
            StatusVerdict::RateLimited.phrase(),
            StatusVerdict::Refused.phrase(),
        ];
        for (i, a) in phrases.iter().enumerate() {
            assert!(!a.is_empty(), "verdict {i} has no phrase");
            for b in &phrases[i + 1..] {
                assert_ne!(a, b, "two verdicts share a phrase");
            }
        }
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

    /// Phase 1's known limitation: `?api_key=…` was echoed verbatim by every
    /// error path, and the transcript is append-only. A secret in a query string
    /// now gets the same treatment as userinfo.
    #[test]
    fn secret_query_parameters_are_redacted() {
        assert_eq!(
            redact_url("https://api.example.com/v1?api_key=Zz9qX7pLmR2v"),
            "https://api.example.com/v1?api_key=[redacted]"
        );
        // The name survives, so the log line still says what was withheld.
        let out = redact_url("https://api.example.com/?token=abc");
        assert!(out.contains("token="), "lost the parameter name: {out}");
        assert!(!out.contains("abc"), "the value leaked: {out}");
    }

    /// `apiKey`, `API_KEY` and `api-key` are one rule, not three — a redactor
    /// that misses a spelling is worse than none, because it looks like coverage.
    #[test]
    fn parameter_name_spelling_variants_are_one_rule() {
        for name in ["apiKey", "API_KEY", "api-key", "Api_Key", "aPi_kEy"] {
            let out = redact_url(&format!("https://example.com/?{name}=s3cr3t"));
            assert!(!out.contains("s3cr3t"), "{name} leaked: {out}");
        }
    }

    /// Ordinary query parameters must survive: redacting `?q=rust` would make
    /// every echoed search URL useless and teach everyone to ignore the marker.
    #[test]
    fn ordinary_query_parameters_are_left_alone() {
        for url in [
            "https://example.com/?q=rust",
            "https://example.com/search?page=3&sort=date",
            "https://example.com/?q=a@b",
            "https://example.com/?keyless=1&monkey=2",
        ] {
            assert_eq!(redact_url(url), url, "{url} was changed");
        }
    }

    /// A key whose value is empty is not a secret, and the fragment must not be
    /// swallowed into the query.
    #[test]
    fn empty_values_and_fragments_are_handled() {
        assert_eq!(
            redact_url("https://example.com/?token="),
            "https://example.com/?token="
        );
        assert_eq!(
            redact_url("https://example.com/?token=abc#section"),
            "https://example.com/?token=[redacted]#section"
        );
    }

    /// Both leaks at once, which is the case a single-purpose redactor gets wrong.
    #[test]
    fn userinfo_and_query_secrets_are_redacted_together() {
        assert_eq!(
            redact_url("https://demo:Zz9qX7pLmR2v@example.com/?api_key=AbCdEf"),
            "https://[redacted]@example.com/?api_key=[redacted]"
        );
    }

    /// A URL with no query is returned byte-identical — the redactor must not
    /// rewrite what it has nothing to redact.
    #[test]
    fn a_url_without_a_query_is_untouched() {
        for url in ["https://example.com/", "https://example.com/a/b?#"] {
            assert_eq!(redact_url(url), redact_userinfo(url));
        }
    }
}
