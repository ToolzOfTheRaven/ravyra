//! The `search` action: a cascade of search engines through the embedded Tor
//! client, HTML result extraction, dedupe, and an optional crawl of the top
//! results. Ported from pi's `tor-search.ts` (engine order, retry counts and
//! output shape kept intact).

use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::Result;
use arti_client::TorClient;
use regex::Regex;
use tor_rtcompat::PreferredRuntime;

use super::html::{
    anchors, attr, class_tokens, collapse_ws, extract_readable_text, is_usable_target_url,
    normalize_display_url, normalize_result_url, strip_markup,
};
use super::http::{self, FetchOptions};

/// Hard cap on returned results (mirrors pi's MAX_RESULTS).
const MAX_RESULTS: usize = 10;
/// How many of the top results the `crawl` option fetches content for.
const CRAWL_LIMIT: usize = 2;
/// Total wall-clock budget for the whole engine cascade.
const CASCADE_BUDGET: Duration = Duration::from_millis(110_000);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(18);
const SEARCH_MAX_BYTES: usize = 2_000_000;
const CRAWL_TIMEOUT: Duration = Duration::from_secs(25);
const CRAWL_MAX_BYTES: usize = 4_000_000;
/// Snippet length per result / crawled result in the final output.
const SNIPPET_LIMIT: usize = 300;
const CRAWL_SNIPPET_LIMIT: usize = 1500;
/// Base delay between retries of the same engine (scaled by attempt number).
const RETRY_BACKOFF: Duration = Duration::from_millis(500);
/// Attempt-log error notes are truncated to this many characters.
const NOTE_LIMIT: usize = 160;

fn cite_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)<cite>(.{0,300}?)</cite>").expect("invalid built-in cite regex")
    })
}

fn bing_title_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)<h2\b.{0,600}?<a\b[^>]*>(.{0,300}?)</a>")
            .expect("invalid built-in bing regex")
    })
}

/// One search hit.
#[derive(Clone, Debug)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    /// True when `snippet` is page text this tool fetched itself rather than the
    /// engine's own blurb. [`format`] gives those the larger [`CRAWL_SNIPPET_LIMIT`]
    /// budget instead of clipping them back to [`SNIPPET_LIMIT`].
    pub crawled: bool,
}

/// What happened during one engine attempt — rendered into the output's
/// attempt log so the caller can see why the cascade went where it did.
pub struct AttemptLog {
    pub engine: String,
    pub attempt: usize,
    pub kind: &'static str,
    pub transport: String,
    pub result_count: usize,
}

/// Everything the `search` action produces.
pub struct SearchOutput {
    pub results: Vec<SearchResult>,
    pub attempts: Vec<AttemptLog>,
    pub source_engine: String,
    pub elapsed: Duration,
}

struct EngineDef {
    id: &'static str,
    url_for: fn(query: &str) -> String,
    parse: fn(html: &str) -> Vec<SearchResult>,
    attempts: usize,
}

/// The cascade, Tier A first (shared, stable DDG markup) — same order and
/// retry counts as pi's tor-search.ts.
const ENGINES: &[EngineDef] = &[
    EngineDef {
        id: "ddg-onion-html",
        url_for: |query| {
            search_url(
                "https://duckduckgogg42xjoc72x3sjasowoarfbgcmvfimaftt6twagswzczad.onion/html/?q=",
                query,
            )
        },
        parse: parse_ddg,
        attempts: 2,
    },
    EngineDef {
        id: "ddg-html",
        url_for: |query| search_url("https://html.duckduckgo.com/html/?q=", query),
        parse: parse_ddg,
        attempts: 2,
    },
    EngineDef {
        id: "ddg-lite",
        url_for: |query| search_url("https://lite.duckduckgo.com/lite/?q=", query),
        parse: parse_ddg_lite,
        attempts: 2,
    },
    EngineDef {
        id: "brave",
        url_for: |query| search_url("https://search.brave.com/search?q=", query),
        parse: parse_brave,
        attempts: 1,
    },
    EngineDef {
        id: "startpage",
        url_for: |query| search_url("https://www.startpage.com/sp/search?query=", query),
        parse: parse_startpage,
        attempts: 1,
    },
    EngineDef {
        id: "bing",
        url_for: |query| search_url("https://www.bing.com/search?q=", query),
        parse: parse_bing,
        attempts: 1,
    },
];

/// Percent-encodes the query onto an engine's search URL.
fn search_url(base: &str, query: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    format!("{base}{encoded}")
}

