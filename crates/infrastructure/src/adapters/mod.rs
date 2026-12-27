//! Concrete adapters implementing [`ravyra_domain::ports`].
//!
//! Each adapter wraps an existing legacy module so the composition root can
//! inject `Arc<dyn Port>` without disturbing the parts of the harness that
//! still use the richer legacy APIs. The archive naming, checkpoint append and
//! message JSON shape are shared with the legacy code through one owner each.

pub mod clock;
pub mod compaction_archive;
pub mod message_codec;
pub mod model_gateway;
pub mod progress;
pub mod session_repository;
pub mod tool_executor;

pub use clock::SystemClock;
pub use compaction_archive::JsonlCompactionArchive;
pub use message_codec::JsonlMessageCodec;
pub use model_gateway::ScovilleModelGateway;
pub use progress::CallbackProgressSink;
pub use session_repository::JsonlSessionRepository;
pub use tool_executor::DispatchToolExecutor;
