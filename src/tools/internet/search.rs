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
    normalize_result_url, strip_markup,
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
#[derive(Clone)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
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
enum Outcome {
    /// Parsed hits — the cascade stops and these become the results.
    Hit(Vec<SearchResult>),
    /// The page loaded but yielded nothing — move to the next engine.
    Empty,
    /// The engine refused us (403/429/503) — retry the same engine after a beat.
    Blocked(u16),
    /// Transport or parse failure — retry the same engine after a beat.
    Failed(String),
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
        Ok(response) if matches!(response.status, 403 | 429 | 503) => {
            Outcome::Blocked(response.status)
        }
        Ok(response) => {
            let html = String::from_utf8_lossy(&response.body);
            let found = (engine.parse)(&html);
            if found.is_empty() {
                Outcome::Empty
            } else {
                Outcome::Hit(found)
            }
        }
        Err(error) => Outcome::Failed(one_line(&error.to_string(), NOTE_LIMIT)),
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
            match try_engine(client, engine, query).await {
                Outcome::Hit(found) => {
                    attempts.push(AttemptLog {
                        engine: engine.id.into(),
                        attempt,
                        kind: "hit",
                        transport: "HTTP 200".into(),
                        result_count: found.len(),
                    });
                    results = found;
                    source_engine = engine.id.into();
                    break 'engines;
                }
                Outcome::Empty => {
                    attempts.push(AttemptLog {
                        engine: engine.id.into(),
                        attempt,
                        kind: "empty",
                        transport: "HTTP 200".into(),
                        result_count: 0,
                    });
                    break; // re-running the same engine would not help
                }
                Outcome::Blocked(status) => {
                    attempts.push(AttemptLog {
                        engine: engine.id.into(),
                        attempt,
                        kind: "blocked",
                        transport: format!("HTTP {status}"),
                        result_count: 0,
                    });
                    if attempt < engine.attempts {
                        tokio::time::sleep(RETRY_BACKOFF * attempt as u32).await;
                    }
                }
                Outcome::Failed(note) => {
                    attempts.push(AttemptLog {
                        engine: engine.id.into(),
                        attempt,
                        kind: "failed",
                        transport: note,
                        result_count: 0,
                    });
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
                result.snippet = if snippet.trim().is_empty() {
                    "[crawl returned no readable text]".into()
                } else {
                    snippet
                };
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
                });
            }
            continue;
        }
        if tokens.contains(&snippet_class) {
            if let Some(last) = results.last_mut() {
                if last.snippet.is_empty() {
                    last.snippet = strip_markup(&anchor.inner);
                }
            }
        }
    }
    dedupe_results(results)
}

/// Bing-specific: each result lives in a `class="b_algo"` block whose
/// `<cite>` holds the URL and whose `<h2><a>` holds the title.
fn parse_bing(html: &str) -> Vec<SearchResult> {
    let mut results = Vec::new();
    for block in html.split("class=\"b_algo\"").skip(1) {
        let url: String = cite_re()
            .captures(block)
            .map_or_else(String::new, |caps| strip_markup(&caps[1]))
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let title = bing_title_re()
            .captures(block)
            .map_or_else(String::new, |caps| strip_markup(&caps[1]));
        if !url.is_empty() && !title.is_empty() && is_usable_target_url(&url, &["bing.com"]) {
            results.push(SearchResult {
                title,
                url,
                snippet: String::new(),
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
        let stem = lowered
            .split(['?', '#'])
            .next()
            .unwrap_or(&lowered);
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
            let snippet: String = result.snippet.chars().take(SNIPPET_LIMIT).collect();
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

    #[test]
    fn dedupe_caps_at_max_results_and_keeps_first_occurrence() {
        let many: Vec<SearchResult> = (0..15)
            .map(|i| SearchResult {
                title: format!("t{i}"),
                url: format!("https://example.com/{i}"),
                snippet: String::new(),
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
}
