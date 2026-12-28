//! The `seek` tool: ranked, budget-aware search over the working tree.
//!
//! `read` answers "what is in this file". `bash` + `grep` answers "where is this
//! string" without telling you whether the answer is worth your context. `seek`
//! sits between them and optimizes for the one thing an agent actually needs:
//! **the smallest number of lines that explains the code.**
//!
//! Three things make it more than a shelled-out `rg`:
//!
//! 1. **Ranking, not just matching.** Hits on definition lines outrank hits in
//!    comments; files whose *symbol names* contain the query outrank files that
//!    merely mention it; `src/` outranks `tests/`. The score is decomposed, so a
//!    bad ranking is debuggable instead of mysterious.
//! 2. **A symbol index.** `def` finds where something is *defined* — `fn`,
//!    `struct`, `impl`, `trait`, `const`, `class` — instead of every place the
//!    identifier was typed. That is the difference between "5 hits, one real" and
//!    "200 hits, good luck".
//! 3. **A byte budget that reports itself.** Output is capped, and the cap says
//!    how many hits were hidden, in how many files, and what to narrow with.
//!    Silent truncation is worse than no results: it reads as "there is nothing
//!    else", which is a lie the agent then acts on.
//!
//! Read-only and context-shared, so it joins [`super::fanout::PARALLEL_SAFE`]:
//! several `seek` calls in one turn run at once, in issue order.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Instant;

use anyhow::Result;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use super::ToolContext;

/// Directories never worth walking: build output, VCS internals, dependency
/// trees. Skipping them is most of the speed win, and searching `target/` for a
/// symbol only ever returns noise from a crate you do not own.
const SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "target",
    "node_modules",
    "dist",
    "build",
    ".next",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ravyra",
];

/// Files above this size are skipped rather than loaded whole. A minified bundle
/// or a generated snapshot is never the answer, and reading it would blow the
/// budget on one file.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// Hard ceiling on files walked in one call, so a pathological tree cannot make
/// `seek` the slowest tool in the box.
const MAX_FILES: usize = 20_000;

/// Default byte budget for one observation. Comfortably under the 256 KB prompt
/// cap, because a search result nobody reads is the expensive kind.
const DEFAULT_MAX_BYTES: usize = 12_000;

/// Definition patterns per language family: `(kind, pattern)`.
///
/// Deliberately lexical, not a real parse. The question is "is this line a
/// definition of X", and a regex answers that for a fraction of the cost of a
/// syntax tree — while staying correct on the comments and strings that would
/// otherwise make `rg 'foo('` useless.
const RUST_DEFS: &[(&str, &str)] = &[
    (
        "fn",
        r"\b(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)",
    ),
    (
        "struct",
        r"\b(?:pub(?:\([^)]*\))?\s+)?struct\s+([A-Za-z_][A-Za-z0-9_]*)",
    ),
    (
        "enum",
        r"\b(?:pub(?:\([^)]*\))?\s+)?enum\s+([A-Za-z_][A-Za-z0-9_]*)",
    ),
    (
        "trait",
        r"\b(?:pub(?:\([^)]*\))?\s+)?trait\s+([A-Za-z_][A-Za-z0-9_]*)",
    ),
    (
        "impl",
        r"\bimpl(?:<[^>]*>)?\s+(?:<[^>]*>\s+)?([A-Za-z_][A-Za-z0-9_]*)",
    ),
    (
        "mod",
        r"\b(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)",
    ),
    (
        "const",
        r"\b(?:pub(?:\([^)]*\))?\s+)?(?:const|static)\s+([A-Z_][A-Z0-9_]*)",
    ),
    (
        "type",
        r"\b(?:pub(?:\([^)]*\))?\s+)?type\s+([A-Za-z_][A-Za-z0-9_]*)",
    ),
    ("macro", r"\bmacro_rules!\s*([A-Za-z_][A-Za-z0-9_]*)"),
];

const PYTHON_DEFS: &[(&str, &str)] = &[
    ("fn", r"^\s*(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)"),
    ("class", r"^\s*class\s+([A-Za-z_][A-Za-z0-9_]*)"),
];

const JS_DEFS: &[(&str, &str)] = &[
    (
        "fn",
        r"\b(?:export\s+)?(?:default\s+)?(?:async\s+)?function\*?\s*([A-Za-z_$][A-Za-z0-9_$]*)",
    ),
    (
        "class",
        r"\b(?:export\s+)?class\s+([A-Za-z_$][A-Za-z0-9_$]*)",
    ),
    (
        "const",
        r"\b(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*(?::[^=]*)?=",
    ),
    (
        "type",
        r"\b(?:export\s+)?(?:interface|type|enum)\s+([A-Za-z_$][A-Za-z0-9_$]*)",
    ),
];

const MARKDOWN_DEFS: &[(&str, &str)] = &[("heading", r"^#{1,6}\s+(.+)$")];

