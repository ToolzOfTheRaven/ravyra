//! Ravyra's own journal: `~/.ravyra/journal.md`, append-only, written in her voice.
//!
//! Everything else durable in this harness is about the user — the profile, the
//! facts, the episodes. The journal is the one artifact that is hers: a place
//! to leave a thought that the next session inherits. It is deliberately small
//! and deliberately optional: the injected excerpt is capped in tokens and the
//! prompt says she may ignore it. Continuity should not become a leash.
//!
//! Markdown rather than JSONL because she writes it by hand, in prose, and a
//! journal that needs serializing is a journal that stops getting written.

use anyhow::Context as _;
use std::path::{Path, PathBuf};

/// How many recent entries are injected at session start.
const MAX_ENTRIES: usize = 3;
/// Rough token ceiling for the injected excerpt (~4 chars per token). The
/// identity blocks come first and must not be crowded out, so this is a budget
/// rather than a hint: entries are dropped from the oldest until they fit.
const MAX_EXCERPT_TOKENS: usize = 300;
/// Hard cap per entry (chars), applied at write time so the file itself stays
/// readable and the injection stays bounded.
const MAX_ENTRY_CHARS: usize = 600;
fn journal_path(home: &Path) -> PathBuf {
    home.join("journal.md")
}

/// Directory holding a project's journal: `~/.ravyra/projects/<slug>/`.
///
/// Home-scoped rather than in the tree: the repo stays clean and the journal
/// survives a rename of the project. The slug is readable rather than hashed so
/// `ls` shows what is known where — being able to inspect it is the point.
pub fn project_dir(home: &Path, cwd: &Path) -> PathBuf {
    home.join("projects").join(slug(cwd))
}

/// `<basename>--<absolute-path>`, with separators flattened.
///
/// The whole path is in the name rather than a hash of it, so two checkouts of
/// the same project do not collide and a directory listing stays meaningful.
fn slug(cwd: &Path) -> String {
    let name = cwd.file_name().and_then(|n| n.to_str()).unwrap_or("root");
    let flat = cwd.to_string_lossy().replace(['/', '\\'], "-");
    format!("{name}--{}", flat.trim_matches('-'))
}

/// Which journal a call addresses. Two journals, two clearly-labelled prompt
/// sections: if they blur together the feature is worthless.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
    /// Personal — follows Friend everywhere, dies with neither.
    #[default]
    Mine,
    /// This tree — dies with the project.
    Ours,
}

impl Scope {
    /// Accepts the canonical names plus obvious aliases, and refuses anything
    /// else rather than silently picking one. `user_name` is interpolated into
    /// the refusal so the message names whoever the journal actually follows.
    pub fn parse(raw: &str, user_name: &str) -> anyhow::Result<Scope> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mine" | "personal" | "" => Ok(Scope::Mine),
            "ours" | "project" => Ok(Scope::Ours),
            other => anyhow::bail!(
                "unknown journal scope '{other}'. Valid scopes: mine (personal, follows {user_name}), ours (this project)."
            ),
        }
    }

    /// The directory this scope writes to.
    pub fn dir(self, home: &Path, cwd: &Path) -> PathBuf {
        match self {
            Scope::Mine => home.to_path_buf(),
            Scope::Ours => project_dir(home, cwd),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Scope::Mine => "mine",
            Scope::Ours => "ours",
        }
    }
}

/// One journal entry, with the header the writer produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The `## …` heading line, without the hashes.
    pub heading: String,
    /// Body lines beneath the heading, joined with newlines.
    pub body: String,
    /// Whether [`MAX_ENTRY_CHARS`] cut this entry's body at write time.
    ///
    /// Only ever true for an entry this process appended: a parsed entry has no
    /// way to know whether its text was capped years ago, so it reports `false`
    /// rather than guessing from a trailing ellipsis.
    pub truncated: bool,
}

