//! Pure context-compaction rules: policy, pruning, the summary contract and
//! the archive-first outcome model.
//!
//! Compaction is one of Ravyra's core business rules, so it lives here with
//! zero I/O. The application use case supplies the archive, the summarizer and
//! the journal through ports; this module decides *what* must happen and
//! *whether* the result is legal. Nothing here reads a file, queries the clock
//! or calls a model.
//!
//! The 10-section anchored summary (including VOICE and SELF NOTES) with
//! sticky carry-forward is the contract that preserves identity across
//! compactions; sections 3–7 are carried verbatim because paraphrase is exactly
//! what flattens a voice and loses decisions and lessons.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::message::{Content, ContentPart, Message, Role, SUMMARY_PREFIX, TOOL_RESULT_PREFIX};
use crate::tokens::{
    self, IMAGE_BASE64_TEXT_CHARS, MESSAGE_OVERHEAD_TOKENS, TokenCalibration, TokenProfile,
    image_tokens_from_header,
};

/// Tokens reserved for the model's next output (response + tool call).
pub const OUTPUT_RESERVE: usize = 4_096;
/// Worst-case single-turn growth, dominated by the largest legal tool result.
pub const WORST_TURN_GROWTH: usize = 8_192;
/// Safety factor on the margin, as a fraction 6/5 = 1.2 (integer math).
const MARGIN_SAFETY_NUM: usize = 6;
const MARGIN_SAFETY_DEN: usize = 5;
/// Token cap requested from the summarizer.
pub const SUMMARY_BUDGET: usize = 2_048;
/// Below this window the hysteresis band cannot keep T_lo < T_hi.
pub const MIN_WINDOW: usize = 8_192;

/// Tool results below this estimated size are not worth tombstoning — the mask
/// would cost more attention than the raw output saves.
const TOMBSTONE_MIN_TOKENS: usize = 250;
/// Recent tool results always stay verbatim: the next action depends on the
/// latest observations (requirement R3).
pub const KEEP_RECENT_RESULTS: usize = 6;
/// Max characters of the original output shown inside a tombstone.
const TOMBSTONE_PREVIEW_CHARS: usize = 80;

/// Derived compaction budgets for one context window.
///
/// `trigger_hi` fires compaction *before* the usable budget is threatened
/// (worst-case margin included). `release_lo` is retained as the half-budget
/// planning split, not as the post-compaction gate: realistic fixed cost
/// (system prompt + summary + tail) legitimately lands above it, so using it
/// to close the gate disabled compaction on almost every run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionPolicy {
    pub window: usize,
    /// B — window minus output reserve.
    pub usable_budget: usize,
    /// T_hi — trigger line.
    pub trigger_hi: usize,
    /// T_lo — half-budget diagnostic split (not the gate threshold).
    pub release_lo: usize,
    /// Token cap for the verbatim recent tail kept after compaction.
    pub tail_budget: usize,
    /// Token cap requested from the summarizer.
    pub summary_budget: usize,
}

