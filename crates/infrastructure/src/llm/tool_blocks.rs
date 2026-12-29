//! Text protocol for harness tool calls embedded in model replies.
//!
//! The model emits fenced JSON or tag-style blocks as plain text; these
//! helpers extract, salvage, strip, and summarize them without native
//! function calling.

use serde_json::{Value, json};

/// The fence that opens a harness tool-call block.
const TOOL_FENCE: &str = "```tool";
/// Tag-style block markers some chat templates emit instead of the fence:
/// `<function=name><parameter=key>value</parameter>...</function>`.
const TAG_OPEN: &str = "<function=";
const TAG_CLOSE: &str = "</function>";
const PARAM_OPEN: &str = "<parameter=";
const PARAM_CLOSE: &str = "</parameter>";
/// Chat-template wrapper that encloses a tool call: `<tool_call>…`.
/// Some templates put the call inside as a `<function=…>` tag, others as a
/// raw JSON object; both shapes are recognised.
pub const WRAPPER_OPEN: &str = "<tool_call>";
pub const WRAPPER_CLOSE: &str = "</tool_call>";

/// The tool-call block formats the model may emit.
#[derive(Clone, Copy, PartialEq)]
enum ToolBlockKind {
    Fence,
    Tag,
    Wrapper,
}

impl ToolBlockKind {
    /// Text that opens a block of this kind.
    fn marker(self) -> &'static str {
        match self {
            Self::Fence => TOOL_FENCE,
            Self::Tag => TAG_OPEN,
            Self::Wrapper => WRAPPER_OPEN,
        }
    }

    /// Text that closes a block of this kind.
    fn closer(self) -> &'static str {
        match self {
            Self::Fence => "```",
            Self::Tag => TAG_CLOSE,
            Self::Wrapper => WRAPPER_CLOSE,
        }
    }
}

/// Locate the earliest tool-call block in `content`: its byte offset and
/// format. `None` when the text holds no block opening.
fn locate_tool_block(content: &str) -> Option<(usize, ToolBlockKind)> {
    let candidates = [
        content
            .find(TOOL_FENCE)
            .map(|pos| (pos, ToolBlockKind::Fence)),
        content.find(TAG_OPEN).map(|pos| (pos, ToolBlockKind::Tag)),
        content
            .find(WRAPPER_OPEN)
            .map(|pos| (pos, ToolBlockKind::Wrapper)),
    ];
    candidates.into_iter().flatten().min_by_key(|(pos, _)| *pos)
}

/// Byte offset in `after_marker` (the text right after a block's opening
/// marker) where a block of `kind` ends — just past its closer — or `None`
/// when the block never closes. For fence blocks the closer is searched only
/// after the end of the balanced JSON object, so literal ``` fences inside
/// string values (e.g. markdown file content) do not end the block early.
fn block_body_end(after_marker: &str, kind: ToolBlockKind) -> Option<usize> {
    let closer = kind.closer();
    let search_from = match kind {
        ToolBlockKind::Fence => json_object_span(after_marker)
            .map(|(_, end)| end + 1)
            .unwrap_or(0),
        _ => 0,
    };
    after_marker[search_from..]
        .find(closer)
        .map(|rel| search_from + rel + closer.len())
}

/// Remove every tool-call block (fence or tag style, closed or still
/// streaming), keeping only visible prose. An unclosed block at the end is
/// dropped entirely so partial payloads never reach the transcript.
pub fn text_without_tool_call(content: &str) -> String {
    let mut result = String::new();
    let mut rest = content;
    while let Some((start, kind)) = locate_tool_block(rest) {
        result.push_str(&rest[..start]);
        let after_marker = &rest[start + kind.marker().len()..];
        rest = match block_body_end(after_marker, kind) {
            Some(end) => &after_marker[end..],
            None => "",
        };
    }
    result.push_str(rest);
    result.trim().to_string()
}

