//! `@path` parsing and image attachment resolution.
use std::path::{Path, PathBuf};

use crate::config::Config;

/// Line separator, as a char so `split_inclusive` needs no escaped literal.
pub(crate) const LINE_FEED: char = '\u{a}';

/// Parse image attachments from user text (Review 3.7).
///
/// Two forms are recognised:
///
/// * `@path` — an explicit marker. The path runs to the end of the line with
///   trailing whitespace and one matching quote pair removed, so paths with
///   spaces work: `@/home/my pics/a.png`.
/// * a bare `name.ext` token — a *candidate* only. It is attached when the
///   file exists, but "look at logo.png" and "rename logo.png" are
///   indistinguishable, so the caller surfaces unresolved refs as a Note
///   rather than failing the turn.
///
/// Returns `(cleaned_text, candidates)`. `cleaned_text` is empty only when
/// the whole message was markers; otherwise the original prose is preserved
/// verbatim so the model keeps the user's wording.
pub(crate) fn parse_user_attachments(text: &str) -> (String, Vec<String>) {
    let mut candidates: Vec<String> = Vec::new();
    // Byte span each `@` marker consumed, so the bare-token pass skips them.
    let mut claimed: Vec<(usize, usize)> = Vec::new();

    let mut line_start = 0usize;
    for line in text.split_inclusive(LINE_FEED) {
        let line_end = line_start + line.len();
        let mut search_from = line_start;
        while let Some(relative) = line[search_from - line_start..].find('@') {
            let at = search_from + relative;
            // `at` is an absolute offset into `text`, so the rest of the line
            // must be sliced from `text` too — slicing `line` with `at` only
            // works on the first line and panics the worker on any later one
            // (a 26KB force-loaded skill tripped this on its `@onready` lines).
            let (candidate, consumed) = marker_path(&text[at + 1..line_end]);
            if !candidate.is_empty() && looks_like_image_path(&candidate) {
                candidates.push(candidate);
                // Claim exactly the marker plus its path, so any prose before
                // and after it stays part of the message. The span starts at
                // the `@` itself: starting at `line_start` made two markers on
                // one line share an origin, and the second removal then sliced
                // `text[end1..line_start]` — start past end — which panicked.
                claimed.push((at, at + 1 + consumed));
            }
            // A `@` that is not an image (an email, a mention) claims nothing,
            // so it stays prose and the bare-token pass still sees the region.
            search_from = at + 1;
        }
        line_start = line_end;
    }

    // Bare tokens, skipping anything a marker already claimed. Their spans
    // join `claimed` so the leftover-text check below sees them too.
    let bare = bare_image_tokens(text, &claimed);
    for (start, end, token) in bare {
        candidates.push(token);
        claimed.push((start, end));
    }
    claimed.sort();

    // No attachment reference anywhere: the message is prose and is returned
    // verbatim, never as empty text.
    if candidates.is_empty() {
        return (text.to_string(), Vec::new());
    }
    // Empty cleaned text means `build_user_message` substitutes the analyze
    // prompt. That is only right when the message *was* the attachment: drop
    // the claimed spans and keep the text only if real prose is left.
    let mut remaining = String::new();
    let mut cursor = 0usize;
    for (start, end) in &claimed {
        // Spans are sorted, but they can still overlap (a bare token nested in
        // a marker span). Never slice backwards: that panics.
        if *end <= cursor {
            continue;
        }
        let from = (*start).max(cursor);
        remaining.push_str(&text[cursor..from]);
        cursor = *end;
    }
    remaining.push_str(&text[cursor..]);
    // Real prose means actual words, not leftover punctuation or a stray
    // " and ": `compare a.png and @b.png` must reach the model with its
    // wording, not as a bare "analyze the attached image(s)".
    let has_prose = remaining.chars().any(char::is_alphanumeric);
    let cleaned = if has_prose {
        text.to_string()
    } else {
        String::new()
    };

    let mut unique: Vec<String> = Vec::new();
    for candidate in candidates {
        if !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }
    (cleaned, unique)
}

/// Quote characters a path may be wrapped in, as byte values (34 = " ,
/// 39 = ' , 96 = `) so the list needs no escaped literals.
const QUOTE_CHARS: [char; 3] = [34u8 as char, 39u8 as char, 96u8 as char];

