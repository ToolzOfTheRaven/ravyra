//! Layered context compaction for the agent loop.
//!
//! Implements the reference design from
//! `docs/context-compaction-for-agent-harnesses.md` end to end: token
//! estimation and the hysteresis trigger (policy layer), deterministic
//! tombstone pruning (L1), the 8-section anchored-summary contract with
//! sticky carry-forward (L2), the archive-first pipeline with retry and
//! graceful fallback, and the compaction journal.

use anyhow::Context;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Rough tokens-per-character divisor. No tokenizer dependency: the harness
/// only needs a stable, monotone estimate to drive the trigger, and chars/4
/// is the standard cheap approximation for English-heavy text.
const CHARS_PER_TOKEN: usize = 4;

/// Per-message serialization overhead (role, separators) charged on top of
/// content tokens when counting an assembled context.
const MESSAGE_OVERHEAD_TOKENS: usize = 4;

/// Tokens reserved for the model's next output (response + tool call).
const OUTPUT_RESERVE: usize = 4_096;

/// Worst-case single-turn growth: dominated by the largest tool result the
/// loop can legally produce. The tool layer already caps its outputs (Layer
/// 0), which keeps this bound modest.
const WORST_TURN_GROWTH: usize = 8_192;

/// Safety factor on the margin, as a fraction 6/5 = 1.2 (integer math).
const MARGIN_SAFETY_NUM: usize = 6;
const MARGIN_SAFETY_DEN: usize = 5;

/// Cap on the summary block the summarizer is asked for.
const SUMMARY_BUDGET: usize = 2_048;

/// Below this window size the margin math cannot keep T_lo < T_hi; compaction
/// is disabled and the caller keeps the plain-count fallback.
const MIN_WINDOW: usize = 8_192;

/// Fallback context window when neither the env override nor the server
/// reports one. Conservative on purpose: overflowing the real window is the
/// failure mode compaction exists to prevent.
const FALLBACK_CONTEXT_WINDOW: usize = 32_768;

/// Resolve the effective context window shared by the TUI and both agent
/// loops: `PIXY_CONTEXT_WINDOW` override, else the server-reported value,
/// else the conservative fallback. Garbage env values are ignored.
pub fn resolve_context_window(server_reported: Option<usize>) -> usize {
    std::env::var("PIXY_CONTEXT_WINDOW")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .map(|value| value as usize)
        .or(server_reported)
        .unwrap_or(FALLBACK_CONTEXT_WINDOW)
}

/// Estimate tokens in a text span (chars/4, rounded up).
pub fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(CHARS_PER_TOKEN)
}

/// Estimate tokens of an assembled OpenAI-style message list: content
/// tokens plus a small per-message overhead.
pub fn count_tokens(messages: &[Value]) -> usize {
    messages.iter().map(message_tokens).sum()
}

/// Tokens of a single message: content estimate + fixed overhead.
fn message_tokens(message: &Value) -> usize {
    let content = message_content_text(message.get("content"));
    estimate_tokens(&content) + MESSAGE_OVERHEAD_TOKENS
}

/// Extract text from a message content value (string or multimodal parts).
fn message_content_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    let Some(parts) = content.as_array() else {
        return content.to_string();
    };
    let mut out = String::new();
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
            Some("image_url") => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str("[image]");
            }
            _ => {}
        }
    }
    out
}

/// Derived compaction budgets for one context window (doc §5.4, §5.8).
///
/// `trigger_hi` fires compaction *before* the usable budget is threatened
/// (worst-case margin included); `release_lo` is the hysteresis floor — if
/// usage is still above it *after* a compaction, the harness is in structural
/// overload and no summary can fix it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionPolicy {
    pub window: usize,
    /// B — window minus output reserve.
    pub usable_budget: usize,
    /// T_hi — trigger line.
    pub trigger_hi: usize,
    /// T_lo — release / overload line.
    pub release_lo: usize,
    /// Token cap for the verbatim recent tail kept after compaction.
    pub tail_budget: usize,
    /// Token cap requested from the summarizer.
    pub summary_budget: usize,
}

impl CompactionPolicy {
    /// Derive a policy from a context window. Returns `None` when the window
    /// is too small for the hysteresis band to be meaningful.
    pub fn for_window(window: usize) -> Option<Self> {
        if window < MIN_WINDOW {
            return None;
        }
        let usable_budget = window - OUTPUT_RESERVE;
        // Margin covers the next output + worst-case turn growth, scaled by
        // the safety factor — but never more than a quarter of the budget,
        // or small windows would lose most of their capacity to the trigger.
        let raw_margin =
            (OUTPUT_RESERVE + WORST_TURN_GROWTH) * MARGIN_SAFETY_NUM / MARGIN_SAFETY_DEN;
        let margin = raw_margin.min(usable_budget / 4);
        Some(Self {
            window,
            usable_budget,
            trigger_hi: usable_budget - margin,
            release_lo: usable_budget / 2,
            tail_budget: usable_budget / 4,
            summary_budget: SUMMARY_BUDGET,
        })
    }

