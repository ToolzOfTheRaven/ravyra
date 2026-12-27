//! System clipboard: path detection and the tool fallback chain.
/// Clipboard helpers tried in order when a path-like line is clicked (§2).
const CLIPBOARD_TOOLS: &[(&str, &[&str])] = &[
    ("wl-copy", &[]),
    ("xclip", &["-selection", "clipboard"]),
    ("xsel", &["--clipboard", "--input"]),
    ("pbcopy", &[]),
];

/// A line qualifies for click-to-copy when it is plausibly a bare path.
pub(super) fn looks_like_path(text: &str) -> bool {
    let bare = text.starts_with('/')
        || text.starts_with("./")
        || text.starts_with("../")
        || text.starts_with("~/")
        || text == "~";
    bare && !text.contains(' ') && !text.contains('`') && text.len() > 1
}

/// Try the usual clipboard helpers; false when none accepts the text.
pub(super) fn copy_to_clipboard(text: &str) -> bool {
    CLIPBOARD_TOOLS
        .iter()
        .any(|(program, args)| run_clipboard_tool(program, args, text))
}

/// Feed `text` into one clipboard program's stdin; false unless it succeeds.
fn run_clipboard_tool(program: &str, args: &[&str], text: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };
    let written = child
        .stdin
        .as_mut()
        .map(|stdin| stdin.write_all(text.as_bytes()))
        .unwrap_or(Err(std::io::Error::other("no stdin")));
    match written.and_then(|()| child.wait()) {
        Ok(status) => status.success(),
        Err(_) => false,
    }
}
