//! Short human-readable descriptions of tool calls and results.
use serde_json::Value;

use ravyra_infrastructure::llm::tool_args_summary_of;

/// Compact one-screen summary of a tool result for the card body.
pub(crate) fn summarize_result(value: &Value) -> String {
    if let Some(output) = value["output"].as_str() {
        return truncate_lines(output, 20);
    }
    if let Some(content) = value["content"].as_str() {
        return truncate_lines(content, 20);
    }
    truncate_lines(&value.to_string(), 5)
}

/// Keep at most `max` lines, noting how many were dropped.
pub(crate) fn truncate_lines(text: &str, max: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max {
        return text.to_string();
    }
    let hidden = lines.len() - max;
    format!("{}\n… {hidden} lines hidden", lines[..max].join("\n"))
}

/// Short human-readable description of a tool call for the card arg line:
/// the shared formatter hides file payloads behind a size receipt, so a
/// `write` card shows `snakris.html · 12.4 KB`, never the content.
pub(crate) fn describe_tool(call: &Value) -> String {
    let summary = tool_args_summary_of(call);
    if summary.is_empty() || summary == "?" {
        call["tool"].as_str().unwrap_or("?").to_string()
    } else {
        summary
    }
}

/// Make tool result cards more verbose/readable for common mutation tools.
pub(crate) fn format_tool_result_text(tool: &str, call: &Value, fallback: &str) -> String {
    match tool {
        "write" => {
            let path = call["file_path"].as_str().unwrap_or("?");
            let bytes = call["content"].as_str().map(|s| s.len()).unwrap_or(0);
            format!(
                "wrote {path} ({bytes} bytes)
{fallback}"
            )
        }
        "edit" => {
            let path = call["file_path"].as_str().unwrap_or("?");
            format!(
                "edited {path}
{fallback}"
            )
        }
        _ => fallback.to_string(),
    }
}
