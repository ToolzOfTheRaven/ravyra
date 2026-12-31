//! Dependency-inversion ports: the boundaries between domain/application and
//! the outside world.
//!
//! Everything the harness touches — JSONL transcripts, the local scoville
//! server, tool execution, the clock, the TUI — is behind an object-safe trait
//! defined here. Application use cases depend only on these traits, so they can
//! be tested with in-memory fakes and no I/O. Adapters in `ravyra-infrastructure`
//! implement them; the `ravyra` binary's composition root wires `Arc<dyn Port>`.
//!
//! Async methods return [`BoxFuture`] instead of using `async-trait`: no proc
//! macro, no heap allocation inside the domain for futures until a port is
//! actually called, and `dyn`-compatible object safety.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::compaction::CompactionEvent;
use crate::error::DomainError;
use crate::message::{ToolCall, ToolResult};
use crate::session::{CompactionCheckpoint, Session, SessionId, SessionSummary};
use crate::turn::TurnState;

/// A boxed, `Send` future returned by an object-safe async port method.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A canonical JSON representation of one wire message.
///
/// The domain never parses JSON; it treats this as an opaque envelope owned by
/// the persistence and transport adapters, which convert to and from
/// [`crate::message::Message`] at the boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalMessage(pub String);

impl CanonicalMessage {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The result of one model call: visible text, reasoning, an optional tool call
/// and the server's own prompt-token count when it reported one.
///
/// Tool-block syntax and wire extraction belong to the transport adapter; the
/// application only sees a typed call or a visible answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelReply {
    pub text: String,
    /// The assistant turn as it belongs in the transcript: thinking markup
    /// stripped, tool block retained.
    ///
    /// Distinct from [`Self::text`], which is the user-visible answer only.
    /// Persisting the visible text instead would drop the tool block, and the
    /// next request would then contain a `TOOL_RESULT` with no assistant call
    /// before it — an unpaired result the model cannot interpret.
    pub stored_turn: String,
    pub thinking: Option<String>,
    pub tool_call: Option<ToolCall>,
    pub prompt_tokens: Option<usize>,
    /// Count of tool blocks the transport detected but could not parse into a
    /// valid call; the use case caps these per turn (no tool runs, so the
    /// repetition guard cannot see them).
    pub unparsable_tool_blocks: usize,
}

/// Cooperative cancellation flag shared by a stream and its tool guards.
///
/// `Clone` copies the `Arc`, so the TUI's `Esc` handler and the worker's tool
/// guards all observe the same flag.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn clear(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// The shared flag itself, for adapters whose underlying transport or tool
    /// guards take an `Arc<AtomicBool>` directly (scoville's cancel watcher,
    /// `ToolContext::set_cancel`).
    pub fn shared(&self) -> &Arc<AtomicBool> {
        &self.0
    }
}

/// Events emitted by use cases for the presentation layer.
///
/// The TUI is a pure function of these events plus its append-only transcript;
/// no shared state crosses the worker/UI boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DomainEvent {
    /// A streaming text delta from the model.
    Delta(String),
    /// A thinking/reasoning block from the model.
    Thinking(String),
    /// A tool call has started running.
    ToolStarted(ToolCall),
    /// A tool call has finished.
    ToolFinished(ToolCall, ToolResult),
    /// A compaction completed and was archived.
    CompactionFinished(CompactionEvent),
    /// The turn reached a terminal state.
    TurnFinished(TurnState),
    /// A non-fatal warning safe to surface in the transcript.
    Diagnostic(String),
}

/// Wall-clock source, injected so time-dependent decisions are testable.
pub trait Clock: Send + Sync {
    fn now_unix_secs(&self) -> u64;
}

