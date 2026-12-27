//! JSONL-backed adapter for [`ravyra_domain::ports::CompactionArchive`].
//!
//! Sharing `compaction::archive_lines` and `compaction::journal_compaction`
//! with the legacy pipeline keeps the archive naming (`compaction-<ts>.jsonl`,
//! exclusive creation) and the journal schema in one place.

use std::path::PathBuf;

use ravyra_domain::compaction::CompactionEvent;
use ravyra_domain::error::DomainError;
use ravyra_domain::ports::{BoxFuture, CanonicalMessage, CompactionArchive, port_error};
use ravyra_domain::session::SessionId;

use crate::compaction;
use crate::session::SESSIONS_DIR;

/// Archive rooted at `<ravyra-home>/sessions`, next to its transcript.
pub struct JsonlCompactionArchive {
    home: PathBuf,
}

impl JsonlCompactionArchive {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    fn transcript_path(&self, id: &SessionId) -> Result<PathBuf, DomainError> {
        let raw = id.as_str();
        if raw.is_empty()
            || raw.contains('/')
            || raw.contains('\\')
            || raw.contains("..")
            || raw.ends_with(".jsonl")
        {
            return Err(DomainError::port(
                "compaction_archive",
                format!("invalid session id '{raw}': expected a bare stem like session-1765891200"),
            ));
        }
        Ok(self.home.join(SESSIONS_DIR).join(format!("{raw}.jsonl")))
    }
}

impl CompactionArchive for JsonlCompactionArchive {
    fn archive<'a>(
        &'a self,
        id: &'a SessionId,
        messages: &'a [CanonicalMessage],
    ) -> BoxFuture<'a, Result<String, DomainError>> {
        Box::pin(async move {
            let path = self.transcript_path(id)?;
            let lines: Vec<String> = messages.iter().map(|m| m.as_str().to_string()).collect();
            let archived = compaction::archive_lines(&path, &lines)
                .map_err(|error| port_error("compaction_archive.archive", error.to_string()))?;
            Ok(archived
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default())
        })
    }

    fn journal<'a>(&'a self, event: &'a CompactionEvent) -> BoxFuture<'a, Result<(), DomainError>> {
        Box::pin(async move {
            let dir = self.home.join(SESSIONS_DIR);
            let archive = dir.join(&event.archive_name);
            compaction::journal_compaction(
                &dir,
                &archive,
                event.tokens_freed,
                event.llm_summary,
                &event.note,
            )
            .map_err(|error| port_error("compaction_archive.journal", error.to_string()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn archive_writes_unique_files_and_journals_the_event() {
        let home = std::env::temp_dir().join(format!("ravyra-archive-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(SESSIONS_DIR)).unwrap();
        let archive_port = JsonlCompactionArchive::new(&home);
        let id = SessionId::new("session-1").unwrap();
        let messages = vec![CanonicalMessage(r#"{"role":"user","content":"hi"}"#.into())];

        let first = archive_port.archive(&id, &messages).await.unwrap();
        let second = archive_port.archive(&id, &messages).await.unwrap();
        assert_ne!(first, second);
        assert!(first.starts_with("compaction-") && first.ends_with(".jsonl"));
        let content = std::fs::read_to_string(home.join(SESSIONS_DIR).join(&first)).unwrap();
        assert_eq!(content, "{\"role\":\"user\",\"content\":\"hi\"}\n");

        archive_port
            .journal(&CompactionEvent {
                archive_name: second.clone(),
                tokens_freed: 42,
                llm_summary: true,
                note: "test".into(),
            })
            .await
            .unwrap();
        let journal =
            std::fs::read_to_string(home.join(SESSIONS_DIR).join("compactions.jsonl")).unwrap();
        assert!(journal.contains(&second));
        assert!(journal.contains("\"tokens_freed\":42"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn transcript_path_refuses_traversal() {
        let port = JsonlCompactionArchive::new("/tmp/ravyra-home");
        assert!(port.transcript_path(&SessionId("session-1".into())).is_ok());
        assert!(
            port.transcript_path(&SessionId("../escape".into()))
                .is_err()
        );
    }
}
