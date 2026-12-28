//! HTML extraction helpers shared by the `search` and `fetch` actions:
//! anchor scanning, attribute extraction, entity decoding, URL normalization,
//! and readable-text extraction. Ported from pi's tor-search.ts /
//! tor_website_grabber.ts HTML handling.

use regex::Regex;
use std::sync::OnceLock;

/// Compiles a regex once and memoizes it for the process lifetime — search
/// engines re-run the same pattern lists on every call, and recompiling them
/// per call would dominate the parse cost.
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

static_regex!(anchor_re, r"(?is)<a\b([^>]*)>(.*?)</a>");
static_regex!(
    attr_re,
    r#"([\w:-]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s">]+))"#
);
// The regex crate has no backreferences, so each hidden-tag family gets its
// own closing-tag pattern instead of one `</\1>` alternation.
static_regex!(script_block_re, r"(?is)<script\b.*?</script>");
static_regex!(style_block_re, r"(?is)<style\b.*?</style>");
static_regex!(noscript_block_re, r"(?is)<noscript\b.*?</noscript>");
static_regex!(svg_block_re, r"(?is)<svg\b.*?</svg>");
static_regex!(any_tag_re, r"<[^>]*>");
static_regex!(nbsp_re, r"(?i)&nbsp;");
static_regex!(quot_re, r"(?i)&quot;");
static_regex!(apos_re, r"(?i)&apos;");
static_regex!(num_dec_re, r"&#(\d{1,5});");
static_regex!(num_hex_re, r"(?i)&#x([0-9a-f]{1,5});");
static_regex!(lt_re, r"(?i)&lt;");
static_regex!(gt_re, r"(?i)&gt;");
static_regex!(amp_re, r"(?i)&amp;");
static_regex!(uddg_re, r#"[?&]uddg=([^&"' ]+)"#);
static_regex!(whitespace_re, r"\s+");
static_regex!(head_tag_re, r"(?i)<(head|meta|title|link)\b[^>]*>");
static_regex!(br_re, r"(?i)<br\s*/?>");
static_regex!(block_close_re, r"(?i)</(p|div|li|h[1-6]|tr)\s*>");
static_regex!(li_open_re, r"(?i)<li\b[^>]*>");
static_regex!(space_re, r"[ \t]+");
static_regex!(blank_lines_re, r"\n{3,}");

/// One `<a>` tag: its attributes (names lowercased, values entity-decoded)
/// and the raw inner markup.
pub struct Anchor {
    pub attrs: Vec<(String, String)>,
    pub inner: String,
}

/// All `<a ...>...</a>` anchors in `html`, in document order.
pub fn anchors(html: &str) -> Vec<Anchor> {
    anchor_re()
        .captures_iter(html)
        .map(|caps| Anchor {
            attrs: extract_attributes(&caps[1]),
            inner: caps[2].to_string(),
        })
        .collect()
}

/// Parses `key="value"` / `key='value'` / `key=value` pairs out of a tag's
/// attribute markup; the first occurrence of a name wins (browsers ignore
/// later duplicates, so the port does too).
pub fn extract_attributes(markup: &str) -> Vec<(String, String)> {
    let mut attrs: Vec<(String, String)> = Vec::new();
    for caps in attr_re().captures_iter(markup) {
        let name = caps[1].to_ascii_lowercase();
        if attrs.iter().any(|(existing, _)| *existing == name) {
            continue;
        }
        let value = caps
            .get(2)
            .or_else(|| caps.get(3))
            .or_else(|| caps.get(4))
            .map_or("", |m| m.as_str());
        attrs.push((name, decode_entities(value)));
    }
    attrs
}

/// Looks up one attribute by (lowercased) name.
pub fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// The `class` attribute split into whitespace-separated tokens.
pub fn class_tokens(attrs: &[(String, String)]) -> Vec<&str> {
    attr(attrs, "class").map_or_else(Vec::new, |class| class.split_whitespace().collect())
}

/// Removes script/style/noscript blocks — and svg too when `include_svg` —
/// so their contents never leak into visible text.
fn strip_hidden_blocks(text: &str, include_svg: bool) -> String {
    let text = script_block_re().replace_all(text, " ");
    let text = style_block_re().replace_all(&text, " ");
    let text = noscript_block_re().replace_all(&text, " ");
    if include_svg {
        svg_block_re().replace_all(&text, " ").into_owned()
    } else {
        text.into_owned()
    }
}

/// Strips script/style/noscript blocks and all remaining tags, decodes
/// entities, and collapses whitespace — the plain-text view of a fragment.
pub fn strip_markup(fragment: &str) -> String {
    let without_blocks = strip_hidden_blocks(fragment, false);
    let without_tags = any_tag_re().replace_all(&without_blocks, " ");
    let decoded = decode_entities(&without_tags);
    let decoded = decoded.replace('\u{a0}', " ");
    collapse_ws(&decoded)
}

/// Collapses all whitespace runs to single spaces and trims.
pub fn collapse_ws(text: &str) -> String {
    whitespace_re().replace_all(text, " ").trim().to_string()
}

/// Decodes the HTML entities search engines actually emit, in the same order
/// as the TS port: numeric refs before `&lt;`/`&gt;`/`&amp;` so double
/// encoding (e.g. `&amp;lt;`) resolves one level correctly, and `&amp;`
/// last so it never re-expands into other entities.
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
/// invalid (surrogates, out-of-range) — matching the TS `safeCodePoint`.
fn safe_code_point(code_point: u32) -> String {
    char::from_u32(code_point).map_or_else(String::new, |c| c.to_string())
}

/// Percent-decodes a string (used for DDG's `uddg=` redirect parameter);
/// malformed escapes pass through literally.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Normalizes a search-result href: entity-decodes it, unwraps DDG's
/// `/l/?uddg=<encoded>` redirect wrapper, and promotes protocol-relative
/// `//host/path` URLs to HTTPS.
pub fn normalize_result_url(raw_href: &str) -> String {
    let href = decode_entities(raw_href);
    if let Some(caps) = uddg_re().captures(&href) {
        return percent_decode(&caps[1]);
    }
    if href.starts_with("//") {
        return format!("https:{href}");
    }
    href
}

/// Characters search engines render in place of `/` when displaying a result
/// URL. Bing's `<cite>` holds `de.wikipedia.org›wiki›Tokio`.
const DISPLAY_PATH_SEPARATORS: &str = "›";

/// Rewrites engine display separators back into `/`, so a `<cite>` URL becomes
/// fetchable.
///
/// A literal `›` is not valid URL syntax — it has to be percent-encoded — so any
/// occurrence here is a display separator rather than part of the address.
/// Only the part before the query or fragment is touched: a `›` inside a query
/// string is data, not a separator.
pub fn normalize_display_url(raw: &str) -> String {
    let split = raw.find(['?', '#']).unwrap_or(raw.len());
    let (head, tail) = raw.split_at(split);
    let mut out = String::with_capacity(raw.len());
    for ch in head.chars() {
        out.push(if DISPLAY_PATH_SEPARATORS.contains(ch) {
            '/'
        } else {
            ch
        });
    }
    out.push_str(tail);
    out
}

/// The authority of an absolute URL — host, optional `:port`, userinfo removed.
fn authority_of(url: &str) -> &str {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
}

/// True when the authority is a plausible hostname: a bracketed IPv6 literal,
/// or a non-empty name of ASCII letters, digits, dots and hyphens — each with an
/// optional `:port` behind it.
///
/// This is a guard, not a parse. `url::Url` accepts nearly any authority and
/// silently punycodes non-ASCII, so `de.wikipedia.org›wiki›Tokio` became the
/// real-looking but nonexistent host `de.wikipedia.xn--orgwikitokio-3g0ge`, and
/// the crawl went and fetched it.
fn has_plausible_host(url: &str) -> bool {
    let authority = authority_of(url);

    // An IPv6 literal keeps its colons inside the brackets, so the port split
    // below cannot mistake them for a port separator.
    if let Some(rest) = authority.strip_prefix('[') {
        let (inner, tail) = match rest.split_once(']') {
            Some(parts) => parts,
            None => return false,
        };
        let port_ok = match tail.strip_prefix(':') {
            Some(port) => !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()),
            None => tail.is_empty(),
        };
        return !inner.is_empty()
            && inner
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
            && port_ok;
    }

    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host);
    !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

