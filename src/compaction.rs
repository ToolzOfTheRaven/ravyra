//! Layered context compaction for the agent loop.
//!
//! Implements the reference design from
//! `docs/context-compaction-for-agent-harnesses.md` end to end: token
//! estimation and the hysteresis trigger (policy layer), deterministic
//! tombstone pruning (L1), the anchored-summary contract (10 sections,
//! including VOICE and SELF NOTES) with sticky carry-forward (L2), the
//! archive-first pipeline with retry and
//! graceful fallback, and the compaction journal.

use anyhow::Context;
use base64::Engine as _;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

// M11: the character-class weights, the profiles and the live calibration
// against the server's own `usage.prompt_tokens` live in `crate::tokens`.
// Keeping them out of here is what makes the estimate portable: this module
// decides *when* to compact, that module decides *how many* tokens there are.
use crate::tokens::{self, TokenCalibration, TokenProfile};

/// Tokens charged for one substantial image attachment (Review 3.1).
///
/// A base64 image is up to 8 MB, but vision models tile the pixels rather than
/// tokenizing the payload — a few hundred to a few thousand tokens. The old
/// estimate rendered `[image]` (~2 tokens), so any session with attachments
/// was massively under-counted and the request overflowed the real window.
/// Deliberately an over-estimate: overflowing is the expensive failure.
const IMAGE_TOKENS: usize = 1_536;

/// Pixels per token used to derive an image's cost from its dimensions.
///
/// Calibrated against a real overflow, not guessed: a session the harness
/// estimated at ~60k tokens was rejected by the server at 131_111 against a
/// 131_072 window. That request carried 26 attachments and ~20.7k text
/// tokens; back-solving gives ~160 pixels per token. Deliberately *not* the
/// more generous ~750 some encoders use, because under-counting is the
/// expensive failure — the server rejects the request and never truncates.
const PIXELS_PER_IMAGE_TOKEN: usize = 160;

/// Floor for one image: even a 1x1 carries encoder overhead.
const IMAGE_TOKENS_MIN: usize = 64;

/// Ceiling for one image, so a single huge attachment cannot make one message
/// appear larger than the whole window and stall compaction forever.
const IMAGE_TOKENS_MAX: usize = 16_384;

/// Bytes read from a PNG to reach IHDR (signature + chunk length + IHDR +
/// width + height).
const PNG_HEADER_BYTES: usize = 24;

/// Bytes scanned in a JPEG to find its start-of-frame marker. Segment headers
/// are short, but a large EXIF block can push SOF past the first kilobyte.
const JPEG_HEADER_SCAN_BYTES: usize = 64 * 1024;

/// Data-URL payloads at or below this many characters are charged as text
/// instead (a tiny placeholder image really is cheap).
const IMAGE_BASE64_TEXT_CHARS: usize = 4_096;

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
/// loops: `RAVYRA_CONTEXT_WINDOW` override, else the server-reported value,
/// else the conservative fallback. Garbage env values are ignored.
pub fn resolve_context_window(server_reported: Option<usize>) -> usize {
    parse_context_window_override(std::env::var("RAVYRA_CONTEXT_WINDOW").ok())
        .or_else(|| server_reported.filter(|value| *value > 0))
        .unwrap_or(FALLBACK_CONTEXT_WINDOW)
}

/// Parse `RAVYRA_CONTEXT_WINDOW`. Negative, zero, fractional and overflowing
/// values are garbage, not a 0/1-token window: `as usize` used to turn `-1`
/// and `NaN` into 0, which silently disabled compaction and pinned the meter
/// at 100%. Tested directly so no test has to mutate the process environment.
fn parse_context_window_override(raw: Option<String>) -> Option<usize> {
    let value = raw?;
    let parsed = value.trim().parse::<usize>().ok()?;
    (parsed > 0).then_some(parsed)
}

/// Estimate tokens in a text span with the default profile's weights.
///
/// Deliberately not a single divisor: the payloads this harness measures are
/// code, JSON tool results and tables, where characters-per-token varies from
/// ~2 to ~11. One class weight per kind of character, summed in thousandths.
///
/// M11: this is the *uncalibrated* estimate — the starting point for an
/// endpoint whose tokenizer is unknown. A live session counts through
/// [`TokenMeter`], which prices with the configured profile and folds in the
/// server's own `usage.prompt_tokens` reports.
pub fn estimate_tokens(text: &str) -> usize {
    tokens::estimate(text)
}

/// The token meter for one endpoint: which character weights to price with,
/// plus the correction that endpoint has taught us about its own tokenizer.
///
/// `Copy` and two integers wide, so it threads through the counting helpers
/// instead of reaching for shared state.
#[derive(Clone, Copy, Debug)]
pub struct TokenMeter {
    profile: TokenProfile,
    calibration: TokenCalibration,
}

impl TokenMeter {
    /// A meter for `profile` with nothing learned yet.
    pub fn new(profile: TokenProfile) -> Self {
        Self {
            profile,
            calibration: TokenCalibration::default(),
        }
    }

    /// Estimated tokens of an assembled OpenAI-style message list, corrected by
    /// whatever the server has reported. Falls back to the plain heuristic while
    /// no calibration is active, so a server that never reports usage behaves
    /// exactly as it did before.
    pub fn messages(&self, messages: &[Value]) -> usize {
        self.calibration
            .apply(count_tokens_with(self.profile, messages))
    }

    /// Fold one (estimate, server-reported) pair into the calibration.
    pub fn observe(&mut self, estimated: usize, reported: usize) {
        self.calibration.observe(estimated, reported);
    }
}

/// Estimated tokens of a message content value with the default profile: text
/// estimate plus a fixed charge per image attachment (Review 3.1).
#[cfg(test)]
fn message_content_tokens(content: Option<&Value>) -> usize {
    message_content_tokens_with(TokenProfile::default(), content)
}

/// As [`message_content_tokens`], pricing the text parts with an explicit
/// profile. Image charges are pixel-derived and stay profile-independent: they
/// describe what the vision encoder sees, not how text tokenizes.
fn message_content_tokens_with(profile: TokenProfile, content: Option<&Value>) -> usize {
    let Some(content) = content else {
        return 0;
    };
    let price = |text: &str| tokens::estimate_with(profile.weights(), text);
    if let Some(text) = content.as_str() {
        return price(text);
    }
    let Some(parts) = content.as_array() else {
        return price(&content.to_string());
    };
    let mut text_tokens = 0;
    let mut image_tokens = 0;
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    text_tokens += price(text);
                }
            }
            Some("image_url") => {
                // Only a small inline data URL is cheap. A normal HTTP URL is
                // short as a string but still costs a full image in the model
                // window; a missing/non-string URL must not silently become a
                // 2-token placeholder either.
                let tmp = part
                    .get("image_url")
                    .and_then(|url| url.get("url"))
                    .and_then(Value::as_str);
                let tiny_inline = tmp.is_some_and(|url| {
                    url.starts_with("data:") && url.chars().count() <= IMAGE_BASE64_TEXT_CHARS
                });
                if tiny_inline {
                    text_tokens += price("[image]");
                } else {
                    image_tokens += image_tokens_from_url(tmp.unwrap_or_default());
                }
            }
            _ => {}
        }
    }
    text_tokens.saturating_add(image_tokens)
}

