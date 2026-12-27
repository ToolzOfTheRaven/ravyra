//! The session aggregate: identity, working-directory scope and checkpoints.
//!
//! A session is an append-only transcript scoped to one working directory. The
//! raw JSONL file is the durable archive; a `compaction_checkpoint` record
//! stores the compacted working context so restoring a session never replays
//! superseded history. The domain owns the identity and invariants; the
//! repository port owns the file format.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::compaction::CompactionPolicy;
use crate::error::DomainError;
use crate::message::Message;

/// Identifier of one session (`session-<unix-ts>`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub String);

impl core::fmt::Display for SessionId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

impl SessionId {
    pub fn new(id: impl Into<String>) -> Result<Self, DomainError> {
        let id = id.into().trim().to_string();
        if id.is_empty() {
            return Err(DomainError::EmptyField {
                field: "session id",
            });
        }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A durable session listing entry, scoped to the active working directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: SessionId,
    pub working_dir: String,
    pub created_at: u64,
}

/// Metadata paired with the compacted working context in a checkpoint record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionCheckpoint {
    pub archive_name: String,
    pub tokens_freed: usize,
    pub messages: Vec<Message>,
}

/// The session aggregate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    /// Canonical working directory; sessions from other directories are not
    /// offered in `/sessions`.
    pub working_dir: String,
    pub messages: Vec<Message>,
}

impl Session {
    /// Create an empty session with the system message already in place.
    pub fn new(
        id: SessionId,
        working_dir: impl Into<String>,
        system_prompt: impl Into<String>,
    ) -> Self {
        let mut messages = Vec::new();
        let system_prompt = system_prompt.into();
        if !system_prompt.is_empty() {
            messages.push(Message::text(crate::message::Role::System, system_prompt));
        }
        Self {
            id,
            working_dir: working_dir.into(),
            messages,
        }
    }
}

/// Verdict on whether a compacted session is still structurally overloaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateVerdict {
    /// Another turn may proceed.
    Open,
    /// Compaction ran but usage is still at/above T_hi; warn once and tell the
    /// user to start a new session rather than compacting in a loop.
    PermanentlyClosed(String),
}

/// Per-session compaction give-up state.
///
/// If a compaction leaves usage at or above the trigger line, the trigger fires
/// again next turn, compacts again, and frees nothing — a paid-for loop with no
/// progress. Once that happens the gate closes for the rest of the session and
/// the user is told to start a new one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactionGate {
    exhausted: bool,
}

impl CompactionGate {
    /// Whether this session has been declared full.
    pub fn exhausted(&self) -> bool {
        self.exhausted
    }

    /// Reopen the gate, for a session restored from a checkpoint.
    pub fn reset(&mut self) {
        self.exhausted = false;
    }

    /// Settle one finished compaction.
    ///
    /// `used_after` is the usage measured on the compacted context. Still at or
    /// above the trigger line means no summary can fix this session, so the gate
    /// closes permanently and the note says so; otherwise the compaction stands
    /// and the gate stays open.
    ///
    /// Callers must not attempt a compaction while [`Self::exhausted`]. That is
    /// what keeps `PermanentlyClosed` a once-per-session event instead of a note
    /// repeated on every round.
    pub fn settle(
        &mut self,
        policy: &CompactionPolicy,
        used_after: usize,
        note: String,
    ) -> GateVerdict {
        if !policy.should_compact(used_after) {
            return GateVerdict::Open;
        }
        self.exhausted = true;
        GateVerdict::PermanentlyClosed(format!(
            "{note} — still at the trigger line; compaction disabled for this session"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_refuses_empty_values() {
        assert!(SessionId::new("   ").is_err());
        assert_eq!(
            SessionId::new("session-100").unwrap().as_str(),
            "session-100"
        );
    }

    fn policy() -> CompactionPolicy {
        CompactionPolicy::for_window(32_768).unwrap()
    }

    #[test]
    fn a_compaction_that_frees_enough_keeps_the_gate_open() {
        let mut gate = CompactionGate::default();
        let policy = policy();
        let verdict = gate.settle(&policy, policy.release_lo, "llm summary".to_string());
        assert_eq!(verdict, GateVerdict::Open);
        assert!(!gate.exhausted());
    }

    #[test]
    fn a_compaction_that_frees_nothing_closes_the_gate_and_says_so() {
        let mut gate = CompactionGate::default();
        let policy = policy();
        let verdict = gate.settle(&policy, policy.trigger_hi, "llm summary".to_string());
        match verdict {
            GateVerdict::PermanentlyClosed(note) => {
                assert!(note.contains("llm summary"));
                assert!(note.contains("compaction disabled for this session"));
            }
            other => panic!("expected PermanentlyClosed, got {other:?}"),
        }
        assert!(gate.exhausted());
    }

    #[test]
    fn a_restored_session_reopens_the_gate() {
        let mut gate = CompactionGate::default();
        let policy = policy();
        gate.settle(&policy, policy.trigger_hi, "full".to_string());
        assert!(gate.exhausted());
        gate.reset();
        assert!(!gate.exhausted());
    }
}