/// Strip `<thinking>...</thinking>` blocks from model output.
pub fn text_without_thinking(content: &str) -> String {
    let mut result = String::new();
    let mut rest = content;
    const OPEN: &str = "<thinking>";
    const CLOSE: &str = "</thinking>";
    while let Some(start) = rest.to_ascii_lowercase().find(OPEN) {
        result.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len()..];
        if let Some(end) = after.to_ascii_lowercase().find(CLOSE) {
            rest = &after[end + CLOSE.len()..];
        } else {
            // Unclosed thinking block at the tail: drop it.
            rest = "";
            break;
        }
    }
    result.push_str(rest);
    result.trim().to_string()
}

/// Concatenate every complete `<thinking>...</thinking>` block in `content`.
///
/// The read side of [`text_without_thinking`]: the stream folder guarantees
/// the canonical `<thinking>` spelling, and adapters that must hand reasoning
/// to the application as a typed field use this instead of stripping it.
/// Unclosed trailing blocks are ignored, mirroring the stripper.
pub fn thinking_content(content: &str) -> Option<String> {
    const OPEN: &str = "<thinking>";
    const CLOSE: &str = "</thinking>";
    let mut blocks = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.to_ascii_lowercase().find(OPEN) {
        let after_open = &rest[start + OPEN.len()..];
        let Some(end) = after_open.to_ascii_lowercase().find(CLOSE) else {
            break;
        };
        let block = after_open[..end].trim();
        if !block.is_empty() {
            blocks.push(block.to_string());
        }
        rest = &after_open[end + CLOSE.len()..];
    }
    if blocks.is_empty() {
        None
    } else {
        Some(blocks.join("\n\n"))
    }
}

/// Final user-visible answer text: no tool-call blocks, no thinking blocks.
pub fn visible_reply(content: &str) -> String {
    text_without_thinking(&text_without_tool_call(content))
}

/// A tool call as far as the live stream has revealed it.
pub struct LiveToolCall {
    /// Tool name, or `"?"` while not yet parseable.
    pub tool: String,
    /// One-line, truncated view of the arguments received so far.
    pub args_preview: String,
}

/// True when the text contains any tool-call block marker (closed or not).
pub fn has_tool_block(content: &str) -> bool {
    locate_tool_block(content).is_some()
}

/// Number of tool-call block markers in `content`, closed or not.
///
/// The transport adapter uses this to report how many blocks failed to yield a
/// valid call, so the application's unparsable-block ceiling can distinguish a
/// single bad block from a stream of them.
pub fn count_tool_blocks(content: &str) -> usize {
    let mut count = 0;
    let mut rest = content;
    while let Some((start, kind)) = locate_tool_block(rest) {
        count += 1;
        let after_marker = &rest[start + kind.marker().len()..];
        rest = match block_body_end(after_marker, kind) {
            Some(end) => &after_marker[end..],
            None => "",
        };
    }
    count
}

/// Split streaming text into prose (tool blocks removed) and the body of the
/// first tool block — partial while still streaming, complete once the block
/// closed. Returns `(prose, Some(body))` when a block is present. Tag-style
/// bodies keep their `<function=name>` header so the live card can name the
/// tool; fence bodies start after the opening fence.
pub fn split_tool_block(content: &str) -> (String, Option<String>) {
    let Some((start, kind)) = locate_tool_block(content) else {
        return (content.to_string(), None);
    };
    let body_start = match kind {
        ToolBlockKind::Fence => start + TOOL_FENCE.len(),
        ToolBlockKind::Tag => start,
        // The wrapper is a container, not a header: the body is whatever
        // sits between the wrapper tags (an inner function tag or raw JSON).
        ToolBlockKind::Wrapper => start + WRAPPER_OPEN.len(),
    };
    let after_marker = &content[body_start..];
    let (body, tail) = match block_body_end(after_marker, kind) {
        Some(end) => (
            &after_marker[..end - kind.closer().len()],
            &after_marker[end..],
        ),
        None => (after_marker, ""),
    };
    // A later block in the same message keeps streaming; strip it too.
    let prose = text_without_tool_call(&format!("{}{}", &content[..start], tail));
    (prose, Some(body.trim().to_string()))
}