/// The readable text of a message content value.
///
/// Tool results and vision turns carry an *array* of parts, and
/// `as_str().unwrap_or("")` turned every one of them into an empty string:
/// the summarizer was shown `--- user ---` with nothing under it, so the text
/// of every image turn was silently dropped from the summary.
fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// Estimated tokens for one `image_url`, derived from its pixel dimensions.
///
/// Reads only the image *header* (PNG IHDR / JPEG SOF) instead of decoding the
/// payload: a session holds megabytes of base64 and this runs on every count.
/// Anything unparseable falls back to the flat `IMAGE_TOKENS` charge.
pub fn image_tokens_from_url(url: &str) -> usize {
    let Some((mime, payload)) = url.split_once("base64,") else {
        // A remote URL: no pixels to measure, so charge the safe constant.
        return IMAGE_TOKENS;
    };
    let Some(bytes) = decode_header(mime, payload) else {
        return IMAGE_TOKENS;
    };
    let Some((width, height)) = png_dimensions(&bytes).or_else(|| jpeg_dimensions(&bytes)) else {
        return IMAGE_TOKENS;
    };
    let pixels = (width as usize).saturating_mul(height as usize);
    pixels
        .saturating_div(PIXELS_PER_IMAGE_TOKEN)
        .clamp(IMAGE_TOKENS_MIN, IMAGE_TOKENS_MAX)
}

/// Decode the leading bytes of a base64 payload in chunks, so a megabyte of
/// image data is never materialized just to read a 24-byte header.
fn decode_header(mime: &str, payload: &str) -> Option<Vec<u8>> {
    use base64::engine::general_purpose::STANDARD;
    let want = if mime.contains("jpeg") {
        JPEG_HEADER_SCAN_BYTES
    } else {
        PNG_HEADER_BYTES
    };
    let bytes = payload.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut position = 0;
    while out.len() < want && position < bytes.len() {
        // base64 decodes in groups of four characters; never split one.
        let chunk = (bytes.len() - position).min(want * 2).min(4096) / 4 * 4;
        if chunk == 0 {
            break;
        }
        let decoded = STANDARD.decode(&bytes[position..position + chunk]).ok()?;
        out.extend_from_slice(&decoded);
        position += chunk;
    }
    Some(out)
}

/// PNG dimensions from IHDR, the first chunk after the signature.
fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < PNG_HEADER_BYTES || bytes[..8] != SIGNATURE {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

/// JPEG dimensions from the first start-of-frame marker (SOF0..SOF15, minus
/// the Huffman/arithmetic/JPEG-extensions tables that share that range).
///
/// A segment is `FF <code> <length:2> <payload>`. After skipping fill bytes
/// `index` sits *on* the code, so relative to it: length at +1, precision at
/// +3, height at +4, width at +6, and the next segment at +2+length.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut index = 2;
    while index + 7 < bytes.len() {
        // Skip 0xFF fill bytes between segments.
        while index < bytes.len() && bytes[index] == 0xFF {
            index += 1;
        }
        let code = *bytes.get(index)?;
        // Standalone markers carry no length field.
        if code == 0x01 || (0xD0..=0xD7).contains(&code) {
            index += 2;
            continue;
        }
        // Start of scan: the frame header was not found before the pixels.
        if code == 0xDA || code == 0xD9 {
            return None;
        }
        let length = u16::from_be_bytes([bytes[index + 1], bytes[index + 2]]) as usize;
        if length < 2 {
            return None;
        }
        let is_sof = (0xC0..=0xCF).contains(&code) && !matches!(code, 0xC4 | 0xC8 | 0xCC);
        if is_sof {
            let height = u16::from_be_bytes([bytes[index + 4], bytes[index + 5]]) as u32;
            let width = u16::from_be_bytes([bytes[index + 6], bytes[index + 7]]) as u32;
            return (width > 0 && height > 0).then_some((width, height));
        }
        index += 2 + length;
    }
    None
}

/// Estimate tokens of an assembled OpenAI-style message list with the default
/// profile's weights: content tokens plus a small per-message overhead.
///
/// The pipeline internals (tombstone floor, tail budget) count with this, not
/// with a configured profile: both are *relative* comparisons — a mask against
/// the text it replaces, a message against a budget — so a 25% weight change
/// cannot flip a decision. Only the context-window trigger needs the endpoint's
/// own weights, and it goes through [`count_tokens_with`].
pub fn count_tokens(messages: &[Value]) -> usize {
    count_tokens_with(TokenProfile::default(), messages)
}

/// As [`count_tokens`], priced with an explicit profile's weights.
pub fn count_tokens_with(profile: TokenProfile, messages: &[Value]) -> usize {
    messages
        .iter()
        .map(|message| message_tokens_with(profile, message))
        .sum()
}

/// Tokens of a single message: content estimate + fixed overhead.
fn message_tokens(message: &Value) -> usize {
    message_tokens_with(TokenProfile::default(), message)
}

/// Tokens of a single message under an explicit profile.
fn message_tokens_with(profile: TokenProfile, message: &Value) -> usize {
    message_content_tokens_with(profile, message.get("content")) + MESSAGE_OVERHEAD_TOKENS
}

/// Derived compaction budgets for one context window (doc §5.4, §5.8).
///
/// `trigger_hi` fires compaction *before* the usable budget is threatened
/// (worst-case margin included). `release_lo` is retained as the half-budget
/// planning split, not as the post-compaction gate: realistic fixed cost
/// (system prompt + summary + tail) legitimately lands above it, so using it
/// to close the gate disabled compaction on almost every run. The gate uses
/// `trigger_hi`, the line that actually decides whether another round would
/// make progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionPolicy {
    pub window: usize,
    /// B — window minus output reserve.
    pub usable_budget: usize,
    /// T_hi — trigger line.
    pub trigger_hi: usize,
    /// T_lo — half-budget diagnostic split (not the gate threshold; see the
    /// struct docs).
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

    /// Structural-overload diagnostic: usage still at/above **T_hi** after a
    /// compaction means the trigger would simply fire again, so no summary can
    /// fix it. Returns the journal/TUI note, or `None` when the compaction
    /// actually helped.
    ///
    /// Review Bug 2: this used to compare against T_lo while claiming the
    /// session was "over T_hi". T_lo is half the budget, so a perfectly normal
    /// compaction (system prompt + tail + summary) landed above it and the
    /// warning fired on nearly every run. The check now uses the line the
    /// message names, and `fixed_tokens` (system prompt + injected summary —
    /// the costs no compaction can remove) is reported so the note says what is
    /// eating the window instead of just crying wolf.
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