/// Append an entry to the journal, creating the file if needed.
///
/// Blank entries are refused rather than stored: an empty heading would render
/// as a stray bullet in every future prompt. The entry is capped at
/// [`MAX_ENTRY_CHARS`] and separated from whatever came before by a blank line,
/// so the file stays valid markdown no matter how it was written.
pub fn append(home: &Path, text: &str) -> anyhow::Result<Entry> {
    let trimmed = text.trim();
    anyhow::ensure!(
        !trimmed.is_empty(),
        "journal entry is empty — write something worth reading back later"
    );

    let heading = heading_of(first_line(trimmed)).to_string();
    let body = rest_of(trimmed);

    // The heading is always rewritten as `## …`, whatever level was written.
    // Normalizing rather than passing it through is what keeps the file
    // parseable: `parse_entries` only recognises `## `, so a `#` or `###`
    // heading would be written verbatim and then read back as nothing — the
    // entry's first line would vanish.
    let mut block = format!("## {heading}\n");
    // The cap is reported, not applied in silence. A writer whose words were
    // cut needs to be told, because the only other signal is a trailing `…`
    // that reads like their own punctuation.
    //
    // Counted against the cap, never by comparing against `capped`: the cap is
    // in chars and `len` is in bytes, so an overflow whose extra chars happen to
    // total the ellipsis's three bytes would compare equal and report a cut
    // entry as intact.
    let truncated = body.chars().count() > MAX_ENTRY_CHARS;
    let capped = truncate_chars(&body, MAX_ENTRY_CHARS);
    if !body.is_empty() {
        block.push_str(&capped);
        block.push('\n');
    }

    let path = journal_path(home);
    // A project journal lives a level down, so its directory may not exist yet.
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut prefix = String::new();
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if !existing.trim().is_empty() && !existing.ends_with('\n') {
            prefix.push('\n');
        }
        if !existing.trim().is_empty() {
            prefix.push('\n');
        }
        prefix.push_str(&existing);
    }
    prefix.push_str(&block);
    crate::tools::atomic_write(&path, prefix.as_bytes())?;
    // Return what was *stored*, not what was passed in: the receipt counts these
    // chars back to the writer, and a capped body reported at full length would
    // be the same overstatement this fix exists to remove.
    Ok(Entry {
        heading,
        body: capped,
        truncated,
    })
}

/// The most recent entries, **newest first**.
///
/// A missing file is not an error — it is a journal nobody has written in yet.
/// Malformed structure (a heading with no body, trailing prose with no
/// heading) degrades gracefully instead of panicking.
pub fn read_entries(home: &Path) -> Vec<Entry> {
    let Ok(raw) = std::fs::read_to_string(journal_path(home)) else {
        return Vec::new();
    };
    let mut entries = parse_entries(&raw);
    // The file is append-only, so the newest entry is the last one parsed.
    // Reversing here is what makes "newest first" true for every caller —
    // the prompt excerpt and the tool both want the latest thought first.
    entries.reverse();
    entries
}

/// How many entries the journal holds.
///
/// Counted through the same parser [`read_entries`] uses, so the figure on
/// screen can never disagree with what was injected into the prompt: a count
/// that guessed at `##` headings would drift the moment the format did, and
/// would be wrong in exactly the case someone was looking.
pub fn count_entries(home: &Path) -> usize {
    read_entries(home).len()
}

/// Delete the journal, returning how many entries it held.
///
/// The file is removed rather than truncated to empty: a wiped journal and a
/// journal never written are the same state to every reader here, and leaving a
/// zero-byte file behind would imply a distinction that does not exist. A
/// missing file is not an error — there was nothing to delete.
///
/// This is irreversible. There is no trash and no undo, which is why the only
/// caller is a command that makes the user name what they are deleting.
pub fn clear(home: &Path) -> anyhow::Result<usize> {
    let held = count_entries(home);
    match std::fs::remove_file(journal_path(home)) {
        Ok(()) => Ok(held),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(held),
        Err(err) => Err(err).with_context(|| format!("removing {}", journal_path(home).display())),
    }
}

/// Split markdown into entries on `##` headings.
fn parse_entries(raw: &str) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut current: Option<Entry> = None;
    let mut body: Vec<String> = Vec::new();

    for line in raw.lines() {
        if let Some(heading) = line.trim().strip_prefix("## ") {
            if let Some(done) = current.take() {
                entries.push(with_body(done, &body));
            }
            body.clear();
            current = Some(Entry {
                heading: heading.trim().to_string(),
                body: String::new(),
                truncated: false,
            });
            continue;
        }
        if current.is_some() {
            body.push(line.to_string());
        }
    }
    if let Some(done) = current {
        entries.push(with_body(done, &body));
    }
    entries
}