/// Best-effort view of a (possibly partial) tool-block body: the tool name
/// and a one-line argument preview for the live card template.
pub fn salvage_live_tool_call(body: &str) -> LiveToolCall {
    if let Some(tag_body) = body.strip_prefix(TAG_OPEN) {
        return salvage_tag_tool_call(tag_body);
    }
    if let Ok(value) = serde_json::from_str::<Value>(body.trim()) {
        let tool = value
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let args_preview = tool_args_summary(&tool, &pairs_from_value(&value));
        return LiveToolCall { tool, args_preview };
    }
    let tool = salvage_tool_name(body);
    let pairs = salvage_partial_args(body);
    if pairs.is_empty() {
        // No complete pair yet: show a bounded raw view so the user sees
        // something is arriving instead of an empty card.
        return LiveToolCall {
            tool,
            args_preview: one_line_truncated(body.trim(), 72),
        };
    }
    let args_preview = tool_args_summary(&tool, &pairs);
    LiveToolCall { tool, args_preview }
}

/// Recover complete `"key": value` pairs from a partial JSON object body.
/// A pair counts only when both key and value are fully received; a trailing
/// half-written pair is ignored so the live preview never shows half a string.
fn salvage_partial_args(body: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut rest = body;
    while let Some(key_start) = rest.find('\"') {
        let (key, after_key) = match json_string(&rest[key_start..]) {
            Some((key, after)) => (key, after),
            None => break, // unterminated key: nothing more is complete
        };
        rest = after_key.trim_start();
        let Some(value_start) = rest.strip_prefix(':') else {
            break;
        };
        let value = value_start.trim_start();
        let (text, after_value) = match json_string(value) {
            Some((text, after)) => (text, after),
            // Non-string values (number/bool/null/object) run to the next
            // top-level comma or closing brace.
            None => match value.find([',', '}']) {
                Some(end) => (value[..end].trim().to_string(), &value[end..]),
                None => break,
            },
        };
        if key != "tool" {
            pairs.push((key, text));
        }
        rest = after_value;
    }
    pairs
}

/// Read one quoted JSON string from the front of `text` (the opening quote
/// is part of `text`), honouring backslash escapes. `None` if `text` does
/// not start with a quote or the string never closes.
fn json_string(text: &str) -> Option<(String, &str)> {
    let rest = text.strip_prefix('\"')?;
    let mut unescaped = String::new();
    let mut prev_was_backslash = false;
    for (idx, ch) in rest.char_indices() {
        if prev_was_backslash {
            prev_was_backslash = false;
            unescaped.push(ch);
            continue;
        }
        match ch {
            '\\' => prev_was_backslash = true,
            '\"' => return Some((unescaped, &rest[idx + 1..])),
            _ => unescaped.push(ch),
        }
    }
    None
}

