//! JSONL session persistence, scoped to a working directory.
//!
//! Every session lives in `<ravyra-home>/sessions/session-<unix-ts>.jsonl`.
//! The first line is a metadata record carrying the canonical working
//! directory, so the `/sessions` picker can show only the conversations that
//! belong to the folder the harness was launched from. Every following line
//! is an append-only message record (crash-safe by design).

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::config::Config;

/// Subdirectory of the ravyra home that holds *all* sessions.
pub const SESSIONS_DIR: &str = "sessions";

/// Discriminator of the metadata record written as the first line.
const META_TYPE: &str = "session";

/// Discriminator of an appended compaction-checkpoint record (M8). The record
/// carries the compacted working context, so a restore can replay the payload
/// the next request would actually send instead of the superseded raw history.
pub const CHECKPOINT_TYPE: &str = "compaction_checkpoint";

/// Append-only JSONL log of one conversation.
pub struct Session {
    path: PathBuf,
    /// Canonical working directory this session belongs to.
    workdir: PathBuf,
    pub messages: Vec<Value>,
}

/// Lightweight summary of a stored session, for the `/sessions` picker.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionInfo {
    pub path: PathBuf,
    /// File stem, e.g. `session-1765891200`.
    pub id: String,
    pub created_at: u64,
    pub workdir: PathBuf,
    pub message_count: usize,
    /// First user message (one line, shortened) shown in the picker.
    pub preview: String,
}

/// Directory holding the transcripts for `home`.
fn sessions_dir(home: &Path) -> PathBuf {
    home.join(SESSIONS_DIR)
}

/// Whole seconds since the unix epoch (0 if the clock is before it).
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Session {
    /// Create a new session under `<home>/sessions`, recording `workdir` in
    /// the metadata header before any message is written.
    pub fn new(config: &Config) -> Result<Self> {
        let dir = sessions_dir(&config.home);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating sessions directory {}", dir.display()))?;
        // Same-second launches (or a stuck clock) are possible; create_new
        // plus a numeric suffix keeps ids unique without sleeping.
        let created_at = now_secs();
        let mut suffix = 0;
        loop {
            let name = if suffix == 0 {
                format!("session-{created_at}.jsonl")
            } else {
                format!("session-{created_at}-{suffix}.jsonl")
            };
            let path = dir.join(name);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    use std::io::Write;
                    let id = path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    let meta = json!({
                        "type": META_TYPE,
                        "id": id,
                        "created_at": created_at,
                        "working_dir": config.workdir.to_string_lossy(),
                    });
                    writeln!(file, "{}", serde_json::to_string(&meta)?)
                        .with_context(|| format!("writing session header {}", path.display()))?;
                    return Ok(Self {
                        path,
                        workdir: config.workdir.clone(),
                        messages: Vec::new(),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    suffix += 1;
                    continue;
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("creating session {}", path.display()));
                }
            }
        }
    }

    /// Load a stored transcript, skipping its metadata header. The working
    /// directory comes from the header, never from the current process.
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("reading session {}", path.display()))?;
        let mut lines = content.lines();
        let header = lines.next().unwrap_or("");
        let meta: Value = serde_json::from_str(header)
            .with_context(|| format!("parsing session header in {}", path.display()))?;
        if meta["type"].as_str() != Some(META_TYPE) {
            bail!("{} has no session metadata header", path.display());
        }
        let raw_workdir = meta["working_dir"]
            .as_str()
            .filter(|dir| !dir.is_empty())
            .context("session metadata has no working_dir")?;
        // M8: the transcript is append-only, so a compaction cannot rewrite it —
        // it appends a checkpoint instead. Replay therefore means: everything
        // before the last checkpoint is superseded by the compacted context that
        // record carries, and only the records after it are live messages. The
        // pre-compaction lines stay on disk untouched for audit.
        let mut messages = Vec::new();
        for line in lines.filter(|line| !line.trim().is_empty()) {
            let record: Value = serde_json::from_str(line)
                .with_context(|| format!("parsing record in {}", path.display()))?;
            match record["type"].as_str() {
                Some(META_TYPE) => continue,
                Some(CHECKPOINT_TYPE) => {
                    let stored = record["messages"].as_array().with_context(|| {
                        format!(
                            "compaction checkpoint in {} carries no message list",
                            path.display()
                        )
                    })?;
                    messages = stored.clone();
                }
                _ => messages.push(record),
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            workdir: PathBuf::from(raw_workdir),
            messages,
        })
    }

    /// List transcripts belonging to `workdir`, newest first. Files without
    /// a metadata header (legacy sessions) are deliberately skipped: their
    /// working directory is unknowable, so they must not be restorable.
    /// This reads only metadata and scans lines for a preview/count (no full
    /// message materialization) so large transcripts stay cheap to list.
    pub fn list_for_workdir(home: &Path, workdir: &Path) -> Result<Vec<SessionInfo>> {
        let dir = sessions_dir(home);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("listing sessions in {}", dir.display()));
            }
        };
        let mut sessions = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(info) = read_session_info(&path, workdir).ok().flatten() else {
                continue;
            };
            sessions.push(info);
        }
        sessions.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(sessions)
    }

    /// File stem, e.g. `session-1765891200`.
    pub fn id(&self) -> String {
        self.path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string()
    }

    /// Canonical working directory recorded in this session's header.
    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// Record a text message and persist it immediately (crash-safe).
    pub fn push(&mut self, role: &str, content: &str) -> Result<()> {
        self.push_message(json!({"role": role, "content": content}))
    }

    /// Record an arbitrary message object and persist it immediately.
    /// Used for multimodal user messages (e.g. text + image content parts).
    pub fn push_message(&mut self, message: Value) -> Result<()> {
        self.messages.push(message.clone());
        let line = serde_json::to_string(&message).context("serializing session line")?;
        append_message_line(&self.path, &line)
    }

    /// Path of the append-only JSONL transcript this session logs to.
    /// Compaction archives pre-compaction state next to it (doc R5).
    pub fn transcript_path(&self) -> &Path {
        &self.path
    }
}