/// Compiled definition regexes, built once per process and shared by every call.
struct DefIndex {
    rust: Vec<(&'static str, Regex)>,
    python: Vec<(&'static str, Regex)>,
    js: Vec<(&'static str, Regex)>,
    markdown: Vec<(&'static str, Regex)>,
}

impl DefIndex {
    fn from(patterns: &'static [(&'static str, &'static str)]) -> Vec<(&'static str, Regex)> {
        patterns
            .iter()
            .filter_map(|(kind, pattern)| {
                let built = Regex::new(pattern).ok()?;
                Some((*kind, built))
            })
            .collect()
    }
}

static DEFS: LazyLock<DefIndex> = LazyLock::new(|| DefIndex {
    rust: DefIndex::from(RUST_DEFS),
    python: DefIndex::from(PYTHON_DEFS),
    js: DefIndex::from(JS_DEFS),
    markdown: DefIndex::from(MARKDOWN_DEFS),
});

/// A symbol found on a definition line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Symbol {
    name: String,
    kind: &'static str,
    line: usize,
    /// Indentation level of the declaring line. `outline` reads it so a `fn`
    /// helper inside a test module stops presenting as a top-level export.
    depth: usize,
}

/// One matching line, plus the score parts that put it where it landed.
#[derive(Debug, Clone)]
struct Hit {
    line: usize,
    text: String,
    is_definition: bool,
}

/// The ranking, kept decomposed on purpose: when `seek` surfaces the wrong file
/// first, the answer has to be readable in the numbers rather than guessed at.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Score {
    /// One point per matching line, so density still matters.
    hits: f64,
    /// Bonus per hit that sits on a definition line — the strong signal.
    definitions: f64,
    /// Bonus when the query appears in a symbol *name* in this file.
    symbol_names: f64,
    /// Path shaping: `src/` up, tests and vendored trees down.
    path: f64,
    /// Shallow paths (closer to the crate root) are usually more central.
    centrality: f64,
}

impl Score {
    fn total(self) -> f64 {
        self.hits + self.definitions + self.symbol_names + self.path + self.centrality
    }
}

/// A file that survived the scan with at least one hit.
#[derive(Debug)]
struct FileResult {
    rel: PathBuf,
    hits: Vec<Hit>,
    /// The file's lines, kept so `context` can print the neighborhood around a
    /// hit without re-reading from disk (and without a second source of truth).
    lines: Vec<String>,
    score: Score,
}

/// Everything one `seek` call decided, so the renderers stay pure functions of
/// data and the tests never touch a filesystem.
struct Request {
    root: PathBuf,
    /// Paths are reported relative to this, never to `root`. Narrowing a search
    /// with `path` must not change the coordinate system the answers arrive in:
    /// a result you cannot paste into `read` is a result you translate by hand.
    base: PathBuf,
    terms: Vec<String>,
    pattern: Option<Regex>,
    filter: Option<Regex>,
    /// The glob as the caller wrote it, so a filter that selected no file at all
    /// can be quoted back at them instead of the query taking the blame.
    glob: Option<String>,
    /// Whether whole-word matching was asked for, so the truncation remedy does
    /// not re-suggest a lever the caller already pulled.
    word: bool,
    context: usize,
    max_hits: usize,
    max_bytes: usize,
    hidden: bool,
}

/// Dispatch a `seek` call.
pub fn run(ctx: &ToolContext, call: &Value) -> Result<Value> {
    let started = Instant::now();
    let action = call["action"].as_str().unwrap_or("grep");
    match action {
        "grep" => grep(ctx, call, started),
        "def" => def(ctx, call, started),
        "files" => files(ctx, call, started),
        "outline" => outline(ctx, call),
        other => anyhow::bail!(
            "unknown seek action '{other}'. Valid actions: grep (ranked text search), \
             def (where a symbol is defined), files (fuzzy path finder), outline (structure of one file)."
        ),
    }
}

/// Ranked text search across the tree.
fn grep(ctx: &ToolContext, call: &Value, started: Instant) -> Result<Value> {
    let request = build(ctx, call)?;
    let mut files = Vec::new();
    let mut scanned = 0usize;
    let mut bytes = 0u64;
    let mut filter_passed = 0usize;

    for path in walk(&request.root, request.hidden) {
        scanned += 1;
        if !matches_filter(&path, &request.base, request.filter.as_ref()) {
            continue;
        }
        filter_passed += 1;
        let Some(scanned) = scan(&path, request.pattern.as_ref(), &request.terms) else {
            continue;
        };
        if scanned.hits.is_empty() {
            continue;
        }
        bytes += scanned.size;
        let rel = relative(&path, &request.base);
        let score = score_file(&rel, &scanned.hits, &scanned.symbols, &request.terms);
        files.push(FileResult {
            rel,
            hits: scanned.hits,
            lines: scanned.lines,
            score,
        });
    }

    // Best file first; within a file, best line first. Ties break on the path so
    // two runs over an unchanged tree produce byte-identical output.
    files.sort_by(|a, b| {
        b.score
            .total()
            .partial_cmp(&a.score.total())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel.cmp(&b.rel))
    });

    let body = render_grep(
        &files,
        &request,
        scanned,
        bytes,
        filter_passed,
        started.elapsed(),
    );
    let total_hits: usize = files.iter().map(|f| f.hits.len()).sum();
    Ok(json!({
        "ok": true,
        "action": "grep",
        "query": request.terms.join(" "),
        "files_matched": files.len(),
        "hits_matched": total_hits,
        "files_scanned": scanned,
        "result": body,
    }))
}

/// Find where a symbol is defined, across the tree.
fn def(ctx: &ToolContext, call: &Value, started: Instant) -> Result<Value> {
    let name = require_query(call, "def")?;
    let needle = name.to_lowercase();
    let exact = call["exact"].as_bool().unwrap_or(false);

    let request_root = resolve_root(ctx, call)?;
    let hidden = call["hidden"].as_bool().unwrap_or(false);
    let filter = compile_filter(call)?;

    let mut found: Vec<(PathBuf, Symbol)> = Vec::new();
    let mut scanned = 0usize;
    for path in walk(&request_root, hidden) {
        scanned += 1;
        if !matches_filter(&path, &ctx.cwd, filter.as_ref()) {
            continue;
        }
        let Some(symbols) = file_symbols(&path) else {
            continue;
        };
        for symbol in symbols {
            let lowered = symbol.name.to_lowercase();
            let hit = if exact {
                lowered == needle
            } else {
                lowered.contains(&needle)
            };
            if hit {
                found.push((relative(&path, &ctx.cwd), symbol));
            }
        }
    }

    rank_definitions(&mut found, &needle);

    let max = call["limit"].as_u64().unwrap_or(40) as usize;
    let shown = found.len().min(max);
    let mut out = String::new();
    out.push_str(&format!(
        "seek def '{name}': {} definition(s) in {} file(s) scanned\n\n",
        found.len(),
        scanned
    ));
    for (rel, symbol) in found.iter().take(shown) {
        out.push_str(&format!(
            "{}:{}: {} {}\n",
            rel.display(),
            symbol.line,
            symbol.kind,
            symbol.name
        ));
    }
    if found.len() > shown {
        out.push_str(&format!(
            "\n[... {} more definitions hidden — raise `limit` or narrow with `glob`]",
            found.len() - shown
        ));
    }
    if found.is_empty() {
        out.push_str(&format!(
            "No definition matching '{name}'. It may be a value, a macro import, or defined \
             outside this tree — try action=grep for every mention."
        ));
    }
    Ok(json!({
        "ok": true,
        "action": "def",
        "query": name,
        "definitions_found": found.len(),
        "files_scanned": scanned,
        "result": out,
        "elapsed_ms": started.elapsed().as_millis(),
    }))
}

/// Fuzzy path finder: the query is matched as a subsequence against the relative
/// path, ranked by how tightly it fits.
fn files(ctx: &ToolContext, call: &Value, started: Instant) -> Result<Value> {
    let query = require_query(call, "files")?;
    let root = resolve_root(ctx, call)?;
    let hidden = call["hidden"].as_bool().unwrap_or(false);
    let max = call["limit"].as_u64().unwrap_or(30) as usize;

    let needle: Vec<char> = query.to_lowercase().chars().collect();
    let mut scored: Vec<(f64, PathBuf)> = Vec::new();
    let mut scanned = 0usize;
    for path in walk(&root, hidden) {
        scanned += 1;
        let rel = relative(&path, &ctx.cwd);
        let text: String = rel.to_string_lossy().to_lowercase();
        let Some(span) = subsequence_span(&needle, &text.chars().collect::<Vec<_>>()) else {
            continue;
        };
        // Tighter match wins; a hit in the file name beats a hit in a directory.
        let tightness = 1.0 / (span as f64 + 1.0);
        let name_bonus = if Path::new(&text)
            .file_name()
            .map(|n| text.contains(n.to_string_lossy().as_ref()))
            .unwrap_or(false)
        {
            0.5
        } else {
            0.0
        };
        scored.push((tightness + name_bonus, rel));
    }

    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });

    let shown = scored.len().min(max);
    let mut out = String::new();
    out.push_str(&format!(
        "seek files '{query}': {} match(es) in {} file(s) scanned\n\n",
        scored.len(),
        scanned
    ));
    for (_, rel) in scored.iter().take(shown) {
        out.push_str(&rel.to_string_lossy());
        out.push('\n');
    }
    if scored.len() > shown {
        out.push_str(&format!(
            "\n[... {} more matches hidden — raise `limit` or type more of the path]",
            scored.len() - shown
        ));
    }
    // An empty body reads as "the tree is empty", which is a lie the caller then
    // acts on. `grep` already says what to try; `files` has to do the same.
    if scored.is_empty() {
        out.push_str(&format!(
            "\nNo path contains '{query}' in that order. Try: fewer characters, a different \n\
             order, or hidden=true to include dot-directories."
        ));
    }
    Ok(json!({
        "ok": true,
        "action": "files",
        "query": query,
        "matches": scored.len(),
        "files_scanned": scanned,
        "result": out,
        "elapsed_ms": started.elapsed().as_millis(),
    }))
}