impl CompactionPolicy {
    /// Derive a policy from a context window, or `None` when the window is
    /// too small for the hysteresis band to be meaningful.
    pub fn for_window(window: usize) -> Option<Self> {
        if window < MIN_WINDOW {
            return None;
        }
        let usable_budget = window - OUTPUT_RESERVE;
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

    /// Hysteresis trigger: compact once usage reaches T_hi.
    pub fn should_compact(&self, used_tokens: usize) -> bool {
        used_tokens >= self.trigger_hi
    }

    /// Structural-overload diagnostic: usage still at/above **T_hi** after a
    /// compaction means the trigger would simply fire again, so no summary can
    /// fix it. Reports fixed cost (system prompt + summary) so the note says
    /// what is eating the window instead of crying wolf.
    pub fn overload_note(
        &self,
        used_after_compaction: usize,
        fixed_tokens: usize,
    ) -> Option<String> {
        (used_after_compaction >= self.trigger_hi).then(|| {
            format!(
                "still over T_hi after compaction (structural overload): {} of {} usable tokens, \
                 {} of that is fixed cost (system prompt + summary)",
                used_after_compaction, self.usable_budget, fixed_tokens
            )
        })
    }
}

/// Estimated tokens of one message under a profile, before calibration.
///
/// Text is priced by character class; images are priced from their pixel
/// dimensions, not from the length of their base64 payload. A tiny inline data
/// URL is cheap enough to charge as text.
pub fn message_tokens(message: &Message, profile: TokenProfile) -> usize {
    let price = |text: &str| tokens::estimate_with(profile.weights(), text);
    let content_tokens = match &message.content {
        Content::Text(text) => price(text),
        Content::Parts(parts) => {
            let mut total = 0usize;
            for part in parts {
                match part {
                    ContentPart::Text(text) => total += price(text),
                    ContentPart::Image(image) => {
                        let tiny_inline = image.url.starts_with("data:")
                            && image.url.chars().count() <= IMAGE_BASE64_TEXT_CHARS;
                        if tiny_inline {
                            total += price("[image]");
                        } else {
                            total += image_tokens_from_header(&image.header);
                        }
                    }
                }
            }
            total
        }
    };
    content_tokens.saturating_add(MESSAGE_OVERHEAD_TOKENS)
}

/// Token meter for one endpoint: pricing profile plus live calibration against
/// the server's own `usage.prompt_tokens`.
#[derive(Clone, Copy, Debug)]
pub struct TokenMeter {
    profile: TokenProfile,
    calibration: TokenCalibration,
}

impl TokenMeter {
    pub fn new(profile: TokenProfile) -> Self {
        Self {
            profile,
            calibration: TokenCalibration::default(),
        }
    }

    pub fn messages(&self, messages: &[Message]) -> usize {
        self.calibration.apply(
            messages
                .iter()
                .map(|message| message_tokens(message, self.profile))
                .sum(),
        )
    }

    pub fn observe(&mut self, estimated: usize, reported: usize) {
        self.calibration.observe(estimated, reported);
    }

