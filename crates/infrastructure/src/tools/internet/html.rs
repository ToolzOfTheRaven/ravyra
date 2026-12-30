//! HTML text helpers shared by the `fetch` action: entity decoding and
//! whitespace collapsing. Used by the DOM tokenizer in [`super::dom`] and the
//! page renderer in [`super::page`].

use regex::Regex;
use std::sync::OnceLock;

/// Compiles a regex once and memoizes it for the process lifetime — every page
/// re-runs the same patterns, and recompiling them per page would dominate the
/// parse cost.
macro_rules! static_regex {
    ($name:ident, $pattern:literal) => {
        fn $name() -> &'static Regex {
            static RE: OnceLock<Regex> = OnceLock::new();
            RE.get_or_init(|| {
                Regex::new($pattern).unwrap_or_else(|error| {
                    panic!("invalid built-in regex {:?}: {error}", $pattern)
                })
            })
        }
    };
}

static_regex!(nbsp_re, r"(?i)&nbsp;");
static_regex!(quot_re, r"(?i)&quot;");
static_regex!(apos_re, r"(?i)&apos;");
static_regex!(num_dec_re, r"&#(\d{1,5});");
static_regex!(num_hex_re, r"(?i)&#x([0-9a-f]{1,5});");
static_regex!(lt_re, r"(?i)&lt;");
static_regex!(gt_re, r"(?i)&gt;");
static_regex!(amp_re, r"(?i)&amp;");
static_regex!(whitespace_re, r"\s+");

/// Collapses all whitespace runs to single spaces and trims.
pub fn collapse_ws(text: &str) -> String {
    whitespace_re().replace_all(text, " ").trim().to_string()
}

/// Decodes the HTML entities a page actually emits, in a fixed order: numeric
/// refs before `&lt;`/`&gt;`/`&amp;` so double encoding (e.g. `&amp;lt;`)
/// resolves one level correctly, and `&amp;` last so it never re-expands into
/// other entities.
pub fn decode_entities(text: &str) -> String {
    let mut out = text.to_string();
    out = nbsp_re().replace_all(&out, " ").into_owned();
    out = quot_re().replace_all(&out, "\"").into_owned();
    out = apos_re().replace_all(&out, "'").into_owned();
    out = num_dec_re()
        .replace_all(&out, |caps: &regex::Captures| {
            safe_code_point(caps[1].parse::<u32>().unwrap_or(u32::MAX))
        })
        .into_owned();
    out = num_hex_re()
        .replace_all(&out, |caps: &regex::Captures| {
            safe_code_point(u32::from_str_radix(&caps[1], 16).unwrap_or(u32::MAX))
        })
        .into_owned();
    out = lt_re().replace_all(&out, "<").into_owned();
    out = gt_re().replace_all(&out, ">").into_owned();
    out = amp_re().replace_all(&out, "&").into_owned();
    out
}

/// Maps a code point to its character, or to the empty string when it is
/// invalid (surrogates, out-of-range) — dropping it rather than emitting a
/// replacement character, which would show up as visible noise in the page.
fn safe_code_point(code_point: u32) -> String {
    char::from_u32(code_point).map_or_else(String::new, |c| c.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_entities_in_the_safe_order() {
        assert_eq!(decode_entities("&lt;script&gt;"), "<script>");
        assert_eq!(decode_entities("a &amp; b"), "a & b");
        assert_eq!(decode_entities("caf&eacute;"), "caf&eacute;"); // unknown entity passes through
        assert_eq!(decode_entities("&#65;&#x42;"), "AB");
        assert_eq!(decode_entities("&#xD800;"), ""); // surrogate dropped
        assert_eq!(decode_entities("&#55296;"), ""); // decimal surrogate dropped
        assert_eq!(decode_entities("&#99999999;"), "&#99999999;"); // >5 digits: no match, passes through
    }

    #[test]
    fn collapses_whitespace_runs() {
        assert_eq!(collapse_ws("  a \n\t b  "), "a b");
    }
}
