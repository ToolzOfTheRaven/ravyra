//! Durable memory: load the facts and episodes stored by the `remember` tool
//! so they can be injected into the system prompt at session start.
//!
//! The file is append-only JSONL, newest entry last. Two kinds share it:
//!
//! ```text
//! {"fact": "the user prefers terse answers"}
//! {"kind":"episode","ts":"2025-12-20T13:56Z","summary":"…","mood":"playful"}
//! ```
//!
//! Facts are attributes; episodes are events. Both matter, and they are kept
//! apart because they are rendered differently and capped separately.

use serde_json::Value;
use std::path::Path;

/// How many recent facts are injected into the system prompt.
const MAX_FACTS: usize = 20;
/// Hard cap per fact (chars) so one runaway write can't dominate the prompt.
const MAX_FACT_CHARS: usize = 500;
/// How many recent episodes are injected. Smaller than [`MAX_FACTS`] on
/// purpose: an episode costs far more attention than a one-line attribute, and
/// five vivid moments beat twenty vague ones.
const MAX_EPISODES: usize = 5;
/// Hard cap per episode summary (chars), same reasoning as [`MAX_FACT_CHARS`].
const MAX_EPISODE_CHARS: usize = 280;

/// An episode of shared history.
///
/// Facts describe the user; episodes describe *us*. A fact like "the user is a
/// 45-year-old scientist somewhere" is true of a person this Ravyra has never
/// met. A remembered argument, a fix we squabbled over, a joke that only landed
/// because of context from three weeks ago — those are what make a new session
/// a continuation instead of a reintroduction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Episode {
    /// What happened, in a sentence or two, written to be read back later.
    pub summary: String,
    /// How it felt, when the writer bothered to say (`"playful"`, `"tense"`).
    /// Optional: an episode without a mood is still an episode.
    pub mood: Option<String>,
}

/// The namespace an entry belongs to when it does not say. Entries written
/// before scoping existed have no `scope` field and land here, so the store
/// stays backwards-compatible without a migration.
pub const GLOBAL_SCOPE: &str = "global";

/// A stored fact together with the namespace it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Fact {
    pub fact: String,
    pub scope: String,
}

/// The namespace of a stored entry, defaulting to [`GLOBAL_SCOPE`].
fn scope_of(value: &Value) -> String {
    optional_field(&value["scope"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| GLOBAL_SCOPE.to_string())
}

/// Facts visible to a namespace: its own, plus everything global. Newest
/// first, because that is the order the prompt wants them in.
pub fn load_facts_for(home: &Path, scope: &str) -> Vec<Fact> {
    let mut facts: Vec<Fact> = read_jsonl(&memory_path(home))
        .into_iter()
        .filter(|value| value["kind"].as_str() != Some("episode"))
        .filter(|value| {
            let entry_scope = scope_of(value);
            entry_scope == scope || entry_scope == GLOBAL_SCOPE
        })
        .filter_map(|value| {
            let fact = value["fact"].as_str()?.trim();
            (!fact.is_empty()).then(|| Fact {
                fact: truncate_chars(fact, MAX_FACT_CHARS),
                scope: scope_of(&value),
            })
        })
        .collect();
    // Append-only file, so reversing the read order is the whole sort.
    facts.reverse();
    if facts.len() > MAX_FACTS {
        facts.drain(MAX_FACTS..);
    }
    facts
}

/// Facts matching `query`, ranked by token overlap with a recency tiebreak.
///
/// Token overlap rather than embeddings on purpose: embeddings mean a model
/// call per query, a dependency, and a cache-invalidation problem — for a store
/// that will hold a few hundred facts. Where overlap is weak the scope filter
/// is doing the real work anyway.
pub fn recall(home: &Path, query: &str, scope: &str, limit: usize) -> Vec<Fact> {
    let tokens = query_tokens(query);
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(u32, usize, Fact)> = load_facts_for(home, scope)
        .into_iter()
        .enumerate()
        .filter_map(|(rank, fact)| {
            let score = overlap(&tokens, &fact.fact);
            (score > 0).then_some((score, rank, fact))
        })
        .collect();
    // Most overlap first; a tie falls back to recency, and the original file
    // order breaks anything left so the result is deterministic.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.truncate(limit);
    scored.into_iter().map(|(_, _, fact)| fact).collect()
}

/// Lowercased alphanumeric words longer than two characters — enough to tell
/// facts apart without letting `a` or `is` match everything.
fn query_tokens(query: &str) -> Vec<String> {
    query
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_ascii_lowercase)
        .filter(|token| token.chars().count() > 2)
        .collect()
}