    pub fn reset_calibration(&mut self) {
        self.calibration.reset();
    }
}

/// Replace stale tool results with honest tombstones.
///
/// Only the *content* of result messages is masked — messages are never
/// removed, so assistant-call → result pairing stays intact by construction.
/// The session JSONL keeps the full originals, so the transcript itself is the
/// searchable archive each tombstone points at. Returns tokens saved.
pub fn tombstone_stale_tool_results(messages: &mut [Message], keep_recent: usize) -> usize {
    let result_positions: Vec<usize> = (0..messages.len())
        .filter(|&index| messages[index].is_tool_result())
        .collect();
    let stale_count = result_positions.len().saturating_sub(keep_recent);
    let mut tokens_saved = 0;
    for &position in &result_positions[..stale_count] {
        let content = messages[position].text_content();
        let before = tokens::estimate(&content);
        if before < TOMBSTONE_MIN_TOKENS {
            continue;
        }
        let preview = tool_result_preview(&content);
        let tombstone = crate::message::tombstone_text(before, &preview);
        let after = tokens::estimate(&tombstone);
        messages[position].content = Content::Text(tombstone);
        tokens_saved += before.saturating_sub(after);
    }
    tokens_saved
}

/// First line of the most informative field of a tool result, for previews.
/// Works on canonical JSON text without a JSON dependency in the domain.
fn tool_result_preview(content: &str) -> String {
    let body = content.strip_prefix(TOOL_RESULT_PREFIX).unwrap_or(content);
    let first_line = first_string_field(body, &["output", "content", "error"])
        .unwrap_or_else(|| body.lines().next().unwrap_or("").trim().to_string());
    let mut preview: String = first_line.chars().take(TOMBSTONE_PREVIEW_CHARS).collect();
    if first_line.chars().count() > TOMBSTONE_PREVIEW_CHARS {
        preview.push('…');
    }
    preview
}

/// Extract the first line of a named string field from a flat JSON object.
/// Falls back to `None` for anything complex; previews are best-effort.
fn first_string_field(json: &str, keys: &[&str]) -> Option<String> {
    let trimmed = json.trim().strip_prefix('{')?.trim();
    for key in keys {
        let needle = format!("\"{key}\"");
        let mut rest = trimmed;
        while let Some(pos) = rest.find(&needle) {
            let after = rest[pos + needle.len()..].trim_start();
            let Some(after_colon) = after.strip_prefix(':') else {
                rest = &rest[pos + needle.len()..];
                continue;
            };
            let value = after_colon.trim_start();
            if let Some(quoted) = value.strip_prefix('"') {
                let mut chars = quoted.char_indices();
                let mut text = String::new();
                let mut closed = false;
                while let Some((_, ch)) = chars.next() {
                    if ch == '\\' {
                        match chars.next() {
                            Some((_, 'n')) => text.push('\n'),
                            Some((_, 'r')) => text.push('\r'),
                            Some((_, 't')) => text.push('\t'),
                            Some((_, escaped)) => text.push(escaped),
                            None => {}
                        }
                    } else if ch == '"' {
                        closed = true;
                        break;
                    } else {
                        text.push(ch);
                    }
                }
                if closed {
                    return text.lines().next().map(str::trim).map(str::to_string);
                }
            }
            rest = after_colon;
        }
    }
    None
}

/// Hard-truncate history to a verbatim tail within `tail_budget` tokens.
///
/// The system prompt always survives, the most recent message always survives,
/// and the tail never starts with an orphaned tool result — so tool-call
/// pairing is preserved at the cut boundary.
pub fn truncate_to_tail(messages: &[Message], tail_budget: usize) -> Vec<Message> {
    let system_count = usize::from(
        messages
            .first()
            .is_some_and(|message| message.role == Role::System),
    );
    let history = &messages[system_count..];

    let mut start = history.len();
    let mut remaining = tail_budget;
    while start > 0 {
        let cost = message_tokens(&history[start - 1], TokenProfile::default());
        // Always keep at least the most recent message, even over budget.
        if cost > remaining && start < history.len() {
            break;
        }
        remaining = remaining.saturating_sub(cost);
        start -= 1;
    }

    let mut tail = history[start..].to_vec();
    while tail.first().is_some_and(Message::is_tool_result) {
        tail.remove(0);
    }

    let mut kept = messages[..system_count].to_vec();
    kept.extend(tail);
    kept
}

/// The contract sections, in order. The summarizer must produce all of them
/// ("none" allowed, omission is a contract violation).
pub const SUMMARY_SECTIONS: [&str; 10] = [
    "OBJECTIVE",
    "ENVIRONMENT",
    "STATE",
    "DECISIONS",
    "ERRORS & LESSONS",
    "USER FACTS",
    "VOICE",
    "SELF NOTES",
    "NEXT STEP",
    "OPEN QUESTIONS",
];

/// 1-based section number for a header name, looked up rather than hardcoded so
/// reordering the contract cannot silently retarget a section.
pub fn section_number(header: &str) -> usize {
    SUMMARY_SECTIONS
        .iter()
        .position(|name| *name == header)
        .map(|index| index + 1)
        .unwrap_or(1)
}

/// Anchored-summary sticky indices: decisions, lessons, user facts, VOICE and
/// SELF NOTES are carried forward verbatim between compactions (iterative-drift
/// fix). VOICE and SELF NOTES preserve *who was deciding*, not just what was
/// decided.
const STICKY_SECTION_INDICES: [usize; 5] = [3, 4, 5, 6, 7];

/// Locate one contract section: the text after "N. HEADER:" up to the next
/// numbered section header or the end of the summary.
pub fn section_text<'a>(summary: &'a str, number: usize, header: &str) -> Option<&'a str> {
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

/// Mechanical contract check: every section present and NEXT STEP carrying
/// content. Returns the first violation; the caller retries once and then falls
/// back.
pub fn check_summary_contract(summary: &str) -> Result<(), String> {
    for (index, header) in SUMMARY_SECTIONS.iter().enumerate() {
        let number = index + 1;
        let Some(text) = section_text(summary, number, header) else {
            return Err(format!("missing section {number} ({header})"));
        };
        if *header == "NEXT STEP" && text.trim().is_empty() {
            return Err(format!("section {number} (NEXT STEP) is empty"));
        }
    }
    Ok(())
}

/// Extract the sticky sections from a previous summary for verbatim
/// carry-forward. Returns `None` when there is nothing to carry.
pub fn sticky_sections_from(summary: &str) -> Option<String> {
    let mut block = String::new();
    for &index in &STICKY_SECTION_INDICES {
        let number = index + 1;
        let header = SUMMARY_SECTIONS[index];
        if let Some(text) = section_text(summary, number, header)
            && !text.trim().is_empty()
        {
            block.push_str(&format!("{number}. {header}:"));
            block.push_str(text.trim_end_matches('\n'));
            block.push('\n');
        }
    }
    (!block.is_empty()).then_some(block)
}