/// Live view of a partial tag-style body (the `<function=` header is already
/// stripped): the tool name plus every fully-received parameter. Two body
/// shapes are understood: `<parameter=key>value</parameter>` pairs and a raw
/// JSON object (the Qwen wrapper style, whose header name is often the
/// generic `tool` — then the JSON's own `tool` name wins).
fn salvage_tag_tool_call(body: &str) -> LiveToolCall {
    let mut tool = match body.find('>') {
        Some(end) => body[..end].trim().to_string(),
        None => "?".to_string(),
    };
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut rest = body;
    while let Some(open) = rest.find(PARAM_OPEN) {
        rest = &rest[open + PARAM_OPEN.len()..];
        let Some(key_end) = rest.find('>') else { break };
        let key = rest[..key_end].trim();
        rest = &rest[key_end + 1..];
        let Some(close) = rest.find(PARAM_CLOSE) else {
            break;
        };
        pairs.push((key.to_string(), rest[..close].trim().to_string()));
        rest = &rest[close + PARAM_CLOSE.len()..];
    }
    if pairs.is_empty() {
        // No parameter tags: try a raw-JSON body instead, complete or partial.
        if let Some(json_start) = body.find('{') {
            let json_tail = &body[json_start..];
            if let Some(object) = json_object_in(json_tail)
                && let Ok(value) = serde_json::from_str::<Value>(object)
            {
                if let Some(name) = value.get("tool").and_then(Value::as_str) {
                    tool = name.to_string();
                }
                pairs = pairs_from_value(&value);
            }
            if pairs.is_empty() {
                let salvaged_tool = salvage_tool_name(json_tail);
                if salvaged_tool != "?" {
                    tool = salvaged_tool;
                }
                pairs = salvage_partial_args(json_tail);
            }
        }
    }
    let args_preview = if pairs.is_empty() {
        one_line_truncated(body.trim(), 72)
    } else {
        tool_args_summary(&tool, &pairs)
    };
    LiveToolCall { tool, args_preview }
}

/// Pull `"tool": "name"` out of partial JSON without a full parse.
fn salvage_tool_name(body: &str) -> String {
    let Some(key_pos) = body.find("\"tool\"") else {
        return "?".to_string();
    };
    let after_key = &body[key_pos + 6..];
    let Some(open_rel) = after_key.find('\"') else {
        return "?".to_string();
    };
    let quoted = &after_key[open_rel + 1..];
    let close = quoted.find('\"').unwrap_or(quoted.len());
    quoted[..close].to_string()
}

/// One-line argument summary for a tool card, shared by the live streaming
/// card and the finished card. `write`/`edit` carry file bodies, so their
/// card shows only the target path plus a size receipt for the hidden
/// payload — the transcript never dumps file content into the chat.
/// Every other tool keeps truncated `key=value` pairs.
pub fn tool_args_summary(tool: &str, pairs: &[(String, String)]) -> String {
    let find = |key: &str| {
        pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    };
    match tool {
        "write" => match (find("file_path"), find("content")) {
            (Some(path), Some(content)) => format!("{path} · {}", human_size(content.len())),
            (Some(path), None) => path.to_string(),
            (None, _) => "?".to_string(),
        },
        "edit" => find("file_path").unwrap_or("?").to_string(),
        _ => {
            let rendered: Vec<String> = pairs
                .iter()
                .map(|(key, value)| format!("{key}={}", one_line_truncated(value, 48)))
                .collect();
            one_line_truncated(&rendered.join(", "), 120)
        }
    }
}

/// Argument summary straight from a complete tool-call JSON object.
pub fn tool_args_summary_of(call: &Value) -> String {
    let tool = call.get("tool").and_then(Value::as_str).unwrap_or("?");
    tool_args_summary(tool, &pairs_from_value(call))
}

/// Stringified `key=value` pairs of a tool-call JSON object, minus the
/// `tool` key itself.
fn pairs_from_value(value: &Value) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    if let Some(object) = value.as_object() {
        for (key, val) in object {
            if key == "tool" {
                continue;
            }
            let text = match val {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            pairs.push((key.clone(), text));
        }
    }
    pairs
}

/// Human-readable byte size for the card receipt (`12.4 KB`).
pub fn human_size(bytes: usize) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Collapse to one line and truncate with an ellipsis past `max` chars.
fn one_line_truncated(text: &str, max: usize) -> String {
    let collapsed = text.replace('\n', " ");
    if collapsed.chars().count() <= max {
        return collapsed;
    }
    let preview: String = collapsed.chars().take(max.saturating_sub(1)).collect();
    format!("{preview}…")
}