/// The path an `@` marker denotes.
///
/// Quoting decides where the path ends, which is the only way to express a
/// path with spaces unambiguously:
///   * `@"my pics/a.png"` — the closing quote ends the path, so the remainder
///     after it is prose;
///   * `@my pics/a.png` with nothing else on the line — the whole remainder,
///     spaces included;
///   * `@logo.png rest` — just the next token, so prose is not swallowed.
fn marker_path(raw: &str) -> (String, usize) {
    let trimmed = raw.trim_start();
    let leading = raw.len() - trimmed.len();
    // A quoted path: take everything up to the matching closing quote.
    if let Some(quote) = QUOTE_CHARS.iter().find(|q| trimmed.starts_with(**q)) {
        let width = quote.len_utf8();
        let body = &trimmed[width..];
        if let Some(close) = body.find(*quote) {
            return (body[..close].to_string(), leading + width + close + width);
        }
        // Unterminated quote: fall through to the token rules.
    }
    // Unquoted: prefer the longest image-looking span, so `@my pics/a.png`
    // works even mid-sentence, and fall back to the next token otherwise.
    if let Some((path, consumed)) = longest_image_span(trimmed) {
        return (path, leading + consumed);
    }
    let token = trimmed.find(' ').map_or(trimmed, |space| &trimmed[..space]);
    let path = trim_path_punct(token);
    (path.to_string(), leading + path.len())
}

/// Characters that can trail a path in prose without belonging to it, as a
/// char predicate so the set needs no escaped literals.
fn is_path_punct(c: char) -> bool {
    "\"'()[]{}<>,;:!?".contains(c)
}

/// Strip trailing prose punctuation from a candidate path, so `(@shot.png)`
/// and a sentence-final `logo.png.` still resolve to the file.
fn trim_path_punct(s: &str) -> &str {
    let trimmed = s.trim_end_matches(is_path_punct);
    if trimmed.is_empty() {
        s
    } else {
        trimmed
    }
}

/// The longest leading span of `value` that looks like an image path, i.e.
/// the last whitespace-delimited word ending in an image extension. Returns
/// the span and its byte length; `None` when no word qualifies.
fn longest_image_span(value: &str) -> Option<(String, usize)> {
    // A later `@` opens the next marker, so this path cannot run past it:
    // `compare a.png @b.png` must not swallow the second marker into one path.
    let limit = value.find('@').unwrap_or(value.len());
    // Every candidate end is a whitespace boundary or the end of the value.
    let mut ends: Vec<usize> = value[..limit]
        .match_indices(char::is_whitespace)
        .map(|(index, _)| index)
        .collect();
    ends.push(limit);

    let mut best: Option<(String, usize)> = None;
    for end in ends {
        // Trailing punctuation is not part of the path, so `@a.png),` still
        // resolves to `a.png`.
        let path = trim_path_punct(value[..end].trim_end());
        if path.is_empty() || !looks_like_image_path(path) {
            continue;
        }
        // `path` is a prefix of `value`, so its own length is the consumed
        // offset — the punctuation stays claimable prose.
        if best.as_ref().is_none_or(|(_, len)| path.len() > *len) {
            best = Some((path.to_string(), path.len()));
        }
    }
    best
}

/// Image-looking whitespace-delimited tokens outside every claimed span.
/// Trailing punctuation is trimmed, since a sentence-final `logo.png.` is not
/// part of the path.
fn bare_image_tokens(text: &str, claimed: &[(usize, usize)]) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    // Whitespace-delimited spans, including a trailing token that has no
    // whitespace after it (`"logo.png"` on its own).
    let mut boundaries: Vec<usize> = text
        .match_indices(char::is_whitespace)
        .map(|(index, _)| index)
        .collect();
    boundaries.push(text.len());

    let mut from = 0usize;
    for boundary in boundaries {
        if from < boundary {
            let token = &text[from..boundary];
            let cleaned = token.trim_matches(|c: char| "\"'()[]{}<>,;".contains(c));
            if looks_like_image_path(cleaned) {
                // Span of the cleaned token, so surrounding punctuation stays
                // part of the prose rather than being consumed.
                let span_start = from + token.find(cleaned).unwrap_or(0);
                let span_end = span_start + cleaned.len();
                // Skip tokens that *overlap* a claimed marker span. Testing the
                // whole token for containment let `(@shot.png)` through as a
                // second candidate for the same file.
                let claimed_already = claimed
                    .iter()
                    .any(|(a, b)| span_start < *b && span_end > *a);
                if !claimed_already {
                    out.push((span_start, span_end, cleaned.to_string()));
                }
            }
        }
        from = boundary + 1;
    }
    out
}

