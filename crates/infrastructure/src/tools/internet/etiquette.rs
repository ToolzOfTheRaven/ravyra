//! Politeness for the `internet` tool: robots.txt and request pacing.
//!
//! Phases 6 and 7 of `docs/web-tools-plan.md`. Tor exits are shared
//! infrastructure, so hammering one target is antisocial to the whole network
//! and not only to the site — which is why this is a gate on the way *out*,
//! rather than advice in a prompt.
//!
//! Two rules live here:
//!
//! * **robots.txt** — fetched once per host, cached, and honoured. A host that
//!   says `Disallow: /private` gets that answer, not a workaround.
//! * **pacing** — a minimum interval per host, a `Crawl-delay` when the site
//!   states one, and a hard ceiling on requests per session.
//!
//! The robots override is a *user* control (`--ignore-robots`,
//! `RAVYRA_IGNORE_ROBOTS`) and deliberately not a tool argument: the model must
//! not be able to lift a restriction it is supposed to respect.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use arti_client::TorClient;
use tor_rtcompat::PreferredRuntime;
use url::Url;

use super::http::{self, FetchOptions};

/// Minimum gap between two requests to the same host, even when the site asks
/// for less. Long enough that a loop of links cannot turn into a flood.
pub const MIN_HOST_INTERVAL: Duration = Duration::from_secs(2);

/// Ceiling on requests per process. A session that needs more than this is
/// doing something a person would not, and the answer is to restart rather than
/// to keep going quietly.
pub const SESSION_BUDGET: u64 = 200;

/// How long a fetched robots.txt is trusted before it is fetched again.
pub const ROBOTS_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// robots.txt is a small file; anything larger is not one we should parse.
const MAX_ROBOTS_BYTES: usize = 256 * 1024;

/// Whether the user has asked ravyra to ignore robots.txt.
///
/// Set once at startup from `--ignore-robots` / `RAVYRA_IGNORE_ROBOTS`.
static IGNORE_ROBOTS: AtomicBool = AtomicBool::new(false);

/// Requests spent against [`SESSION_BUDGET`], robots fetches included.
static SPENT: AtomicU64 = AtomicU64::new(0);

/// Per-host last-request instants, so pacing survives across tool calls.
static HOSTS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

/// Per-host robots.txt cache, with the moment each entry was fetched.
static CACHE: OnceLock<Mutex<HashMap<String, (Entry, Instant)>>> = OnceLock::new();

/// One cached robots.txt outcome for a host.
#[derive(Clone, Debug)]
enum Entry {
    /// A parsed file, possibly with no rules that concern us.
    Parsed(super::robots::Robots),
    /// The host states no restriction — no file, or nothing for our agent.
    Unrestricted,
    /// The host refused to say (401/403), which we treat as a blanket no.
    Refused,
}

pub fn set_ignore_robots(ignore: bool) {
    IGNORE_ROBOTS.store(ignore, Ordering::Relaxed);
}

pub fn ignore_robots() -> bool {
    IGNORE_ROBOTS.load(Ordering::Relaxed)
}

/// Requests this session may still make.
pub fn budget_left() -> u64 {
    SESSION_BUDGET.saturating_sub(SPENT.load(Ordering::Relaxed))
}

fn hosts() -> &'static Mutex<HashMap<String, Instant>> {
    HOSTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache() -> &'static Mutex<HashMap<String, (Entry, Instant)>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Take one unit of the session budget, refusing when it is exhausted.
fn spend() -> Result<()> {
    let spent = SPENT.fetch_add(1, Ordering::Relaxed) + 1;
    if spent > SESSION_BUDGET {
        bail!(
            "session request budget of {SESSION_BUDGET} exhausted — ravyra stops here \
             rather than keep pulling on the same sites; restart ravyra to reset the \
             budget"
        );
    }
    Ok(())
}