/// Pull the first tool-call block out of the model output, in any of the
/// three formats the model may emit: a ```tool {...}``` JSON fence
/// (preferred), a `<function=name>…</function>` tag block, or a
/// `<tool_call>{…} wrapper around a raw JSON object. All failing (or only partial
/// blocks present) yields `None`.
pub fn extract_tool_calls(content: &str) -> Vec<Value> {
    let mut calls = Vec::new();
    // Scan every fence, not just the first: prose may quote an example tool
    // block before the real call, and a quoted example is usually not a valid
    // call. The first fence that parses into a real call wins.
    let mut from = 0usize;
    while let Some(found) = content[from..].find(TOOL_FENCE) {
        let body = &content[from + found + TOOL_FENCE.len()..];
        let after_marker = from + found + TOOL_FENCE.len();
        let Some(closer) = body.find("```") else {
            break;
        };
        from = after_marker + closer;
        // Prefer the balanced-object scan: the JSON string values may contain
        // literal ``` fences (writing markdown files), which would otherwise
        // truncate the block at the first inner fence.
        if let Some(object) = json_object_in(body)
            && let Some(value) = parse_lenient_json(object)
            && is_tool_call(&value)
        {
            calls.push(value);
            continue;
        }
        // Fallback for bodies without a closed object: strict region up to the
        // next fence (covers trailing text between object and closer).
        if let Some(value) = parse_lenient_json(body[..closer].trim())
            && is_tool_call(&value)
        {
            calls.push(value);
        }
    }
    // Tag and wrapper styles are fallbacks for models that do not use fences.
    // Both scan every block: a model that emits two of them in one message
    // means two calls, and taking only the first silently drops work it asked
    // for — which is exactly what a batch is made of.
    if calls.is_empty() {
        let mut fallback = extract_tag_tool_calls(content);
        if fallback.is_empty() {
            fallback = extract_wrapper_tool_calls(content);
        }
        // Same rule the fence scan uses: a batch of tag blocks may quote an
        // example before the real call, and an example naming a tool that does
        // not exist is prose. Drop those when a real one is present — but keep
        // every block when nothing is known, so an unknown name still dispatches
        // and reports itself rather than vanishing without a word.
        if fallback.iter().any(is_tool_call) {
            fallback.retain(is_tool_call);
        }
        calls.extend(fallback);
    }
    calls
}

/// The first tool call the turn contains, or `None`.
pub fn extract_tool_call(content: &str) -> Option<Value> {
    extract_tool_calls(content).into_iter().next()
}

/// True when a parsed value names a tool this harness actually implements, so
/// a quoted example fence in prose is skipped instead of failing the whole
/// turn. Checking the *name* against the registry — not merely that a `tool`
/// key exists — is what lets the real call further down win: an example
/// quoting a made-up name is prose, not a call.
fn is_tool_call(value: &Value) -> bool {
    value
        .get("tool")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.is_empty() && crate::tools::is_known_tool(name))
}

/// Why a tool block that [`has_tool_block`] located still produced no call.
///
/// The two predicates are allowed to disagree, and that gap is where the old
/// retry note was useless. `has_tool_block` asks whether a block *marker* is
/// present; [`extract_tool_call`] asks whether a block *parses into a known
/// tool*. Telling the model "resend a valid tool block" cannot help when the
/// JSON was valid and only the tool name was unknown — so it resent the same
/// block, spent the retry budget, and tripped the loop guard it was meant to
/// avoid. Naming the actual failure makes recovery one step.
pub fn unparsable_tool_block_reason(content: &str) -> String {
    // Mirror `extract_tool_call`'s scan order so the diagnosis describes the
    // block that actually failed rather than a different one.
    let mut from = 0usize;
    let mut unclosed_fence = false;
    // A parse complaint is the fallback, never the answer: a nameable rejection
    // (wrong tool, missing field) is the more actionable of the two, and an
    // unparseable earlier block must not mask it.
    let mut parse_failure: Option<String> = None;
    while let Some(found) = content[from..].find(TOOL_FENCE) {
        let body_start = from + found + TOOL_FENCE.len();
        let body = &content[body_start..];
        let Some(closer) = body.find("```") else {
            unclosed_fence = true;
            break;
        };
        from = body_start + closer;
        let object = json_object_in(body).unwrap_or(body[..closer].trim());
        let Some(value) = parse_lenient_json(object) else {
            parse_failure = Some(format!(
                "the JSON inside the tool block did not parse: {}",
                one_line_truncated(object.trim(), 160)
            ));
            continue;
        };
        // A value passing `is_tool_call` would have been returned by
        // `extract_tool_call`, so reaching here means it was rejected for a
        // nameable reason.
        if let Some(reason) = rejected_tool_call_reason(&value) {
            return reason;
        }
    }
    if let Some(reason) = parse_failure {
        return reason;
    }
    if unclosed_fence {
        return "the ```tool block was never closed — it was cut off mid-write, so its arguments are truncated".to_string();
    }
    // Tag or wrapper style: a marker is present but never yielded a call.
    "the tool block was incomplete — resend the whole call as one complete ```tool {\"tool\": \"…\", …} block".to_string()
}