pub(crate) fn looks_like_image_path(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Resolve attachment candidates leniently: existing files become paths,
/// everything else is reported back as an unresolved reference. A filename
/// *mentioned* in prose must never abort the user's turn (Review M1) — the
/// caller surfaces unresolved refs as a transcript Note.
pub(crate) fn resolve_image_paths(
    config: &Config,
    paths: &[String],
) -> (Vec<PathBuf>, Vec<String>) {
    let mut resolved = Vec::new();
    let mut unresolved = Vec::new();
    for raw in paths {
        let p = Path::new(raw);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            config.workdir.join(p)
        };
        match std::fs::metadata(&full) {
            Ok(meta) if meta.is_file() => resolved.push(full),
            _ => unresolved.push(raw.clone()),
        }
    }
    (resolved, unresolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::testutil::temp_config;

    use super::super::vision::effective_user_text;
    const DQ: &str = "\"";

    #[test]
    fn prose_mentioning_missing_images_keeps_the_turn() {
        let (config, _dir) = temp_config();
        let original = "rename logo.png to banner.png";
        let (text, candidates) = parse_user_attachments(original);
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert_eq!(candidates.len(), 2);
        assert!(resolved.is_empty());
        assert_eq!(
            unresolved,
            vec!["logo.png".to_string(), "banner.png".to_string()]
        );
        assert_eq!(text, original, "prose is kept verbatim");
        assert_eq!(
            effective_user_text(original, &text, &candidates, &resolved),
            original
        );
    }

    #[test]
    fn existing_image_refs_resolve_and_prose_survives() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("shot.png"), "fake png").unwrap();
        let (text, candidates) = parse_user_attachments("look at shot.png please");
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert_eq!(resolved, vec![dir.join("shot.png")]);
        assert!(unresolved.is_empty());
        assert_eq!(text, "look at shot.png please");
    }

    #[test]
    fn directories_are_unresolved_not_attached() {
        let (config, dir) = temp_config();
        std::fs::create_dir_all(dir.join("pics.png")).unwrap();
        let (_, candidates) = parse_user_attachments("pics.png");
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert!(resolved.is_empty());
        assert_eq!(unresolved, vec!["pics.png".to_string()]);
    }

    #[test]
    fn all_refs_unresolved_falls_back_to_original_text() {
        let (config, _dir) = temp_config();
        let original = "@missing.png";
        let (text, candidates) = parse_user_attachments(original);
        assert!(text.is_empty(), "an all-refs message strips to empty");
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert!(resolved.is_empty());
        assert_eq!(unresolved, vec!["missing.png".to_string()]);
        assert_eq!(
            effective_user_text(original, &text, &candidates, &resolved),
            original
        );
    }

    /// Review 3.7: an `@` marker runs to the end of the line, so a path with
    /// spaces is expressible. The old whitespace split could not represent it.
    #[test]
    fn marker_paths_may_contain_spaces() {
        let (config, dir) = temp_config();
        std::fs::create_dir_all(dir.join("my pics")).unwrap();
        std::fs::write(dir.join("my pics/a.png"), "x").unwrap();
        let (text, candidates) = parse_user_attachments("look: @my pics/a.png ok");
        assert_eq!(candidates, vec!["my pics/a.png".to_string()]);
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert_eq!(resolved, vec![dir.join("my pics/a.png")]);
        assert!(unresolved.is_empty());
        assert_eq!(text, "look: @my pics/a.png ok", "prose is kept");
    }

    /// A marker quoted in prose keeps its path intact.
    #[test]
    fn marker_quotes_are_stripped_not_truncated() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("a b.png"), "x").unwrap();
        let quoted = format!("see @{}a b.png{} now", DQ, DQ);
        let (_, candidates) = parse_user_attachments(&quoted);
        assert_eq!(candidates, vec!["a b.png".to_string()]);
        let (resolved, _) = resolve_image_paths(&config, &candidates);
        assert_eq!(resolved, vec![dir.join("a b.png")]);
    }

    /// A marker-only message still collapses to empty text, so the analyze
    /// prompt is substituted rather than sending "@shot.png".
    #[test]
    fn marker_only_message_becomes_empty_text() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("shot.png"), "x").unwrap();
        let (text, candidates) = parse_user_attachments("@shot.png");
        assert_eq!(candidates, vec!["shot.png".to_string()]);
        assert!(
            text.trim().is_empty(),
            "marker-only text collapses: {text:?}"
        );
        let (resolved, _) = resolve_image_paths(&config, &candidates);
        assert_eq!(resolved, vec![dir.join("shot.png")]);
    }

    /// An `@` that is not an image path is left alone entirely.
    #[test]
    fn non_image_at_signs_are_not_attachments() {
        let (_config, _dir) = temp_config();
        let original = "mail someone@example.com about it";
        let (text, candidates) = parse_user_attachments(original);
        assert!(candidates.is_empty());
        assert_eq!(text, original);
    }

    /// B1: two markers on one line used to record spans sharing `line_start`,
    /// so the second removal sliced start > end and panicked the worker.
    #[test]
    fn two_image_markers_on_one_line_do_not_panic_and_preserve_prose() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("a.png"), "x").unwrap();
        std::fs::write(dir.join("b.png"), "x").unwrap();
        let (text, candidates) = parse_user_attachments("compare @a.png with @b.png now");
        assert_eq!(
            candidates,
            vec!["a.png".to_string(), "b.png".to_string()],
            "both markers are found, in order"
        );
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert_eq!(resolved.len(), 2);
        assert!(unresolved.is_empty());
        assert_eq!(text, "compare @a.png with @b.png now", "prose survives");
    }

    /// B1's quieter half: prose *before* a marker was swallowed, because the
    /// claimed span started at the line origin.
    #[test]
    fn prose_before_a_marker_is_not_swallowed() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("b.png"), "x").unwrap();
        let (text, candidates) = parse_user_attachments("compare a.png and @b.png");
        assert!(candidates.contains(&"b.png".to_string()));
        let (resolved, _) = resolve_image_paths(&config, &candidates);
        assert_eq!(resolved, vec![dir.join("b.png")]);
        // The user's wording must reach the model, not the generic prompt.
        assert!(
            !text.trim().is_empty(),
            "leading prose is preserved, not replaced by the analyze prompt"
        );
        assert!(text.contains("compare"), "wording kept: {text:?}");
    }

    /// A marker glued to punctuation claims only the path itself.
    #[test]
    fn marker_adjacent_to_punctuation_claims_only_the_path() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("shot.png"), "x").unwrap();
        let (text, candidates) = parse_user_attachments("(@shot.png), ok?");
        assert_eq!(candidates, vec!["shot.png".to_string()]);
        let (resolved, _) = resolve_image_paths(&config, &candidates);
        assert_eq!(resolved, vec![dir.join("shot.png")]);
        assert_eq!(text, "(@shot.png), ok?", "surrounding punctuation stays");
    }

    /// Multi-byte prose before a marker must not shift the byte spans.
    #[test]
    fn cjk_and_emoji_before_a_marker_keep_byte_offsets() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("a.png"), "x").unwrap();
        std::fs::write(dir.join("b.png"), "x").unwrap();
        let (text, candidates) = parse_user_attachments("看看这个 ❤️ @a.png 和 @b.png 一样吗");
        assert_eq!(candidates, vec!["a.png".to_string(), "b.png".to_string()]);
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert_eq!(resolved.len(), 2);
        assert!(unresolved.is_empty());
        assert_eq!(text, "看看这个 ❤️ @a.png 和 @b.png 一样吗");
    }

    /// A path cannot run past a following `@`, which opens the next marker.
    #[test]
    fn marker_path_stops_at_the_next_marker() {
        let (_config, _dir) = temp_config();
        let (_, candidates) = parse_user_attachments("@a.png @b.png");
        assert_eq!(candidates, vec!["a.png".to_string(), "b.png".to_string()]);
    }

    /// An image marker after the first line: `at` is an absolute offset, and
    /// the old code used it to slice the current *line* — on a second line
    /// that index runs past the line's end (panic) or reads the wrong prose.
    /// The first line here is longer than the second so the old slice is
    /// guaranteed out of bounds.
    #[test]
    fn image_marker_after_the_first_line_is_found_and_does_not_panic() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("b.png"), "x").unwrap();
        let message = "the first line is deliberately longer than the second\n@b.png here";
        let (text, candidates) = parse_user_attachments(message);
        assert_eq!(candidates, vec!["b.png".to_string()]);
        let (resolved, unresolved) = resolve_image_paths(&config, &candidates);
        assert_eq!(resolved, vec![dir.join("b.png")]);
        assert!(unresolved.is_empty());
        assert!(
            text.contains("deliberately"),
            "prose survives on both lines: {text:?}"
        );
    }

    /// The skill-load shape: a long multi-line message whose later lines carry
    /// non-image `@` tokens (GDScript `@onready`/`@export` annotations) must
    /// pass through untouched. The old code sliced before it ever checked
    /// whether the token was an image, so even harmless `@` prose panicked.
    #[test]
    fn non_image_at_tokens_on_later_lines_pass_through() {
        let original =
            "follow the skill\n@onready var sprite: Sprite2D = $Sprite2D\n@export var hp := 5";
        let (text, candidates) = parse_user_attachments(original);
        assert!(candidates.is_empty());
        assert_eq!(text, original, "verbatim prose, no panic");
    }
}
