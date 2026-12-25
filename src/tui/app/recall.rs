//! Durable-recall counts for the side panel: how much the journal and memory
//! hold, read once per turn rather than once per frame.

use std::path::Path;

use crate::{journal, memory};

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