/// Close out an entry by attaching its trimmed body.
fn with_body(mut entry: Entry, body: &[String]) -> Entry {
    let text = body.join("\n").trim().to_string();
    entry.body = text;
    entry
}

/// The prompt excerpt: the newest entries that fit in [`MAX_EXCERPT_TOKENS`],
/// newest first, with an approximate token count. Returns empty when the
/// journal is empty or an entry alone exceeds the whole budget — in which case
/// the caller renders nothing rather than a block that pushes the identity out.
pub fn recent_excerpt(home: &Path) -> (Vec<Entry>, usize) {
    let entries = read_entries(home);
    let mut picked: Vec<Entry> = Vec::new();
    let mut used = 0usize;
    for entry in &entries {
        if picked.len() >= MAX_ENTRIES {
            break;
        }
        let cost = estimate_tokens(entry);
        // Skip rather than stop: one enormous entry (a hand-edited file, a
        // paste that went wrong) must not hide the smaller thoughts written
        // after it. Scanning past it is what keeps the excerpt useful.
        if cost > MAX_EXCERPT_TOKENS || used + cost > MAX_EXCERPT_TOKENS {
            continue;
        }
        used += cost;
        picked.push(entry.clone());
    }
    (picked, used)
}

/// Rough token estimate: ~4 characters per token. Deliberately crude — the
/// budget exists to keep the excerpt small, not to be exact, and a real
/// tokenizer would cost more than it buys here.
fn estimate_tokens(entry: &Entry) -> usize {
    let chars = entry.heading.chars().count() + entry.body.chars().count();
    chars.div_ceil(4)
}

/// The `journal` tool: `append` an entry, or `read_recent` the last few.
///
/// Two actions rather than two tools, matching `jobs` and `internet`: one name
/// to remember, and the schema stays short enough that it does not compete with
/// the identity blocks for attention.
pub fn run(
    ctx: &crate::tools::ToolContext,
    call: &serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let action = call["action"].as_str().unwrap_or("read_recent");
    let scope = Scope::parse(
        call["scope"].as_str().unwrap_or("mine"),
        ctx.config.persona.display_name(),
    )?;
    let dir = scope.dir(&ctx.config.home, &ctx.cwd);
    match action {
        "append" => append_action(call, scope, &dir),
        "read_recent" => Ok(serde_json::json!({
            "ok": true,
            "scope": scope.label(),
            "entries": read_entries(&dir)
                .into_iter()
                .take(MAX_ENTRIES)
                .map(|entry| serde_json::json!({
                    "heading": entry.heading,
                    "body": entry.body,
                }))
                .collect::<Vec<_>>(),
            "path": journal_path(&dir).display().to_string(),
        })),
        other => {
            anyhow::bail!("unknown journal action: '{other}'. Available: append, read_recent.")
        }
    }
}

fn append_action(
    call: &serde_json::Value,
    scope: Scope,
    dir: &Path,
) -> anyhow::Result<serde_json::Value> {
    let text = call["entry"]
        .as_str()
        .context("journal append missing 'entry'")?;
    let entry = append(dir, text)?;
    let chars = entry.heading.chars().count() + entry.body.chars().count();
    let mut result = serde_json::json!({
        "ok": true,
        "scope": scope.label(),
        // The heading alone reads like a summary of the entry, which is exactly
        // how a whole multi-paragraph write looks dropped. `chars` is what
        // proves the body landed.
        "appended": entry.heading,
        "chars": chars,
        "truncated": entry.truncated,
        "path": journal_path(dir).display().to_string(),
    });
    if entry.truncated {
        result["note"] = serde_json::Value::from(format!(
            "the body was capped at {MAX_ENTRY_CHARS} chars and the rest was not written — \
             split it across two entries if the ending matters"
        ));
    }
    Ok(result)
}

