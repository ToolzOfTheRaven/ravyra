//! Test helpers shared by the `agent` submodules.
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::mpsc;

use serde_json::{Value, json};

use ravyra_infrastructure::config::Config;
use ravyra_infrastructure::persona::Persona;

static DIR_SEQ: AtomicU32 = AtomicU32::new(0);

/// A Config over a unique temp dir (same pattern as the tool-layer tests).
pub(crate) fn temp_config() -> (Config, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "ravyra-agent-test-{}-{}",
        std::process::id(),
        DIR_SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config = Config {
        base_url: String::new(),
        model: String::new(),
        thinking: Default::default(),
        thinking_style: Default::default(),
        vision: Default::default(),
        model_supports_images: false,
        vision_probe: None,
        token_profile: Default::default(),
        api_key: None,
        workdir: dir.clone(),
        home: dir.clone(),
        initial_message: None,
        settings: Default::default(),
        persona: Persona::default(),
        offline: false,
        ignore_robots: false,
        skills: Default::default(),
    };
    (config, dir)
}

/// An interjection inbox with nothing typed into it.
///
/// The sender is dropped with the return value, so a drain sees an empty inbox
/// — exactly "the user said nothing mid-turn", the state most worker tests
/// care about. Tests that *do* exercise interjection build their own pair so
/// they hold the sending end.
pub(crate) fn no_interjections() -> mpsc::UnboundedReceiver<String> {
    let (_tx, rx) = mpsc::unbounded_channel();
    rx
}

pub(crate) fn tool_call(tool: &str, path: &str) -> Value {
    json!({"tool": tool, "file_path": path})
}

pub(crate) fn fixed_result() -> Value {
    json!({"ok": true, "output": "same output"})
}

/// A summary that satisfies `check_summary_contract`, so the contract-retry
/// path is not what a test is counting.
pub(crate) const CONTRACT_VALID_SUMMARY: &str = "1. OBJECTIVE: fix the build\n2. ENVIRONMENT: cwd /repo\n3. STATE: nothing done\n4. DECISIONS: none\n5. ERRORS & LESSONS: none\n6. USER FACTS: none\n7. VOICE: dry and brief\n8. SELF NOTES: none\n9. NEXT STEP: continue\n10. OPEN QUESTIONS: none";