/// A result URL is usable when it is absolute http(s), carries a plausible
/// hostname, and does not point at one of the engine's own (noise) hosts.
pub fn is_usable_target_url(url: &str, noise_hosts: &[&str]) -> bool {
    let lowered = url.to_ascii_lowercase();
    let absolute = lowered.starts_with("http://") || lowered.starts_with("https://");
    absolute && has_plausible_host(url) && !noise_hosts.iter().any(|host| lowered.contains(host))
}

/// The readable-text view of a whole page: drops script/style/svg blocks and
/// head metadata, turns block boundaries into newlines and list items into
/// dashes, then collapses excess whitespace. Used by the search crawl and
/// the fetch action.
pub fn extract_readable_text(html: &str) -> String {
    let text = strip_hidden_blocks(html, true);
    let text = head_tag_re().replace_all(&text, " ");
    let text = br_re().replace_all(&text, "\n");
    let text = block_close_re().replace_all(&text, "\n");
    let text = li_open_re().replace_all(&text, "- ");
    let text = any_tag_re().replace_all(&text, " ");
    let decoded = decode_entities(&text);
    let decoded = space_re().replace_all(&decoded, " ");
    let decoded = blank_lines_re().replace_all(&decoded, "\n\n");
    decoded.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_anchor_attributes_with_first_wins_and_entity_decoding() {
        let attrs = extract_attributes(
            r#"HREF="https://example.com/?a=1&amp;b=2" class="result__a" data-x='y'"#,
        );
        assert_eq!(
            attrs[0],
            (
                "href".to_string(),
                "https://example.com/?a=1&b=2".to_string()
            )
        );
        assert_eq!(attrs[1], ("class".to_string(), "result__a".to_string()));
        assert_eq!(attrs[2], ("data-x".to_string(), "y".to_string()));
    }

    #[test]
    fn anchor_scan_finds_links_in_document_order() {
        let found =
            anchors(r#"<a href="/a">One</a><p>x</p><a class="result__snippet" href="/b">Two</a>"#);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].inner, "One");
        assert_eq!(found[1].inner, "Two");
        assert!(class_tokens(&found[1].attrs).contains(&"result__snippet"));
    }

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
    fn unwraps_ddg_redirects_and_promotes_protocol_relative_urls() {
        let wrapped = "/l/?uddg=https%3A%2F%2Fexample.com%2Fpage&rut=abc";
        assert_eq!(normalize_result_url(wrapped), "https://example.com/page");
        assert_eq!(
            normalize_result_url("//cdn.example.com/x.png"),
            "https://cdn.example.com/x.png"
        );
        assert_eq!(
            normalize_result_url("https://example.com/keep"),
            "https://example.com/keep"
        );
    }

    #[test]
    fn noise_hosts_and_relative_urls_are_rejected() {
        assert!(is_usable_target_url(
            "https://example.com/page",
            &["duckduckgo.com"]
        ));
        assert!(!is_usable_target_url(
            "https://duckduckgo.com/y.js",
            &["duckduckgo.com"]
        ));
        assert!(!is_usable_target_url("/relative/path", &[]));
        assert!(!is_usable_target_url("javascript:void(0)", &[]));
    }

    #[test]
    fn strip_markup_removes_tags_and_collapses_whitespace() {
        let text = strip_markup("<div class='x'>  Hello <b>world</b>  </div>");
        assert_eq!(text, "Hello world");
    }

    /// Bing displays result URLs with `›` where a `/` belongs. Repaired here so
    /// the crawler is handed a fetchable address instead of a hostname that
    /// punycodes into a domain which cannot exist.
    #[test]
    fn display_separators_become_path_separators() {
        assert_eq!(
            normalize_display_url("https://de.wikipedia.org›wiki›Tokio"),
            "https://de.wikipedia.org/wiki/Tokio"
        );
        // A single separator, and a URL that needed no repair, are untouched.
        assert_eq!(
            normalize_display_url("https://example.com›page"),
            "https://example.com/page"
        );
        assert_eq!(
            normalize_display_url("https://example.com/keep"),
            "https://example.com/keep"
        );
        // A `›` past the query is data, not a separator.
        assert_eq!(
            normalize_display_url("https://example.com/s?q=a›b"),
            "https://example.com/s?q=a›b"
        );
    }

    /// The guard that stops malformed authorities from reaching the network.
    /// `url::Url` punycodes non-ASCII instead of rejecting it, so the prefix
    /// check alone let nonsense through.
    #[test]
    fn implausible_hosts_are_rejected() {
        assert!(has_plausible_host("https://de.wikipedia.org/wiki/Tokio"));
        assert!(has_plausible_host("https://example.co.uk:8443/x"));
        assert!(has_plausible_host("http://user:pw@example.com/x"));
        assert!(has_plausible_host("https://[2001:db8::1]/x"));
        assert!(has_plausible_host("https://[2001:db8::1]:8443/x"));
        // An unterminated bracket, or a non-hex body, is not an IPv6 literal.
        assert!(!has_plausible_host("https://[2001:db8::1/x"));
        assert!(!has_plausible_host("https://[not-an-address]/x"));

        // The shape that produced `xn--orgwikitokio-3g0ge`.
        assert!(!has_plausible_host("https://de.wikipedia.org›wiki›Tokio"));
        assert!(!has_plausible_host("https://exämple.com/x"));
        assert!(!has_plausible_host("https:///no-host"));
        assert!(!has_plausible_host("https://exa mple.com/x"));
    }

    #[test]
    fn a_garbled_authority_fails_the_usability_check() {
        assert!(!is_usable_target_url(
            "https://de.wikipedia.org›wiki›Tokio",
            &[]
        ));
        assert!(is_usable_target_url(
            "https://de.wikipedia.org/wiki/Tokio",
            &[]
        ));
    }
}