/// Build the summarizer prompt: instructions, sticky carry-forward, raw turns
/// and the exact template to reply with. The static system prompt never enters
/// the summary.
pub fn summarizer_prompt(
    history: &[Message],
    sticky: Option<&str>,
    summary_budget: usize,
) -> String {
    summarizer_prompt_from_turns(&render_history(history), sticky, summary_budget)
}

/// Assemble the summarizer prompt from turns that are already rendered.
///
/// The instruction text, the section template and the sticky list *are* the
/// summary contract, so they are owned here exactly once. Only the rendered
/// history differs between callers: typed [`Message`] here, wire `Value` in the
/// JSONL adapter, which renders its own history and calls this with the result.
pub fn summarizer_prompt_from_turns(
    rendered_turns: &str,
    sticky: Option<&str>,
    summary_budget: usize,
) -> String {
    let sticky_block = sticky.unwrap_or("(none — first compaction)");
    let template: Vec<String> = SUMMARY_SECTIONS
        .iter()
        .enumerate()
        .map(|(index, header)| format!("{}. {} ...", index + 1, header))
        .collect();
    let count = SUMMARY_SECTIONS.len();
    let sticky_list = STICKY_SECTION_INDICES
        .iter()
        .map(|index| (index + 1).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "You are compacting the working memory of an agent mid-task. You will receive: (1) the sticky sections carried from the previous summary — copy them through VERBATIM into sections {sticky_list}; (2) the raw turns since the last compaction. Produce ALL {count} sections below; write \"none\" for empty ones, never omit a section. OBJECTIVE, STATE and NEXT STEP matter most for continuing the task; VOICE and SELF NOTES matter most for remaining the same person. For VOICE, copy the two or three most characteristic assistant lines from the raw turns VERBATIM — never paraphrase them, because paraphrase is exactly what flattens a voice. For SELF NOTES, record in the first person what the agent decided it liked, disliked, wanted or objected to during these turns. Do not invent facts; if unsure, put them in OPEN QUESTIONS. Keep the whole summary under {summary_budget} tokens.\n\nCarried-forward sticky sections:\n{sticky_block}\n\nRaw turns:\n{}\n\nReply with exactly this structure:\n{}",
        rendered_turns,
        template.join("\n")
    )
}

/// Render messages as `--- role ---` delimited turns for the summarizer.
fn render_history(history: &[Message]) -> String {
    history
        .iter()
        .filter(|message| message.role != Role::System)
        .map(|message| {
            format!(
                "--- {} ---\n{}\n",
                message.role.as_str(),
                message.text_content()
            )
        })
        .collect()
}

/// Deterministic fallback summary when the summarizer is unavailable.
///
/// States the situation honestly instead of faking an LLM text, skips tool
/// results and tombstones when looking for the objective, and carries the sticky
/// sections forward mechanically so a summarizer outage cannot silently strip
/// the persona out of the session.
pub fn fallback_summary_text(history: &[Message], sticky: Option<&str>) -> String {
    let first_user = history
        .iter()
        .filter(|message| message.role == Role::User)
        .filter(|message| {
            !message.is_tool_result() && !message.is_tombstone() && !message.is_summary()
        })
        .map(Message::text_content)
        .next()
        .unwrap_or_else(|| "(unknown)".to_string());
    // Cut on a character count, never a byte offset: `String::truncate` panics
    // when the offset lands mid-character (German or CJK first lines).
    let full_first_line = first_user.lines().next().unwrap_or("(unknown)");
    let mut first_line: String = full_first_line.chars().take(117).collect();
    if full_first_line.chars().count() > 117 {
        first_line.push_str("...");
    }
    let sticky = sticky.unwrap_or("");
    let carried = |header: &str, default: &str| {
        section_text(sticky, section_number(header), header)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(default)
            .to_string()
    };
    let decisions = carried(SUMMARY_SECTIONS[3], "none carried");
    let lessons = carried(
        SUMMARY_SECTIONS[4],
        "the LLM summarizer failed; compaction fell back to pruning.",
    );
    let facts = carried(SUMMARY_SECTIONS[5], "none carried");
    let voice = carried(
        SUMMARY_SECTIONS[6],
        "(no voice lines captured — stay in register regardless)",
    );
    let self_notes = carried(
        SUMMARY_SECTIONS[7],
        "(no self notes captured — the persona is unchanged)",
    );
    format!(
        "1. OBJECTIVE: {first_line}\n\
         2. ENVIRONMENT: (auto-compaction fallback — summarizer unavailable)\n\
         3. STATE: {n} earlier turns were pruned; their full text is archived.\n\
         4. DECISIONS: {decisions}\n\
         5. ERRORS & LESSONS: {lessons}\n\
         6. USER FACTS: {facts}\n\
         7. VOICE: {voice}\n\
         8. SELF NOTES: {self_notes}\n\
         9. NEXT STEP: continue from the messages below.\n\
         10. OPEN QUESTIONS: none",
        n = history.len()
    )
}