    /// Hysteresis trigger: compact once usage reaches T_hi. After a
    /// successful compaction usage lands far below T_hi, so this cannot
    /// thrash without an explicit release check.
    pub fn should_compact(&self, used_tokens: usize) -> bool {
        used_tokens >= self.trigger_hi
    }

    /// Structural-overload diagnostic: usage still at/above T_lo after a
    /// compaction means the static prefix alone eats the window.
    pub fn is_overloaded(&self, used_after_compaction: usize) -> bool {
        used_after_compaction >= self.release_lo
    }
}

// ---------------------------------------------------------------------------
// Layer 1: deterministic pruning (doc §5.3)
// ---------------------------------------------------------------------------

/// Marker prefix every tool-result message carries (see `agent.rs`).
pub const TOOL_RESULT_PREFIX: &str = "TOOL_RESULT: ";

/// Tool results below this estimated size are not worth tombstoning — the
/// mask would cost more attention than the raw output saves.
const TOMBSTONE_MIN_TOKENS: usize = 250;

/// Recent tool results always stay verbatim: the next action depends on the
/// latest observations (doc requirement R3).
pub const KEEP_RECENT_RESULTS: usize = 6;

/// Max characters of the original output shown inside a tombstone.
const TOMBSTONE_PREVIEW_CHARS: usize = 80;

/// True for the user messages that carry a tool result.
pub fn is_tool_result(message: &Value) -> bool {
    message["role"].as_str() == Some("user")
        && message["content"]
            .as_str()
            .unwrap_or_default()
            .starts_with(TOOL_RESULT_PREFIX)
}

/// Replace stale tool results with honest tombstones (doc §3.2, §5.3).
///
/// Only the *content* of result messages is masked — messages are never
/// removed, so assistant-call → result pairing stays intact by construction.
/// The session JSONL file keeps the full originals, so the transcript itself
/// is the searchable archive each tombstone points at. Returns tokens saved.
pub fn tombstone_stale_tool_results(messages: &mut [Value], keep_recent: usize) -> usize {
    let result_positions: Vec<usize> = (0..messages.len())
        .filter(|&index| is_tool_result(&messages[index]))
        .collect();
    let stale_count = result_positions.len().saturating_sub(keep_recent);
    let mut tokens_saved = 0;
    for &position in &result_positions[..stale_count] {
        let content = messages[position]["content"].as_str().unwrap_or_default();
        let before = estimate_tokens(content);
        if before < TOMBSTONE_MIN_TOKENS {
            continue;
        }
        let tombstone = tombstone_text(content, before);
        let after = estimate_tokens(&tombstone);
        messages[position]["content"] = Value::String(tombstone);
        tokens_saved += before.saturating_sub(after);
    }
    tokens_saved
}

/// Build one tombstone: an honest mask naming the pruned size, a preview of
/// the original, and where the full text still lives.
fn tombstone_text(content: &str, tokens: usize) -> String {
    let preview = tool_result_preview(content);
    format!("[pruned {tokens} tokens: {preview} — full text preserved in the session transcript]")
}

/// First line of the most informative field of a tool result, for previews.
fn tool_result_preview(content: &str) -> String {
    let body = content.strip_prefix(TOOL_RESULT_PREFIX).unwrap_or(content);
    let parsed = serde_json::from_str::<Value>(body).ok();
    let text = parsed
        .as_ref()
        .and_then(|value| {
            value["output"]
                .as_str()
                .or_else(|| value["content"].as_str())
                .or_else(|| value["error"].as_str())
        })
        .unwrap_or(body);
    let first_line = text.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        return "tool result".to_string();
    }
    let mut preview: String = first_line.chars().take(TOMBSTONE_PREVIEW_CHARS).collect();
    if first_line.chars().count() > TOMBSTONE_PREVIEW_CHARS {
        preview.push('…');
    }
    preview
}