/// The classified result of one engine attempt, used to drive the cascade.
#[derive(Debug)]
enum Outcome {
    /// Parsed hits — the cascade stops and these become the results. Carries
    /// the status they arrived with, for the same reason `Empty` does.
    Hit(u16, Vec<SearchResult>),
    /// The page loaded but yielded nothing, carrying the status it came back
    /// with: the attempt log reports that number, so a challenge page cannot be
    /// recorded as a clean "HTTP 200" empty result.
    Empty(u16),
    /// The engine refused us — retry the same engine after a beat.
    Blocked(u16),
    /// Transport or parse failure — retry the same engine after a beat.
    Failed(String),
}

/// True when the response is a bot challenge rather than a search page.
///
/// DuckDuckGo answers Tor exits with HTTP 202 and an anomaly challenge instead
/// of a 403, so a status check alone classifies it as a merely empty result and
/// the cascade never explains why the engine was skipped.
fn is_bot_challenge(status: u16, html: &str) -> bool {
    // 202 is DDG's challenge status; the asset path is its own marker and keeps
    // the check honest if that status ever changes.
    status == 202 || html.contains("assets/anomaly/images/challenge/")
}

async fn try_engine(
    client: &TorClient<PreferredRuntime>,
    engine: &EngineDef,
    query: &str,
) -> Outcome {
    let url = match (engine.url_for)(query).parse::<url::Url>() {
        Ok(parsed) => parsed,
        Err(error) => return Outcome::Failed(one_line(&error.to_string(), NOTE_LIMIT)),
    };
    let opts = FetchOptions {
        timeout: SEARCH_TIMEOUT,
        max_bytes: SEARCH_MAX_BYTES,
    };
    match http::fetch(client, url, &opts).await {
        Ok(response) => {
            let html = String::from_utf8_lossy(&response.body);
            classify_response(response.status, &html, engine.parse)
        }
        Err(error) => Outcome::Failed(one_line(&error.to_string(), NOTE_LIMIT)),
    }
}

/// Classify one response into an [`Outcome`], apart from the fetch so the
/// decision can be tested without a network.
fn classify_response(status: u16, html: &str, parse: fn(&str) -> Vec<SearchResult>) -> Outcome {
    if is_bot_challenge(status, html) {
        return Outcome::Blocked(status);
    }
    if matches!(status, 403 | 429 | 503) {
        return Outcome::Blocked(status);
    }
    let found = parse(html);
    if found.is_empty() {
        Outcome::Empty(status)
    } else {
        Outcome::Hit(status, found)
    }
}

/// Translate one engine outcome into the line the attempt log reports.
///
/// Apart from the cascade so what the log *writes* can be tested. Every
/// transport string here comes from the response: hardcoding "HTTP 200" made the
/// log report a clean empty search for a page that was actually a bot challenge.
fn attempt_log(engine_id: &str, attempt: usize, outcome: &Outcome) -> AttemptLog {
    match outcome {
        Outcome::Hit(status, found) => AttemptLog {
            engine: engine_id.into(),
            attempt,
            kind: "hit",
            transport: format!("HTTP {status}"),
            result_count: found.len(),
        },
        Outcome::Empty(status) => AttemptLog {
            engine: engine_id.into(),
            attempt,
            kind: "empty",
            transport: format!("HTTP {status}"),
            result_count: 0,
        },
        Outcome::Blocked(status) => AttemptLog {
            engine: engine_id.into(),
            attempt,
            kind: "blocked",
            transport: format!("HTTP {status}"),
            result_count: 0,
        },
        Outcome::Failed(note) => AttemptLog {
            engine: engine_id.into(),
            attempt,
            kind: "failed",
            transport: note.clone(),
            result_count: 0,
        },
    }
}