// ---------------------------------------------------------------------------
// Layer 1: deterministic pruning (doc §5.3)
// ---------------------------------------------------------------------------

/// Marker prefix every tool-result message carries (see `agent.rs`).
pub const TOOL_RESULT_PREFIX: &str = "TOOL_RESULT: ";

/// Marker prefix of a Layer-1 tombstone. It is appended *after*
/// `TOOL_RESULT: ` so a masked message still parses as a tool result —
/// otherwise `truncate_to_tail` stops recognising tombstoned results as
/// orphans and the "tail never starts with one" invariant silently breaks
/// (Review Bug 4).
pub const TOMBSTONE_PREFIX: &str = "[pruned ";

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

/// True for a Layer-1 tombstone (a tool result that has been masked). The
/// mask text follows the `TOOL_RESULT: ` marker, so both are checked.
fn is_tombstone(message: &Value) -> bool {
    message["content"].as_str().is_some_and(|content| {
        content
            .strip_prefix(TOOL_RESULT_PREFIX)
            .unwrap_or(content)
            .starts_with(TOMBSTONE_PREFIX)
    })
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
///
/// The `TOOL_RESULT: ` marker is kept in front of the mask text so the
/// message stays recognisable as a tool result (Review Bug 4).
fn tombstone_text(content: &str, tokens: usize) -> String {
    let preview = tool_result_preview(content);
    format!(
        "{TOOL_RESULT_PREFIX}[pruned {tokens} tokens: {preview} — full text preserved in the session transcript]"
    )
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

/// 1-based section number for a header name. Looked up rather than hardcoded
/// so reordering the contract cannot silently retarget a section.
fn section_number(header: &str) -> usize {
    SUMMARY_SECTIONS
        .iter()
        .position(|name| *name == header)
        .map(|index| index + 1)
        .unwrap_or(1)
}

/// The anchored-summary scheme (doc §5.4): these sections are carried
/// forward verbatim between compactions, so decisions, failures and user
/// facts never pass through a second summarization (iterative-drift fix).
///
/// VOICE and SELF NOTES join the sticky set. Before this, every compaction
/// preserved *what was decided* and dropped *who was deciding it* — the session
/// survived as a well-informed stranger. Both are a few lines each, so
/// carrying them verbatim costs almost nothing and is the strongest
/// anti-flattening mechanism in the harness.
const STICKY_SECTION_INDICES: [usize; 5] = [3, 4, 5, 6, 7];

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
    let count = SUMMARY_SECTIONS.len();
    let sticky_list = STICKY_SECTION_INDICES
        .iter()
        .map(|index| (index + 1).to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "You are compacting the working memory of an agent mid-task. You will receive: (1) the sticky sections carried from the previous summary — copy them through VERBATIM into sections {sticky_list}; (2) the raw turns since the last compaction. Produce ALL {count} sections below; write \"none\" for empty ones, never omit a section. OBJECTIVE, STATE and NEXT STEP matter most for continuing the task; VOICE and SELF NOTES matter most for remaining the same person. For VOICE, copy the two or three most characteristic assistant lines from the raw turns VERBATIM — never paraphrase them, because paraphrase is exactly what flattens a voice. For SELF NOTES, record in the first person what the agent decided it liked, disliked, wanted or objected to during these turns. Do not invent facts; if unsure, put them in OPEN QUESTIONS. Keep the whole summary under {summary_budget} tokens.\n\nCarried-forward sticky sections:\n{sticky_block}\n\nRaw turns:\n{}\n\nReply with exactly this structure:\n{}",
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
            format!("--- {role} ---\n{}\n", content_text(message.get("content")))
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
///    `~/.ravyra/compaction-<ts>.jsonl` BEFORE anything is mutated.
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
    let archive_path = archive_messages(transcript, messages)?;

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
    //    then a mechanical fallback (R8). With no new history there is nothing
    //    to summarise: carry the previous summary forward verbatim rather than
    //    paying for two summarizer calls that can only add tokens.
    let previous_text = last_summary_text(messages);
    let previous = sticky_sections_from(&previous_text);
    let mut summary_text = None;
    let mut llm_summary = false;
    let tombstone_note = format!("{tombstoned} tokens tombstoned");
    let note;
    if history.is_empty() {
        if previous_text.is_empty() {
            note = format!("no new history to summarise; verbatim tail only, {tombstone_note}");
        } else {
            let carried = previous_text
                .strip_prefix(SUMMARY_PREFIX)
                .unwrap_or(&previous_text)
                .to_string();
            summary_text = Some(carried);
            note = format!("carried previous summary (no new history), {tombstone_note}");
        }
    } else {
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
                llm_summary = true;
                note = format!("llm summary, {tombstone_note}");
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
                        llm_summary = true;
                        note = format!("llm summary (retry), {tombstone_note}");
                    }
                    Err(second) => {
                        note = format!("fallback after summary failure ({first}; retry: {second}), {tombstone_note}");
                    }
                }
            }
        }
    }
    let summary_text = summary_text.or_else(|| {
        (!history.is_empty()).then(|| fallback_summary_text(history, previous.as_deref()))
    });

    // 5. Apply: system + summary message + verbatim tail; journal the event.
    let freed_before = count_tokens(messages);
    let new_messages = apply_compacted_messages(system, summary_text, tail);
    let fixed_tokens = new_messages
        .iter()
        .filter(|message| message["role"] == json!("system") || is_summary_message(message))
        .map(message_tokens)
        .sum::<usize>();
    *messages = new_messages;
    let tokens_freed = freed_before.saturating_sub(count_tokens(messages));
    // Structural overload (doc §5.8): if usage is still above T_hi after
    // compaction the trigger fires again and no summary can fix it — carry
    // the warning in the note so the journal and the TUI line both surface it.
    // Measured against T_hi (the line that is actually tested) and reported
    // with the fixed-cost breakdown, so the diagnostic says what is eating the
    // window instead of crying wolf (Review Bug 2).
    let note = policy
        .overload_note(count_tokens(messages), fixed_tokens)
        .map(|diagnostic| format!("{note} — {diagnostic}"))
        .unwrap_or(note);

    // Journaling is observability, not correctness. The in-memory session has
    // already been compacted (and archived) by this point: returning `Err`
    // here used to make the caller report "compaction skipped" and skip gate
    // settlement even though the context was actually rewritten.
    if let Err(error) = journal_event(transcript, &archive_path, tokens_freed, llm_summary, &note) {
        // m2: routed through the sink. This fires from inside the worker while
        // the UI is drawing, so stderr would smudge the transcript.
        crate::notify::note(format!("compaction journal write failed: {error:#}"));
    }
    // M8: checkpoint the compacted working context into the append-only log.
    // Rewriting only the in-memory list meant every restore re-loaded the
    // superseded history and paid for another summarizer round. Failure here is
    // not fatal: the context is already compacted in memory and the raw log is
    // untouched, so the next compaction just writes a newer checkpoint.
    if let Err(error) =
        crate::session::append_checkpoint(transcript, messages, &archive_path, tokens_freed)
    {
        crate::notify::note(format!("compaction checkpoint write failed: {error:#}"));
    }
    Ok(CompactionOutcome { tokens_freed, note })
}