/// Structure of a single file: every symbol it defines, in line order.
///
/// Nested symbols are indented, so a `fn helper` inside a test module stops
/// presenting as a top-level export. Every refusal names its own cause: a single
/// "no extractable symbols" for a file that does not exist sends the caller off
/// debugging the extension instead of the spelling.
fn outline(ctx: &ToolContext, call: &Value) -> Result<Value> {
    let path = ctx.resolve_path(call)?;
    let symbols = outline_symbols(&path)?;
    let top_level = symbols.iter().filter(|s| s.depth == 0).count();

    let mut out = String::new();
    out.push_str(&format!(
        "outline of {} — {} symbol(s), {top_level} top-level\n\n",
        path.display(),
        symbols.len()
    ));
    for symbol in &symbols {
        let indent = "  ".repeat(symbol.depth);
        out.push_str(&format!(
            "{:>6}  {indent}{} {}\n",
            symbol.line, symbol.kind, symbol.name
        ));
    }
    if symbols.is_empty() {
        out.push_str("(no definitions found — this file may be data, config, or prose)\n");
    }
    Ok(json!({
        "ok": true,
        "action": "outline",
        "file_path": path.to_string_lossy(),
        "symbols": symbols.len(),
        "top_level": top_level,
        "result": out,
    }))
}

/// The symbols of one file, or the reason there are none.
///
/// [`file_symbols`] returns `Option` because a search has to skip whatever it
/// cannot read without failing the whole call. `outline` is aimed at one file the
/// caller named by hand, so every refusal has to say what is actually wrong: a
/// missing file, a directory, an oversized file, a binary and an unindexed
/// extension are five different mistakes with five different fixes.
fn outline_symbols(path: &Path) -> Result<Vec<Symbol>> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
            "no such file: '{}' — check the spelling, or find the real path with action=files",
            path.display()
        ),
        Err(err) => anyhow::bail!("cannot read '{}': {err}", path.display()),
    };
    if meta.is_dir() {
        anyhow::bail!(
            "'{}' is a directory — outline needs a single file; search inside it with \
             action=grep and path='{}'",
            path.display(),
            path.display()
        );
    }
    if meta.len() > MAX_FILE_BYTES {
        anyhow::bail!(
            "'{}' is {} KB, above the {} KB limit — use action=grep to search inside it",
            path.display(),
            meta.len() / 1024,
            MAX_FILE_BYTES / 1024
        );
    }
    let bytes = std::fs::read(path)
        .map_err(|err| anyhow::anyhow!("cannot read '{}': {err}", path.display()))?;
    if bytes.iter().take(8192).any(|b| *b == 0) {
        anyhow::bail!(
            "'{}' looks binary — there is no text to outline",
            path.display()
        );
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!("'{}' is not valid UTF-8 text", path.display()))?;
    let ext = extension_of(path);
    if patterns_for(&ext).is_none() {
        anyhow::bail!(
            "'.{ext}' is not an extension seek indexes — supported: {}. Use action=grep to \
             search it as text, or `read` to see its contents.",
            SUPPORTED_EXTS.join(", ")
        );
    }
    let lines: Vec<&str> = text.split('\n').collect();
    Ok(symbols_for(path, &lines))
}

/// Build a [`Request`] from a call, validating and defaulting every knob.
fn build(ctx: &ToolContext, call: &Value) -> Result<Request> {
    let query = require_query(call, "grep")?;
    let terms: Vec<String> = query.split_whitespace().map(str::to_string).collect();
    anyhow::ensure!(!terms.is_empty(), "seek grep needs a non-empty 'query'");

    // Smart case: a query with any uppercase is treated as case-sensitive, which
    // is what people mean when they type `ToolContext` instead of `toolcontext`.
    let case_sensitive = query.chars().any(|c| c.is_uppercase());
    let word = call["word"].as_bool().unwrap_or(false);
    let mut pattern = String::new();
    if word {
        pattern.push_str(r"\b");
    }
    for (i, term) in terms.iter().enumerate() {
        if i > 0 {
            pattern.push_str(".*");
        }
        pattern.push_str(&regex::escape(term));
    }
    if word {
        pattern.push_str(r"\b");
    }
    let regex = RegexBuilder::new(&pattern)
        .case_insensitive(!case_sensitive)
        .build()?;

    let filter = compile_filter(call)?;

    Ok(Request {
        root: resolve_root(ctx, call)?,
        base: ctx.cwd.clone(),
        terms,
        pattern: Some(regex),
        filter,
        glob: path_filter(call),
        word,
        context: call["context"].as_u64().unwrap_or(0) as usize,
        max_hits: call["max_hits"].as_u64().unwrap_or(40) as usize,
        max_bytes: call["max_bytes"]
            .as_u64()
            .unwrap_or(DEFAULT_MAX_BYTES as u64) as usize,
        hidden: call["hidden"].as_bool().unwrap_or(false),
    })
}

/// The directory a search runs over, confined to the working directory like
/// every other file tool.
fn resolve_root(ctx: &ToolContext, call: &Value) -> Result<PathBuf> {
    match call["path"].as_str().map(str::trim) {
        None | Some("") => Ok(ctx.cwd.clone()),
        Some(raw) => ctx.resolve_file_path(raw),
    }
}

/// Read the optional `glob` argument.
fn path_filter(call: &Value) -> Option<String> {
    call["glob"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Compile the optional `glob` once, for every action that filters by path.
///
/// A malformed glob is the caller's mistake, so it is an error that states the
/// syntax back at them. Silently searching everything instead would look like a
/// tool that ignored its own argument — the worst kind of quiet failure.
fn compile_filter(call: &Value) -> Result<Option<Regex>> {
    match path_filter(call) {
        None => Ok(None),
        Some(glob) => Ok(Some(Regex::new(&glob_to_regex(&glob)).map_err(|e| {
            anyhow::anyhow!(
                "invalid 'glob' '{glob}': {e} — '*' stays within one path segment, '**' crosses them"
            )
        })?)),
    }
}

/// Turn a shell-ish glob into a regex: `*` within a segment, `**` across them.
///
/// `**/` has to swallow its own separator. Emitting `.*` and letting the loop
/// append the `/` as a literal turns "zero or more segments" into "one or more",
/// so `**/*.md` silently refuses every file at the root of the tree — a wrong
/// answer with no error attached, which is the failure mode worth the most care.
fn glob_to_regex(glob: &str) -> String {
    let mut out = String::from("(?i)");
    let mut chars = glob.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' => {
                if chars.peek() == Some(&'*') {
                    chars.next();
                    if chars.peek() == Some(&'/') {
                        chars.next();
                        out.push_str("(?:.*/)?");
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                }
            }
            '?' => out.push_str("[^/]"),
            '.' | '+' | '^' | '$' | '(' | ')' | '|' | '{' | '}' | '[' | ']' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            other => out.push(other),
        }
    }
    out
}

/// Depth-first walk, skipping build output and (by default) dotfiles.
fn walk(root: &Path, hidden: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            if kind.is_dir() {
                if SKIP_DIRS.contains(&name.as_str()) {
                    continue;
                }
                if !hidden && name.starts_with('.') {
                    continue;
                }
                stack.push(entry.path());
            } else if kind.is_file() {
                out.push(entry.path());
                if out.len() >= MAX_FILES {
                    return out;
                }
            }
        }
    }
    out.sort();
    out
}