/// Runs the engine cascade until one engine yields parseable results or the
/// wall-clock budget runs out; optionally crawls the top results afterwards.
pub async fn search(
    client: &TorClient<PreferredRuntime>,
    query: &str,
    crawl: bool,
) -> Result<SearchOutput> {
    let started = Instant::now();
    let mut attempts: Vec<AttemptLog> = Vec::new();
    let mut results: Vec<SearchResult> = Vec::new();
    let mut source_engine = String::new();

    'engines: for engine in ENGINES {
        if started.elapsed() > CASCADE_BUDGET {
            break;
        }
        for attempt in 1..=engine.attempts {
            let outcome = try_engine(client, engine, query).await;
            attempts.push(attempt_log(engine.id, attempt, &outcome));
            match outcome {
                Outcome::Hit(_, found) => {
                    results = found;
                    source_engine = engine.id.into();
                    break 'engines;
                }
                Outcome::Empty(_) => break, // re-running the same engine would not help
                Outcome::Blocked(_) | Outcome::Failed(_) => {
                    if attempt < engine.attempts {
                        tokio::time::sleep(RETRY_BACKOFF * attempt as u32).await;
                    }
                }
            }
        }
    }

    if crawl && !results.is_empty() {
        crawl_top(client, &mut results).await;
    }

    Ok(SearchOutput {
        results,
        attempts,
        source_engine,
        elapsed: started.elapsed(),
    })
}

/// Fetches readable-text snippets for the top [`CRAWL_LIMIT`] results; each
/// crawl is fault-tolerant — a failure just leaves a note in that result's
/// snippet and the cascade output stays usable.
async fn crawl_top(client: &TorClient<PreferredRuntime>, results: &mut [SearchResult]) {
    for result in results.iter_mut().take(CRAWL_LIMIT) {
        let url = match result.url.parse::<url::Url>() {
            Ok(parsed) => parsed,
            Err(_) => {
                result.snippet = "[crawl failed: URL is not parseable]".into();
                continue;
            }
        };
        let opts = FetchOptions {
            timeout: CRAWL_TIMEOUT,
            max_bytes: CRAWL_MAX_BYTES,
        };
        match http::fetch(client, url, &opts).await {
            Ok(response) => {
                let html = String::from_utf8_lossy(&response.body);
                let readable = extract_readable_text(&html);
                let snippet: String = readable.chars().take(CRAWL_SNIPPET_LIMIT).collect();
                if snippet.trim().is_empty() {
                    result.snippet = "[crawl returned no readable text]".into();
                } else {
                    result.snippet = snippet;
                    // Page text we paid a round trip for earns the larger budget.
                    result.crawled = true;
                }
            }
            Err(error) => {
                result.snippet = format!(
                    "[crawl failed: {}]",
                    one_line(&error.to_string(), NOTE_LIMIT)
                );
            }
        }
    }
}

fn parse_ddg(html: &str) -> Vec<SearchResult> {
    parse_class_anchored(html, "result__a", "result__snippet", &["duckduckgo.com"])
}

fn parse_ddg_lite(html: &str) -> Vec<SearchResult> {
    parse_class_anchored(html, "result-link", "result-snippet", &["duckduckgo.com"])
}

fn parse_brave(html: &str) -> Vec<SearchResult> {
    parse_class_anchored(html, "title", "snippet", &["brave.com"])
}

fn parse_startpage(html: &str) -> Vec<SearchResult> {
    parse_class_anchored(
        html,
        "result-link",
        "description",
        &["startpage.com", "app.startpage.com"],
    )
}

/// Class-anchored extraction: an anchor whose class contains `link_class`
/// starts a result; the next anchor with `snippet_class` fills its snippet.
fn parse_class_anchored(
    html: &str,
    link_class: &str,
    snippet_class: &str,
    noise_hosts: &[&str],
) -> Vec<SearchResult> {
    let mut results: Vec<SearchResult> = Vec::new();
    for anchor in anchors(html) {
        let tokens = class_tokens(&anchor.attrs);
        if tokens.contains(&link_class) {
            let url = normalize_result_url(attr(&anchor.attrs, "href").unwrap_or(""));
            let title = strip_markup(&anchor.inner);
            if !url.is_empty() && !title.is_empty() && is_usable_target_url(&url, noise_hosts) {
                results.push(SearchResult {
                    title,
                    url,
                    snippet: String::new(),
                    crawled: false,
                });
            }
            continue;
        }
        if tokens.contains(&snippet_class)
            && let Some(last) = results.last_mut()
            && last.snippet.is_empty()
        {
            last.snippet = strip_markup(&anchor.inner);
        }
    }
    dedupe_results(results)
}