/// Durable session transcripts and compaction checkpoints.
pub trait SessionRepository: Send + Sync {
    fn load<'a>(&'a self, id: &'a SessionId) -> BoxFuture<'a, Result<Session, DomainError>>;
    fn list<'a>(
        &'a self,
        working_dir: &'a str,
    ) -> BoxFuture<'a, Result<Vec<SessionSummary>, DomainError>>;
    fn append<'a>(
        &'a self,
        id: &'a SessionId,
        messages: &'a [CanonicalMessage],
    ) -> BoxFuture<'a, Result<(), DomainError>>;
    fn append_checkpoint<'a>(
        &'a self,
        id: &'a SessionId,
        checkpoint: &'a CompactionCheckpoint,
    ) -> BoxFuture<'a, Result<(), DomainError>>;
}

/// Archive-first pre-compaction snapshots and the compaction journal.
pub trait CompactionArchive: Send + Sync {
    /// Copy the full pre-compaction messages to a unique archive next to the
    /// transcript and return the archive's file name.
    fn archive<'a>(
        &'a self,
        id: &'a SessionId,
        messages: &'a [CanonicalMessage],
    ) -> BoxFuture<'a, Result<String, DomainError>>;
    fn journal<'a>(&'a self, event: &'a CompactionEvent) -> BoxFuture<'a, Result<(), DomainError>>;
}

/// Converts between domain [`Message`]s and the canonical wire/persistence
/// envelope (`serde_json::Value` serialized to a string).
///
/// JSON stays in the infrastructure adapter; neither the domain nor the use
/// cases parse or produce JSON.
pub trait MessageCodec: Send + Sync {
    fn encode(
        &self,
        messages: &[crate::message::Message],
    ) -> Result<Vec<CanonicalMessage>, DomainError>;
    fn decode(
        &self,
        messages: &[CanonicalMessage],
    ) -> Result<Vec<crate::message::Message>, DomainError>;
}

/// The local OpenAI-compatible model endpoint.
pub trait ModelGateway: Send + Sync {
    /// Send one message list and return the assistant's reply.
    fn chat<'a>(
        &'a self,
        messages: &'a [CanonicalMessage],
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<ModelReply, DomainError>>;
    /// Best-effort context-window discovery from `/models`, when available.
    fn context_window<'a>(&'a self) -> BoxFuture<'a, Result<Option<usize>, DomainError>>;
}

/// Dispatch of one tool call through the tool layer.
pub trait ToolExecutor: Send + Sync {
    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<ToolResult, DomainError>>;

    /// Classify a tool call for loop detection.
    ///
    /// The default is conservative (no exemption, the raw call as signature and
    /// label) so an adapter that does not know a tool's semantics still gets a
    /// working guard. Adapters should override to normalize volatile arguments
    /// and to mark intentionally-repeatable calls exempt.
    fn observe(&self, call: &ToolCall) -> crate::turn::LoopObservation {
        crate::turn::LoopObservation {
            signature: call.as_str().into(),
            label: call.as_str().chars().take(80).collect(),
            exempt: false,
        }
    }
}

/// Releasing the resources an adapter holds on the process's behalf.
///
/// Kept separate from the ports that *use* those resources, so a use case that
/// only dispatches tool calls never learns teardown exists. An adapter owning
/// child processes, a proxy listener, a tunnel or a server pool implements this
/// and the composition root shuts it down; anything owning nothing need not.
///
/// Implementations must be idempotent: shutdown runs on every exit path,
/// including the error paths, so it can legitimately be reached twice.
pub trait Shutdown: Send + Sync {
    fn shutdown<'a>(&'a self) -> BoxFuture<'a, ()>;
}

/// Observation channel to the presentation layer.
pub trait ProgressSink: Send + Sync {
    fn emit(&self, event: DomainEvent);
}

/// No-op sink for one-shot runs and tests that do not observe progress.
#[derive(Debug, Default)]
pub struct NullProgressSink;

impl ProgressSink for NullProgressSink {
    fn emit(&self, _event: DomainEvent) {}
}

/// Convert an owned adapter description into a port error.
pub fn port_error(port: &'static str, reason: impl Into<String>) -> DomainError {
    DomainError::port(port, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_token_is_shared_by_clones() {
        let token = CancelToken::new();
        let other = token.clone();
        assert!(!token.is_cancelled());
        other.cancel();
        assert!(token.is_cancelled());
        token.clear();
        assert!(!other.is_cancelled());
    }
}