/// Append the compacted working context to `transcript_path` as a checkpoint
/// record (M8).
///
/// Without this, compaction rewrote only the in-memory message list: the next
/// `/sessions` restore loaded the full pre-compaction transcript, re-seeded the
/// system prompt and paid for another summarizer round, while the visible
/// transcript disagreed with the request payload. Appending a derived record
/// keeps the append-only log intact — the raw history is still there for audit
/// — and lets `load` replay what the model would really receive.
pub fn append_checkpoint(
    transcript_path: &Path,
    messages: &[Value],
    archive: &Path,
    tokens_freed: usize,
) -> Result<()> {
    let lines = messages
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<String>, _>>()
        .context("serializing compaction checkpoint messages")?;
    append_checkpoint_lines(transcript_path, &lines, archive, tokens_freed)
}

/// Append one already-serialized message line to `transcript_path`.
///
/// Shared by [`Session::push_message`] and the
/// [`crate::adapters::JsonlSessionRepository`] port adapter so append-only
/// crash-safe persistence has one owner.
pub fn append_message_line(transcript_path: &Path, line: &str) -> Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(transcript_path)
        .with_context(|| format!("opening {}", transcript_path.display()))?;
    writeln!(file, "{line}").context("writing session line")?;
    Ok(())
}

/// Append a checkpoint carrying already-serialized compacted messages.
///
/// The lines are parsed back into JSON values so `record["messages"]` keeps the
/// exact object shape `Session::load` replays.
pub fn append_checkpoint_lines(
    transcript_path: &Path,
    message_lines: &[String],
    archive: &Path,
    tokens_freed: usize,
) -> Result<()> {
    use std::io::Write;
    let messages: Vec<Value> = message_lines
        .iter()
        .map(|line| serde_json::from_str(line).context("parsing checkpoint message line"))
        .collect::<Result<_, _>>()?;
    let record = json!({
        "type": CHECKPOINT_TYPE,
        "at": now_secs(),
        "archive": archive.display().to_string(),
        "tokens_freed": tokens_freed,
        "messages": messages,
    });
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(transcript_path)
        .with_context(|| format!("opening {}", transcript_path.display()))?;
    serde_json::to_writer(&mut file, &record).context("serializing compaction checkpoint")?;
    file.write_all(b"\n")
        .context("writing checkpoint newline")?;
    Ok(())
}