/// Hard-truncate history to a verbatim tail within `tail_budget` tokens
/// (doc §3.1; the graceful-degradation fallback of §5.4). The system prompt
/// always survives, the most recent message always survives, and the tail
/// never starts with an orphaned tool result — so tool-call pairing is
/// preserved at the cut boundary.
pub fn truncate_to_tail(messages: &[Value], tail_budget: usize) -> Vec<Value> {
    let system_count = usize::from(
        messages
            .first()
            .is_some_and(|message| message["role"].as_str() == Some("system")),
    );
    let history = &messages[system_count..];

    let mut start = history.len();
    let mut remaining = tail_budget;
    while start > 0 {
        let cost = message_tokens(&history[start - 1]);
        // Always keep at least the most recent message, even over budget.
        if cost > remaining && start < history.len() {
            break;
        }
        remaining = remaining.saturating_sub(cost);
        start -= 1;
    }

    let mut tail = history[start..].to_vec();
    // Safe boundary: an orphaned result whose assistant call was dropped.
    while tail.first().is_some_and(is_tool_result) {
        tail.remove(0);
    }

    let mut kept: Vec<Value> = messages[..system_count].to_vec();
    kept.extend(tail);
    kept
}

// ---------------------------------------------------------------------------
// Layer 2: the summary contract (doc §5.4)
// ---------------------------------------------------------------------------

/// The eight contract sections, in order. The summarizer must produce all
/// of them ("none" allowed, omission is a contract violation).
pub const SUMMARY_SECTIONS: [&str; 8] = [
    "OBJECTIVE",
    "ENVIRONMENT",
    "STATE",
    "DECISIONS",
    "ERRORS & LESSONS",
    "USER FACTS",
    "NEXT STEP",
    "OPEN QUESTIONS",
];

/// The anchored-summary scheme (doc §5.4): these sections are carried
/// forward verbatim between compactions, so decisions, failures and user
/// facts never pass through a second summarization (iterative-drift fix).
const STICKY_SECTION_INDICES: [usize; 3] = [3, 4, 5];

/// Locate one contract section: the text after "N. HEADER:" up to the next
/// numbered section header or the end of the summary.
fn section_text<'a>(summary: &'a str, number: usize, header: &str) -> Option<&'a str> {
    let needle = format!("{number}. {header}:");
    let start = summary.find(&needle)? + needle.len();
    let end = SUMMARY_SECTIONS
        .iter()
        .enumerate()
        .filter(|&(index, _)| index + 1 != number)
        .filter_map(|(index, header)| {
            let next_needle = format!("{}. {header}:", index + 1);
            summary[start..]
                .find(&next_needle)
                .map(|offset| start + offset)
        })
        .min()
        .unwrap_or(summary.len());
    Some(summary.get(start..end).unwrap_or_default())
}

/// Mechanical contract check (doc §5.6): every section present and NEXT
/// STEP carrying content. Returns `Err(first violation)`; the pipeline
/// retries once with a larger budget, then falls back (doc R8).
pub fn check_summary_contract(summary: &str) -> Result<(), String> {
    for (index, header) in SUMMARY_SECTIONS.iter().enumerate() {
        let number = index + 1;
        let Some(text) = section_text(summary, number, header) else {
            return Err(format!("missing section {number} ({header})"));
        };
        if *header == "NEXT STEP" && text.trim().is_empty() {
            return Err("section 7 (NEXT STEP) is empty".to_string());
        }
    }
    Ok(())
}

/// Extract the sticky sections (4–6) from a previous summary for verbatim
/// carry-forward. Returns `None` when there is nothing to carry.
pub fn sticky_sections_from(summary: &str) -> Option<String> {
    let mut block = String::new();
    for &index in &STICKY_SECTION_INDICES {
        let number = index + 1;
        let header = SUMMARY_SECTIONS[index];
        if let Some(text) = section_text(summary, number, header) {
            if !text.trim().is_empty() {
                block.push_str(&format!("{number}. {header}:"));
                block.push_str(text.trim_end_matches('\n'));
                block.push('\n');
            }
        }
    }
    if block.is_empty() {
        None
    } else {
        Some(block)
    }
}

/// Build the summarizer call (doc §5.7): instructions, the sticky
/// carry-forward block, the raw turns to condense, and the exact template
/// to reply with. The static system prompt is never part of the summary.
pub fn summarizer_prompt(history: &[Value], sticky: Option<&str>, summary_budget: usize) -> String {
    let sticky_block = sticky.unwrap_or("(none — first compaction)");
    let template: Vec<String> = SUMMARY_SECTIONS
        .iter()
        .enumerate()
        .map(|(index, header)| format!("{}. {} ...", index + 1, header))
        .collect();
    format!(
        "You are compacting the working memory of an agent mid-task. You will receive: (1) the sticky sections carried from the previous summary — copy them through VERBATIM into sections 4, 5 and 6; (2) the raw turns since the last compaction. Produce ALL 8 sections below; write \"none\" for empty ones, never omit a section. Sections 1, 3 and 7 are the most important: the agent must be able to continue correctly from your summary alone. Do not invent facts; if unsure, put them in OPEN QUESTIONS. Keep the whole summary under {summary_budget} tokens.\n\nCarried-forward sticky sections:\n{sticky_block}\n\nRaw turns:\n{}\n\nReply with exactly this structure:\n{}",
        render_history(history),
        template.join("\n")
    )
}