/// Bing-specific: each result lives in a `class="b_algo"` block whose
/// `<cite>` holds the URL and whose `<h2><a>` holds the title.
///
/// The cite is a *display* string, not a URL: Bing separates path segments with
/// `›` and wraps lines, so it is repaired with [`normalize_display_url`] before
/// use. Left as-is, `de.wikipedia.org›wiki›Tokio` parsed as one hostname and got
/// punycoded into a domain that cannot exist.
fn parse_bing(html: &str) -> Vec<SearchResult> {
    let mut results = Vec::new();
    for block in html.split("class=\"b_algo\"").skip(1) {
        let url: String = cite_re()
            .captures(block)
            .map_or_else(String::new, |caps| strip_markup(&caps[1]))
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let url = normalize_display_url(&url);
        let title = bing_title_re()
            .captures(block)
            .map_or_else(String::new, |caps| strip_markup(&caps[1]));
        if !url.is_empty() && !title.is_empty() && is_usable_target_url(&url, &["bing.com"]) {
            results.push(SearchResult {
                title,
                url,
                snippet: String::new(),
                crawled: false,
            });
        }
    }
    dedupe_results(results)
}

/// Keeps the first occurrence of each URL (case-insensitive, ignoring
/// query/fragment and a trailing slash), capped at [`MAX_RESULTS`].
fn dedupe_results(results: Vec<SearchResult>) -> Vec<SearchResult> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut unique: Vec<SearchResult> = Vec::new();
    for result in results {
        let lowered = result.url.to_lowercase();
        let stem = lowered.split(['?', '#']).next().unwrap_or(&lowered);
        let key = stem.trim_end_matches('/').to_string();
        if seen.insert(key) {
            unique.push(result);
            if unique.len() >= MAX_RESULTS {
                break;
            }
        }
    }
    unique
}

