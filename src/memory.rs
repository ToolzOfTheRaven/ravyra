//! Durable memory: load the facts stored by the `remember` tool so they can
//! be injected into the system prompt at session start. The file is
//! append-only JSONL (`{"fact": "..."}` per line); the newest entries win.

use serde_json::Value;
use std::path::Path;

/// How many recent facts are injected into the system prompt.
const MAX_FACTS: usize = 20;
/// Hard cap per fact (chars) so one runaway write can't dominate the prompt.
const MAX_FACT_CHARS: usize = 500;

/// The most recent stored facts, oldest first. A missing file, malformed
/// lines, or entries without a string `fact` are skipped silently — a
/// corrupt memory file must never block a session (paper §4.7, P8).
pub fn load_recent_facts(home: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(home.join("memory.jsonl")) else {
        return Vec::new();
    };
    let mut facts: Vec<String> = raw
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|value| value["fact"].as_str().map(str::to_string))
        .map(truncate_fact)
        .collect();
    if facts.len() > MAX_FACTS {
        facts.drain(..facts.len() - MAX_FACTS);
    }
    facts
}

/// Cap a fact at `MAX_FACT_CHARS` chars, marking the cut with an ellipsis.
fn truncate_fact(fact: String) -> String {
    if fact.chars().count() <= MAX_FACT_CHARS {
        return fact;
    }
    let cut: String = fact.chars().take(MAX_FACT_CHARS - 1).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_home(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pixy-memory-test-{tag}-{}-{}",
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
}