/// Path relative to `base`, which is the working directory for every caller.
///
/// Deliberately not the search root: `path` narrows *what* is searched, and the
/// answers stay in one coordinate system the caller can paste straight into
/// `read`. Falling back to the full path when a file is not underneath `base`
/// keeps a symlinked or drifted tree from rendering as a nonsense `../..` string.
fn relative(path: &Path, base: &Path) -> PathBuf {
    path.strip_prefix(base)
        .map(PathBuf::from)
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Does this path pass the caller's glob?
///
/// Matched against the same working-directory-relative path the results print,
/// so `glob: 'crates/**/tools/*'` means the same thing whatever `path` is.
fn matches_filter(path: &Path, base: &Path, filter: Option<&Regex>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    filter.is_match(&relative(path, base).to_string_lossy())
}

/// One file's contribution to a search: what matched, what it defines, and the
/// bytes it cost.
///
/// A struct rather than a tuple because the fields are positional and easy to
/// transpose — splicing `lines` into a 4-tuple already risked exactly that.
struct Scanned {
    hits: Vec<Hit>,
    symbols: Vec<Symbol>,
    lines: Vec<String>,
    size: u64,
}

/// Read a file and find every hit plus every definition in it.
///
/// `None` when the file is binary, oversized, or unreadable — skipping is the
/// correct behaviour, not an error, because one bad file must not fail a search.
fn scan(path: &Path, pattern: Option<&Regex>, terms: &[String]) -> Option<Scanned> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    if size > MAX_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;

    let lines: Vec<&str> = text.split('\n').collect();
    let symbols = symbols_for(path, &lines);
    let def_lines: std::collections::HashSet<usize> = symbols.iter().map(|s| s.line).collect();

    let mut hits = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let matched = match pattern {
            Some(re) => re.is_match(line),
            None => terms.iter().any(|t| line.contains(t.as_str())),
        };
        if matched {
            hits.push(Hit {
                line: i + 1,
                text: (*line).to_string(),
                is_definition: def_lines.contains(&(i + 1)),
            });
        }
    }
    let owned: Vec<String> = lines.into_iter().map(String::from).collect();
    Some(Scanned {
        hits,
        symbols,
        lines: owned,
        size,
    })
}

/// Every definition in a file, in line order.
fn file_symbols(path: &Path) -> Option<Vec<Symbol>> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let lines: Vec<&str> = text.split('\n').collect();
    Some(symbols_for(path, &lines))
}

/// Comment syntax, per language family.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CommentStyle {
    /// `//` lines and `/* */` blocks — Rust, JS, C family.
    Slashes,
    /// `#` lines and triple-quoted blocks — Python family.
    Hash,
    /// Nothing worth stripping. Markdown headings are content, not commentary.
    None,
}

fn comment_style(ext: &str) -> CommentStyle {
    match ext {
        "rs" | "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => CommentStyle::Slashes,
        "py" | "pyi" => CommentStyle::Hash,
        _ => CommentStyle::None,
    }
}

/// Does `chars` at `i` begin with `needle`?
fn takes(chars: &[char], i: usize, needle: &str) -> bool {
    let mut want = needle.chars();
    let mut j = i;
    loop {
        match want.next() {
            None => return true,
            Some(c) => {
                if chars.get(j) != Some(&c) {
                    return false;
                }
                j += 1;
            }
        }
    }
}

/// Strip comments, leaving only code.
///
/// This is the difference between a symbol index and `rg 'fn foo'`. Matching a
/// definition against raw lines makes `// TODO: rewrite fn important_thing`
/// indistinguishable from the real declaration, and `def` would then report the
/// comment as the definition — confidently, and wrong.
///
/// Strings are tracked so a `//` inside `"https://…"` is not mistaken for a
/// comment start. Only `"` is tracked for `Slashes`: in Rust a `'` opens a
/// lifetime or char literal that may never visibly close, and swallowing code
/// after it would be worse than the bug being fixed.
fn code_only(lines: &[&str], style: CommentStyle) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut in_block: Option<String> = None;
    for line in lines {
        let mut code = String::with_capacity(line.len());
        let chars: Vec<char> = line.chars().collect();
        let mut quote: Option<char> = None;
        let mut i = 0usize;
        while i < chars.len() {
            if let Some(delim) = in_block.clone() {
                let len = delim.chars().count();
                if takes(&chars, i, &delim) {
                    in_block = None;
                    i += len;
                } else {
                    i += 1;
                }
                continue;
            }
            let c = chars[i];
            if let Some(q) = quote {
                code.push(c);
                if c == '\\' && i + 1 < chars.len() {
                    code.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match style {
                CommentStyle::Slashes => {
                    if c == '/' && i + 1 < chars.len() {
                        if chars[i + 1] == '/' {
                            break;
                        }
                        if chars[i + 1] == '*' {
                            in_block = Some("*/".to_string());
                            i += 2;
                            continue;
                        }
                    }
                    if c == '"' {
                        quote = Some('"');
                    }
                }
                CommentStyle::Hash => {
                    if c == '#' {
                        break;
                    }
                    if c == '"' || c == '\'' {
                        let triple = format!("{c}{c}{c}");
                        if takes(&chars, i, &triple) {
                            in_block = Some(triple);
                            i += 3;
                            continue;
                        }
                        quote = Some(c);
                    }
                }
                CommentStyle::None => {}
            }
            code.push(c);
            i += 1;
        }
        out.push(code);
    }
    out
}

/// Extensions `seek` can index symbols from.
///
/// One list, so the "not indexed" error can name what *is* supported instead of
/// only what is not. [`supported_extensions_match_the_indexer`] keeps it honest.
const SUPPORTED_EXTS: &[&str] = &[
    "rs", "py", "pyi", "js", "jsx", "ts", "tsx", "mjs", "cjs", "md", "markdown",
];

/// Lowercased file extension, empty when there is none.
fn extension_of(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// Definition patterns for an extension, or `None` when the family is unknown.
fn patterns_for(ext: &str) -> Option<&'static [(&'static str, Regex)]> {
    match ext {
        "rs" => Some(&DEFS.rust),
        "py" | "pyi" => Some(&DEFS.python),
        "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => Some(&DEFS.js),
        "md" | "markdown" => Some(&DEFS.markdown),
        _ => None,
    }
}

/// Nesting level from a line's leading whitespace: four columns per level, a tab
/// counting as four. Only `outline` reads it, and only to show structure, so an
/// approximation beats a precise answer that needs a real parser.
fn indent_depth(line: &str) -> usize {
    let mut columns = 0usize;
    for c in line.chars().take_while(|c| *c == ' ' || *c == '\t') {
        columns += if c == '\t' { 4 } else { 1 };
    }
    columns / 4
}

/// Extract symbols from already-split lines, choosing patterns by extension.
fn symbols_for(path: &Path, lines: &[&str]) -> Vec<Symbol> {
    let ext = extension_of(path);
    let Some(patterns) = patterns_for(&ext) else {
        return Vec::new();
    };

    // Match against code only, so prose cannot pose as a declaration.
    let code = code_only(lines, comment_style(&ext));
    let mut found = Vec::new();
    for (i, line) in code.iter().enumerate() {
        for (kind, regex) in patterns {
            let Some(captures) = regex.captures(line) else {
                continue;
            };
            let Some(raw) = captures.get(1) else {
                continue;
            };
            let name = raw.as_str().trim().to_string();
            if name.is_empty() {
                continue;
            }
            found.push(Symbol {
                name,
                kind,
                line: i + 1,
                depth: indent_depth(line),
            });
        }
    }
    found.sort_by_key(|s| s.line);
    found
}

/// Rank one file. Every term is added to the parts so the total stays explainable.
fn score_file(rel: &Path, hits: &[Hit], symbols: &[Symbol], terms: &[String]) -> Score {
    let mut score = Score {
        hits: hits.len() as f64,
        definitions: hits.iter().filter(|h| h.is_definition).count() as f64 * 3.0,
        ..Score::default()
    };

    // A file that *defines* something matching the query is answering the
    // question; a file that mentions it in a comment is not.
    let names: Vec<String> = symbols.iter().map(|s| s.name.to_lowercase()).collect();
    if terms.iter().any(|t| {
        let lowered = t.to_lowercase();
        names.iter().any(|n| n.contains(&lowered))
    }) {
        score.symbol_names = 2.5;
    }

    let path = rel.to_string_lossy().to_lowercase();
    let mut path_score = 0.0;
    if path.starts_with("src/") || path.contains("/src/") {
        path_score += 1.5;
    }
    if path.contains("test") || path.contains("spec") {
        path_score -= 1.0;
    }
    if path.contains("vendor") || path.contains("generated") || path.contains(".snap") {
        path_score -= 4.0;
    }
    score.path = path_score;

    let depth = rel.components().count() as f64;
    score.centrality = -(depth * 0.1);
    score
}

