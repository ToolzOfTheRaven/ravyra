//! JSONL-backed adapter for [`ravyra_domain::ports::SessionRepository`].
//!
//! It wraps the legacy `session.rs` persistence (header metadata, append-only
//! records, checkpoint replay) and converts between canonical wire strings and
//! domain [`Message`]s through [`JsonlMessageCodec`].

use std::path::{Path, PathBuf};

use ravyra_domain::error::DomainError;
use ravyra_domain::ports::{
    BoxFuture, CanonicalMessage, MessageCodec, SessionRepository, port_error,
};
use ravyra_domain::session::{CompactionCheckpoint, Session, SessionId, SessionSummary};

use crate::adapters::message_codec::JsonlMessageCodec;
use crate::session::{self, SESSIONS_DIR};

/// Repository rooted at `<ravyra-home>/sessions`.
pub struct JsonlSessionRepository {
    home: PathBuf,
    codec: JsonlMessageCodec,
}

impl JsonlSessionRepository {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            codec: JsonlMessageCodec,
        }
    }

    /// Resolve a session id to its transcript path, refusing path traversal.
    fn path_for(&self, id: &SessionId) -> Result<PathBuf, DomainError> {
        let raw = id.as_str();
        if raw.is_empty()
            || raw.contains('/')
            || raw.contains('\\')
            || raw.contains("..")
            || raw.ends_with(".jsonl")
        {
            return Err(DomainError::port(
                "session_repository",
                format!("invalid session id '{raw}': expected a bare stem like session-1765891200"),
            ));
        }
        Ok(self.home.join(SESSIONS_DIR).join(format!("{raw}.jsonl")))
    }
}

impl SessionRepository for JsonlSessionRepository {
    fn load<'a>(&'a self, id: &'a SessionId) -> BoxFuture<'a, Result<Session, DomainError>> {
        Box::pin(async move {
            let path = self.path_for(id)?;
            let loaded = match session::Session::load(&path) {
                Ok(loaded) => loaded,
                Err(error) if path_does_not_exist(&error) => {
                    return Err(DomainError::SessionNotFound {
                        id: id.as_str().into(),
                    });
                }
                Err(error) => return Err(port_error("session_repository.load", error.to_string())),
            };
            let wire = loaded
                .messages
                .iter()
                .map(|value| {
                    serde_json::to_string(value)
                        .map(CanonicalMessage)
                        .map_err(|error| port_error("session_repository.load", error.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let messages = self.codec.decode(&wire)?;
            Ok(Session {
                id: SessionId::new(loaded.id()).unwrap_or_else(|_| id.clone()),
                working_dir: loaded.workdir().to_string_lossy().into_owned(),
                messages,
            })
        })
    }

    fn list<'a>(
        &'a self,
        working_dir: &'a str,
    ) -> BoxFuture<'a, Result<Vec<SessionSummary>, DomainError>> {
        Box::pin(async move {
            let infos = session::Session::list_for_workdir(&self.home, Path::new(working_dir))
                .map_err(|error| port_error("session_repository.list", error.to_string()))?;
            Ok(infos
                .into_iter()
                .filter_map(|info| {
                    Some(SessionSummary {
                        id: SessionId::new(info.id).ok()?,
                        working_dir: info.workdir.to_string_lossy().into_owned(),
                        created_at: info.created_at,
                    })
                })
                .collect())
        })
    }

    fn append<'a>(
        &'a self,
        id: &'a SessionId,
        messages: &'a [CanonicalMessage],
    ) -> BoxFuture<'a, Result<(), DomainError>> {
        Box::pin(async move {
            let path = self.path_for(id)?;
            for message in messages {
                session::append_message_line(&path, message.as_str())
                    .map_err(|error| port_error("session_repository.append", error.to_string()))?;
            }
            Ok(())
        })
    }

    fn append_checkpoint<'a>(
        &'a self,
        id: &'a SessionId,
        checkpoint: &'a CompactionCheckpoint,
    ) -> BoxFuture<'a, Result<(), DomainError>> {
        Box::pin(async move {
            let path = self.path_for(id)?;
            let lines: Vec<String> = self
                .codec
                .encode(&checkpoint.messages)?
                .into_iter()
                .map(|message| message.0)
                .collect();
            session::append_checkpoint_lines(
                &path,
                &lines,
                Path::new(&checkpoint.archive_name),
                checkpoint.tokens_freed,
            )
            .map_err(|error| port_error("session_repository.append_checkpoint", error.to_string()))
        })
    }
}

fn path_does_not_exist(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ravyra_domain::message::{Message, Role};

    #[test]
    fn path_for_refuses_traversal() {
        let repo = JsonlSessionRepository::new("/tmp/ravyra-home");
        assert!(repo.path_for(&SessionId("session-1".into())).is_ok());
        for bad in ["../escape", "a/b", "a\\b", "session-1.jsonl", ""] {
            assert!(
                repo.path_for(&SessionId(bad.into())).is_err(),
                "should refuse {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn append_and_load_round_trip_messages() {
        let home = std::env::temp_dir().join(format!("ravyra-repo-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(SESSIONS_DIR)).unwrap();
        let transcript = home.join(SESSIONS_DIR).join("session-1.jsonl");
        std::fs::write(
            &transcript,
            "{\"type\":\"session\",\"id\":\"session-1\",\"created_at\":1,\"working_dir\":\"/tmp\"}\n",
        )
        .unwrap();

        let repo = JsonlSessionRepository::new(&home);
        let id = SessionId("session-1".into());
        let codec = JsonlMessageCodec;
        let messages = vec![
            Message::text(Role::System, "system"),
            Message::text(Role::User, "hello"),
        ];
        let wire = codec.encode(&messages).unwrap();
        repo.append(&id, &wire).await.unwrap();

        let loaded = repo.load(&id).await.unwrap();
        assert_eq!(loaded.id, id);
        assert_eq!(loaded.working_dir, "/tmp");
        assert_eq!(loaded.messages, messages);
        assert!(matches!(
            repo.load(&SessionId("session-missing".into())).await,
            Err(DomainError::SessionNotFound { .. })
        ));
        let _ = std::fs::remove_dir_all(&home);
    }
}
