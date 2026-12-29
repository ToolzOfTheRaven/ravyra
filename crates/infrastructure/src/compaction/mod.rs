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
use serde_json::{Value, json};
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

// The wire markers are owned by `ravyra_domain::message`. One owner, so the
// domain's `Message` predicates and this module's `[Value]` predicates cannot
// drift apart and mask a result the other side no longer recognises — which is
// exactly how `truncate_to_tail` used to lose the "tail never starts with an
// orphaned tool result" invariant (Review Bug 4).
pub use ravyra_domain::message::{TOMBSTONE_PREFIX, TOOL_RESULT_PREFIX};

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

// The summary contract is owned by `ravyra_domain::compaction`, and every rule
// below delegates to it. Two owners of one contract is how the anchored-summary
// invariants drift apart silently, and the contract is the most
// behavior-loaded invariant in this harness. What stays in this module is only
// the `[Value]`-shaped JSON boundary: reading and writing wire messages.
pub use ravyra_domain::compaction::{
    SUMMARY_SECTIONS, check_summary_contract, sticky_sections_from,
};
use ravyra_domain::compaction::{section_number, section_text};

/// Build the summarizer call (doc §5.7) for wire-shaped history.
///
/// The instruction text, the section template and the sticky list are the
/// contract and live in `ravyra_domain::compaction`; this wrapper owns only the
/// `[Value]`-to-text rendering of the turns, which is the JSON boundary. Keeping
/// the template here as well is how the two copies of the contract drift.
pub fn summarizer_prompt(history: &[Value], sticky: Option<&str>, summary_budget: usize) -> String {
    ravyra_domain::compaction::summarizer_prompt_from_turns(
        &render_history(history),
        sticky,
        summary_budget,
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
                        note = format!(
                            "fallback after summary failure ({first}; retry: {second}), {tombstone_note}"
                        );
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
/// to find sticky sections; never shown raw to the user in the TUI). Owned by
/// `ravyra_domain::message`, re-exported so the two `is_summary` predicates
/// cannot disagree about what marks a summary.
pub use ravyra_domain::message::SUMMARY_PREFIX;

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
    let lines = messages
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<String>, _>>()
        .context("serializing pre-compaction messages")?;
    archive_lines(transcript_path, &lines)
}

/// Claim a unique archive path next to `transcript_path` and write already
/// serialized message lines into it. Shared by the legacy pipeline and the
/// [`crate::adapters::JsonlCompactionArchive`] port adapter so the archive
/// naming and exclusive-creation policy has a single owner.
pub(crate) fn archive_lines(transcript_path: &Path, lines: &[String]) -> anyhow::Result<PathBuf> {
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
                });
            }
        };
        for line in lines {
            file.write_all(line.as_bytes())
                .with_context(|| format!("writing archive message in {}", candidate.display()))?;
            file.write_all(b"\n")
                .with_context(|| format!("writing archive newline in {}", candidate.display()))?;
        }
        return Ok(candidate);
    }
}

/// Journal one compaction event (doc R6) to `<home>/sessions/compactions.jsonl`.
fn journal_event(
    transcript_path: &Path,
    archive_path: &Path,
    tokens_freed: usize,
    llm_summary: bool,
    note: &str,
) -> anyhow::Result<()> {
    let dir = transcript_path.parent().unwrap_or(Path::new("."));
    journal_compaction(dir, archive_path, tokens_freed, llm_summary, note)
}

/// Write the compaction-journal record into `dir`. Shared by the legacy
/// pipeline and the port adapter so both write the same schema.
pub(crate) fn journal_compaction(
    dir: &Path,
    archive_path: &Path,
    tokens_freed: usize,
    llm_summary: bool,
    note: &str,
) -> anyhow::Result<()> {
    journal_record(
        dir,
        json!({
            "at": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            "archive": archive_path.display().to_string(),
            "tokens_freed": tokens_freed,
            "llm_summary": llm_summary,
            "note": note,
        }),
    )
}

fn journal_record(dir: &Path, record: Value) -> anyhow::Result<()> {
    use std::io::Write;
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
mod tests;