/// Render messages as `--- role ---` delimited turns for the summarizer.
/// System-prompt messages are skipped: the static prefix is never summarized.
fn render_history(history: &[Value]) -> String {
    history
        .iter()
        .filter(|message| message["role"].as_str() != Some("system"))
        .map(|message| {
            let role = message["role"].as_str().unwrap_or("?");
            let content = message["content"].as_str().unwrap_or("");
            format!("--- {role} ---\n{content}\n")
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Layer 3: the pipeline (doc §5) — archive → L2 summary → tail → apply
// ---------------------------------------------------------------------------

/// Everything the pipeline needs from the session: the path of the
/// append-only transcript (for the archive copy) and the live messages.
pub struct SessionView<'a> {
    pub transcript_path: &'a Path,
    pub messages: &'a mut Vec<Value>,
}

/// The outcome of one compaction attempt, for journaling and the TUI line.
pub struct CompactionOutcome {
    /// Tokens freed in the session after compaction (0 = no-op).
    pub tokens_freed: usize,
    /// Human-readable note for the journal / TUI (e.g. fallback reason).
    pub note: String,
}

/// Run the full layered pipeline on the session (doc §5):
///
/// 1. **Archive first (R5):** copy the pre-compaction messages to
///    `~/.pixy/compaction-<ts>.jsonl` BEFORE anything is mutated.
/// 2. **L1:** tombstone stale tool results (deterministic, no LLM).
/// 3. **Tail (R2):** keep the verbatim recent messages up to `tail_budget`,
///    starting at a safe boundary (never an orphaned tool result).
/// 4. **L2:** summarise the history between head and tail with the contract
///    prompt; on contract failure retry once with a larger budget, then fall
///    back to a mechanical tombstone+truncate compaction (R8).
/// 5. **Apply:** session = system + summary message + tail; journal the event.
///
/// `summarize` performs the LLM call (the caller supplies it so this function
/// stays testable without a server); it receives the prompt and returns the
/// model's text, or `Err` on transport/cancel failure.
pub async fn compact_session<F, Fut>(
    session: &mut SessionView<'_>,
    policy: &CompactionPolicy,
    mut summarize: F,
) -> anyhow::Result<CompactionOutcome>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let transcript = session.transcript_path;
    let messages: &mut Vec<Value> = session.messages;
    if messages.len() <= 2 {
        return Ok(CompactionOutcome {
            tokens_freed: 0,
            note: "nothing to compact".into(),
        });
    }

    // 1. Archive first: the full pre-compaction state, before any mutation.
    let archive_path = archive_path(transcript)?;
    write_archive(&archive_path, messages)?;

    // 2. L1: tombstone stale tool results in place (deterministic, no LLM).
    let tombstoned = tombstone_stale_tool_results(messages, KEEP_RECENT_RESULTS);

    // 3. Split: system head, then the verbatim tail within `tail_budget`
    //    starting at a safe boundary; everything between is summary fodder.
    let system: Vec<Value> = messages
        .iter()
        .filter(|m| m["role"] == json!("system"))
        .cloned()
        .collect();
    let body: Vec<Value> = messages
        .iter()
        .filter(|m| m["role"] != json!("system"))
        .cloned()
        .collect();
    let tail = truncate_to_tail(&body, policy.tail_budget);
    let history = &body[..body.len().saturating_sub(tail.len())];

    // 4. L2: contract-verified summary; one retry with a larger budget,
    //    then a mechanical fallback (R8).
    let previous = sticky_sections_from(&last_summary_text(messages));
    let mut summary_text = None;
    let note;
    match attempt_summary(
        history,
        previous.as_deref(),
        policy.summary_budget,
        &mut summarize,
    )
    .await
    {
        Ok(text) => {
            summary_text = Some(text);
            note = format!("llm summary, {tombstoned} tombstones");
        }
        Err(first) => {
            match attempt_summary(
                history,
                previous.as_deref(),
                policy.summary_budget * 2,
                &mut summarize,
            )
            .await
            {
                Ok(text) => {
                    summary_text = Some(text);
                    note = format!("llm summary (retry), {tombstoned} tombstones");
                }
                Err(second) => {
                    note = format!("fallback after summary failure ({first}; retry: {second}), {tombstoned} tombstones");
                }
            }
        }
    }
    let llm_summary = summary_text.is_some();
    let summary_text = summary_text.or_else(|| Some(fallback_summary_text(history, &tail)));

    // 5. Apply: system + summary message + verbatim tail; journal the event.
    let freed_before = count_tokens(messages);
    let mut new_messages = system;
    if let Some(text) = &summary_text {
        new_messages.push(json!({ "role": "user", "content": format!("{SUMMARY_PREFIX}{text}") }));
    }
    new_messages.extend(tail);
    *messages = new_messages;
    let tokens_freed = freed_before.saturating_sub(count_tokens(messages));
    // Structural overload (doc §5.8): if usage is still above T_hi after
    // compaction, no summary can fix it — carry the warning in the note so
    // the journal and the TUI line both surface it.
    let note = if policy.is_overloaded(count_tokens(messages)) {
        format!("{note} — still over T_hi after compaction (structural overload)")
    } else {
        note
    };

    journal_event(transcript, &archive_path, tokens_freed, llm_summary, &note)?;
    Ok(CompactionOutcome { tokens_freed, note })
}

/// Prefix marking the injected summary message (parsed by later compactions
/// to find sticky sections; never shown raw to the user in the TUI).
pub const SUMMARY_PREFIX: &str = "[CONTEXT SUMMARY] ";

/// Try one summarizer call + mechanical contract check (doc §5.6).
async fn attempt_summary<F, Fut>(
    history: &[Value],
    sticky: Option<&str>,
    budget: usize,
    mut summarize: F,
) -> Result<String, String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let prompt = summarizer_prompt(history, sticky, budget);
    let text = summarize(prompt).await?;
    check_summary_contract(&text).map_err(|e| format!("contract: {e}"))?;
    Ok(text)
}