/// Collapses whitespace and truncates to `max_chars` — for error notes in
/// the attempt log, which must stay one short line.
fn one_line(text: &str, max_chars: usize) -> String {
    let collapsed = collapse_ws(text);
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut truncated: String = collapsed.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

/// Renders the search output the way pi's tor_search did: a header with the
/// source engine and elapsed time, then numbered results; on no results, the
/// attempt log plus a hint when engines refused us.
pub fn format(output: &SearchOutput) -> String {
    let seconds = output.elapsed.as_secs();
    if output.results.is_empty() {
        let mut lines = vec![format!(
            "No results returned ({} engine attempt(s), {}s).",
            output.attempts.len(),
            seconds
        )];
        for attempt in &output.attempts {
            lines.push(format!(
                "  - {} #{}: {} ({}, {} results)",
                attempt.engine,
                attempt.attempt,
                attempt.kind,
                attempt.transport,
                attempt.result_count
            ));
        }
        if output
            .attempts
            .iter()
            .any(|attempt| attempt.kind == "blocked")
        {
            lines.push(
                "Engines that refused us were retried with a different browser fingerprint; \
                 if this keeps happening, rephrase the query or try again later."
                    .to_string(),
            );
        }
        return lines.join("\n");
    }

    let mut lines = vec![format!(
        "Found {} results ({}, {}s):\n",
        output.results.len(),
        output.source_engine,
        seconds
    )];
    for (index, result) in output.results.iter().enumerate() {
        lines.push(format!("\n[{}] {}", index + 1, result.title));
        lines.push(format!("    URL: {}", result.url));
        if !result.snippet.is_empty() {
            // Clipping a crawled snippet to the blurb limit would discard most of
            // the text the crawl just fetched, so each keeps its own budget.
            let limit = if result.crawled {
                CRAWL_SNIPPET_LIMIT
            } else {
                SNIPPET_LIMIT
            };
            let snippet: String = result.snippet.chars().take(limit).collect();
            lines.push(format!("    {}", collapse_ws(&snippet)));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_url_percent_encodes_the_query() {
        let url = search_url("https://html.duckduckgo.com/html/?q=", "cat pics & tea");
        assert_eq!(url, "https://html.duckduckgo.com/html/?q=cat+pics+%26+tea");
    }

    #[test]
    fn class_anchored_parse_extracts_title_url_snippet_and_dedupes() {
        let html = r##"
            <div>
              <a class="result__a" href="//example.com/one">One <b>title</b></a>
              <a class="result__snippet" href="#">First snippet</a>
              <a class="result__a" href="https://example.com/one?utm=x">Duplicate</a>
              <a class="result__a" href="https://duckduckgo.com/y.js">Noise</a>
              <a class="result__a" href="https://other.org/two">Two</a>
            </div>"##;
        let results = parse_ddg(html);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "One title");
        assert_eq!(results[0].url, "https://example.com/one");
        assert_eq!(results[0].snippet, "First snippet");
        assert_eq!(results[1].url, "https://other.org/two");
    }

    #[test]
    fn bing_parse_extracts_cite_url_and_h2_title() {
        let html = r#"
            <li class="b_algo">
              <h2><a href="https://example.com/a">Example <b>A</b></a></h2>
              <div class="b_caption"><p>snippet</p></div>
              <cite>https://example.com/a</cite>
            </li>"#;
        let results = parse_bing(html);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].url, "https://example.com/a");
        assert_eq!(results[0].title, "Example A");
    }

    /// The bug this change exists for: Bing's cite separates path segments with
    /// `›`. It used to survive into the result URL, where `url::Url` read the lot
    /// as one hostname and punycoded it into `de.wikipedia.xn--orgwikitokio-3g0ge`
    /// — a domain that cannot exist, which the crawler then fetched and reported
    /// as a network failure.
    #[test]
    fn a_bing_cite_with_display_separators_becomes_a_real_url() {
        let html = r##"
            <li class="b_algo">
              <h2><a href="#">Tokio – Wikipedia</a></h2>
              <cite>https://de.wikipedia.org›wiki›Tokio</cite>
            </li>"##;
        let results = parse_bing(html);
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].url, "https://de.wikipedia.org/wiki/Tokio",
            "the cite must be repaired into a fetchable URL"
        );
        // And it must parse to a real host and path, not one bogus authority.
        let parsed = results[0].url.parse::<url::Url>().expect("parses");
        assert_eq!(parsed.host_str(), Some("de.wikipedia.org"));
        assert_eq!(parsed.path(), "/wiki/Tokio");
    }

    /// A cite whose authority cannot be a hostname is dropped at parse time,
    /// rather than handed to the crawler as a plausible-looking address.
    #[test]
    fn a_bing_cite_with_no_plausible_host_is_dropped() {
        let html = r##"
            <li class="b_algo">
              <h2><a href="#">Broken</a></h2>
              <cite>https://exämple.com/x</cite>
            </li>"##;
        assert!(parse_bing(html).is_empty());
    }

    /// A challenge page is a refusal, not an empty result: DDG answers Tor
    /// exits with HTTP 202 and an anomaly page rather than a 403, and treating
    /// that as "empty" made the cascade skip all three DDG engines silently.
    #[test]
    fn a_bot_challenge_is_not_mistaken_for_an_empty_search_page() {
        let challenge = r#"
            <form>Select all squares containing a duck</form>
            <img src="https://html.duckduckgo.com/assets/anomaly/images/challenge/abc.jpg">
            <a class="result__a" href="https://example.com/real">Real result</a>"#;
        assert!(
            is_bot_challenge(200, challenge),
            "the asset path alone marks it"
        );
        assert!(
            is_bot_challenge(202, "<html></html>"),
            "202 is DDG's challenge"
        );
        // A genuine page with results is neither.
        assert!(!is_bot_challenge(
            200,
            r#"<a class="result__a" href="https://e.com">T</a>"#
        ));
    }

    /// The attempt log reports the status the engine actually returned. It used
    /// to hardcode "HTTP 200" for every empty result, so a challenge page was
    /// recorded as a clean empty search — the log lied about what happened.
    #[test]
    fn a_challenge_status_classifies_as_blocked_not_empty() {
        let outcome = classify_response(202, "<html></html>", parse_ddg);
        assert!(
            matches!(outcome, Outcome::Blocked(202)),
            "a 202 challenge must classify as blocked, got {outcome:?}"
        );
        // The statuses that always were refusals still are.
        assert!(matches!(
            classify_response(429, "<html></html>", parse_ddg),
            Outcome::Blocked(429)
        ));
        // A genuinely empty 200 stays empty, and now carries its status.
        assert!(matches!(
            classify_response(200, "<html></html>", parse_ddg),
            Outcome::Empty(200)
        ));
    }

    /// A page that parses to hits wins over its status: a 200 with results is a
    /// result, not a refusal or an empty page.
    #[test]
    fn a_page_with_hits_is_a_hit_whatever_its_status() {
        let html = r#"<a class="result__a" href="https://example.com/a">Title</a>"#;
        assert!(matches!(
            classify_response(200, html, parse_ddg),
            Outcome::Hit(_, found) if found.len() == 1
        ));
    }

    /// Every transport string in the attempt log comes from the response that
    /// produced it. Nothing may invent a status: a hardcoded "HTTP 200" turned a
    /// bot challenge into a clean empty search in the report.
    #[test]
    fn the_attempt_log_reports_the_status_it_actually_saw() {
        let hit = attempt_log(
            "ddg-html",
            1,
            &Outcome::Hit(
                200,
                vec![SearchResult {
                    title: "T".into(),
                    url: "https://example.com".into(),
                    snippet: String::new(),
                    crawled: false,
                }],
            ),
        );
        assert_eq!(hit.transport, "HTTP 200");
        assert_eq!(hit.result_count, 1);

        let empty = attempt_log("ddg-lite", 2, &Outcome::Empty(204));
        assert_eq!(empty.transport, "HTTP 204", "the status must survive");
        assert_eq!(empty.kind, "empty");

        let blocked = attempt_log("brave", 1, &Outcome::Blocked(429));
        assert_eq!(blocked.transport, "HTTP 429");

        let failed = attempt_log("bing", 1, &Outcome::Failed("dns refused".into()));
        assert_eq!(failed.transport, "dns refused");
    }

    #[test]
    fn dedupe_caps_at_max_results_and_keeps_first_occurrence() {
        let many: Vec<SearchResult> = (0..15)
            .map(|i| SearchResult {
                title: format!("t{i}"),
                url: format!("https://example.com/{i}"),
                snippet: String::new(),
                crawled: false,
            })
            .collect();
        let deduped = dedupe_results(many);
        assert_eq!(deduped.len(), MAX_RESULTS);
        assert_eq!(deduped[0].url, "https://example.com/0");
    }

    #[test]
    fn one_line_truncates_with_marker() {
        let long = "x".repeat(400);
        let line = one_line(&long, 10);
        assert_eq!(line.chars().count(), 11); // 10 chars + ellipsis
        assert!(line.ends_with('…'));
        assert_eq!(one_line("  a\n b  ", 10), "a b");
    }

    #[test]
    fn format_renders_results_and_empty_attempt_log() {
        let output = SearchOutput {
            results: vec![SearchResult {
                title: "T".into(),
                url: "https://example.com".into(),
                snippet: "S".into(),
                crawled: false,
            }],
            attempts: vec![AttemptLog {
                engine: "ddg-html".into(),
                attempt: 1,
                kind: "hit",
                transport: "HTTP 200".into(),
                result_count: 1,
            }],
            source_engine: "ddg-html".into(),
            elapsed: Duration::from_secs(3),
        };
        let text = format(&output);
        assert!(text.contains("Found 1 results (ddg-html, 3s):"));
        assert!(text.contains("[1] T"));
        assert!(text.contains("URL: https://example.com"));

        let empty = SearchOutput {
            results: vec![],
            attempts: vec![AttemptLog {
                engine: "bing".into(),
                attempt: 1,
                kind: "blocked",
                transport: "HTTP 403".into(),
                result_count: 0,
            }],
            source_engine: String::new(),
            elapsed: Duration::from_secs(1),
        };
        let text = format(&empty);
        assert!(text.contains("No results returned"));
        assert!(text.contains("bing #1: blocked (HTTP 403, 0 results)"));
    }

    /// The bug this exists for: `crawl_top` fetches up to `CRAWL_SNIPPET_LIMIT`
    /// chars of page text, and `format` then clipped every snippet back to
    /// `SNIPPET_LIMIT` — silently discarding most of what the crawl paid for.
    #[test]
    fn a_crawled_snippet_keeps_its_larger_budget() {
        let long = "x".repeat(CRAWL_SNIPPET_LIMIT);
        let output = SearchOutput {
            results: vec![
                SearchResult {
                    title: "blurb".into(),
                    url: "https://a.example".into(),
                    snippet: long.clone(),
                    crawled: false,
                },
                SearchResult {
                    title: "crawled".into(),
                    url: "https://b.example".into(),
                    snippet: long,
                    crawled: true,
                },
            ],
            attempts: vec![],
            source_engine: "ddg-html".into(),
            elapsed: Duration::from_secs(1),
        };
        let text = format(&output);
        // `format` indents each snippet body by four spaces, so trim before
        // measuring the rendered length.
        let bodies: Vec<usize> = text
            .lines()
            .map(str::trim_start)
            .filter(|line| !line.is_empty() && line.chars().all(|c| c == 'x'))
            .map(|line| line.chars().count())
            .collect();
        assert_eq!(bodies.len(), 2, "both snippets must be rendered");
        assert_eq!(
            bodies[0], SNIPPET_LIMIT,
            "an engine blurb stays at the short limit"
        );
        assert_eq!(
            bodies[1], CRAWL_SNIPPET_LIMIT,
            "crawled page text must survive at the larger limit"
        );
    }
}