/// Extract plain text from a message content value (string or multimodal parts).
fn message_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let parts = content.as_array()?;
    let mut out = String::new();
    for part in parts {
        if part.get("type").and_then(Value::as_str) == Some("text")
            && let Some(text) = part.get("text").and_then(Value::as_str)
        {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(text);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Read only session metadata/preview/count for the picker.
fn read_session_info(path: &Path, wanted_workdir: &Path) -> Result<Option<SessionInfo>> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("reading session {}", path.display()))?;
    let mut lines = content.lines();
    let Some(header) = lines.next() else {
        return Ok(None);
    };
    let meta: Value = match serde_json::from_str(header) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    if meta["type"].as_str() != Some(META_TYPE) {
        return Ok(None);
    }
    let Some(raw_workdir) = meta["working_dir"].as_str().filter(|d| !d.is_empty()) else {
        return Ok(None);
    };
    let workdir = PathBuf::from(raw_workdir);
    if workdir != wanted_workdir {
        return Ok(None);
    }
    let mut message_count = 0usize;
    let mut preview: Option<String> = None;
    for line in lines.filter(|line| !line.trim().is_empty()) {
        let Ok(message) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        // Records that are not conversation messages (a checkpoint supersedes
        // them, the header describes the file) must not inflate the count.
        if matches!(
            message["type"].as_str(),
            Some(META_TYPE) | Some(CHECKPOINT_TYPE)
        ) {
            continue;
        }
        message_count += 1;
        if preview.is_none()
            && message["role"] == json!("user")
            && message_text(message.get("content")).is_some_and(|text| {
                !text.starts_with("TOOL_RESULT: ")
                    && !text.starts_with(crate::compaction::SUMMARY_PREFIX)
            })
        {
            preview = message_text(message.get("content")).map(|text| {
                let line = text.lines().next().unwrap_or("");
                let mut chars = line.chars();
                let head: String = chars.by_ref().take(48).collect();
                if chars.next().is_some() {
                    format!("{head}…")
                } else {
                    head
                }
            });
        }
    }
    if message_count == 0 {
        return Ok(None);
    }
    Ok(Some(SessionInfo {
        path: path.to_path_buf(),
        id: path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string(),
        created_at: meta["created_at"].as_u64().unwrap_or(0),
        workdir,
        message_count,
        preview: preview.unwrap_or_else(|| "(no messages)".to_string()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(home: &Path, workdir: &Path) -> Config {
        Config {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: "test-model".to_string(),
            thinking: crate::models::ThinkingMode::Off,
            thinking_style: Default::default(),
            vision: crate::models::VisionMode::Auto,
            model_supports_images: false,
            vision_probe: None,
            token_profile: Default::default(),
            api_key: None,
            workdir: workdir.to_path_buf(),
            home: home.to_path_buf(),
            initial_message: None,
            settings: crate::settings::Settings::default(),
            persona: crate::persona::Persona::default(),
            offline: false,
            ignore_robots: false,
            skills: Default::default(),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("ravyra-session-{tag}-{nanos}"));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn session_header_records_working_dir_under_sessions_dir() {
        let home = temp_dir("header");
        let workdir = Path::new("/work/one");
        let session = Session::new(&config(&home, workdir)).unwrap();

        assert_eq!(session.workdir(), workdir);
        assert_eq!(session.path.parent().unwrap(), sessions_dir(&home));
        let raw = std::fs::read_to_string(session.transcript_path()).unwrap();
        let header: Value = serde_json::from_str(raw.lines().next().unwrap()).unwrap();
        assert_eq!(header["type"], json!(META_TYPE));
        assert_eq!(header["working_dir"], json!(workdir.to_string_lossy()));
        assert_eq!(header["id"], json!(session.id()));
    }

    #[test]
    fn load_round_trips_messages_and_workdir() {
        let home = temp_dir("load");
        let workdir = Path::new("/work/two");
        let mut session = Session::new(&config(&home, workdir)).unwrap();
        session.push("user", "hello").unwrap();
        session.push("assistant", "hi").unwrap();

        let loaded = Session::load(session.transcript_path()).unwrap();
        assert_eq!(loaded.workdir(), workdir);
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[0]["content"], json!("hello"));
        assert_eq!(loaded.messages[1]["role"], json!("assistant"));
    }

    #[test]
    fn list_only_returns_sessions_for_the_current_workdir() {
        let home = temp_dir("list");
        let here = Path::new("/work/here");
        let there = Path::new("/work/there");
        let mut mine = Session::new(&config(&home, here)).unwrap();
        mine.push("user", "mine").unwrap();
        let mut theirs = Session::new(&config(&home, there)).unwrap();
        theirs.push("user", "theirs").unwrap();

        let sessions = Session::list_for_workdir(&home, here).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, mine.id());
        assert_eq!(sessions[0].preview, "mine");
        assert_eq!(sessions[0].message_count, 1);

        assert!(
            Session::list_for_workdir(&home, Path::new("/work/nowhere"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn empty_startup_session_is_not_offered_for_resume() {
        let home = temp_dir("empty");
        let workdir = Path::new("/work/here");
        Session::new(&config(&home, workdir)).unwrap();

        assert!(
            Session::list_for_workdir(&home, workdir)
                .unwrap()
                .is_empty()
        );
    }

    /// M8: a checkpoint supersedes the raw history before it, so a restore
    /// replays the compacted context instead of the transcript the model has
    /// already been paid to condense. Messages appended after the checkpoint are
    /// still live, and the raw lines stay on disk for audit.
    #[test]
    fn load_replays_the_latest_checkpoint_instead_of_the_superseded_history() {
        let home = temp_dir("checkpoint");
        let workdir = Path::new("/work/three");
        let mut session = Session::new(&config(&home, workdir)).unwrap();
        for index in 0..20 {
            session.push("user", &format!("old turn {index}")).unwrap();
            session
                .push("assistant", &format!("old reply {index}"))
                .unwrap();
        }

        let compacted = vec![
            json!({"role": "system", "content": "sys"}),
            json!({
                "role": "user",
                "content": format!("{}summary of everything", crate::compaction::SUMMARY_PREFIX)
            }),
            json!({"role": "user", "content": "recent turn"}),
        ];
        append_checkpoint(
            session.transcript_path(),
            &compacted,
            Path::new("archive.jsonl"),
            5_000,
        )
        .unwrap();
        session.push("user", "after the checkpoint").unwrap();

        let loaded = Session::load(session.transcript_path()).unwrap();
        assert_eq!(
            loaded.messages.len(),
            compacted.len() + 1,
            "the raw 40 superseded lines are not replayed"
        );
        assert_eq!(loaded.messages[0]["role"], json!("system"));
        assert!(
            loaded.messages[1]["content"]
                .as_str()
                .unwrap()
                .starts_with(crate::compaction::SUMMARY_PREFIX)
        );
        assert_eq!(
            loaded.messages.last().unwrap()["content"],
            json!("after the checkpoint")
        );
        // Audit: the superseded lines are still physically there.
        let raw = std::fs::read_to_string(session.transcript_path()).unwrap();
        assert!(raw.contains("old turn 0"));
    }

    /// A checkpoint is a derived record, not a conversation message: the picker
    /// must not count it or offer it as a preview.
    #[test]
    fn checkpoint_records_do_not_inflate_the_picker_count() {
        let home = temp_dir("picker");
        let workdir = Path::new("/work/four");
        let mut session = Session::new(&config(&home, workdir)).unwrap();
        session.push("user", "hello there").unwrap();
        append_checkpoint(
            session.transcript_path(),
            &[],
            Path::new("archive.jsonl"),
            10,
        )
        .unwrap();

        let infos = Session::list_for_workdir(&home, workdir).unwrap();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].message_count, 1);
        assert_eq!(infos[0].preview, "hello there");
    }

    #[test]
    fn legacy_sessions_without_header_are_not_restorable() {
        let home = temp_dir("legacy");
        let dir = sessions_dir(&home);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session-1.jsonl");
        std::fs::write(&path, "{\"role\":\"user\",\"content\":\"old\"}\n").unwrap();

        assert!(Session::load(&path).is_err());
        assert!(
            Session::list_for_workdir(&home, Path::new("/work/here"))
                .unwrap()
                .is_empty()
        );
    }
}