/// The text of the most recent injected summary message, if any (source of
/// sticky carry-forward).
fn last_summary_text(messages: &[Value]) -> String {
    messages
        .iter()
        .rev()
        .find(|m| {
            m.get("content")
                .and_then(Value::as_str)
                .is_some_and(|c| c.starts_with(SUMMARY_PREFIX))
        })
        .and_then(|m| m.get("content").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

/// Deterministic fallback summary (R8): the summarizer is down, but the task
/// must continue. State the situation honestly instead of faking an LLM text.
fn fallback_summary_text(history: &[Value], tail: &[Value]) -> String {
    let first_user = history
        .iter()
        .find(|m| m["role"] == json!("user"))
        .and_then(|m| m.get("content").and_then(Value::as_str))
        .unwrap_or("(unknown)");
    let mut first_line = first_user.lines().next().unwrap_or("(unknown)").to_string();
    if first_line.chars().count() > 120 {
        first_line.truncate(117);
        first_line.push_str("...");
    }
    format!(
        "1. OBJECTIVE: {first_line}\n\
         2. ENVIRONMENT: (auto-compaction fallback — summarizer unavailable)\n\
         3. STATE: {n} earlier turns were pruned; their full text is archived.\n\
         4. DECISIONS: none carried\n\
         5. ERRORS & LESSONS: the LLM summarizer failed; compaction fell back to pruning.\n\
         6. USER FACTS: none carried\n\
         7. NEXT STEP: continue from the messages below.\n\
         8. OPEN QUESTIONS: none",
        n = history.len().saturating_sub(tail.len())
    )
}

fn archive_path(transcript_path: &Path) -> anyhow::Result<PathBuf> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = transcript_path.parent().unwrap_or(Path::new("."));
    Ok(dir.join(format!("compaction-{stamp}.jsonl")))
}

fn write_archive(path: &Path, messages: &[Value]) -> anyhow::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)
        .with_context(|| format!("creating compaction archive {}", path.display()))?;
    for message in messages {
        serde_json::to_writer(&mut file, message).context("serializing archive message")?;
        file.write_all(b"\n").context("writing archive newline")?;
    }
    Ok(())
}

/// Journal one compaction event (doc R6) to `<home>/compactions.jsonl`.
fn journal_event(
    transcript_path: &Path,
    archive_path: &Path,
    tokens_freed: usize,
    llm_summary: bool,
    note: &str,
) -> anyhow::Result<()> {
    journal_record(
        transcript_path,
        json!({
            "at": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            "archive": archive_path.display().to_string(),
            "tokens_freed": tokens_freed,
            "llm_summary": llm_summary,
            "note": note,
        }),
    )
}