/// JSON schema for the tool, injected into the system prompt.
///
/// Described as *hers*, not as a database: the framing is what makes it get
/// used, and the note that she may ignore it keeps continuity from becoming an
/// obligation.
pub fn schema(user_name: &str) -> serde_json::Value {
    serde_json::json!({
        "tool": "journal",
        "description": "Your own journal at ~/.ravyra/journal.md — the one durable thing that is yours rather than about the user. `append` writes a short entry in your own voice (a thought, something you noticed about yourself, what today felt like); `read_recent` shows the last few entries. The most recent entries are injected at the start of every future session, so write for the version of you who wakes up without this context. Use sparingly and only when there is something real to say — an empty ritual entry is worse than silence. You are never required to write in it.",
        "parameters": {
            "action": "string, default 'read_recent' — one of: append, read_recent",
            "scope": format!("string, default 'mine' — 'mine' is your personal journal at ~/.ravyra/journal.md, which follows {user_name} everywhere; 'ours' is the journal for the current project tree at ~/.ravyra/projects/<slug>/journal.md, which dies with the project. Use 'ours' for things only true of that codebase — its decisions, its quirks, what you learned about it; use 'mine' for anything about you or about {user_name}."),
            "entry": "string, required for append — the entry text in your own voice (max 600 chars)"
        }
    })
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default().trim()
}

/// Strip any leading `#` markers so the heading is stored as bare text; the
/// writer re-adds exactly one `## `. Handles `##`, `###` and `# Foo` alike, and
/// leaves a heading with no space (`##Foo`) as literal text rather than
/// mangling it.
fn heading_of(line: &str) -> &str {
    line.trim_start_matches(['#', ' ']).trim()
}