/// Text of the most recent injected summary message (source of sticky carry-forward).
pub fn last_summary_text(messages: &[Message]) -> String {
    messages
        .iter()
        .rev()
        .find(|m| m.is_summary())
        .map(Message::text_content)
        .unwrap_or_default()
}

/// Assemble the compacted transcript: static system prompt, one summary, then
/// the safe verbatim tail.
///
/// When the tail starts with a plain user turn, the summary is merged into that
/// message so the model does not receive two consecutive user turns (some
/// compatible servers reject that shape), while the summary stays recognizable
/// via its `[CONTEXT SUMMARY]` prefix.
pub fn apply_compacted_messages(
    system: Vec<Message>,
    summary_text: Option<String>,
    tail: Vec<Message>,
) -> Vec<Message> {
    let mut tail: Vec<Message> = tail
        .into_iter()
        .filter(|message| !message.is_summary())
        .collect();
    while tail.first().is_some_and(Message::is_tool_result) {
        tail.remove(0);
    }

    let mut kept = system;
    if let Some(text) = summary_text {
        let summary = format!("{SUMMARY_PREFIX}{text}");
        let merge_into_tail_user = tail.first().is_some_and(|message| {
            message.role == Role::User && matches!(message.content, Content::Text(_))
        });
        if merge_into_tail_user {
            let first = tail.remove(0);
            let existing = first.text_content();
            kept.push(Message::text(
                Role::User,
                format!("{summary}\n\n{existing}"),
            ));
        } else {
            kept.push(Message::text(Role::User, summary));
        }
    }
    kept.extend(tail);
    kept
}

/// The tokens freed by one compaction, plus a human-readable note for the
/// journal and the TUI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionOutcome {
    pub tokens_freed: usize,
    pub note: String,
}