fn journal_record(transcript_path: &Path, record: Value) -> anyhow::Result<()> {
    use std::io::Write;
    let dir = transcript_path.parent().unwrap_or(Path::new("."));
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("compactions.jsonl"))
        .context("opening compaction journal")?;
    serde_json::to_writer(&mut file, &record).context("serializing journal record")?;
    file.write_all(b"\n").context("writing journal newline")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A well-formed summary satisfying the whole contract.
    fn valid_summary() -> String {
        "1. OBJECTIVE: fix the build\n\
         2. ENVIRONMENT: cwd /repo, rust 1.75\n\
         3. STATE: edited src/main.rs\n\
         4. DECISIONS: chose tombstones over deletion\n\
         5. ERRORS & LESSONS: fmt failed once, fixed\n\
         6. USER FACTS: user likes terse answers\n\
         7. NEXT STEP: run cargo test\n\
         8. OPEN QUESTIONS: none"
            .to_string()
    }

    /// A TOOL_RESULT user message wrapping a plain `output` field.
    fn tool_result_message(output: &str) -> Value {
        json!({"role": "user", "content": format!("{TOOL_RESULT_PREFIX}{{\"ok\": true, \"output\": \"{output}\"}}")})
    }

    #[test]
    fn estimate_tokens_rounds_up() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens(&"x".repeat(1_000)), 250);
    }

    #[test]
    fn count_tokens_adds_per_message_overhead() {
        let messages = vec![
            json!({"role": "system", "content": "abcd"}),
            json!({"role": "user", "content": "efgh"}),
        ];
        // 1 + 4 overhead per message.
        assert_eq!(count_tokens(&messages), 10);
        assert_eq!(count_tokens(&[]), 0);
    }

    #[test]
    fn policy_for_typical_window_matches_doc_shape() {
        let policy = CompactionPolicy::for_window(131_072).unwrap();
        assert_eq!(policy.usable_budget, 131_072 - OUTPUT_RESERVE);
        // Margin is the uncapped formula here: (4096 + 8192) * 6/5 = 14_745.
        assert_eq!(policy.trigger_hi, policy.usable_budget - 14_745);
        assert_eq!(policy.release_lo, policy.usable_budget / 2);
        assert_eq!(policy.tail_budget, policy.usable_budget / 4);
    }

    #[test]
    fn policy_caps_margin_on_small_windows_and_keeps_band_valid() {
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        // Margin capped at usable/4 = 7_168 instead of the raw 14_745.
        assert_eq!(
            policy.trigger_hi,
            policy.usable_budget - policy.usable_budget / 4
        );
        // Hysteresis invariant: release below trigger, tail + summary fit
        // under the release line so a compaction always lands clear of it.
        assert!(policy.release_lo < policy.trigger_hi);
        assert!(policy.tail_budget + policy.summary_budget < policy.release_lo);
    }

    #[test]
    fn policy_rejects_tiny_windows() {
        assert!(CompactionPolicy::for_window(MIN_WINDOW - 1).is_none());
        assert!(CompactionPolicy::for_window(MIN_WINDOW).is_some());
    }

    #[test]
    fn trigger_fires_at_hi_and_not_below() {
        let policy = CompactionPolicy::for_window(131_072).unwrap();
        assert!(!policy.should_compact(policy.trigger_hi - 1));
        assert!(policy.should_compact(policy.trigger_hi));
        assert!(policy.should_compact(policy.trigger_hi + 50_000));
    }

    #[test]
    fn overload_detects_usage_above_release_line() {
        let policy = CompactionPolicy::for_window(131_072).unwrap();
        assert!(!policy.is_overloaded(policy.release_lo - 1));
        assert!(policy.is_overloaded(policy.release_lo));
    }

    #[test]
    fn tombstone_masks_old_results_but_keeps_recent_verbatim() {
        let big = "x".repeat(2_000); // ~500 tokens each
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            tool_result_message(&big),
            tool_result_message(&big),
            tool_result_message("latest observation"),
        ];
        let saved = tombstone_stale_tool_results(&mut messages, 1);

        assert!(saved > 800, "both stale big results masked, saved={saved}");
        assert!(messages[1]["content"]
            .as_str()
            .unwrap()
            .starts_with("[pruned"));
        assert!(messages[2]["content"]
            .as_str()
            .unwrap()
            .starts_with("[pruned"));
        // Most recent result stays verbatim; system prompt untouched.
        assert!(messages[3]["content"]
            .as_str()
            .unwrap()
            .starts_with(TOOL_RESULT_PREFIX));
        assert_eq!(messages[0]["content"], "sys");
    }

    #[test]
    fn tombstone_leaves_small_old_results_alone() {
        let mut messages = vec![tool_result_message("ok"), tool_result_message("also ok")];
        let saved = tombstone_stale_tool_results(&mut messages, 1);
        assert_eq!(saved, 0);
        assert!(messages[0]["content"]
            .as_str()
            .unwrap()
            .starts_with(TOOL_RESULT_PREFIX));
    }

    #[test]
    fn tombstone_preview_shows_first_output_line_and_archive_hint() {
        let big = format!("hello world{}", "y".repeat(2_000));
        let mut messages = vec![tool_result_message(&big)];
        tombstone_stale_tool_results(&mut messages, 0);
        let tombstone = messages[0]["content"].as_str().unwrap();
        assert!(tombstone.contains("hello world"));
        assert!(tombstone.contains("session transcript"));
    }

    #[test]
    fn tombstone_is_idempotent() {
        let big = "x".repeat(2_000);
        let mut messages = vec![tool_result_message(&big), tool_result_message("recent")];
        let first_pass = tombstone_stale_tool_results(&mut messages, 1);
        let snapshot = messages.clone();
        let second_pass = tombstone_stale_tool_results(&mut messages, 1);
        assert!(first_pass > 0);
        assert_eq!(second_pass, 0);
        assert_eq!(messages, snapshot);
    }

    #[test]
    fn truncate_keeps_system_and_recent_tail() {
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "old ".repeat(500)}),
            json!({"role": "assistant", "content": "tail answer"}),
        ];
        let kept = truncate_to_tail(&messages, 100);
        assert_eq!(kept[0]["role"], "system");
        assert_eq!(kept.last().unwrap()["content"], "tail answer");
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn contract_accepts_well_formed_summary() {
        assert!(check_summary_contract(&valid_summary()).is_ok());
    }

    #[test]
    fn contract_rejects_missing_section_by_name() {
        let broken = valid_summary().replace("4. DECISIONS: chose tombstones over deletion\n", "");
        let error = check_summary_contract(&broken).unwrap_err();
        assert!(
            error.contains("DECISIONS"),
            "error names the section: {error}"
        );
    }

    #[test]
    fn contract_rejects_empty_next_step() {
        let broken = valid_summary().replace("7. NEXT STEP: run cargo test", "7. NEXT STEP:");
        let error = check_summary_contract(&broken).unwrap_err();
        assert!(
            error.contains("NEXT STEP"),
            "error names the section: {error}"
        );
    }

    #[test]
    fn section_text_stops_at_next_header() {
        assert_eq!(
            section_text(&valid_summary(), 1, "OBJECTIVE"),
            Some(" fix the build\n")
        );
        assert_eq!(
            section_text(&valid_summary(), 8, "OPEN QUESTIONS"),
            Some(" none")
        );
        assert_eq!(section_text(&valid_summary(), 2, "NOPE"), None);
    }

    #[test]
    fn sticky_extraction_carries_sections_4_to_6_verbatim() {
        let sticky = sticky_sections_from(&valid_summary()).unwrap();
        assert!(sticky.contains("4. DECISIONS: chose tombstones over deletion"));
        assert!(sticky.contains("5. ERRORS & LESSONS: fmt failed once, fixed"));
        assert!(sticky.contains("6. USER FACTS: user likes terse answers"));
        assert!(!sticky.contains("OBJECTIVE"));
        // The carried block re-parses as the same sections.
        assert_eq!(
            section_text(&sticky, 4, "DECISIONS"),
            Some(" chose tombstones over deletion\n")
        );
    }

    #[test]
    fn sticky_extraction_returns_none_without_content() {
        assert!(sticky_sections_from("no sections here").is_none());
        let empty = valid_summary()
            .replace(
                "4. DECISIONS: chose tombstones over deletion\n",
                "4. DECISIONS: none\n",
            )
            .replace(
                "5. ERRORS & LESSONS: fmt failed once, fixed\n",
                "5. ERRORS & LESSONS: none\n",
            )
            .replace(
                "6. USER FACTS: user likes terse answers\n",
                "6. USER FACTS: none\n",
            );
        assert!(sticky_sections_from(&empty).is_some()); // "none" is content
    }

    #[test]
    fn summarizer_prompt_contains_contract_turns_and_sticky() {
        let history = vec![
            json!({"role": "system", "content": "SECRET SYSTEM PROMPT"}),
            json!({"role": "user", "content": "fix the build"}),
            json!({"role": "assistant", "content": "done"}),
        ];
        let prompt = summarizer_prompt(&history, Some("4. DECISIONS: tombstones\n"), 2_048);
        assert!(prompt.contains("1. OBJECTIVE ..."));
        assert!(prompt.contains("8. OPEN QUESTIONS ..."));
        assert!(prompt.contains("fix the build"));
        assert!(prompt.contains("4. DECISIONS: tombstones"));
        assert!(prompt.contains("2,048") || prompt.contains("2048"));
        // The static system prompt is never summarized.
        assert!(!prompt.contains("SECRET SYSTEM PROMPT"));
    }

    // -- pipeline (async, file-backed) --------------------------------------

    /// A unique scratch directory for one pipeline test.
    fn scratch_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pixy-compact-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A conversation whose body far exceeds any tail budget: each turn is
    /// ~1k tokens, so `pairs` pairs total ~2·pairs k tokens (60k for 30).
    fn padded_conversation(pairs: usize) -> Vec<Value> {
        let mut messages = vec![json!({ "role": "system", "content": "you are pixy" })];
        for i in 0..pairs {
            let pad = "x".repeat(4_000);
            messages.push(json!({ "role": "user", "content": format!("turn {i}: {pad}") }));
            messages.push(json!({ "role": "assistant", "content": format!("reply {i}: {pad}") }));
        }
        messages
    }

    fn read_jsonl(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn pipeline_archives_applies_summary_and_journals() {
        let dir = scratch_dir("happy");
        let transcript = dir.join("session-x.jsonl");
        let mut messages = padded_conversation(30);
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let summary = valid_summary();
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            move |_prompt: String| {
                let body = summary.clone();
                async move { Ok(body) }
            },
        )
        .await
        .unwrap();

        assert!(outcome.tokens_freed > 0);
        // Applied shape: system head + summary message + verbatim tail.
        assert_eq!(messages[0]["role"], json!("system"));
        let summary_content = messages[1]["content"].as_str().unwrap();
        assert!(summary_content.starts_with(SUMMARY_PREFIX));
        assert!(summary_content.contains("OBJECTIVE"));
        // The tail ends with the most recent message, verbatim.
        assert!(messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .starts_with("reply 29:"));
        assert!(messages.len() < 61);
        // Archive holds the full pre-compaction state (R5).
        let archive = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("compaction-"))
            })
            .expect("archive file written");
        assert_eq!(read_jsonl(&archive).len(), 61);
        // Journal recorded the event (R6).
        let journal = read_jsonl(&dir.join("compactions.jsonl"));
        assert_eq!(journal[0]["llm_summary"], json!(true));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn pipeline_falls_back_when_summarizer_fails() {
        let dir = scratch_dir("fallback");
        let transcript = dir.join("session-x.jsonl");
        let mut messages = padded_conversation(30);
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            |_prompt: String| async { Err("server down".to_string()) },
        )
        .await
        .unwrap();

        assert!(outcome.tokens_freed > 0);
        // Still compacted: the fallback summary is contract-shaped.
        let summary = messages
            .iter()
            .find(|m| {
                m["content"]
                    .as_str()
                    .is_some_and(|c| c.starts_with(SUMMARY_PREFIX))
            })
            .expect("fallback summary injected");
        let text = summary["content"].as_str().unwrap();
        assert!(check_summary_contract(text).is_ok());
        assert!(text.contains("fallback"));
        // The journal records the failure with the error messages.
        let journal = read_jsonl(&dir.join("compactions.jsonl"));
        assert_eq!(journal[0]["llm_summary"], json!(false));
        let note = journal[0]["note"].as_str().unwrap();
        assert!(
            note.contains("server down"),
            "note carries the error: {note}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn pipeline_retries_once_on_contract_violation() {
        let dir = scratch_dir("retry");
        let transcript = dir.join("session-x.jsonl");
        let mut messages = padded_conversation(30);
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let summary = valid_summary();
        let calls = std::cell::Cell::new(0usize);
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            {
                move |prompt: String| {
                    assert!(prompt.contains("Raw turns"));
                    calls.set(calls.get() + 1);
                    let body = if calls.get() == 1 {
                        "garbage, no sections".to_string()
                    } else {
                        summary.clone()
                    };
                    async move { Ok(body) }
                }
            },
        )
        .await
        .unwrap();

        assert!(
            outcome.note.contains("retry"),
            "note marks the retry: {}",
            outcome.note
        );
        let journal = read_jsonl(&dir.join("compactions.jsonl"));
        assert_eq!(journal[0]["llm_summary"], json!(true));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn truncate_never_starts_tail_with_orphaned_tool_result() {
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "assistant", "content": "call tool"}),
            tool_result_message("fine output"),
            json!({"role": "user", "content": "next question"}),
            json!({"role": "assistant", "content": "final"}),
        ];
        // Budget exactly fits the last three messages, cutting between the
        // assistant call and its result.
        let budget = message_tokens(&messages[2])
            + message_tokens(&messages[3])
            + message_tokens(&messages[4]);
        let kept = truncate_to_tail(&messages, budget);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[1]["role"], "user");
        assert!(!kept[1]["content"]
            .as_str()
            .unwrap()
            .starts_with(TOOL_RESULT_PREFIX));
        assert_eq!(kept[2]["content"], "final");
    }
}
