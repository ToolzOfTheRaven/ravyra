//! The durable stores behind the side panel's Recall section: how much the
//! journal and memory hold — and the wipe that empties them (`/forget`).
//!
//! Read at startup, at each turn boundary, and whenever the worker reports a
//! durable write (`UiEvent::RecallChanged`), so a fact stored mid-turn is on the
//! panel while the turn is still running. Never per frame: the stores change on
//! disk, not on a timer, and re-statting two files sixty times a second would be
//! work with nothing to show for it.

use std::path::Path;

use ravyra_infrastructure::{journal, memory};

/// How much durable memory the session carries into its prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct RecallCounts {
    /// Entries in `~/.ravyra/journal.md`.
    pub journal: usize,
    /// Facts and episodes in `~/.ravyra/memory.jsonl`.
    pub memory: memory::Counts,
}

/// Read both stores from `home`.
///
/// A missing file counts as zero rather than failing: the panel is a readout,
/// and "nothing stored yet" is a true answer that a first-run session deserves
/// to see instead of a blank where a number should be.
pub(super) fn read(home: &Path) -> RecallCounts {
    RecallCounts {
        journal: journal::count_entries(home),
        memory: memory::counts(home),
    }
}

/// Which durable store a `/forget` targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    /// `~/.ravyra/journal.md` alone.
    Journal,
    /// `~/.ravyra/memory.jsonl` alone.
    Memory,
    /// Both — "all the Recall stuff".
    All,
}

impl Target {
    /// Parse a `/forget` argument.
    ///
    /// `None` when the word names no store, so the caller answers with a usage
    /// line instead of guessing which file the user meant to delete. Guessing is
    /// the one thing a destructive command must not do.
    pub(super) fn parse(arg: &str) -> Option<Target> {
        match arg.to_ascii_lowercase().as_str() {
            "journal" => Some(Target::Journal),
            "memory" => Some(Target::Memory),
            "all" => Some(Target::All),
            _ => None,
        }
    }
}

/// Empty the targeted stores, returning what each held beforehand.
///
/// The counts are read *before* the deletion, because afterwards they are all
/// zero and "0 entries cleared" would be true and useless. A store that was
/// never written is not a failure: there was simply nothing to remove.
pub(super) fn clear(home: &Path, target: Target) -> anyhow::Result<RecallCounts> {
    let mut cleared = RecallCounts::default();
    if matches!(target, Target::Journal | Target::All) {
        cleared.journal = journal::clear(home)?;
    }
    if matches!(target, Target::Memory | Target::All) {
        cleared.memory = memory::clear(home)?;
    }
    Ok(cleared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::testkit::temp_home;

    /// Seed both stores with something countable.
    fn seed(home: &Path) {
        journal::append(home, "## One\nA thought.").unwrap();
        std::fs::write(
            home.join("memory.jsonl"),
            "{\"fact\":\"a\"}\n{\"kind\":\"episode\",\"summary\":\"b\"}\n",
        )
        .unwrap();
    }

    #[test]
    fn parse_accepts_the_three_targets_and_rejects_the_rest() {
        assert_eq!(Target::parse("all"), Some(Target::All));
        assert_eq!(Target::parse("JOURNAL"), Some(Target::Journal));
        assert_eq!(Target::parse("Memory"), Some(Target::Memory));
        assert_eq!(Target::parse("everything"), None);
        assert_eq!(Target::parse(""), None);
    }

    #[test]
    fn clear_all_empties_both_stores_and_reports_what_it_held() {
        let home = temp_home("recall-clear-all");
        seed(&home);

        let cleared = clear(&home, Target::All).unwrap();

        assert_eq!(cleared.journal, 1, "the journal count is reported");
        assert_eq!(cleared.memory.facts, 1);
        assert_eq!(cleared.memory.episodes, 1);
        assert_eq!(
            read(&home),
            RecallCounts::default(),
            "both stores are empty afterwards"
        );
        std::fs::remove_dir_all(&home).ok();
    }

    /// Clearing one store must leave the other intact — that is the whole reason
    /// they are named separately.
    #[test]
    fn clear_journal_leaves_memory_alone() {
        let home = temp_home("recall-clear-journal");
        seed(&home);

        let cleared = clear(&home, Target::Journal).unwrap();

        assert_eq!(cleared.journal, 1);
        assert_eq!(cleared.memory, memory::Counts::default(), "untouched store");
        assert_eq!(read(&home).memory.facts, 1, "memory survived");
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn clear_memory_leaves_the_journal_alone() {
        let home = temp_home("recall-clear-memory");
        seed(&home);

        clear(&home, Target::Memory).unwrap();

        assert_eq!(read(&home).journal, 1, "journal survived");
        std::fs::remove_dir_all(&home).ok();
    }

    /// A first-run session has nothing stored. Clearing it is still a success —
    /// reporting an error for an empty store would be noise.
    #[test]
    fn clearing_a_home_that_was_never_written_is_not_an_error() {
        let home = temp_home("recall-clear-empty");

        let cleared = clear(&home, Target::All).unwrap();

        assert_eq!(cleared, RecallCounts::default());
        std::fs::remove_dir_all(&home).ok();
    }
}
