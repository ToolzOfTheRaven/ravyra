//! A robots.txt parser, small enough to audit.
//!
//! This implements the part of <https://www.rfc-editor.org/rfc/rfc9309> that
//! decides a real request:
//! `User-agent` groups, `Allow`/`Disallow` prefixes, the `*` wildcard, the `$`
//! end anchor, and longest-match-wins with Allow breaking ties.
//!
//! Deliberately absent: `sitemap`, crawl-rate negotiation beyond `Crawl-delay`,
//! and multi-agent group continuation past a blank line. Those do not change
//! what a single GET is allowed to do, and every line here is one a reader can
//! check against the RFC without a second file.

use std::time::Duration;

/// The rules one host published for one agent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Robots {
    /// Rules that apply to our agent, in the order the file listed them.
    rules: Vec<Rule>,
    /// `Crawl-delay`, when the group for our agent stated one.
    crawl_delay: Option<Duration>,
}

/// One `Allow` or `Disallow` line.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    pattern: String,
    allow: bool,
}

/// Parse a robots.txt body.
///
/// Unknown fields are ignored, comments are stripped, and CRLF is accepted —
/// the file comes off the wire, so it is never assumed to be well-formed.
pub fn parse(body: &str) -> Robots {
    let mut robots = Robots::default();
    // Agents seen since the last non-`User-agent` field: RFC 9309 groups a run
    // of `User-agent` lines with the rules that follow them.
    let mut pending: Vec<String> = Vec::new();
    for line in body.lines() {
        let line = strip_comment(line).trim().to_string();
        if line.is_empty() {
            // A blank line ends the group.
            pending.clear();
            continue;
        }
        let Some((field, value)) = line.split_once(':') else {
            // Not a field at all; RFC 9309 says ignore the line.
            continue;
        };
        let field = field.trim().to_ascii_lowercase();
        let value = value.trim();
        match field.as_str() {
            "user-agent" => pending.push(value.to_ascii_lowercase()),
            "disallow" | "allow" => {
                if !applies_to_us(&pending) {
                    continue;
                }
                // An empty `Disallow:` means "allow everything" and carries no
                // pattern, so recording it would match every path.
                if !value.is_empty() {
                    robots.rules.push(Rule {
                        pattern: value.to_string(),
                        allow: field == "allow",
                    });
                }
            }
            "crawl-delay" => {
                if !applies_to_us(&pending) {
                    continue;
                }
                // A fractional or negative delay is not a delay; ignore it
                // rather than sleep for a nonsense interval.
                if let Ok(seconds) = value.parse::<f64>() {
                    let seconds = seconds.max(0.0);
                    let asked = Duration::from_secs_f64(seconds);
                    robots.crawl_delay = Some(
                        robots
                            .crawl_delay
                            .map_or(asked, |old: Duration| old.max(asked)),
                    );
                }
            }
            _ => {}
        }
    }
    robots
}

/// Whether any listed agent is ours, or the wildcard.
///
/// "Ours" is the `ravyra` token, *not* the browser string the wire now carries —
/// see [`super::http::Fingerprint::agent_token`] for why those two deliberately
/// disagree. Honouring rules written for our own name is the conservative
/// direction; matching on browser tokens would silently drop them.
fn applies_to_us(agents: &[String]) -> bool {
    agents
        .iter()
        .any(|agent| agent == "*" || agent.contains(super::http::FINGERPRINT.agent_token()))
}

/// Drop a trailing `#` comment and the whitespace before it. A `#` inside a
/// path is legal, so only a whitespace-preceded one (or a leading one) starts
/// a comment.
fn strip_comment(line: &str) -> &str {
    match line.find('#') {
        Some(at) if at == 0 || line.as_bytes()[at - 1] == b' ' => line[..at].trim_end(),
        _ => line,
    }
}

impl Robots {
    /// The rule that forbids `path`, if any.
    ///
    /// Longest match wins, and an `Allow` of equal length beats a `Disallow` —
    /// the RFC's tie-break, which is what makes `Allow: /public/ok` inside
    /// `Disallow: /public/` work.
    pub fn decision(&self, path: &str) -> Option<String> {
        let path = if path.is_empty() { "/" } else { path };
        let mut best: Option<(usize, bool, &str)> = None;
        for rule in &self.rules {
            let Some(length) = matches(&rule.pattern, path) else {
                continue;
            };
            let better = match best {
                None => true,
                Some((best_length, best_allow, _)) => {
                    length > best_length || (length == best_length && rule.allow && !best_allow)
                }
            };
            if better {
                best = Some((length, rule.allow, &rule.pattern));
            }
        }
        // Only a winning *Disallow* forbids the path.
        match best {
            Some((_, false, pattern)) => Some(pattern.to_string()),
            _ => None,
        }
    }

    /// The delay this host asked for, if it stated one.
    pub fn crawl_delay(&self) -> Option<Duration> {
        self.crawl_delay
    }
}