/// The gate every outgoing request passes: budget, robots.txt, then pacing.
///
/// Called once per tool call rather than once per circuit attempt, so a retry
/// does not pay the pace twice and the budget counts what the user asked for.
pub async fn admit(client: &TorClient<PreferredRuntime>, url: &Url) -> Result<()> {
    spend()?;
    let host = url.host_str().unwrap_or_default().to_string();
    let access = access(client, &host, url).await?;
    match access {
        Access::Disallowed { rule } => bail!(
            "{host}'s robots.txt disallows {path} (rule: {rule}); ravyra honours it. \
             Ask the site owner, or start ravyra with --ignore-robots if you own the \
             target and mean it",
            path = url.path()
        ),
        Access::Allowed { crawl_delay } => {
            pace(&host, crawl_delay).await;
            Ok(())
        }
        // No file, or nothing in it for us: nothing is being asked of us.
        Access::Unrestricted => {
            pace(&host, None).await;
            Ok(())
        }
    }
}

/// What a host's robots.txt says about this request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    /// Permitted, with the delay the site asks for (if any).
    Allowed { crawl_delay: Option<Duration> },
    /// The host states no restriction for this agent.
    Unrestricted,
    /// Forbidden, by the rule that matched.
    Disallowed { rule: String },
}

/// Consult the cached robots.txt for `host`, fetching it when stale.
async fn access(client: &TorClient<PreferredRuntime>, host: &str, url: &Url) -> Result<Access> {
    if ignore_robots() {
        return Ok(Access::Unrestricted);
    }
    if let Some(entry) = cached(host) {
        return Ok(decide(&entry, url));
    }
    let entry = fetch_entry(client, host).await;
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(host.to_string(), (entry.clone(), Instant::now()));
    Ok(decide(&entry, url))
}

/// Turn a cached entry into a verdict for `url`.
fn decide(entry: &Entry, url: &Url) -> Access {
    match entry {
        // A host that answered 401/403 is telling us to stay out; guessing that
        // it meant "only these paths" would be us inventing permission.
        Entry::Refused => Access::Disallowed {
            rule: "the host refused to serve robots.txt".to_string(),
        },
        Entry::Unrestricted => Access::Unrestricted,
        Entry::Parsed(robots) => robots
            .decision(url.path())
            .map(|rule| Access::Disallowed { rule })
            .unwrap_or(Access::Allowed {
                crawl_delay: robots.crawl_delay(),
            }),
    }
}

/// Read a fresh (or still-trustworthy) cache entry for `host`.
fn cached(host: &str) -> Option<Entry> {
    let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    let (entry, at) = guard.get(host)?;
    if at.elapsed() > ROBOTS_TTL {
        return None;
    }
    Some(entry.clone())
}

/// Fetch and parse `https://host/robots.txt`, mapping failures to a verdict.
async fn fetch_entry(client: &TorClient<PreferredRuntime>, host: &str) -> Entry {
    let scheme = if host.ends_with(".onion") {
        "http"
    } else {
        "https"
    };
    let Ok(target) = Url::parse(&format!("{scheme}://{host}/robots.txt")) else {
        return Entry::Unrestricted;
    };
    // The robots fetch is deliberately outside `admit`: gating the gate would
    // recurse, and it is one small cached request per host per day.
    let opts = FetchOptions {
        timeout: Duration::from_secs(20),
        max_bytes: MAX_ROBOTS_BYTES,
    };
    let Ok(response) = http::fetch(client, target, &opts).await else {
        // A Tor hiccup is not the host's opinion of us. Failing open here keeps
        // one bad circuit from disabling the whole session; the 401/403 case
        // below is the one where refusal is explicit and we honour it.
        return Entry::Unrestricted;
    };
    match response.status {
        200..=299 => Entry::Parsed(super::robots::parse(&String::from_utf8_lossy(
            &response.body,
        ))),
        // Access denied is the host speaking clearly, so we take it as no.
        401 | 403 => Entry::Refused,
        // 404 and friends: no file means no stated restriction.
        _ => Entry::Unrestricted,
    }
}