/// The nameable reason a parsed tool-call object was rejected, or `None` when
/// [`is_tool_call`] would have accepted it.
pub fn rejected_tool_call_reason(value: &Value) -> Option<String> {
    match value.get("tool").and_then(Value::as_str) {
        None => Some(
            "the tool block has no \"tool\" field — the JSON must name the tool, \
             e.g. {\"tool\": \"bash\", \"command\": \"ls\"}"
                .to_string(),
        ),
        Some(name) if name.trim().is_empty() => {
            Some("the tool block's \"tool\" field is empty".to_string())
        }
        // The registry gate `extract_tool_call` itself uses. Without this arm the
        // diagnosis contradicts the extractor and calls a working `bash` broken.
        Some(name) if crate::tools::is_known_tool(name) => None,
        Some(name) => Some(format!(
            "there is no tool named '{name}'. Available tools: {}.{}",
            crate::tools::available_tools_line(),
            crate::tools::near_miss_hint(name)
        )),
    }
}

/// Parse JSON tolerating raw control characters (literal newlines/tabs) inside
/// string values — a common model deviation when embedding multi-line file
/// content. Strict parse first; on failure, escape the raw control bytes and
/// retry. `None` only when the text is genuinely not a JSON object.
fn parse_lenient_json(text: &str) -> Option<Value> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Some(value);
    }
    let repaired = escape_control_chars_in_strings(text);
    serde_json::from_str::<Value>(&repaired).ok()
}