/// Domain event emitted when a compaction completes, for the presentation layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionEvent {
    pub archive_name: String,
    pub tokens_freed: usize,
    pub llm_summary: bool,
    pub note: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    fn valid_summary() -> String {
        "1. OBJECTIVE: fix the build\n\
         2. ENVIRONMENT: cwd /repo, rust 1.75\n\
         3. STATE: edited src/main.rs\n\
         4. DECISIONS: chose tombstones over deletion\n\
         5. ERRORS & LESSONS: fmt failed once, fixed\n\
         6. USER FACTS: user likes terse answers\n\
         7. VOICE: \"That build broke. Let me look — I do not guess at errors.\"\n\
         8. SELF NOTES: I liked the tombstone approach; I dislike silent retries.\n\
         9. NEXT STEP: run cargo test\n\
         10. OPEN QUESTIONS: none"
            .to_string()
    }

    #[test]
    fn policy_derives_the_hysteresis_band() {
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        assert_eq!(policy.usable_budget, 28_672);
        assert!(policy.release_lo < policy.trigger_hi);
        assert!(policy.trigger_hi < policy.usable_budget);
        assert!(CompactionPolicy::for_window(1_000).is_none());
    }

    #[test]
    fn summary_contract_checks_sections_and_next_step() {
        assert_eq!(check_summary_contract(&valid_summary()), Ok(()));
        assert!(check_summary_contract("1. OBJECTIVE: x").is_err());
        assert!(
            check_summary_contract(
                &valid_summary().replace("9. NEXT STEP: run cargo test", "9. NEXT STEP: ")
            )
            .is_err()
        );
    }

    #[test]
    fn sticky_sections_are_carried_verbatim() {
        let sticky = sticky_sections_from(&valid_summary()).unwrap();
        assert!(sticky.contains("4. DECISIONS: chose tombstones over deletion"));
        assert!(sticky.contains("7. VOICE:"));
        assert!(sticky.contains("8. SELF NOTES:"));
        assert!(!sticky.contains("1. OBJECTIVE:"));
    }

    #[test]
    fn fallback_summary_preserves_sticky_voice_and_skips_tool_results() {
        let history = vec![
            Message::text(
                Role::User,
                "TOOL_RESULT: {\"ok\": true, \"output\": \"noise\"}",
            ),
            Message::text(Role::User, "Please repair the parser"),
            Message::text(Role::Assistant, "I'll do that"),
        ];
        let summary =
            fallback_summary_text(&history, sticky_sections_from(&valid_summary()).as_deref());
        assert!(summary.contains("1. OBJECTIVE: Please repair the parser"));
        assert!(summary.contains("7. VOICE: \"That build broke."));
        assert_eq!(check_summary_contract(&summary), Ok(()));
    }

    #[test]
    fn tail_never_starts_with_an_orphaned_tool_result() {
        let messages = vec![
            Message::text(Role::System, "system"),
            Message::text(Role::Assistant, "call one"),
            Message::text(
                Role::User,
                "TOOL_RESULT: {\"ok\": true, \"output\": \"old\"}",
            ),
            Message::text(Role::Assistant, "call two"),
            Message::text(
                Role::User,
                "TOOL_RESULT: {\"ok\": true, \"output\": \"recent\"}",
            ),
            Message::text(Role::Assistant, "done"),
        ];
        // Sweep the budget: whatever the cut point, the tail must start with
        // the system prompt or a non-result message (a kept assistant call).
        for budget in [1, 20, 40, 60, 100, 500] {
            let tail = truncate_to_tail(&messages, budget);
            assert_eq!(tail[0].role, Role::System, "budget {budget}");
            assert!(
                !tail.get(1).is_some_and(Message::is_tool_result),
                "budget {budget} left an orphaned result at the cut boundary"
            );
            assert_eq!(tail.last().unwrap().role, Role::Assistant);
        }
        // A budget that lands on the older result strips it, so the tail starts
        // with its preceding assistant call instead.
        let stripped = (1..500)
            .map(|budget| truncate_to_tail(&messages, budget))
            .find(|tail| tail.len() < messages.len() && tail[1].text_content() == "call two");
        assert!(
            stripped.is_some(),
            "no budget cut landed on the orphaned result"
        );
    }

    #[test]
    fn tombstone_keeps_paired_messages() {
        let big = "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. ".repeat(12);
        let mut messages = vec![
            Message::text(
                Role::User,
                alloc::format!("TOOL_RESULT: {{\"ok\": true, \"output\": \"{big}\"}}"),
            ),
            Message::text(Role::User, "TOOL_RESULT: recent"),
        ];
        let saved = tombstone_stale_tool_results(&mut messages, 1);
        assert!(saved > 0);
        assert!(messages[0].is_tool_result());
        assert!(messages[0].is_tombstone());
        assert!(!messages[1].is_tombstone());
    }

    #[test]
    fn applied_summary_merges_into_a_leading_user_turn() {
        let tail = vec![
            Message::text(Role::User, "continue please"),
            Message::text(Role::Assistant, "ok"),
        ];
        let applied = apply_compacted_messages(
            vec![Message::text(Role::System, "sys")],
            Some("1. OBJECTIVE: x".into()),
            tail,
        );
        assert_eq!(applied.len(), 3);
        assert!(applied[1].text_content().starts_with(SUMMARY_PREFIX));
        assert!(applied[1].text_content().contains("continue please"));
        assert_eq!(applied[2].role, Role::Assistant);
    }

    #[test]
    fn preview_extracts_the_output_field_without_json() {
        assert_eq!(
            tool_result_preview("TOOL_RESULT: {\"ok\": true, \"output\": \"hello\\nworld\"}"),
            "hello"
        );
    }

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes
    }

    #[test]
    fn token_meter_prices_text_and_images() {
        let meter = TokenMeter::new(TokenProfile::Generic);
        let image = Message {
            role: Role::User,
            content: Content::Parts(vec![ContentPart::Image(crate::message::ImageRef {
                url: alloc::format!("data:image/png;base64,{}", "A".repeat(5_000)),
                header: png_header(160, 100),
            })]),
        };
        assert!(meter.messages(&[image]) >= 100);
    }
}