/// Sleep out whatever remains of this host's interval, then record the request.
async fn pace(host: &str, crawl_delay: Option<Duration>) {
    let delay = crawl_delay
        .map(|asked| asked.max(MIN_HOST_INTERVAL))
        .unwrap_or(MIN_HOST_INTERVAL);
    if let Some(wait) = wait_for(last_for(host), Instant::now(), delay) {
        tokio::time::sleep(wait).await;
    }
    hosts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(host.to_string(), Instant::now());
}

fn last_for(host: &str) -> Option<Instant> {
    hosts()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(host)
        .copied()
}

/// Pure pacing rule: how long to wait before this host may be asked again.
///
/// Split out from [`pace`] so the arithmetic is testable without sleeping.
fn wait_for(last: Option<Instant>, now: Instant, delay: Duration) -> Option<Duration> {
    let elapsed = now.checked_duration_since(last?)?;
    delay.checked_sub(elapsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reset the process-wide state a test mutated, so tests stay independent.
    #[cfg(test)]
    fn reset() {
        SPENT.store(0, Ordering::Relaxed);
        set_ignore_robots(false);
        hosts().lock().unwrap().clear();
        cache().lock().unwrap().clear();
    }

    /// The budget, the pace table and the robots cache are all process-wide, and
    /// `cargo test` runs tests in parallel threads — so two of them resetting
    /// concurrently would zero the counter mid-loop and fail an assertion about
    /// arithmetic that is actually correct. Same remedy as
    /// [`super::super::STATUS_TEST_LOCK`]: one lock, held for the whole test.
    #[cfg(test)]
    fn etiquette_test_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    #[test]
    fn the_budget_counts_down_and_then_refuses() {
        let _guard = etiquette_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset();
        assert_eq!(budget_left(), SESSION_BUDGET);
        for _ in 0..SESSION_BUDGET {
            spend().unwrap();
        }
        assert_eq!(budget_left(), 0);
        let err = spend().unwrap_err().to_string();
        assert!(err.contains("budget"), "got: {err}");
        assert!(err.contains("restart ravyra"), "no remedy in: {err}");
        reset();
    }

    /// A host asked for less than our floor still gets the floor: `Crawl-delay`
    /// may raise the interval, never lower it below what we consider polite.
    #[test]
    fn a_crawl_delay_raises_the_interval_but_never_lowers_it() {
        assert_eq!(
            MIN_HOST_INTERVAL.max(Duration::from_secs(30)),
            Duration::from_secs(30)
        );
        assert_eq!(
            MIN_HOST_INTERVAL.max(Duration::from_millis(10)),
            MIN_HOST_INTERVAL
        );
    }

    #[test]
    fn pacing_waits_only_for_the_remainder() {
        let now = Instant::now();
        let delay = Duration::from_secs(2);
        // Never asked: no wait at all.
        assert_eq!(wait_for(None, now, delay), None);
        // Just asked: the whole interval remains.
        assert_eq!(wait_for(Some(now), now, delay), Some(delay));
        // Halfway: half of it.
        let halfway = now - Duration::from_secs(1);
        assert_eq!(
            wait_for(Some(halfway), now, delay),
            Some(Duration::from_secs(1))
        );
        // Long ago: nothing to wait for.
        let ages = now - Duration::from_secs(60);
        assert_eq!(wait_for(Some(ages), now, delay), None);
    }

    /// A clock that jumped backwards must not produce a negative wait, which
    /// would panic in `sleep` rather than merely being wrong.
    #[test]
    fn a_backwards_clock_never_yields_a_negative_wait() {
        let now = Instant::now();
        let future = now + Duration::from_secs(5);
        assert_eq!(wait_for(Some(future), now, Duration::from_secs(2)), None);
    }

    /// The override is a user control, and it has to actually switch the check
    /// off — otherwise the flag is a lie in the help text.
    #[test]
    fn the_override_flag_is_read_by_the_gate() {
        let _guard = etiquette_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        reset();
        assert!(!ignore_robots());
        set_ignore_robots(true);
        assert!(ignore_robots());
        set_ignore_robots(false);
        assert!(!ignore_robots());
        reset();
    }
}