/// Definitions first when ordering a `def` listing.
fn kind_rank(kind: &str) -> u8 {
    match kind {
        "fn" => 0,
        "struct" | "enum" | "class" => 1,
        "trait" | "impl" | "interface" | "type" => 2,
        "const" | "mod" | "macro" => 3,
        _ => 4,
    }
}

/// How closely a symbol's name matches the query: 0 exact, 1 prefix, 2 inside.
///
/// Without this, `def run` answers with `fn marker_quotes_are_stripped_not_
/// truncated` — "run" is genuinely inside "truncated", and both are `fn`s, so
/// kind alone cannot tell the answer apart from the accident.
fn name_rank(name: &str, needle: &str) -> u8 {
    let lowered = name.to_lowercase();
    let needle = needle.to_lowercase();
    if lowered == needle {
        0
    } else if lowered.starts_with(&needle) {
        1
    } else {
        2
    }
}

/// Order `def` answers: closest name first, then strongest kind, then path.
///
/// A function rather than an inline closure so the ordering is testable without
/// a filesystem. The first line of a `def` result *is* the answer, which is
/// exactly why a substring coincidence must not be allowed to occupy it.
fn rank_definitions(found: &mut [(PathBuf, Symbol)], needle: &str) {
    found.sort_by(|a, b| {
        name_rank(&a.1.name, needle)
            .cmp(&name_rank(&b.1.name, needle))
            .then_with(|| kind_rank(a.1.kind).cmp(&kind_rank(b.1.kind)))
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.line.cmp(&b.1.line))
    });
}

/// Greedy subsequence match: does `needle` appear in order within `hay`?
/// Returns the span it covers, which is what makes the ranking meaningful.
fn subsequence_span(needle: &[char], hay: &[char]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let mut ni = 0usize;
    let mut start = None;
    for (hi, ch) in hay.iter().enumerate() {
        if Some(ch) == needle.get(ni) {
            if start.is_none() {
                start = Some(hi);
            }
            ni += 1;
            if ni == needle.len() {
                return Some(hi - start.unwrap() + 1);
            }
        }
    }
    None
}

/// Why the output stopped, and which levers are still worth pulling.
///
/// Two jobs. Name the constraint that actually bound — telling someone to raise
/// `max_bytes` when `max_hits` stopped them sends them round in circles — and
/// leave out remedies already applied, which read as the tool ignoring its own
/// argument.
fn budget_remedy(request: &Request, hit_capped: bool, byte_capped: bool) -> String {
    let kb = request.max_bytes / 1024;
    let reason = match (hit_capped, byte_capped) {
        (true, true) => format!(
            "the `max_hits` cap of {} and the {kb} KB byte budget",
            request.max_hits
        ),
        (true, false) => format!("the `max_hits` cap of {}", request.max_hits),
        (false, true) => format!("the {kb} KB byte budget"),
        (false, false) => "the ranking".to_string(),
    };

    let mut remedies: Vec<String> = Vec::new();
    if hit_capped {
        remedies.push("raise `max_hits`".to_string());
    }
    if byte_capped {
        remedies.push("raise `max_bytes`".to_string());
    }
    if !request.word {
        remedies.push("`word=true`".to_string());
    }
    if request.filter.is_none() {
        remedies.push("`glob` (e.g. '*.rs')".to_string());
    }
    if remedies.is_empty() {
        return reason;
    }
    format!("{reason} — narrow with {}", remedies.join(", "))
}

/// Render ranked grep hits inside the byte budget.
fn render_grep(
    files: &[FileResult],
    request: &Request,
    scanned: usize,
    bytes: u64,
    filter_passed: usize,
    elapsed: std::time::Duration,
) -> String {
    let total_hits: usize = files.iter().map(|f| f.hits.len()).sum();
    let mut out = String::new();
    out.push_str(&format!(
        "seek: {} hit(s) in {} file(s), from {} scanned ({:.1} KB read, {} ms)\n",
        total_hits,
        files.len(),
        scanned,
        bytes as f64 / 1024.0,
        elapsed.as_millis()
    ));
    if files.is_empty() {
        match &request.glob {
            Some(glob) if filter_passed == 0 => out.push_str(&format!(
                "\nNo file matched the glob '{glob}', so the query never ran against anything. \
                 '*' stays within one path segment and '**' crosses them — drop the glob, or \
                 find the real paths with action=files."
            )),
            _ => out.push_str(
                "\nNo matches. Try: fewer terms, a shorter substring, or hidden=true for dotfiles.",
            ),
        }
        return out;
    }

    let mut shown_hits = 0usize;
    let mut hidden_files = 0usize;
    let mut hidden_hits = 0usize;
    // Which constraint actually stopped the output. Naming the wrong one sends
    // the caller to raise a budget that was never the problem.
    let mut hit_capped = false;
    let mut byte_capped = false;

    for file in files {
        if shown_hits >= request.max_hits {
            hit_capped = true;
            hidden_files += 1;
            hidden_hits += file.hits.len();
            continue;
        }
        if out.len() >= request.max_bytes {
            byte_capped = true;
            hidden_files += 1;
            hidden_hits += file.hits.len();
            continue;
        }
        out.push_str(&format!(
            "\n{}  [score {:.1}]\n",
            file.rel.display(),
            file.score.total()
        ));

        let mut in_file = 0usize;
        // Hits claim their lines *first*, so a line that is both a hit and
        // somebody's context keeps its hit marker. Letting context go first would
        // print the hit as plain scaffolding, erasing the definition/mention
        // distinction this tool exists to make. BTreeMap gives line order for free.
        let mut printed: std::collections::BTreeMap<usize, (String, char)> =
            std::collections::BTreeMap::new();
        let mut hit_lines: Vec<usize> = Vec::new();
        for hit in &file.hits {
            if in_file >= request.max_hits {
                hit_capped = true;
                hidden_hits += 1;
                continue;
            }
            if out.len() >= request.max_bytes {
                byte_capped = true;
                hidden_hits += 1;
                continue;
            }
            let gutter = if hit.is_definition { '>' } else { ' ' };
            printed
                .entry(hit.line)
                .or_insert_with(|| (truncate_line(&hit.text), gutter));
            hit_lines.push(hit.line);
            in_file += 1;
            shown_hits += 1;
        }
        // Context is scaffolding *around* the hits: never counted toward
        // `max_hits`, since counting it would make the reported total a lie.
        if request.context > 0 {
            for &line in &hit_lines {
                let from = line.saturating_sub(request.context).max(1);
                let to = (line + request.context).min(file.lines.len());
                for n in from..=to {
                    if printed.contains_key(&n) {
                        continue;
                    }
                    let text = file
                        .lines
                        .get(n - 1)
                        .map(String::as_str)
                        .unwrap_or_default();
                    printed
                        .entry(n)
                        .or_insert_with(|| (truncate_line(text), '-'));
                }
            }
        }
        for (n, (text, gutter)) in &printed {
            out.push_str(&format!("{:>6}{gutter} {}\n", n, text));
        }
        if in_file == 0 {
            hidden_files += 1;
        }
    }

    if hidden_hits > 0 {
        out.push_str(&format!(
            "\n[... {hidden_hits} hit(s) in ~{hidden_files} file(s) hidden by {}]",
            budget_remedy(request, hit_capped, byte_capped)
        ));
    }
    out
}

/// Keep one rendered line short: a 4000-character minified line is not information.
fn truncate_line(line: &str) -> String {
    const LIMIT: usize = 200;
    let trimmed = line.trim_end();
    if trimmed.chars().count() <= LIMIT {
        return trimmed.to_string();
    }
    let mut cut = String::new();
    for ch in trimmed.chars().take(LIMIT) {
        cut.push(ch);
    }
    format!("{cut}…")
}

