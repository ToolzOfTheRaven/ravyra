//! `CallbackProgressSink` — the `ProgressSink` port backed by a callback.
//!
//! The port is deliberately neutral: `DomainEvent` in, no presentation types
//! out. The mapping to `UiEvent` (TUI channel) or `notify::` (diagnostic
//! channel) belongs to the composition root in `api`, so this adapter never
//! names a UI type — layering stays intact.
//!
//! `emit` runs inline on the worker task, so the callback must not block;
//! hand it a cheap sender or a queue push, never a lock held across I/O.

use std::sync::Arc;

use ravyra_domain::ports::{DomainEvent, ProgressSink};

/// A sink that forwards every [`DomainEvent`] to `emit`.
pub struct CallbackProgressSink {
    emit: Arc<dyn Fn(DomainEvent) + Send + Sync>,
}

impl CallbackProgressSink {
    /// Build a sink from any closure that can take an event by value.
    pub fn new<F>(emit: F) -> Self
    where
        F: Fn(DomainEvent) + Send + Sync + 'static,
    {
        Self {
            emit: Arc::new(emit),
        }
    }
}

impl ProgressSink for CallbackProgressSink {
    fn emit(&self, event: DomainEvent) {
        (self.emit)(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravyra_domain::message::{ToolCall, ToolResult};
    use ravyra_domain::turn::TurnState;
    use std::sync::Mutex;

    /// The port requires `Send + Sync`; prove it at compile time, not by
    /// waiting for the composition root to discover it.
    fn assert_port_bounds<T: ProgressSink + Send + Sync>() {}

    #[test]
    fn the_sink_satisfies_the_port_bounds() {
        assert_port_bounds::<CallbackProgressSink>();
    }

    #[test]
    fn events_reach_the_callback_in_order() {
        let seen: Arc<Mutex<Vec<DomainEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&seen);
        let sink = CallbackProgressSink::new(move |event| {
            recorder.lock().expect("recorder not poisoned").push(event);
        });

        let call = ToolCall(r#"{"tool":"jobs"}"#.to_string());
        sink.emit(DomainEvent::Delta("hello".into()));
        sink.emit(DomainEvent::Thinking("hmm".into()));
        sink.emit(DomainEvent::ToolStarted(call.clone()));
        sink.emit(DomainEvent::ToolFinished(
            call,
            ToolResult {
                json: r#"{"ok":true}"#.into(),
                image: None,
            },
        ));
        sink.emit(DomainEvent::Diagnostic("careful".into()));
        sink.emit(DomainEvent::TurnFinished(TurnState::Cancelled));

        let seen = seen.lock().expect("recorder not poisoned");
        assert_eq!(
            *seen,
            vec![
                DomainEvent::Delta("hello".into()),
                DomainEvent::Thinking("hmm".into()),
                DomainEvent::ToolStarted(ToolCall(r#"{"tool":"jobs"}"#.to_string())),
                DomainEvent::ToolFinished(
                    ToolCall(r#"{"tool":"jobs"}"#.to_string()),
                    ToolResult {
                        json: r#"{"ok":true}"#.into(),
                        image: None,
                    },
                ),
                DomainEvent::Diagnostic("careful".into()),
                DomainEvent::TurnFinished(TurnState::Cancelled),
            ]
        );
    }
}
