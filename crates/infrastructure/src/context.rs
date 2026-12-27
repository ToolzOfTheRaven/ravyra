//! A window onto the session's own context, published by the worker so a tool
//! can report on it instead of guessing.
//!
//! The worker owns the truth: it has the message list, the calibrated meter and
//! the compaction outcome. A tool call has no path to any of that, so the worker
//! publishes a snapshot at each turn boundary and the tool reads it. The numbers
//! therefore come from the session rather than from a second, disagreeing
//! estimate — which is the whole reason this exists.
//!
//! Read-only by construction. Nothing here can change what the model sees; it
//! can only describe it.

use std::sync::{Arc, RwLock};

/// What the context looks like at the last turn boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextSnapshot {
    /// Named sections with their estimated token cost, in prompt order.
    pub sections: Vec<(String, usize)>,
    /// The model's context window, or 0 when it is not known yet.
    pub budget: usize,
    /// What compaction dropped, newest first.
    pub evicted: Vec<String>,
    /// Whether compaction has given up for this session.
    pub exhausted: bool,
}

impl ContextSnapshot {
    /// Total estimated tokens across the reported sections.
    pub fn used(&self) -> usize {
        self.sections.iter().map(|(_, tokens)| tokens).sum()
    }

    /// How much of the window is left, saturating at zero. `budget` is 0 until
    /// the worker learns the window, and "0 left" would read as a crisis.
    pub fn remaining(&self) -> usize {
        self.budget.saturating_sub(self.used())
    }
}

/// Shared, read-mostly handle to the latest snapshot.
pub type ContextHandle = Arc<RwLock<ContextSnapshot>>;

/// A fresh handle holding an empty snapshot.
pub fn new_handle() -> ContextHandle {
    Arc::new(RwLock::new(ContextSnapshot::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window of 0 means "not known yet", and must not read as "no room left".
    #[test]
    fn an_unknown_budget_reports_nothing_left_rather_than_a_crisis() {
        let snapshot = ContextSnapshot {
            sections: vec![("system".into(), 500)],
            budget: 0,
            evicted: vec![],
            exhausted: false,
        };
        assert_eq!(snapshot.used(), 500);
        assert_eq!(snapshot.remaining(), 0);
    }

    #[test]
    fn used_sums_sections_and_remaining_saturates() {
        let snapshot = ContextSnapshot {
            sections: vec![("system".into(), 300), ("history".into(), 200)],
            budget: 1000,
            evicted: vec![],
            exhausted: false,
        };
        assert_eq!(snapshot.used(), 500);
        assert_eq!(snapshot.remaining(), 500);

        let over = ContextSnapshot {
            sections: vec![("system".into(), 1200)],
            budget: 1000,
            evicted: vec![],
            exhausted: false,
        };
        assert_eq!(
            over.remaining(),
            0,
            "an over-budget context reads as full, not negative"
        );
    }

    /// The handle must be shareable across the worker and the tool call, and a
    /// publish must be visible to a later read.
    #[test]
    fn a_published_snapshot_is_visible_to_a_later_reader() {
        let handle = new_handle();
        assert_eq!(*handle.read().unwrap(), ContextSnapshot::default());

        let published = ContextSnapshot {
            sections: vec![("system".into(), 100)],
            budget: 8000,
            evicted: vec!["turn 3".into()],
            exhausted: false,
        };
        *handle.write().unwrap() = published.clone();
        assert_eq!(*handle.read().unwrap(), published);
    }
}