/// Rewrite raw control characters (bytes < 0x20) inside JSON string literals
/// as their escape sequences, leaving everything outside strings untouched.
fn escape_control_chars_in_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            out.push(ch);
            continue;
        }
        match ch {
            '\\' if in_string => {
                escaped = true;
                out.push(ch);
            }
            '"' => {
                in_string = !in_string;
                out.push(ch);
            }
            c if in_string && (c as u32) < 0x20 => {
                for byte in escape_replacement(c).as_bytes() {
                    out.push(*byte as char);
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// JSON escape text for one raw control character.
fn escape_replacement(c: char) -> String {
    match c {
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        other => format!("\\u{:04x}", other as u32),
    }
}

/// Parse a complete tag-style block into the harness tool-call JSON shape.
/// Fail-closed: no block, no closing tag or a missing name yields `None`.
/// Malformed inner parameters are skipped, not fatal — the tool call itself
/// is still recoverable. Two body shapes are understood: `<parameter=key>`
/// pairs and a raw JSON object (some templates wrap the JSON in a generic
/// `<function=tool>` tag, in which case the object's own `tool` name wins).
fn extract_tag_tool_calls(content: &str) -> Vec<Value> {
    let mut calls = Vec::new();
    let mut from = 0usize;
    while let Some(found) = content[from..].find(TAG_OPEN) {
        let after_marker = from + found + TAG_OPEN.len();
        let Some(name_end) = content[after_marker..].find('>') else {
            break;
        };
        let name = content[after_marker..after_marker + name_end].trim();
        let after_name = after_marker + name_end + 1;
        let Some(close) = content[after_name..].find(TAG_CLOSE) else {
            break;
        };
        let inner = &content[after_name..after_name + close];
        from = after_name + close + TAG_CLOSE.len();
        if name.is_empty() {
            continue;
        }
        if inner.contains(PARAM_OPEN) {
            calls.push(call_from_tag_parameters(name, inner));
            continue;
        }
        // Raw-JSON body: the object may carry the real tool name itself.
        if let Some(object) = json_object_in(inner)
            && let Some(mut value) = parse_lenient_json(object)
        {
            if value.get("tool").and_then(Value::as_str).is_none() {
                value["tool"] = json!(name);
            }
            calls.push(value);
            continue;
        }
        // Neither body style parseable: the name alone still dispatches, so the
        // tool itself reports the missing arguments (errors are prompts).
        calls.push(json!({"tool": name}));
    }
    calls
}

/// Assemble the tool-call JSON from a `<parameter=key>value</parameter>`
/// body. A malformed parameter ends the loop; the call survives it.
fn call_from_tag_parameters(name: &str, inner: &str) -> Value {
    let mut call = json!({"tool": name});
    let mut rest = inner;
    while let Some(open) = rest.find(PARAM_OPEN) {
        rest = &rest[open + PARAM_OPEN.len()..];
        let Some(key_end) = rest.find('>') else { break };
        let key = rest[..key_end].trim();
        rest = &rest[key_end + 1..];
        let Some(param_close) = rest.find(PARAM_CLOSE) else {
            break;
        };
        if !key.is_empty() {
            call[key] = json!(rest[..param_close].trim());
        }
        rest = &rest[param_close + PARAM_CLOSE.len()..];
    }
    call
}

/// Parse a `<tool_call>{…}  wrapper whose body is a raw JSON object
/// (no inner `<function=` tag — that shape is handled by
/// [`extract_tag_tool_calls`], which runs first). Fail-closed: a body without
/// a parseable object carrying a `tool` name is skipped.
fn extract_wrapper_tool_calls(content: &str) -> Vec<Value> {
    let mut calls = Vec::new();
    let mut from = 0usize;
    while let Some(found) = content[from..].find(WRAPPER_OPEN) {
        let after_open = from + found + WRAPPER_OPEN.len();
        let Some(end) = content[after_open..].find(WRAPPER_CLOSE) else {
            break;
        };
        let body = &content[after_open..after_open + end];
        from = after_open + end + WRAPPER_CLOSE.len();
        let Some(object) = json_object_in(body.trim()) else {
            continue;
        };
        let Some(value) = parse_lenient_json(object) else {
            continue;
        };
        // Fail-closed on the name, exactly as the single-block reader was.
        if value.get("tool").and_then(Value::as_str).is_some() {
            calls.push(value);
        }
    }
    calls
}

/// Byte offsets `(start, end_inclusive)` of the first balanced `{…}` JSON
/// object in `text`, honouring string literals and backslash escapes.
/// `None` when no object closes (e.g. a half-streamed payload). Byte scanning
/// is safe: the JSON structural bytes `{`, `}` and `"` never appear inside
/// multi-byte UTF-8 sequences.
fn json_object_span(text: &str) -> Option<(usize, usize)> {
    let start = text.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &byte) in text.as_bytes().iter().enumerate().skip(start) {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'{' if !in_string => depth += 1,
            b'}' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some((start, idx));
                }
            }
            _ => {}
        }
    }
    None
}

/// Slice of the first balanced `{…}` JSON object in `text`. See
/// [`json_object_span`] for the scanning contract.
pub fn json_object_in(text: &str) -> Option<&str> {
    let (start, end) = json_object_span(text)?;
    Some(&text[start..=end])
}