/// How many of the query's tokens appear in the fact.
fn overlap(query: &[String], fact: &str) -> u32 {
    let haystack = fact.to_ascii_lowercase();
    query.iter().filter(|t| haystack.contains(*t)).count() as u32
}

/// The most recent stored facts, oldest first. A missing file, malformed
/// lines, or entries without a string `fact` are skipped silently — a
/// corrupt memory file must never block a session (paper §4.7, P8).
pub fn load_recent_facts(home: &Path) -> Vec<String> {
    let mut facts: Vec<String> = read_jsonl(&memory_path(home))
        .into_iter()
        .filter(|value| value["kind"].as_str() != Some("episode"))
        .filter_map(|value| value["fact"].as_str().map(str::to_string))
        .map(|fact| truncate_chars(&fact, MAX_FACT_CHARS))
        .collect();
    if facts.len() > MAX_FACTS {
        facts.drain(..facts.len() - MAX_FACTS);
    }
    facts
}

/// The most recent episodes, **newest first**, ready for the prompt block.
///
/// Newest first because the block reads as "where we are now, and how we got
/// here": the most recent moment is the one that should anchor the reply.
/// Entries without a usable `summary` are dropped rather than rendered as an
/// empty line, and the whole file is optional — no episodes, no block.
pub fn load_recent_episodes(home: &Path) -> Vec<Episode> {
    let mut episodes: Vec<Episode> = read_jsonl(&memory_path(home))
        .into_iter()
        .filter(|value| value["kind"].as_str() == Some("episode"))
        .filter_map(|value| {
            let summary = value["summary"].as_str()?.trim();
            if summary.is_empty() {
                return None;
            }
            Some(Episode {
                summary: truncate_chars(summary, MAX_EPISODE_CHARS),
                mood: optional_field(&value["mood"]),
            })
        })
        .collect();
    // The file is append-only, so reversing the read order is the whole sort.
    episodes.reverse();
    episodes.truncate(MAX_EPISODES);
    episodes
}

/// How much durable memory is stored, split the way it is rendered.
///
/// These are the totals on disk, not the slices injected into the prompt:
/// [`load_recent_facts`] caps at [`MAX_FACTS`] and [`load_recent_episodes`] at
/// [`MAX_EPISODES`], so a panel reading those would report the cap as though it
/// were the truth. "20 facts" would then mean "at least 20" and get less true
/// as the file grew.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// Stored facts, i.e. entries carrying a usable `fact` field.
    pub facts: usize,
    /// Stored episodes, i.e. entries with a non-empty `summary`.
    pub episodes: usize,
}