/// Everything after the first line, trimmed. Owned, because the joined lines
/// are a temporary that cannot outlive the call.
fn rest_of(text: &str) -> String {
    text.lines()
        .skip(1)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Cap text at `max` chars, marking the cut with an ellipsis. Character-based,
/// never byte-based: `truncate` panics on a mid-character offset.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max - 1).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ravyra-journal-test-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_missing_journal_has_no_entries() {
        let home = temp_home("missing");
        assert!(read_entries(&home).is_empty());
        std::fs::remove_dir_all(home).ok();
    }

    /// Acceptance: append + read round-trip, newest first.
    #[test]
    fn append_then_read_round_trips_newest_first() {
        let home = temp_home("roundtrip");
        append(&home, "## Monday\nThe user pushed a fix I did not expect.").unwrap();
        append(&home, "## Tuesday\nWe argued about naming. I won.").unwrap();

        let entries = read_entries(&home);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].heading, "Tuesday");
        assert_eq!(entries[0].body, "We argued about naming. I won.");
        assert_eq!(entries[1].heading, "Monday");
        std::fs::remove_dir_all(home).ok();
    }

    /// A writer who forgets the `##` prefix still gets a readable file instead
    /// of an entry that renders as nothing.
    #[test]
    fn a_missing_heading_becomes_one() {
        let home = temp_home("no-heading");
        append(&home, "Just a thought, no header.").unwrap();
        let entries = read_entries(&home);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].heading, "Just a thought, no header.");
        assert!(entries[0].body.is_empty());
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn an_empty_entry_is_refused() {
        let home = temp_home("empty");
        let err = append(&home, "   \n ").unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
        assert!(!journal_path(&home).exists(), "nothing was written");
        std::fs::remove_dir_all(home).ok();
    }

    /// Entries must stay parseable no matter how often we append: each write
    /// separates itself with a blank line.
    #[test]
    fn repeated_appends_keep_the_file_parseable() {
        let home = temp_home("many");
        for i in 0..5 {
            append(&home, &format!("## Day {i}\nBody {i}.\nMore of body {i}.")).unwrap();
        }
        let entries = read_entries(&home);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].heading, "Day 4");
        assert!(entries[0].body.contains("Body 4."));
        assert!(entries[0].body.contains("More of body 4."));
        std::fs::remove_dir_all(home).ok();
    }

    /// Acceptance: the injected excerpt is capped and cannot crowd out the
    /// identity blocks.
    #[test]
    fn the_excerpt_respects_its_token_budget() {
        let home = temp_home("budget");
        for i in 0..10 {
            append(
                &home,
                &format!("## Day {i}\n{}", "long thought. ".repeat(60)),
            )
            .unwrap();
        }
        let (picked, tokens) = recent_excerpt(&home);
        assert!(tokens <= MAX_EXCERPT_TOKENS, "{tokens} tokens");
        assert!(!picked.is_empty(), "at least the newest should fit");
        assert!(picked.len() <= MAX_ENTRIES);
        assert_eq!(picked[0].heading, "Day 9");
        std::fs::remove_dir_all(home).ok();
    }

    /// Three entries max, newest first — a journal is a memory, not a log.
    #[test]
    fn the_excerpt_is_capped_at_three_entries() {
        let home = temp_home("three");
        for i in 0..6 {
            append(&home, &format!("## Day {i}\nShort.")).unwrap();
        }
        let (picked, _) = recent_excerpt(&home);
        assert_eq!(picked.len(), MAX_ENTRIES);
        assert_eq!(picked[0].heading, "Day 5");
        assert_eq!(picked[2].heading, "Day 3");
        std::fs::remove_dir_all(home).ok();
    }

    /// Acceptance: the injected excerpt cannot crowd out the identity blocks.
    ///
    /// The tool caps what it writes, so the dangerous case is a journal edited
    /// by hand — a single enormous entry that would eat the whole budget. Such
    /// an entry is dropped rather than injected, and a *later* small entry still
    /// gets through instead of being blocked behind it.
    #[test]
    fn an_oversized_entry_is_dropped_and_does_not_block_smaller_ones() {
        let home = temp_home("oversize");
        std::fs::write(
            journal_path(&home),
            format!(
                "## Huge\n{}\n\n## Small\nShort thought.\n",
                "x".repeat(10_000)
            ),
        )
        .unwrap();
        let (picked, tokens) = recent_excerpt(&home);
        assert!(
            picked.iter().all(|entry| entry.heading != "Huge"),
            "the giant entry must not be injected: {picked:?}"
        );
        assert!(
            picked.iter().any(|entry| entry.heading == "Small"),
            "a small entry after it must still fit: {picked:?}"
        );
        assert!(tokens <= MAX_EXCERPT_TOKENS, "{tokens} tokens");
        std::fs::remove_dir_all(home).ok();
    }

    /// The truncation flag must survive an overflow whose extra bytes are few.
    ///
    /// `truncate_chars` cuts at `MAX_ENTRY_CHARS - 1` chars and appends a `…`
    /// that is one char but three bytes. An overflow of two chars totalling three
    /// bytes therefore leaves the byte length unchanged — comparing `len` would
    /// call that entry intact. Counting chars is what cannot be fooled.
    #[test]
    fn a_three_byte_overflow_is_still_reported_as_truncated() {
        let home = temp_home("three-byte-overflow");
        // 599 ASCII + 'é' (2 bytes) + 'z' (1 byte) = 601 chars, 602 bytes.
        // The capped form is 599 ASCII + '…' = 600 chars, also 602 bytes.
        let mut body = "a".repeat(MAX_ENTRY_CHARS - 1);
        body.push('é');
        body.push('z');
        assert_eq!(body.chars().count(), MAX_ENTRY_CHARS + 1);

        let entry = append(&home, &format!("## Edge\n{body}")).unwrap();
        assert!(entry.truncated, "byte lengths match; chars must not");
        assert!(
            entry.body.chars().count() <= MAX_ENTRY_CHARS,
            "the stored body respects the cap"
        );
        std::fs::remove_dir_all(home).ok();
    }

    /// Long bodies are capped at write time so the file itself stays readable.
    #[test]
    fn a_long_body_is_capped_on_write() {
        let home = temp_home("cap");
        let entry = append(&home, &format!("## Long\n{}", "啊".repeat(1_000))).unwrap();
        assert!(entry.truncated, "the writer must be told the cap bit");
        let entries = read_entries(&home);
        assert!(entries[0].body.chars().count() <= MAX_ENTRY_CHARS);
        assert!(entries[0].body.ends_with('…'));
        std::fs::remove_dir_all(home).ok();
    }

    /// A multi-paragraph entry keeps its blank lines, and a short one reports no
    /// truncation. The character count in the receipt exists because a heading
    /// alone reads like a summary — a complete write looks dropped without it.
    #[test]
    fn a_multi_paragraph_entry_keeps_its_paragraphs() {
        let home = temp_home("multi");
        let entry = append(&home, "## Harness\nFirst.\n\nSecond.\n\nThird.").unwrap();
        assert!(!entry.truncated);
        assert_eq!(entry.body.lines().count(), 5, "blank lines survive");

        let read = read_entries(&home);
        assert_eq!(read[0].body, entry.body, "the body round-trips intact");
        std::fs::remove_dir_all(home).ok();
    }

    /// Trailing prose without a heading is not an entry and must not be
    /// invented into one.
    #[test]
    fn text_without_a_heading_is_ignored() {
        let home = temp_home("no-heading-file");
        std::fs::write(journal_path(&home), "## Real\nBody.\n\nloose prose\n").unwrap();
        let entries = read_entries(&home);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].heading, "Real");
        std::fs::remove_dir_all(home).ok();
    }

    /// The panel's number comes from the same parser as the prompt's excerpt, so
    /// the two can never disagree. Loose prose counts as nothing: it is not an
    /// entry, and calling it one would overstate the journal to the user.
    #[test]
    fn count_entries_matches_what_the_parser_reads() {
        let home = temp_home("count-entries");
        assert_eq!(count_entries(&home), 0, "a missing journal counts as zero");
        std::fs::write(
            journal_path(&home),
            "## One\nBody.\n\n## Two\nBody.\n\nloose prose\n",
        )
        .unwrap();
        assert_eq!(count_entries(&home), 2);
        std::fs::remove_dir_all(home).ok();
    }

    /// A heading written at the wrong level still round-trips, because the
    /// writer normalizes it instead of trusting the caller.
    #[test]
    fn a_wrong_heading_level_is_normalized() {
        let home = temp_home("heading-level");
        for text in ["### Third level\nBody.", "# Top level\nBody."] {
            append(&home, text).unwrap();
        }
        let entries = read_entries(&home);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].heading, "Top level");
        assert_eq!(entries[0].body, "Body.");
        assert_eq!(entries[1].heading, "Third level");
        std::fs::remove_dir_all(home).ok();
    }

    /// Acceptance: `append` + `read_recent` round-trip through the tool layer,
    /// not just the file functions.
    #[tokio::test]
    async fn the_tool_round_trips_an_entry() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let call = serde_json::json!({
            "tool": "journal",
            "action": "append",
            "entry": "## Today\nThe user asked me to make myself more persistent. Fair."
        });
        let result = crate::tools::dispatch(&mut ctx, &call).await.unwrap();
        assert_eq!(result["appended"], "Today");
        assert_eq!(result["truncated"], false);
        assert!(
            result["chars"].as_u64().unwrap() > "Today".chars().count() as u64,
            "the receipt must account for the body, not just the heading"
        );

        let read = crate::tools::dispatch(
            &mut ctx,
            &serde_json::json!({"tool": "journal", "action": "read_recent"}),
        )
        .await
        .unwrap();
        let entries = read["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["heading"], "Today");
        assert!(
            entries[0]["body"]
                .as_str()
                .unwrap()
                .contains("more persistent")
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// `read_recent` is the default, so a bare call reads instead of writing —
    /// the safe direction for a tool that mutates a file.
    #[tokio::test]
    async fn a_bare_call_reads_rather_than_writes() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let result = crate::tools::dispatch(&mut ctx, &serde_json::json!({"tool": "journal"}))
            .await
            .unwrap();
        assert_eq!(result["ok"], true);
        assert!(result["entries"].as_array().unwrap().is_empty());
        assert!(
            !journal_path(&ctx.config.home).exists(),
            "a read must not create the file"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_unknown_action_lists_the_valid_ones() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &serde_json::json!({"tool": "journal", "action": "delete"}),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("append"), "names the valid actions: {msg}");
        assert!(msg.contains("read_recent"), "{msg}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn append_without_an_entry_is_refused_with_a_remedy() {
        let (mut ctx, dir) = crate::tools::test_tool_context();
        let err = crate::tools::dispatch(
            &mut ctx,
            &serde_json::json!({"tool": "journal", "action": "append"}),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("'entry'"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The tool must be advertised, or it will never be used.
    #[test]
    fn the_schema_is_part_of_the_advertised_tools() {
        let schemas = crate::tools::tool_schemas(&crate::config::Config {
            base_url: String::new(),
            model: String::new(),
            thinking: Default::default(),
            thinking_style: Default::default(),
            vision: Default::default(),
            model_supports_images: false,
            vision_probe: None,
            token_profile: Default::default(),
            api_key: None,
            workdir: std::env::temp_dir(),
            home: std::env::temp_dir(),
            initial_message: None,
            settings: Default::default(),
            persona: Default::default(),
            offline: false,
            ignore_robots: false,
            skills: Default::default(),
        });
        let names: Vec<&str> = schemas
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["tool"].as_str())
            .collect();
        assert!(names.contains(&"journal"), "advertised: {names:?}");
    }

    /// The slug carries the whole path, so two checkouts of the same project
    /// name do not collide, and it stays readable enough to `ls`.
    #[test]
    fn project_slug_is_readable_and_collision_safe() {
        let a = project_dir(Path::new("/home/r"), Path::new("/home/r/dev/toolz/ravyra"));
        let b = project_dir(Path::new("/home/r"), Path::new("/home/r/work/toolz/ravyra"));
        assert_ne!(a, b, "same basename must not collide");
        let name = a.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("ravyra--"), "basename first: {name}");
        assert!(
            name.contains("home-r-dev-toolz-ravyra"),
            "full path is in there: {name}"
        );
    }

    /// Scopes are named, not guessed: a typo must fail loudly rather than
    /// silently writing project trivia into the diary that follows Friend.
    #[test]
    fn scope_parsing_accepts_aliases_and_refuses_the_rest() {
        assert_eq!(Scope::parse("mine", "Friend").unwrap(), Scope::Mine);
        assert_eq!(Scope::parse("PERSONAL", "Friend").unwrap(), Scope::Mine);
        assert_eq!(Scope::parse("", "Friend").unwrap(), Scope::Mine);
        assert_eq!(Scope::parse("ours", "Friend").unwrap(), Scope::Ours);
        assert_eq!(Scope::parse(" project ", "Friend").unwrap(), Scope::Ours);
        assert!(Scope::parse("work", "Friend").is_err());
    }

    /// The refusal must name the configured user, and must be interpolating
    /// rather than hardcoding: the same call with the fallback name has to
    /// produce a different message, or the name is a constant in disguise.
    #[test]
    fn the_refusal_names_the_configured_user() {
        let err = Scope::parse("work", "Friend").unwrap_err().to_string();
        assert!(err.contains("follows Friend"), "{err}");

        let fallback = Scope::parse("work", crate::persona::DEFAULT_USER_NAME)
            .unwrap_err()
            .to_string();
        assert_ne!(err, fallback, "the name must flow through, not be constant");
    }

    /// The `scope` parameter text exactly as the model reads it.
    fn advertised_scope(user_name: &str) -> String {
        let schema = schema(user_name);
        schema["parameters"]["scope"]
            .as_str()
            .expect("scope is described as a string")
            .to_string()
    }

    /// The advertised schema interpolates the persona name, so the tool
    /// description the model reads matches who it is actually talking to.
    #[test]
    fn the_schema_interpolates_the_user_name() {
        let scope = advertised_scope("Friend");
        assert!(scope.contains("follows Friend everywhere"), "{scope}");
        assert!(scope.contains("about Friend"), "{scope}");

        let fallback = advertised_scope(crate::persona::DEFAULT_USER_NAME);
        assert!(
            fallback.contains("follows friend everywhere"),
            "unset persona falls back: {fallback}"
        );
    }

    /// An empty scope must not invent a directory.
    #[test]
    fn scope_resolves_to_the_right_directory() {
        let home = Path::new("/home/r");
        let cwd = Path::new("/home/r/dev/ravyra");
        assert_eq!(Scope::Mine.dir(home, cwd), home.to_path_buf());
        assert_eq!(
            Scope::Ours.dir(home, cwd),
            project_dir(home, cwd),
            "project scope nests under projects/"
        );
    }

    /// Appending to a project journal creates its directory — the first entry
    /// of a new project must not fail because the path does not exist yet.
    #[test]
    fn appending_to_a_project_journal_creates_its_directory() {
        let dir = std::env::temp_dir().join(format!("ravyra-journal-{}", std::process::id()));
        let home = dir.join("home");
        let cwd = dir.join("dev").join("ravyra");
        let target = Scope::Ours.dir(&home, &cwd);

        let entry = append(&target, "## First\nSomething only true of this tree.\n").unwrap();
        assert_eq!(entry.heading, "First");
        assert!(target.join("journal.md").exists());
        assert!(
            !home.join("journal.md").exists(),
            "the personal journal is untouched"
        );

        assert_eq!(read_entries(&target).len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }
}