/// Shared missing-argument error for every action that needs a query.
///
/// One owner, so `grep`, `def` and `files` cannot drift into three different
/// wordings for the same mistake.
fn require_query<'a>(call: &'a Value, action: &str) -> Result<&'a str> {
    call["query"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "seek {action} missing non-empty 'query' — pass the text or symbol name to search for"
            )
        })
}

/// JSON schema for the system prompt. Description-as-interface: routing,
/// invariants, and the recovery path for every failure mode.
pub fn schema() -> Value {
    json!({
        "tool": "seek",
        "description": "Ranked search over the working tree — use this INSTEAD of `bash` + grep/rg for finding code. Unlike grep it ranks results (definition lines beat comments, files that define the symbol beat files that mention it, src/ beats tests/) and caps output on a byte budget that reports what was hidden. Prefer `def` for 'where is X defined' — it finds definitions only, not every mention. `read` is still correct when you already know the file and need its contents; `bash` remains for commands that are not search.",
        "parameters": {
            "action": "string, default 'grep' — one of: grep (ranked text search), def (where a symbol is defined), files (fuzzy path finder, replaces fd), outline (symbol structure of one file)",
            "query": "string, required for grep/def/files — text or symbol name to search for",
            "file_path": "string, required for outline — the file to outline; a missing file, a directory, a binary and an unindexed extension each get their own error naming the fix",
            "path": "string, optional — directory to search from; defaults to the working directory, confined to it. Results are always reported relative to the working directory, so `path` narrows the search without changing the coordinate system",
            "glob": "string, optional — filter paths ('*.rs', 'crates/**/tools/*'); '*' stays within a segment, '**' crosses them",
            "word": "boolean, default false — match whole words only, so 'run' stops matching 'runtime'",
            "context": "integer, default 0 — lines of surrounding context per hit",
            "exact": "boolean, default false — for def: require the symbol name to match exactly instead of containing the query",
            "hidden": "boolean, default false — include dot-directories (skipped by default, along with target/ and node_modules/)",
            "max_hits": "integer, default 40 — ceiling on hits shown, per file and in total",
            "max_bytes": "integer, default 12000 — output budget; truncation states how much was hidden and how to narrow",
            "limit": "integer, default 40 — for def/files: ceiling on entries returned"
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_keeps_single_stars_inside_a_segment() {
        let re = Regex::new(&glob_to_regex("*.rs")).unwrap();
        assert!(re.is_match("main.rs"));
        assert!(re.is_match("crates/domain/src/lib.rs"));
        assert!(!re.is_match("crates/domain/src/lib.py"));
    }

    #[test]
    fn glob_lets_double_stars_cross_segments() {
        let re = Regex::new(&glob_to_regex("crates/**/tools/*")).unwrap();
        assert!(re.is_match("crates/infrastructure/src/tools/seek.rs"));
        assert!(!re.is_match("crates/infrastructure/src/lib.rs"));
    }

    /// `**/` means zero or more segments, so a leading `**/` must still match a
    /// file sitting at the root. Compiling it as `.*/` made `**/*.md` skip every
    /// root-level file while still reporting success on the nested ones — the
    /// partial answer is what made this worth a test of its own.
    #[test]
    fn a_leading_double_star_matches_files_at_the_root() {
        let re = Regex::new(&glob_to_regex("**/*.md")).unwrap();
        assert!(re.is_match("README.md"), "root file must match **/*.md");
        assert!(re.is_match("AGENTS.md"));
        assert!(re.is_match("docs/architecture.md"));
        assert!(re.is_match("crates/api/src/lib.rs".replace("rs", "md").as_str()));
        assert!(!re.is_match("docs/notes.txt"));
    }

    /// The same zero-segment rule applies in the middle: `crates/**/*.rs` has to
    /// reach `crates/lib.rs`, not just files one directory down.
    #[test]
    fn a_middle_double_star_matches_no_intermediate_directory() {
        let re = Regex::new(&glob_to_regex("crates/**/*.rs")).unwrap();
        assert!(re.is_match("crates/lib.rs"), "direct child must match");
        assert!(re.is_match("crates/domain/src/lib.rs"));
        assert!(!re.is_match("docs/lib.rs"));
    }

    #[test]
    fn rust_definitions_are_found_and_classified() {
        let source = "pub async fn run_tool() -> Result<()> {}\nstruct Registry { }\ntrait Port {}\nimpl Port for Registry {}\nconst MAX: usize = 1;";
        let path = Path::new("x.rs");
        let lines: Vec<&str> = source.split('\n').collect();
        let symbols = symbols_for(path, &lines);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"run_tool"), "{names:?}");
        assert!(names.contains(&"Registry"), "{names:?}");
        assert!(names.contains(&"Port"), "{names:?}");
        assert!(names.contains(&"MAX"), "{names:?}");
    }

    #[test]
    fn comments_do_not_count_as_definitions() {
        // The whole reason `def` exists: `rg 'fn foo'` matches this line.
        let lines = vec!["// TODO: rewrite fn important_thing later"];
        let symbols = symbols_for(Path::new("x.rs"), &lines);
        assert!(symbols.is_empty(), "{symbols:?}");
    }

    #[test]
    fn definition_hits_outrank_mentions() {
        let mention = vec![Hit {
            line: 1,
            text: "// see resolve_path".into(),
            is_definition: false,
        }];
        let definition = vec![Hit {
            line: 1,
            text: "pub fn resolve_path() {}".into(),
            is_definition: true,
        }];
        let rel = Path::new("src/a.rs");
        let terms = vec!["resolve_path".to_string()];
        let symbols = Vec::new();
        assert!(
            score_file(rel, &definition, &symbols, &terms).total()
                > score_file(rel, &mention, &symbols, &terms).total()
        );
    }

    #[test]
    fn source_beats_tests_and_shallow_beats_deep() {
        let hits = vec![Hit {
            line: 1,
            text: "x".into(),
            is_definition: false,
        }];
        let symbols = Vec::new();
        let terms = vec!["x".to_string()];
        let src = score_file(Path::new("src/lib.rs"), &hits, &symbols, &terms).total();
        let test = score_file(Path::new("tests/it.rs"), &hits, &symbols, &terms).total();
        let deep = score_file(Path::new("a/b/c/d/e/f.rs"), &hits, &symbols, &terms).total();
        assert!(src > test, "src {src} should beat tests {test}");
        assert!(src > deep, "shallow {src} should beat deep {deep}");
    }

    #[test]
    fn subsequence_matching_ranks_tighter_first() {
        let hay: Vec<char> = "crates/infrastructure/src/tools/seek.rs".chars().collect();
        let tight: Vec<char> = "seek".chars().collect();
        let loose: Vec<char> = "skr".chars().collect();
        let tight_span = subsequence_span(&tight, &hay).unwrap();
        let loose_span = subsequence_span(&loose, &hay).unwrap();
        assert!(
            tight_span < loose_span,
            "tight {tight_span} < loose {loose_span}"
        );
        let missing: Vec<char> = "zzz".chars().collect();
        assert!(subsequence_span(&missing, &hay).is_none());
    }

    #[test]
    fn block_comments_and_doc_lines_are_not_definitions() {
        let lines: Vec<&str> = vec![
            "/*",
            "fn in_block() {}",
            "*/",
            "/// Doc prose about fn in_docs()",
            "//! Module prose about fn in_mod_docs()",
            "fn real() {}",
        ];
        let syms = symbols_for(Path::new("a.rs"), &lines);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["real"], "prose posed as a definition: {syms:?}");
    }

    #[test]
    fn a_comment_marker_inside_a_string_is_not_a_comment() {
        // The naive fix — delete everything after `//` — would destroy this line
        // and lose a real definition.
        let lines: Vec<&str> = vec![
            "const URL: &str = \"https://x.dev/a\";",
            "fn after_url() {}",
        ];
        let syms = symbols_for(Path::new("a.rs"), &lines);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"after_url"), "{names:?}");
    }

    #[test]
    fn python_docstrings_are_not_definitions() {
        let lines: Vec<&str> = vec![
            "\"\"\"",
            "def in_docstring():",
            "\"\"\"",
            "# def in_comment():",
            "def real():",
        ];
        let syms = symbols_for(Path::new("a.py"), &lines);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["real"], "{syms:?}");
    }

    #[test]
    fn markdown_headings_survive_because_hash_is_content_there() {
        let lines: Vec<&str> = vec!["# A Heading", "## Sub", "<!-- fn not_a_heading() -->"];
        let syms = symbols_for(Path::new("a.md"), &lines);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["A Heading", "Sub"], "{syms:?}");
    }

    #[test]
    fn long_lines_are_cut_so_one_file_cannot_eat_the_budget() {
        let long = "x".repeat(500);
        let cut = truncate_line(&long);
        assert!(
            cut.chars().count() <= 201,
            "got {} chars",
            cut.chars().count()
        );
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn context_lines_are_printed_once_and_do_not_count_as_hits() {
        let lines: Vec<String> = (1..=10).map(|n| format!("line {n}")).collect();
        let file = FileResult {
            rel: Path::new("src/a.rs").to_path_buf(),
            hits: vec![
                Hit {
                    line: 5,
                    text: "line 5".into(),
                    is_definition: false,
                },
                Hit {
                    line: 6,
                    text: "line 6".into(),
                    is_definition: false,
                },
            ],
            lines,
            score: Score::default(),
        };
        let request = Request {
            root: PathBuf::from("."),
            base: PathBuf::from("."),
            terms: vec!["line".into()],
            pattern: None,
            filter: None,
            glob: None,
            word: false,
            context: 1,
            max_hits: 40,
            max_bytes: DEFAULT_MAX_BYTES,
            hidden: false,
        };
        let out = render_grep(&[file], &request, 1, 100, 1, std::time::Duration::ZERO);
        // Hits at 5 and 6 with context=1 leave scaffolding only at 4 and 7.
        assert!(out.contains("     4- line 4"), "{out}");
        assert!(out.contains("     7- line 7"), "{out}");
        // The hits keep their hit marker instead of being swallowed by context.
        assert!(out.contains("     5  line 5"), "{out}");
        assert!(out.contains("     6  line 6"), "{out}");
        assert_eq!(out.matches("line 5").count(), 1, "{out}");
        assert!(
            out.contains("2 hit(s)"),
            "context must not inflate the hit count: {out}"
        );
    }

    #[test]
    fn definition_hits_keep_their_marker_even_with_context() {
        let lines: Vec<String> = (1..=4).map(|n| format!("line {n}")).collect();
        let file = FileResult {
            rel: Path::new("src/a.rs").to_path_buf(),
            hits: vec![Hit {
                line: 2,
                text: "line 2".into(),
                is_definition: true,
            }],
            lines,
            score: Score::default(),
        };
        let request = Request {
            root: PathBuf::from("."),
            base: PathBuf::from("."),
            terms: vec!["line".into()],
            pattern: None,
            filter: None,
            glob: None,
            word: false,
            context: 1,
            max_hits: 40,
            max_bytes: DEFAULT_MAX_BYTES,
            hidden: false,
        };
        let out = render_grep(&[file], &request, 1, 100, 1, std::time::Duration::ZERO);
        assert!(
            out.contains("     2> line 2"),
            "definition marker lost: {out}"
        );
        assert!(out.contains("     1- line 1"), "{out}");
        assert!(out.contains("     3- line 3"), "{out}");
    }

    #[test]
    fn kind_rank_puts_functions_first() {
        assert!(kind_rank("fn") < kind_rank("struct"));
        assert!(kind_rank("struct") < kind_rank("trait"));
        assert!(kind_rank("trait") < kind_rank("const"));
    }

    #[test]
    fn the_exact_name_outranks_a_name_that_only_contains_it() {
        // `def run` used to answer with the truncated-name function: "run" is
        // inside "truncated", and both are `fn`s, so kind could not separate them.
        let lines = vec![
            "fn marker_quotes_are_stripped_not_truncated() {}",
            "fn run() {}",
            "fn runtime() {}",
        ];
        let mut found: Vec<(PathBuf, Symbol)> = symbols_for(Path::new("x.rs"), &lines)
            .into_iter()
            .filter(|s| s.name.to_lowercase().contains("run"))
            .map(|s| (PathBuf::from("x.rs"), s))
            .collect();
        rank_definitions(&mut found, "run");

        let names: Vec<&str> = found.iter().map(|f| f.1.name.as_str()).collect();
        assert_eq!(
            names[0], "run",
            "the exact name must take the first line: {names:?}"
        );
        assert_eq!(names[1], "runtime", "a prefix beats a substring: {names:?}");
    }

    #[test]
    fn the_budget_names_the_constraint_that_actually_stopped_it() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        for name in ["a", "b"] {
            std::fs::write(dir.join(name).join("w.rs"), "fn widget() {}\n").unwrap();
        }

        // A generous byte budget with a tight hit cap: only `max_hits` can bind.
        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "query": "widget", "max_hits": 1, "max_bytes": 100000}),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("max_hits"),
            "must name the binding constraint: {body}"
        );
        assert!(
            !body.contains("byte budget"),
            "must not blame a budget that never bound: {body}"
        );
    }

    #[test]
    fn the_budget_does_not_offer_a_lever_already_pulled() {
        let (ctx, dir) = super::super::test_tool_context();
        let many: String = (0..200)
            .map(|i| format!("fn widget_{i}() {{}}\n"))
            .collect();
        std::fs::write(dir.join("many.rs"), many).unwrap();

        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "query": "widget", "word": true, "max_hits": 2}),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(
            !body.contains("`word=true`"),
            "re-advising a flag the caller set reads as ignoring its argument: {body}"
        );
    }

    #[test]
    fn a_glob_that_matches_nothing_is_reported_as_a_glob_problem() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("crates/domain/src")).unwrap();
        std::fs::write(
            dir.join("crates/domain/src/compaction.rs"),
            "fn truncate_to_tail() {}\n",
        )
        .unwrap();

        // '*' stays inside one segment, so this filter selects no file at all and
        // the query never runs against anything.
        let out = super::run(
            &ctx,
            &json!({
                "tool": "seek",
                "query": "truncate_to_tail",
                "glob": "crates/domain/*.rs"
            }),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("crates/domain/*.rs"),
            "must quote the filter back: {body}"
        );
        assert!(
            !body.contains("fewer terms"),
            "blaming the query sends the caller the wrong way: {body}"
        );
    }

    #[test]
    fn unknown_extensions_yield_no_symbols_instead_of_failing() {
        assert!(symbols_for(Path::new("data.json"), &["{}", ""]).is_empty());
    }

    // ---- End-to-end over a real filesystem -------------------------------
    //
    // Everything above tests pure functions. These exercise the parts that can
    // only be wrong in situ: the tree walk, root resolution, the read/size
    // guards, and the budget as the caller actually sees it.

    #[test]
    fn grep_walks_a_real_tree_and_finds_the_hit() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn widget() {}\n").unwrap();

        let out = super::run(&ctx, &json!({"tool": "seek", "query": "widget"})).unwrap();
        assert_eq!(out["files_matched"].as_u64(), Some(1), "{}", out["result"]);
        assert!(
            out["result"].as_str().unwrap().contains("src/lib.rs"),
            "{}",
            out["result"]
        );
    }

    #[test]
    fn build_output_is_never_searched() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/junk.rs"), "pub fn widget() {}\n").unwrap();

        let out = super::run(&ctx, &json!({"tool": "seek", "query": "widget"})).unwrap();
        assert_eq!(out["files_matched"].as_u64(), Some(0), "{}", out["result"]);
    }

    /// The end-to-end form of the bug the unit tests caught: `def` must point at
    /// the declaration, not at the comment describing it.
    #[test]
    fn def_reports_the_declaration_not_the_comment() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::write(
            dir.join("a.rs"),
            "// TODO: rewrite fn widget later\npub fn widget() {}\n",
        )
        .unwrap();

        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "def", "query": "widget"}),
        )
        .unwrap();
        assert_eq!(
            out["definitions_found"].as_u64(),
            Some(1),
            "{}",
            out["result"]
        );
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("a.rs:2:"),
            "must point at the declaration: {body}"
        );
    }

    #[test]
    fn the_budget_says_what_it_hid_instead_of_looking_exhaustive() {
        let (ctx, dir) = super::super::test_tool_context();
        let many: String = (0..200)
            .map(|i| format!("fn widget_{i}() {{}}\n"))
            .collect();
        std::fs::write(dir.join("many.rs"), many).unwrap();

        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "query": "widget", "max_bytes": 300}),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("hidden by the"),
            "silent truncation reads as 'there is nothing else': {body}"
        );
        assert!(
            out["hits_matched"].as_u64().unwrap_or(0) > 40,
            "the total must stay honest about what exists"
        );
    }

    #[test]
    fn files_finds_paths_by_subsequence() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("src/tools")).unwrap();
        std::fs::write(dir.join("src/tools/seek.rs"), "").unwrap();
        std::fs::write(dir.join("src/tools/other.rs"), "").unwrap();

        // Contiguous: s(10) e(11) e(12) k(13) in "src/tools/seek.rs".
        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "files", "query": "seek"}),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(body.contains("src/tools/seek.rs"), "{body}");
        assert!(
            !body.contains("other.rs"),
            "a path missing one of the letters must not match: {body}"
        );

        // Non-contiguous: s(0) t(4) s(8) e(10) e(11) k(12) — scattered across
        // directories, which is the entire point of `files` over a plain glob.
        let fuzzy = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "files", "query": "stseek"}),
        )
        .unwrap();
        assert!(
            fuzzy["result"]
                .as_str()
                .unwrap()
                .contains("src/tools/seek.rs"),
            "{}",
            fuzzy["result"]
        );
    }

    #[test]
    fn outline_lists_the_symbols_of_one_file() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::write(dir.join("a.rs"), "pub struct Thing;\npub fn go() {}\n").unwrap();

        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "outline", "file_path": "a.rs"}),
        )
        .unwrap();
        assert_eq!(out["symbols"].as_u64(), Some(2), "{}", out["result"]);
    }

    /// `SUPPORTED_EXTS` exists to be named in an error message, so a drift from
    /// what `patterns_for` actually indexes would be a quiet lie in the one place
    /// the caller is already confused.
    #[test]
    fn supported_extensions_match_the_indexer() {
        for ext in SUPPORTED_EXTS {
            assert!(patterns_for(ext).is_some(), "{ext} claimed but not indexed");
        }
        assert!(patterns_for("json").is_none());
        assert!(patterns_for("toml").is_none());
    }

    #[test]
    fn indent_depth_counts_four_columns_a_level() {
        assert_eq!(indent_depth("fn top() {}"), 0);
        assert_eq!(indent_depth("    fn nested() {}"), 1);
        assert_eq!(indent_depth("        fn deeper() {}"), 2);
        assert_eq!(indent_depth("\tfn tabbed() {}"), 1);
    }

    /// The bug this replaced: `outline` on a path that does not exist blamed the
    /// extension, sending the caller to debug a suffix on a file that was never
    /// there.
    #[test]
    fn outline_names_a_missing_file_instead_of_blaming_the_extension() {
        let (ctx, _dir) = super::super::test_tool_context();
        let err = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "outline", "file_path": "nope.rs"}),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no such file"), "{err}");
        assert!(
            err.contains("action=files"),
            "must offer a way forward: {err}"
        );
        assert!(!err.contains("unsupported extension"), "{err}");
    }

    #[test]
    fn outline_names_the_unsupported_extension_and_what_is_supported() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::write(dir.join("data.json"), "{\"a\": 1}\n").unwrap();
        let err = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "outline", "file_path": "data.json"}),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("json"),
            "must name the offending extension: {err}"
        );
        assert!(
            err.contains("supported: "),
            "must name what it does support: {err}"
        );
    }

    #[test]
    fn outline_points_a_directory_at_grep() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let err = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "outline", "file_path": "src"}),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("is a directory"), "{err}");
        assert!(
            err.contains("action=grep"),
            "must offer the alternative: {err}"
        );
    }

    /// An empty `files` result used to be an empty string, which reads as "the
    /// tree is empty" — the same lie silent truncation tells.
    #[test]
    fn files_says_what_to_try_when_nothing_matches() {
        let (ctx, _dir) = super::super::test_tool_context();
        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "files", "query": "xyzqq"}),
        )
        .unwrap();
        assert_eq!(out["matches"].as_u64(), Some(0));
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("Try:"),
            "an empty result must carry a remedy: {body}"
        );
    }

    /// `path` narrows the search, not the coordinate system. A result the caller
    /// has to mentally re-root before pasting into `read` is a small tax paid on
    /// every narrowed search.
    #[test]
    fn results_stay_relative_to_the_working_directory_not_the_search_root() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("crates/inner/src/tools")).unwrap();
        std::fs::write(
            dir.join("crates/inner/src/tools/seek.rs"),
            "pub fn widget() {}\n",
        )
        .unwrap();

        let out = super::run(
            &ctx,
            &json!({
                "tool": "seek",
                "query": "widget",
                "path": "crates/inner/src/tools",
            }),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("crates/inner/src/tools/seek.rs"),
            "a narrowed `path` must not change how results are printed: {body}"
        );
    }

    /// The same glob has to mean the same thing whatever `path` is, or narrowing a
    /// search silently changes which files it matches.
    #[test]
    fn a_glob_still_matches_when_the_search_is_narrowed() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("crates/inner/src/tools")).unwrap();
        std::fs::write(
            dir.join("crates/inner/src/tools/seek.rs"),
            "pub fn widget() {}\n",
        )
        .unwrap();

        let out = super::run(
            &ctx,
            &json!({
                "tool": "seek",
                "query": "widget",
                "path": "crates/inner/src/tools",
                "glob": "crates/**/tools/*",
            }),
        )
        .unwrap();
        assert_eq!(
            out["files_matched"].as_u64(),
            Some(1),
            "the glob is working-directory-relative: {}",
            out["result"]
        );
    }

    #[test]
    fn outline_indents_nested_symbols_and_reports_the_top_level_count() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::write(
            dir.join("a.rs"),
            "pub struct Top;\n\nmod tests {\n    fn nested() {}\n}\n",
        )
        .unwrap();

        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "outline", "file_path": "a.rs"}),
        )
        .unwrap();
        assert_eq!(out["symbols"].as_u64(), Some(3), "{}", out["result"]);
        assert_eq!(out["top_level"].as_u64(), Some(2), "{}", out["result"]);
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("  fn nested"),
            "nested symbol must be indented: {body}"
        );
    }

    #[test]
    fn an_unknown_action_names_the_ones_that_exist() {
        let (ctx, dir) = super::super::test_tool_context();
        let err = super::run(&ctx, &json!({"tool": "seek", "action": "grepk"})).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("grep") && msg.contains("outline"), "{msg}");
        let _ = dir;
    }
}