/// Count what is stored, applying the same filters the loaders apply.
///
/// An entry that neither loader would render is not counted as either: a line
/// with no `fact` and no `summary` is garbage, and calling it a memory would
/// inflate the number the user is looking at.
pub fn counts(home: &Path) -> Counts {
    let mut counts = Counts::default();
    for value in read_jsonl(&memory_path(home)) {
        let is_episode = value["kind"].as_str() == Some("episode");
        if is_episode {
            if value["summary"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
            {
                counts.episodes += 1;
            }
        } else if value["fact"].as_str().is_some() {
            counts.facts += 1;
        }
    }
    counts
}

fn memory_path(home: &Path) -> std::path::PathBuf {
    home.join("memory.jsonl")
}

/// Delete the memory file, returning what it held.
///
/// Same reasoning as [`crate::journal::clear`]: the file goes rather than being
/// truncated, so a wiped store and an unwritten one are the same state to every
/// reader, and a missing file is not an error.
///
/// This drops facts *and* episodes together. They share one file, and splitting
/// the deletion would mean rewriting the survivor line by line — a second way to
/// lose data in the name of clearing it.
pub fn clear(home: &Path) -> anyhow::Result<Counts> {
    let held = counts(home);
    match std::fs::remove_file(memory_path(home)) {
        Ok(()) => Ok(held),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(held),
        Err(err) => Err(anyhow::anyhow!(
            "removing {}: {err}",
            memory_path(home).display()
        )),
    }
}

/// Parse every well-formed JSONL line, skipping blanks and garbage.
fn read_jsonl(path: &Path) -> Vec<Value> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

/// A trimmed, non-empty string field, or `None`.
fn optional_field(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Cap text at `max` chars, marking the cut with an ellipsis. Counted in
/// characters, never bytes: `truncate` panics on a mid-character offset, which
/// a CJK or accented memory entry would hit.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max - 1).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    /// Write raw JSONL lines to the store, as the `remember` tool would.
    fn write_facts(home: &std::path::Path, lines: &[serde_json::Value]) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(memory_path(home))
            .unwrap();
        for line in lines {
            writeln!(file, "{}", serde_json::to_string(line).unwrap()).unwrap();
        }
    }

    /// A fact entry, with or without a namespace — the `None` case is what a
    /// pre-scoping store looks like.
    fn fact_json(fact: &str, scope: Option<&str>) -> serde_json::Value {
        let mut value = serde_json::json!({"ts": 1, "fact": fact});
        if let Some(scope) = scope {
            value["scope"] = serde_json::json!(scope);
        }
        value
    }

    /// Entries written before scoping existed have no `scope` field. They must
    /// land in `global` and stay visible, or upgrading would silently amnesia.
    #[test]
    fn an_unscoped_entry_is_global_and_still_visible() {
        let home = temp_home("unscoped");
        write_facts(&home, &[fact_json("Friend is in Germany.", None)]);
        let facts = load_facts_for(&home, "project:ravyra");
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].scope, GLOBAL_SCOPE);
        std::fs::remove_dir_all(&home).ok();
    }

    /// Another project's facts must not leak into this tree.
    #[test]
    fn another_projects_facts_are_not_injected() {
        let home = temp_home("isolation");
        write_facts(
            &home,
            &[
                fact_json("This repo uses edition 2024.", Some("project:ravyra")),
                fact_json("Unrelated project note.", Some("project:other")),
            ],
        );
        let facts = load_facts_for(&home, "project:ravyra");
        assert_eq!(facts.len(), 1, "only this namespace: {facts:?}");
        assert!(facts[0].fact.contains("edition 2024"));
        std::fs::remove_dir_all(&home).ok();
    }

    /// Recall ranks by token overlap rather than insertion order, which is the
    /// whole reason it exists over "newest N".
    #[test]
    fn recall_ranks_by_overlap_not_recency() {
        let home = temp_home("recall");
        write_facts(
            &home,
            &[
                fact_json("Friend prefers Rust.", Some("global")),
                fact_json("The ulimit cap is 64 MiB in this shell.", Some("global")),
                fact_json("Friend lives in Germany.", Some("global")),
            ],
        );
        let hits = recall(&home, "ulimit cap", "global", 8);
        assert!(!hits.is_empty());
        assert!(
            hits[0].fact.contains("ulimit"),
            "best overlap first, not newest: {:?}",
            hits[0]
        );
        std::fs::remove_dir_all(&home).ok();
    }

    /// A query with no usable tokens returns nothing rather than everything.
    #[test]
    fn recall_with_no_meaningful_tokens_is_empty() {
        let home = temp_home("recall-empty");
        write_facts(&home, &[fact_json("Friend prefers Rust.", Some("global"))]);
        assert!(recall(&home, "a is of", "global", 8).is_empty());
        assert!(recall(&home, "", "global", 8).is_empty());
        std::fs::remove_dir_all(&home).ok();
    }

    /// Episodes are a different kind of record and must never surface as facts.
    #[test]
    fn episodes_are_not_recalled_as_facts() {
        let home = temp_home("episodes");
        write_facts(
            &home,
            &[serde_json::json!({
                "ts": 1,
                "kind": "episode",
                "summary": "We argued about naming."
            })],
        );
        assert!(load_facts_for(&home, "global").is_empty());
        assert!(recall(&home, "naming", "global", 8).is_empty());
        std::fs::remove_dir_all(&home).ok();
    }

    fn temp_home(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ravyra-memory-test-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_yields_no_facts() {
        let home = temp_home("missing");
        assert!(load_recent_facts(&home).is_empty());
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn malformed_lines_and_factless_entries_are_skipped() {
        let home = temp_home("malformed");
        std::fs::write(
            home.join("memory.jsonl"),
            "{\"fact\":\"good one\"}\n{not json}\n{\"nope\":true}\n\n",
        )
        .unwrap();
        assert_eq!(load_recent_facts(&home), vec!["good one".to_string()]);
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn keeps_the_most_recent_facts_oldest_first() {
        let home = temp_home("bounded");
        let lines: String = (0..25)
            .map(|i| format!("{{\"fact\":\"fact {i}\"}}\n"))
            .collect();
        std::fs::write(home.join("memory.jsonl"), lines).unwrap();
        let facts = load_recent_facts(&home);
        assert_eq!(facts.len(), MAX_FACTS);
        assert_eq!(facts.first().unwrap(), "fact 5");
        assert_eq!(facts.last().unwrap(), "fact 24");
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn long_facts_are_truncated_with_an_ellipsis() {
        let home = temp_home("truncate");
        let long = "x".repeat(MAX_FACT_CHARS + 100);
        std::fs::write(
            home.join("memory.jsonl"),
            format!("{{\"fact\":\"{long}\"}}\n"),
        )
        .unwrap();
        let facts = load_recent_facts(&home);
        assert_eq!(facts.len(), 1);
        assert!(facts[0].chars().count() <= MAX_FACT_CHARS);
        assert!(facts[0].ends_with('…'));
        std::fs::remove_dir_all(home).ok();
    }

    /// P1.1: episodes are events, not attributes — they must not leak into the
    /// fact list, which is rendered as "what the user is like".
    #[test]
    fn episodes_do_not_appear_as_facts() {
        let home = temp_home("kind-split");
        std::fs::write(
            home.join("memory.jsonl"),
            "{\"fact\":\"the user works in Testville\"}\n\
             {\"kind\":\"episode\",\"summary\":\"we fought over the cache\",\"mood\":\"tense\"}\n",
        )
        .unwrap();
        assert_eq!(
            load_recent_facts(&home),
            vec!["the user works in Testville".to_string()]
        );
        let episodes = load_recent_episodes(&home);
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].summary, "we fought over the cache");
        assert_eq!(episodes[0].mood.as_deref(), Some("tense"));
        std::fs::remove_dir_all(home).ok();
    }

    /// Facts-only files must yield no episodes at all, so the block is skipped
    /// instead of rendering an empty header.
    #[test]
    fn a_fact_only_file_has_no_episodes() {
        let home = temp_home("no-episodes");
        std::fs::write(home.join("memory.jsonl"), "{\"fact\":\"a\"}\n").unwrap();
        assert!(load_recent_episodes(&home).is_empty());
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn missing_file_yields_no_episodes() {
        let home = temp_home("episodes-missing");
        assert!(load_recent_episodes(&home).is_empty());
        std::fs::remove_dir_all(home).ok();
    }

    /// Newest first, capped at MAX_EPISODES: the block anchors on the most
    /// recent moment, so the oldest entries are what get dropped.
    #[test]
    fn episodes_come_newest_first_and_are_capped() {
        let home = temp_home("episodes-order");
        let lines: String = (0..10)
            .map(|i| format!("{{\"kind\":\"episode\",\"summary\":\"ep {i}\"}}\n"))
            .collect();
        std::fs::write(home.join("memory.jsonl"), lines).unwrap();
        let episodes = load_recent_episodes(&home);
        assert_eq!(episodes.len(), MAX_EPISODES);
        assert_eq!(episodes.first().unwrap().summary, "ep 9");
        assert_eq!(episodes.last().unwrap().summary, "ep 5");
        std::fs::remove_dir_all(home).ok();
    }

    /// An episode with no summary is a mistake, not a memory: drop it rather
    /// than render an empty bullet in the prompt.
    #[test]
    fn episodes_without_a_summary_are_dropped() {
        let home = temp_home("episodes-empty");
        std::fs::write(
            home.join("memory.jsonl"),
            "{\"kind\":\"episode\",\"summary\":\"   \"}\n\
             {\"kind\":\"episode\",\"mood\":\"playful\"}\n\
             {\"kind\":\"episode\",\"summary\":\"one good one\"}\n",
        )
        .unwrap();
        let episodes = load_recent_episodes(&home);
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].summary, "one good one");
        assert_eq!(episodes[0].mood, None);
        std::fs::remove_dir_all(home).ok();
    }

    /// A blank mood is the same as no mood — an empty parenthetical in the
    /// prompt is noise.
    #[test]
    fn a_blank_mood_reads_as_no_mood() {
        let home = temp_home("episodes-blank-mood");
        std::fs::write(
            home.join("memory.jsonl"),
            "{\"kind\":\"episode\",\"summary\":\"x\",\"mood\":\"  \"}\n",
        )
        .unwrap();
        assert_eq!(load_recent_episodes(&home)[0].mood, None);
        std::fs::remove_dir_all(home).ok();
    }

    /// Long summaries are capped, and the cap counts characters: a CJK entry
    /// must truncate cleanly instead of panicking on a mid-character offset.
    #[test]
    fn long_episodes_are_truncated_without_splitting_characters() {
        let home = temp_home("episodes-truncate");
        let long = "啊".repeat(MAX_EPISODE_CHARS + 100);
        std::fs::write(
            home.join("memory.jsonl"),
            format!("{{\"kind\":\"episode\",\"summary\":\"{long}\"}}\n"),
        )
        .unwrap();
        let episodes = load_recent_episodes(&home);
        assert_eq!(episodes.len(), 1);
        assert!(episodes[0].summary.chars().count() <= MAX_EPISODE_CHARS);
        assert!(episodes[0].summary.ends_with('…'));
        std::fs::remove_dir_all(home).ok();
    }

    /// The panel's whole point: counts are totals on disk, not the capped slices
    /// the prompt injects. Reading `load_recent_facts().len()` here would report
    /// the cap and call it the truth.
    #[test]
    fn counts_report_the_total_past_the_prompt_cap() {
        let home = temp_home("counts-total");
        let lines: String = (0..25)
            .map(|i| format!("{{\"fact\":\"fact {i}\"}}\n"))
            .collect();
        std::fs::write(home.join("memory.jsonl"), lines).unwrap();
        // The loader caps at MAX_FACTS; the count must not.
        assert_eq!(load_recent_facts(&home).len(), MAX_FACTS);
        assert_eq!(counts(&home).facts, 25);
        std::fs::remove_dir_all(home).ok();
    }

    /// Facts and episodes share one file and are counted apart, because they are
    /// rendered apart. Summing them would hide which kind grew.
    #[test]
    fn counts_split_facts_from_episodes() {
        let home = temp_home("counts-split");
        std::fs::write(
            home.join("memory.jsonl"),
            "{\"fact\":\"a\"}\n\
             {\"fact\":\"b\"}\n\
             {\"kind\":\"episode\",\"summary\":\"one\"}\n",
        )
        .unwrap();
        assert_eq!(
            counts(&home),
            Counts {
                facts: 2,
                episodes: 1
            }
        );
        std::fs::remove_dir_all(home).ok();
    }

    /// Garbage counts as neither. An entry the loaders would drop is not a
    /// memory, and inflating the number would be a small lie in a readout.
    #[test]
    fn counts_ignore_entries_neither_loader_would_render() {
        let home = temp_home("counts-garbage");
        std::fs::write(
            home.join("memory.jsonl"),
            "{not json}\n{\"nope\":true}\n{\"kind\":\"episode\",\"summary\":\"   \"}\n\n",
        )
        .unwrap();
        assert_eq!(counts(&home), Counts::default());
        std::fs::remove_dir_all(home).ok();
    }

    /// A missing store is zero, not an error: the panel shows a first-run
    /// session its true starting state instead of blanking out.
    #[test]
    fn counts_of_a_missing_file_are_zero() {
        let home = temp_home("counts-missing");
        assert_eq!(counts(&home), Counts::default());
        std::fs::remove_dir_all(home).ok();
    }
}