/// Prefix marking the injected summary message (parsed by later compactions
/// to find sticky sections; never shown raw to the user in the TUI).
pub const SUMMARY_PREFIX: &str = "[CONTEXT SUMMARY] ";

/// True for an injected summary message.
fn is_summary_message(message: &Value) -> bool {
    message["content"]
        .as_str()
        .is_some_and(|content| content.starts_with(SUMMARY_PREFIX))
}

/// Assemble the compacted transcript: static system prompt, one summary, then
/// the safe verbatim tail.
///
/// The old summary is dropped (its sticky sections were carried forward), and
/// an orphaned tool result at the cut boundary is dropped too. When the tail
/// starts with a plain user turn, the summary is merged into that message so
/// the model does not receive two consecutive user turns — some compatible
/// servers reject that shape, and the summary itself stays recognisable via
/// its `[CONTEXT SUMMARY]` prefix.
fn apply_compacted_messages(
    system: Vec<Value>,
    summary_text: Option<String>,
    tail: Vec<Value>,
) -> Vec<Value> {
    let mut tail: Vec<Value> = tail
        .into_iter()
        .filter(|message| !is_summary_message(message))
        .collect();
    while tail.first().is_some_and(is_tool_result) {
        tail.remove(0);
    }

    let mut kept = system;
    if let Some(text) = summary_text {
        let summary = format!("{SUMMARY_PREFIX}{text}");
        let merge_into_tail_user = tail
            .first()
            .is_some_and(|message| message["role"] == json!("user"))
            && tail[0]["content"].is_string();
        if merge_into_tail_user {
            let first = tail.remove(0);
            let existing = first["content"].as_str().unwrap_or_default();
            kept.push(json!({
                "role": "user",
                "content": format!("{summary}\n\n{existing}"),
            }));
        } else {
            kept.push(json!({ "role": "user", "content": summary }));
        }
    }
    kept.extend(tail);
    kept
}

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
fn fallback_summary_text(history: &[Value], sticky: Option<&str>) -> String {
    // Review Bug 3: tool results are also `role: "user"` in this harness, so
    // the first user message may be a tool result or a tombstone. Using it as
    // the objective would make the fallback summary's most important section
    // garbage exactly when the summarizer is down. Skip those and take the
    // next real user turn.
    let first_user = history
        .iter()
        .filter(|m| m["role"] == json!("user"))
        .filter(|m| {
            !is_tool_result(m)
                && !is_tombstone(m)
                && !m["content"]
                    .as_str()
                    .is_some_and(|content| content.starts_with(SUMMARY_PREFIX))
        })
        .find_map(|m| m.get("content").and_then(Value::as_str))
        .unwrap_or("(unknown)");
    // Cut on a character count, never a byte offset: `String::truncate` panics
    // when the offset lands mid-character, which a long German or CJK first
    // line would do (Review 2.3).
    let full_first_line = first_user.lines().next().unwrap_or("(unknown)");
    let mut first_line: String = full_first_line.chars().take(117).collect();
    if full_first_line.chars().count() > 117 {
        first_line.push_str("...");
    }
    // The summarizer is down, but the sticky sections are the most expensive
    // to lose. Carry them forward mechanically rather than replacing them with
    // "none carried" on every fallback — including VOICE and SELF NOTES, so a
    // summarizer outage cannot silently strip the persona out of the session.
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

/// Claim a unique archive path next to `transcript_path` and write the
/// pre-compaction messages into it.
///
/// The name is `compaction-<unix-secs>.jsonl`, resolved with `create_new`
/// plus a numeric suffix: two compactions inside the same second (the retry
/// path calls the summarizer twice; a fallback loop can re-trigger) would
/// otherwise truncate the first archive with `File::create` and destroy the
/// pre-compaction state R5 exists to preserve (Review 2.4). Same approach as
/// `session.rs`.
fn archive_messages(transcript_path: &Path, messages: &[Value]) -> anyhow::Result<PathBuf> {
    use std::io::Write;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = transcript_path.parent().unwrap_or(Path::new("."));
    let mut suffix = 0;
    loop {
        let name = if suffix == 0 {
            format!("compaction-{stamp}.jsonl")
        } else {
            format!("compaction-{stamp}-{suffix}.jsonl")
        };
        let candidate = dir.join(name);
        // Claim the name by opening exclusively, so nothing else can take it.
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                suffix += 1;
                continue;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("creating compaction archive {}", candidate.display())
                })
            }
        };
        for message in messages {
            serde_json::to_writer(&mut file, message).with_context(|| {
                format!("serializing archive message in {}", candidate.display())
            })?;
            file.write_all(b"\n")
                .with_context(|| format!("writing archive newline in {}", candidate.display()))?;
        }
        return Ok(candidate);
    }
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
         7. VOICE: \"That build broke. Let me look — I do not guess at errors.\"\n\
         8. SELF NOTES: I liked the tombstone approach; I dislike silent retries.\n\
         9. NEXT STEP: run cargo test\n\
         10. OPEN QUESTIONS: none"
            .to_string()
    }

    /// A TOOL_RESULT user message wrapping a plain `output` field.
    fn tool_result_message(output: &str) -> Value {
        json!({"role": "user", "content": format!("{TOOL_RESULT_PREFIX}{{\"ok\": true, \"output\": \"{output}\"}}")})
    }

    /// Base64 of a well-formed PNG header describing `width` x `height`.
    /// Only IHDR matters to the estimator, so the payload stops there.
    fn png_data_url_payload(width: u32, height: u32) -> String {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        bytes.extend_from_slice(&[0, 0, 0, 13]); // IHDR length
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// Base64 of a JPEG whose start-of-frame marker describes `width` x
    /// `height`, preceded by an APP0 segment so the scan has to walk one.
    fn jpeg_data_url_payload(width: u32, height: u32) -> String {
        let mut bytes = vec![0xFF, 0xD8];
        // APP0/JFIF segment: 14 bytes of payload plus its own 2-byte length.
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00]);
        bytes.extend_from_slice(&[0; 9]);
        // SOF0: length, precision, height, width.
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&(height as u16).to_be_bytes());
        bytes.extend_from_slice(&(width as u16).to_be_bytes());
        bytes.extend_from_slice(&[0; 3]);
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn context_window_override_accepts_only_positive_integers() {
        assert_eq!(
            parse_context_window_override(Some(" 65536 ".to_string())),
            Some(65_536)
        );
        for garbage in [
            "",
            "0",
            "-1",
            "1.5",
            "NaN",
            "inf",
            "999999999999999999999999999999999999",
        ] {
            assert_eq!(
                parse_context_window_override(Some(garbage.to_string())),
                None,
                "{garbage} must be ignored"
            );
        }
        assert_eq!(parse_context_window_override(None), None);
    }

    #[test]
    fn estimate_tokens_rounds_up() {
        assert_eq!(estimate_tokens(""), 0);
        // Four letters = 860 thousandths, rounded up to one token.
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        // 1000 letters = 215_000 thousandths.
        assert_eq!(estimate_tokens(&"x".repeat(1_000)), 215);
    }

    /// Review 3.2: the estimate is per character, so multibyte text is not
    /// inflated by its UTF-8 encoding.
    #[test]
    fn estimate_tokens_counts_characters_not_bytes() {
        // One accented letter is charged its own weight, not two bytes' worth.
        assert_eq!(estimate_tokens("ä"), 2);
        let german = "äöü".repeat(400); // 1200 chars, 2400 bytes
        assert_eq!(estimate_tokens(&german), 1260);
        assert_ne!(estimate_tokens(&german), 2400 / 4);
    }

    /// The point of the class weights: a single divisor is wrong in both
    /// directions, so each class has to be priced on its own.
    #[test]
    fn estimate_tokens_prices_hard_classes_above_letters() {
        let letters = estimate_tokens(&"a".repeat(100));
        let digits = estimate_tokens(&"1".repeat(100));
        let punctuation = estimate_tokens(&"|".repeat(100));
        let cjk = estimate_tokens(&"漢字".repeat(50));

        assert!(digits > letters, "digits must cost more than letters");
        assert!(
            punctuation > letters,
            "punctuation must cost more than letters"
        );
        // CJK: 100 ideographs at ~0.49 tokens each.
        assert_eq!(cjk, 49);
    }

    /// Whitespace is priced separately: a newline is its own token in most
    /// chat templates, while a space is absorbed into the next word.
    #[test]
    fn estimate_tokens_prices_newlines_above_spaces() {
        assert_eq!(estimate_tokens("\n"), 2);
        assert_eq!(estimate_tokens(&" ".repeat(100)), 12);
        assert!(estimate_tokens(&"\n".repeat(100)) > estimate_tokens(&" ".repeat(100)));
    }

    /// M11: the endpoint's profile must actually change the price, otherwise
    /// the configured knob is decoration.
    #[test]
    fn token_meter_prices_with_its_configured_profile() {
        let messages = vec![json!({"role": "user", "content": "x".repeat(1_000)})];
        let generic = TokenMeter::new(TokenProfile::Generic).messages(&messages);
        let conservative = TokenMeter::new(TokenProfile::Conservative).messages(&messages);
        assert!(
            conservative > generic,
            "the conservative profile must price higher: {generic} vs {conservative}"
        );
    }

    /// M11: an uncalibrated meter is the plain heuristic, so a server that
    /// never reports usage behaves exactly as before this change.
    #[test]
    fn token_meter_without_calibration_matches_the_plain_count() {
        let messages = vec![
            json!({"role": "system", "content": "you are ravyra"}),
            json!({"role": "user", "content": "hi"}),
        ];
        let meter = TokenMeter::new(TokenProfile::Generic);
        assert_eq!(meter.messages(&messages), count_tokens(&messages));
    }

    /// M11: once the server reports its own count twice, the meter trusts it.
    /// This is the whole point — the trigger must fire on the number the server
    /// means, not on the harness's guess.
    #[test]
    fn token_meter_follows_the_servers_reported_count() {
        let messages = vec![json!({"role": "user", "content": "x".repeat(1_000)})];
        let mut meter = TokenMeter::new(TokenProfile::Generic);
        let estimated = meter.messages(&messages);
        // One report seeds the correction but stays gated (MIN_SAMPLES), so the
        // count is untouched; the second report activates it.
        meter.observe(estimated, estimated * 2);
        assert_eq!(
            meter.messages(&messages),
            estimated,
            "a single report must not move the count"
        );
        meter.observe(estimated, estimated * 2);
        assert!(
            meter.messages(&messages) > estimated,
            "a server reporting more tokens must raise the estimate"
        );
    }

    /// Review 3.1: a real attachment is charged the vision constant, not the
    /// length of the `[image]` placeholder.
    #[test]
    fn image_attachments_are_charged_the_vision_constant() {
        let big_image = format!("data:image/png;base64,{}", "A".repeat(50_000));
        let with_image = json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "what is this?"},
                {"type": "image_url", "image_url": {"url": big_image}},
            ]
        });
        let text_only = json!({"role": "user", "content": "what is this?"});

        let counted = message_content_tokens(with_image.get("content"));
        let plain = message_content_tokens(text_only.get("content"));
        assert_eq!(counted, plain + IMAGE_TOKENS);
        assert!(counted > 1_000, "an image must not cost ~2 tokens");
    }

    /// Two images in one message are charged twice.
    #[test]
    fn each_image_attachment_is_charged_separately() {
        let url = format!("data:image/png;base64,{}", "B".repeat(50_000));
        let content = json!([
            {"type": "image_url", "image_url": {"url": url}},
            {"type": "image_url", "image_url": {"url": url}},
        ]);
        assert_eq!(message_content_tokens(Some(&content)), 2 * IMAGE_TOKENS);
    }

    /// A tiny placeholder data URL stays cheap — not every `image_url` is a
    /// full-resolution screenshot.
    #[test]
    fn tiny_image_placeholders_are_not_charged_the_vision_constant() {
        let content = json!([
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
        ]);
        assert_eq!(
            message_content_tokens(Some(&content)),
            estimate_tokens("[image]")
        );
    }

    /// A short HTTP URL is still a whole image in the model's window; a
    /// missing or malformed URL must not be treated as a tiny placeholder.
    #[test]
    fn non_inline_image_urls_are_charged_the_vision_constant() {
        for image in [
            json!({"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}),
            json!({"type": "image_url", "image_url": {}}),
            json!({"type": "image_url", "image_url": {"url": 7}}),
        ] {
            let content = json!([image]);
            assert_eq!(
                message_content_tokens(Some(&content)),
                IMAGE_TOKENS,
                "every real/unknown image costs a full image: {content}"
            );
        }
    }

    /// A PNG attachment is charged from its real pixel count. This is the
    /// overflow that killed a session: 26 attachments priced at the flat
    /// constant while the server measured ~4_246 tokens each.
    #[test]
    fn png_images_are_charged_from_their_pixel_count() {
        let url = format!("data:image/png;base64,{}", png_data_url_payload(664, 1024));
        let counted = image_tokens_from_url(&url);
        assert_eq!(counted, (664 * 1024) / PIXELS_PER_IMAGE_TOKEN);
        assert!(
            counted > IMAGE_TOKENS,
            "a tall image costs more than the flat constant: {counted}"
        );
    }

    /// Cost scales with area, so an icon and a screenshot are no longer priced
    /// identically — the flat constant priced them the same.
    #[test]
    fn image_cost_scales_with_area() {
        let icon = image_tokens_from_url(&format!(
            "data:image/png;base64,{}",
            png_data_url_payload(128, 128)
        ));
        let screenshot = image_tokens_from_url(&format!(
            "data:image/png;base64,{}",
            png_data_url_payload(1888, 1028)
        ));
        assert!(
            icon < screenshot,
            "area drives cost: {icon} vs {screenshot}"
        );
    }

    /// Tiny images stay cheap but never free; huge ones cannot make a single
    /// message look bigger than the whole window.
    #[test]
    fn image_cost_is_clamped_to_a_floor_and_a_ceiling() {
        let tiny = image_tokens_from_url(&format!(
            "data:image/png;base64,{}",
            png_data_url_payload(1, 1)
        ));
        assert_eq!(tiny, IMAGE_TOKENS_MIN);
        let huge = image_tokens_from_url(&format!(
            "data:image/png;base64,{}",
            png_data_url_payload(8_192, 8_192)
        ));
        assert_eq!(huge, IMAGE_TOKENS_MAX);
    }

    /// JPEG dimensions come from the start-of-frame marker, so a JPEG
    /// attachment is measured instead of falling back.
    #[test]
    fn jpeg_images_are_charged_from_their_pixel_count() {
        let url = format!("data:image/jpeg;base64,{}", jpeg_data_url_payload(800, 600));
        assert_eq!(
            image_tokens_from_url(&url),
            (800 * 600) / PIXELS_PER_IMAGE_TOKEN
        );
    }

    /// Unparseable and truncated payloads must never be cheaper than the flat
    /// constant: under-counting is what overflows the window.
    #[test]
    fn unmeasurable_images_never_cost_less_than_the_flat_constant() {
        let truncated: String = png_data_url_payload(64, 64).chars().take(8).collect();
        for url in [
            format!("data:image/png;base64,{truncated}"),
            "data:image/png;base64,not-base64!!".to_string(),
            "data:text/plain;base64,aGVsbG8=".to_string(),
        ] {
            assert!(
                image_tokens_from_url(&url) >= IMAGE_TOKENS,
                "{url} must fall back to the constant"
            );
        }
        // A remote URL has no pixels to read, so it takes the constant.
        assert_eq!(
            image_tokens_from_url("https://example.com/a.png"),
            IMAGE_TOKENS
        );
    }

    /// The summarizer must see the text of a vision turn. `as_str()` on an
    /// array of parts returned "", so every image turn was summarized as an
    /// empty message and its content vanished from the summary.
    #[test]
    fn summarizer_sees_the_text_of_image_turns() {
        let history = vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "look at this drawing"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ]
        })];
        let prompt = summarizer_prompt(&history, None, 2_048);
        assert!(
            prompt.contains("look at this drawing"),
            "image-turn text reaches the summarizer"
        );
        assert!(
            !prompt.contains("AAAA"),
            "raw base64 never reaches the summarizer"
        );
    }

    /// The fallback's STATE line must count the turns actually being
    /// summarised, not `history.len() - tail.len()` (which undercounted when
    /// the tail was longer than the pruned prefix).
    #[test]
    fn fallback_summary_counts_the_pruned_history() {
        let history = vec![
            json!({"role": "user", "content": "first task"}),
            json!({"role": "assistant", "content": "working"}),
            json!({"role": "user", "content": "continue"}),
        ];
        let summary = fallback_summary_text(&history, None);
        assert!(
            summary.contains("3 earlier turns were pruned"),
            "history length is the pruned count: {summary}"
        );
    }

    /// When the summarizer is unavailable, the mechanical fallback must still
    /// carry the sticky sections verbatim instead of writing "none carried".
    #[test]
    fn fallback_summary_carries_sticky_sections() {
        let history = vec![json!({"role": "user", "content": "new task"})];
        let sticky = concat!(
            "4. DECISIONS: keep the old design\n",
            "5. ERRORS & LESSONS: fmt failed once\n",
            "6. USER FACTS: terse answers\n",
        );
        let summary = fallback_summary_text(&history, Some(sticky));
        assert!(summary.contains("4. DECISIONS: keep the old design"));
        assert!(summary.contains("5. ERRORS & LESSONS: fmt failed once"));
        assert!(summary.contains("6. USER FACTS: terse answers"));
        assert!(check_summary_contract(&summary).is_ok());
    }

    /// Review 2.3: the fallback summary must not panic on a long multibyte
    /// first line — byte offset 117 lands mid-character in both cases here.
    #[test]
    fn fallback_summary_survives_long_multibyte_first_lines() {
        for line in [
            "ä".repeat(200),
            "漢".repeat(200),
            "a".repeat(200),
            "x".repeat(117),
            "x".repeat(118),
            "kurz".to_string(),
        ] {
            let history = vec![json!({"role": "user", "content": line})];
            let summary = fallback_summary_text(&history, None);
            assert!(check_summary_contract(&summary).is_ok(), "line of {line:?}");
        }
        // 118–120 chars used to be clipped without any truncation marker.
        let clipped =
            fallback_summary_text(&[json!({"role": "user", "content": "x".repeat(118)})], None);
        assert!(clipped.contains("..."), "clipped text is marked: {clipped}");
    }

    /// Review 2.4: two archives claimed in the same second get distinct names
    /// and each keeps its own content.
    #[test]
    fn archive_names_do_not_collide_within_one_second() {
        let dir = scratch_dir("archive-collision");
        let transcript = dir.join("session-x.jsonl");
        let first = vec![json!({"role": "user", "content": "first"})];
        let second = vec![json!({"role": "user", "content": "second"})];

        let path_a = archive_messages(&transcript, &first).unwrap();
        let path_b = archive_messages(&transcript, &second).unwrap();

        assert_ne!(path_a, path_b, "same-second archives must not share a name");
        assert_eq!(read_jsonl(&path_a)[0]["content"], json!("first"));
        assert_eq!(read_jsonl(&path_b)[0]["content"], json!("second"));
        std::fs::remove_dir_all(&dir).ok();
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

    /// Review Bug 2: the overload verdict is measured against T_hi — the line
    /// the message actually names — not T_lo. A normal compaction lands between
    /// the two, and must not be reported as structural overload.
    #[test]
    fn overload_is_measured_against_the_trigger_line_not_the_release_line() {
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        // Between T_lo and T_hi: usage grew, but the trigger is not re-armed.
        assert!(policy.release_lo < policy.trigger_hi);
        assert!(policy.overload_note(policy.trigger_hi - 1, 0).is_none());
        // At or above T_hi: the trigger would fire again, so warn.
        let note = policy
            .overload_note(policy.trigger_hi, 9_000)
            .expect("overloaded at T_hi");
        assert!(note.contains("T_hi"), "names the tested line: {note}");
        assert!(note.contains("fixed cost"), "reports fixed costs: {note}");
        assert!(note.contains("9000"), "names the fixed cost: {note}");
    }

    /// Review Bug 2, numeric: with a realistic system prompt (6–10k tokens)
    /// plus a full summary, a *normal* compaction of a 32k window lands above
    /// the old T_lo check — which is why the warning used to fire every time.
    #[test]
    fn realistic_system_prompt_does_not_trigger_a_false_overload_warning() {
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let system_prompt = 8_000;
        let summary = SUMMARY_BUDGET;
        // A tail that fills its own budget, plus the fixed costs.
        let used_after = policy.tail_budget + system_prompt + summary + 500;
        assert!(
            used_after > policy.release_lo,
            "the old T_lo check would have warned here"
        );
        assert!(
            used_after < policy.trigger_hi,
            "...but the session is still under the trigger line"
        );
        assert!(policy
            .overload_note(used_after, system_prompt + summary)
            .is_none());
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
        // Review Bug 4: the tombstone keeps the tool-result marker, so masked
        // messages are still recognised as tool results.
        for index in [1, 2] {
            let content = messages[index]["content"].as_str().unwrap();
            assert!(content.starts_with(TOOL_RESULT_PREFIX));
            assert!(is_tombstone(&messages[index]));
            assert!(is_tool_result(&messages[index]));
        }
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

    /// Review Bug 4: a tombstoned result must still be dropped from the front
    /// of the tail. Before, the mask replaced the `TOOL_RESULT: ` marker, so
    /// `is_tool_result` no longer saw it and the orphan survived the cut.
    #[test]
    fn tombstoned_tool_result_is_still_dropped_from_the_tail_front() {
        let big = "x".repeat(2_000);
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "assistant", "content": "call tool"}),
            tool_result_message(&big),
            json!({"role": "user", "content": "next question"}),
            json!({"role": "assistant", "content": "final"}),
        ];
        tombstone_stale_tool_results(&mut messages, 0);
        assert!(is_tombstone(&messages[2]));

        let budget = message_tokens(&messages[2])
            + message_tokens(&messages[3])
            + message_tokens(&messages[4]);
        let kept = truncate_to_tail(&messages, budget);
        assert!(
            !kept.iter().any(is_tool_result),
            "no orphaned (even tombstoned) tool result in the tail"
        );
        assert_eq!(kept.last().unwrap()["content"], "final");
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
        let broken = valid_summary().replace("9. NEXT STEP: run cargo test", "9. NEXT STEP:");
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
            section_text(&valid_summary(), 10, "OPEN QUESTIONS"),
            Some(" none")
        );
        assert_eq!(section_text(&valid_summary(), 2, "NOPE"), None);
    }

    #[test]
    fn sticky_extraction_carries_sections_4_to_8_verbatim() {
        let sticky = sticky_sections_from(&valid_summary()).unwrap();
        assert!(sticky.contains("4. DECISIONS: chose tombstones over deletion"));
        assert!(sticky.contains("5. ERRORS & LESSONS: fmt failed once, fixed"));
        assert!(sticky.contains("6. USER FACTS: user likes terse answers"));
        // The persona travels with the facts, so a voice
        // established early in a session is never paraphrased away.
        assert!(sticky.contains("7. VOICE:"));
        assert!(sticky.contains("8. SELF NOTES:"));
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
        assert!(prompt.contains("10. OPEN QUESTIONS ..."));
        // The persona sections are part of the contract, not an afterthought.
        assert!(prompt.contains("7. VOICE ..."));
        assert!(prompt.contains("8. SELF NOTES ..."));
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
        let dir = std::env::temp_dir().join(format!("ravyra-compact-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A conversation whose body far exceeds any tail budget: each turn is
    /// ~1k tokens, so `pairs` pairs total ~2·pairs k tokens (60k for 30).
    fn padded_conversation(pairs: usize) -> Vec<Value> {
        let mut messages = vec![json!({ "role": "system", "content": "you are ravyra" })];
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

    /// With no new turns to condense, compaction must carry the existing
    /// summary forward instead of paying for summarizer calls that only add
    /// tokens — and must not drop the only summary in the session.
    #[tokio::test]
    async fn pipeline_carries_the_previous_summary_when_there_is_no_new_history() {
        let dir = scratch_dir("carry-summary");
        let transcript = dir.join("session-x.jsonl");
        let old = format!("{SUMMARY_PREFIX}{}", valid_summary());
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": old.clone()}),
            json!({"role": "assistant", "content": "still working"}),
        ];
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let calls = std::cell::Cell::new(0usize);
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            |_prompt: String| {
                calls.set(calls.get() + 1);
                async { Ok(valid_summary()) }
            },
        )
        .await
        .unwrap();

        assert_eq!(calls.get(), 0, "no summarizer call without new history");
        assert!(outcome.note.contains("carried previous summary"));
        let summaries: Vec<&str> = messages
            .iter()
            .filter_map(|m| m["content"].as_str())
            .filter(|c| c.starts_with(SUMMARY_PREFIX))
            .collect();
        assert_eq!(summaries.len(), 1, "exactly one summary survives");
        assert_eq!(summaries[0], old);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A journal write is observability, not part of the compaction contract.
    /// Failing it after the session was rewritten must not surface as
    /// "compaction skipped" and must not undo the rewrite.
    #[tokio::test]
    async fn journal_write_failure_does_not_undo_compaction() {
        let dir = scratch_dir("journal-fail");
        let transcript = dir.join("session-x.jsonl");
        std::fs::create_dir_all(dir.join("compactions.jsonl")).unwrap();
        let mut messages = padded_conversation(30);
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            |_prompt: String| async { Ok(valid_summary()) },
        )
        .await
        .expect("journal failure is logged, not fatal");

        assert!(outcome.tokens_freed > 0);
        assert!(
            messages.iter().any(is_summary_message),
            "the rewritten session survives a journal failure"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// M8: compaction used to rewrite only the in-memory message list, so a
    /// restore re-loaded the superseded history and paid for another summarizer
    /// round. The checkpoint appended to the transcript must carry exactly the
    /// compacted context, and the raw pre-compaction lines must stay for audit.
    #[tokio::test]
    async fn compaction_checkpoints_the_compacted_context_into_the_transcript() {
        let dir = scratch_dir("checkpoint");
        let transcript = dir.join("session-x.jsonl");
        let mut raw = padded_conversation(30);
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut raw,
            },
            &policy,
            |_prompt: String| async { Ok(valid_summary()) },
        )
        .await
        .unwrap();

        let records = read_jsonl(&transcript);
        let checkpoints: Vec<&Value> = records
            .iter()
            .filter(|record| record["type"].as_str() == Some(crate::session::CHECKPOINT_TYPE))
            .collect();
        assert_eq!(
            checkpoints.len(),
            1,
            "exactly one checkpoint per compaction"
        );
        let checkpoint = checkpoints[0];
        let stored = checkpoint["messages"]
            .as_array()
            .expect("checkpoint messages");
        assert_eq!(
            stored.len(),
            raw.len(),
            "the checkpoint is the compacted context"
        );
        assert_eq!(stored[0]["role"], json!("system"));
        assert!(stored.iter().any(is_summary_message));
        assert_eq!(checkpoint["tokens_freed"], json!(outcome.tokens_freed));
        // The archive still holds the full pre-compaction state (R5).
        let archive = read_jsonl(Path::new(checkpoint["archive"].as_str().unwrap()));
        assert_eq!(archive.len(), 61);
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

    /// Review Bug 3: tool results are also `role: "user"`, so the fallback
    /// summary must skip them (and tombstones) when it looks for the objective.
    /// Otherwise the most important section becomes a tool dump exactly when
    /// the summarizer is down.
    #[test]
    fn fallback_objective_skips_tool_results_and_tombstones() {
        let mut history = vec![
            tool_result_message(&"x".repeat(2_000)),
            json!({"role": "assistant", "content": "running the tool"}),
            json!({"role": "user", "content": "TOOL_RESULT: [pruned 900 tokens: ok:true]"}),
            json!({"role": "user", "content": format!("{SUMMARY_PREFIX}1. OBJECTIVE: old")}),
            json!({"role": "assistant", "content": "noted"}),
            json!({"role": "user", "content": "the real task: fix the build"}),
        ];
        tombstone_stale_tool_results(&mut history, 0);
        let summary = fallback_summary_text(&history, None);
        assert!(
            summary.contains("1. OBJECTIVE: the real task: fix the build"),
            "objective is the first real user turn: {summary}"
        );
        assert!(!summary.contains("[pruned"), "no tombstone text: {summary}");
        assert!(!summary.contains("TOOL_RESULT"), "no tool dump: {summary}");
        assert!(check_summary_contract(&summary).is_ok());
    }

    /// With nothing but tool results in range, the objective stays `(unknown)`
    /// rather than inventing one from a tool dump.
    #[test]
    fn fallback_objective_is_unknown_when_only_tool_results_exist() {
        let history = vec![tool_result_message(&"x".repeat(2_000))];
        let summary = fallback_summary_text(&history, None);
        assert!(summary.contains("1. OBJECTIVE: (unknown)"), "{summary}");
    }

    /// Review Bug 6: a previous summary inside the tail must not survive next
    /// to the new one — two overlapping `[CONTEXT SUMMARY]` blocks make the
    /// model work out which is current.
    #[tokio::test]
    async fn pipeline_drops_the_previous_summary_from_the_tail() {
        let dir = scratch_dir("dup-summary");
        let transcript = dir.join("session-x.jsonl");
        let mut messages = padded_conversation(30);
        // An old summary sitting inside the tail budget (i.e. near the end).
        let old = format!("{SUMMARY_PREFIX}1. OBJECTIVE: stale old summary\n");
        messages.insert(
            messages.len() - 2,
            json!({ "role": "user", "content": old }),
        );
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let summary = valid_summary();
        compact_session(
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

        let summaries: Vec<&Value> = messages
            .iter()
            .filter(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|content| content.starts_with(SUMMARY_PREFIX))
            })
            .collect();
        assert_eq!(
            summaries.len(),
            1,
            "exactly one summary message survives: {:?}",
            summaries.len()
        );
        assert!(
            !messages.iter().any(|m| m["content"]
                .as_str()
                .is_some_and(|c| c.contains("stale old summary"))),
            "the stale summary is gone"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A summary is injected as a user message. If the verbatim tail also
    /// starts with a user turn, merge them so the model never sees two
    /// consecutive user messages after compaction.
    #[test]
    fn compaction_merges_the_summary_into_a_user_starting_tail() {
        let system = vec![json!({"role": "system", "content": "sys"})];
        let tail = vec![
            json!({"role": "user", "content": "new question"}),
            json!({"role": "assistant", "content": "answer"}),
        ];
        let compacted = apply_compacted_messages(system, Some(valid_summary()), tail);
        let roles: Vec<&str> = compacted
            .iter()
            .map(|m| m["role"].as_str().unwrap_or("?"))
            .collect();
        assert_eq!(roles, ["system", "user", "assistant"]);
        let merged = compacted[1]["content"].as_str().unwrap();
        assert!(
            merged.starts_with(SUMMARY_PREFIX),
            "summary stays detectable"
        );
        assert!(merged.contains("new question"), "tail turn is preserved");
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