/// Match one pattern against a path, returning the matched length.
///
/// `None` when it does not match. The length is what longest-match-wins
/// compares, so a pattern with a trailing `*` scores its literal prefix.
fn matches(pattern: &str, path: &str) -> Option<usize> {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(stripped) => (stripped, true),
        None => (pattern, false),
    };
    // Split on `*` and require the literal pieces in order.
    let mut pieces = pattern.split('*');
    let head = pieces.next().unwrap_or("");
    let mut offset = path.find(head)?;
    let mut matched = head.len();
    for piece in pieces {
        if piece.is_empty() {
            continue;
        }
        let from = offset + matched;
        let at = path[from..].find(piece)? + from;
        matched = at + piece.len();
        offset = at;
    }
    if anchored {
        // `$` requires the pattern to run to the end of the path.
        return (matched == path.len()).then_some(matched);
    }
    Some(matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blanket_disallow_forbids_everything() {
        let robots = parse("User-agent: *\nDisallow: /\n");
        assert_eq!(robots.decision("/anything"), Some("/".to_string()));
        assert_eq!(robots.decision("/"), Some("/".to_string()));
    }

    /// An empty `Disallow:` is the RFC's way of saying "everything is fine".
    /// Recording it as a rule would forbid every path instead.
    #[test]
    fn an_empty_disallow_is_not_a_rule() {
        let robots = parse("User-agent: *\nDisallow:\n");
        assert_eq!(robots.decision("/private"), None);
    }

    #[test]
    fn a_prefix_disallow_forbids_its_subtree_only() {
        let robots = parse("User-agent: *\nDisallow: /private\n");
        assert_eq!(robots.decision("/private"), Some("/private".to_string()));
        assert_eq!(
            robots.decision("/private/key"),
            Some("/private".to_string())
        );
        assert_eq!(robots.decision("/public"), None);
    }

    /// The tie-break that makes an exception inside a ban work: same length is
    /// not enough, `Allow` has to win the equal-length case.
    #[test]
    fn an_allow_of_equal_length_beats_a_disallow() {
        let robots = parse("User-agent: *\nDisallow: /public\nAllow: /public\n");
        assert_eq!(robots.decision("/public"), None);
    }

    #[test]
    fn the_longest_match_wins() {
        let robots = parse("User-agent: *\nDisallow: /a\nAllow: /a/b/c\nDisallow: /a/b\n");
        assert_eq!(robots.decision("/a/b/c/d"), None);
        assert_eq!(robots.decision("/a/b/x"), Some("/a/b".to_string()));
    }

    #[test]
    fn the_dollar_anchor_requires_the_end_of_the_path() {
        let robots = parse("User-agent: *\nDisallow: /*.pdf$\n");
        assert_eq!(robots.decision("/paper.pdf"), Some("/*.pdf$".to_string()));
        assert_eq!(robots.decision("/paper.pdf.html"), None);
    }

    #[test]
    fn a_wildcard_matches_in_the_middle() {
        let robots = parse("User-agent: *\nDisallow: /tmp/*/draft\n");
        assert_eq!(
            robots.decision("/tmp/42/draft"),
            Some("/tmp/*/draft".to_string())
        );
        assert_eq!(robots.decision("/tmp/42/final"), None);
    }

    /// A rule written for another agent is not ours to honour, and a rule for
    /// `*` is. Getting this backwards would either ignore real restrictions or
    /// invent them.
    #[test]
    fn only_our_agent_and_the_wildcard_apply() {
        let other = parse("User-agent: badbot\nDisallow: /\n");
        assert_eq!(other.decision("/secret"), None);
        let wildcard = parse("User-agent: *\nDisallow: /secret\n");
        assert_eq!(wildcard.decision("/secret"), Some("/secret".to_string()));
        let ours = parse("User-agent: ravyra\nDisallow: /secret\n");
        assert_eq!(ours.decision("/secret"), Some("/secret".to_string()));
    }

    /// RFC 9309 groups consecutive `User-agent` lines with the rules after them.
    #[test]
    fn a_group_of_agent_lines_shares_the_rules_that_follow() {
        let robots = parse("User-agent: ravyra\nUser-agent: other\nDisallow: /x\n");
        assert_eq!(robots.decision("/x"), Some("/x".to_string()));
    }

    #[test]
    fn comments_and_crlf_are_tolerated() {
        let robots = parse("User-agent: *\r\nDisallow: /x # the private bit\r\n\r\n");
        assert_eq!(robots.decision("/x"), Some("/x".to_string()));
    }

    /// A `#` inside a path is part of the path, not a comment.
    #[test]
    fn a_hash_inside_a_path_survives() {
        assert_eq!(strip_comment("/a#b"), "/a#b");
        assert_eq!(strip_comment("/a # note"), "/a");
    }

    #[test]
    fn a_crawl_delay_is_read_and_never_negative() {
        assert_eq!(
            parse("User-agent: *\nCrawl-delay: 5\n").crawl_delay(),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            parse("User-agent: *\nCrawl-delay: -3\n").crawl_delay(),
            Some(Duration::ZERO)
        );
        assert_eq!(parse("User-agent: *\n").crawl_delay(), None);
        // Garbage is ignored rather than slept on.
        assert_eq!(
            parse("User-agent: *\nCrawl-delay: soon\n").crawl_delay(),
            None
        );
    }

    /// A file that is not robots.txt at all must yield no rules, not a panic.
    #[test]
    fn a_malformed_file_yields_no_rules() {
        let robots = parse("this is not a robots file\n::::\n\n\n");
        assert_eq!(robots.decision("/anything"), None);
        assert_eq!(robots.crawl_delay(), None);
    }
}
