//! Tolerant HTML tokenizer + tiny DOM tree, ported from the pi
//! `tor_website_grabber.ts` extension. This is not a spec-complete parser —
//! it is just good enough to turn real pages into readable markdown and link
//! buckets for the `fetch` action.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use super::html::decode_entities;

/// A flat token produced by the tokenizer.
#[derive(Clone, Debug)]
pub struct Token {
    pub kind: TokenKind,
    pub tag: String,
    pub attrs: HashMap<String, String>,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Text,
    Open,
    Close,
    SelfClose,
}

/// A node in the parsed tree.
#[derive(Clone, Debug)]
pub struct Node {
    pub tag: String,
    pub attrs: HashMap<String, String>,
    pub children: Vec<Node>,
    pub text: String,
    pub is_text: bool,
}

impl Node {
    fn root() -> Self {
        Self {
            tag: "#root".to_string(),
            attrs: HashMap::new(),
            children: Vec::new(),
            text: String::new(),
            is_text: false,
        }
    }

    fn text_node(text: String) -> Self {
        Self {
            tag: String::new(),
            attrs: HashMap::new(),
            children: Vec::new(),
            text,
            is_text: true,
        }
    }

    fn element(tag: String, attrs: HashMap<String, String>) -> Self {
        Self {
            tag,
            attrs,
            children: Vec::new(),
            text: String::new(),
            is_text: false,
        }
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }
}

fn void_tags() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
            "source", "track", "wbr",
        ]
        .into_iter()
        .collect()
    })
}

/// Tokenizes raw HTML into a flat token stream.
pub fn tokenize(html: &str) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut cursor: usize = 0;

    while cursor < html.len() {
        let Some(open_rel) = html[cursor..].find('<') else {
            flush_text(&mut tokens, &html[cursor..]);
            break;
        };
        let open = cursor + open_rel;
        flush_text(&mut tokens, &html[cursor..open]);

        if html[open..].starts_with("<!--") {
            let end = html[open + 4..]
                .find("-->")
                .map(|i| open + 4 + i + 3)
                .unwrap_or(html.len());
            cursor = end;
            continue;
        }
        if html[open..].starts_with("<!") {
            let end = html[open..]
                .find('>')
                .map(|i| open + i + 1)
                .unwrap_or(html.len());
            cursor = end;
            continue;
        }

        match read_tag(html, open) {
            Some((token, end)) => {
                tokens.push(token);
                cursor = end;
            }
            None => {
                flush_text(&mut tokens, "<");
                cursor = open + 1;
            }
        }
    }

    tokens
}

fn flush_text(tokens: &mut Vec<Token>, raw: &str) {
    if raw.is_empty() {
        return;
    }
    let has_non_ws = raw.chars().any(|c| !c.is_whitespace());
    if !has_non_ws {
        if raw.contains('\n') || raw.contains('\r') || raw.contains('\t') || raw.contains(' ') {
            tokens.push(Token {
                kind: TokenKind::Text,
                tag: String::new(),
                attrs: HashMap::new(),
                text: " ".to_string(),
            });
        }
        return;
    }
    tokens.push(Token {
        kind: TokenKind::Text,
        tag: String::new(),
        attrs: HashMap::new(),
        text: decode_entities(raw),
    });
}

fn read_tag(html: &str, start: usize) -> Option<(Token, usize)> {
    let bytes = html.as_bytes();
    let mut cursor = start + 1;
    let is_closing = html[start..].starts_with("</");
    if is_closing {
        cursor += 1;
    }
    if cursor >= bytes.len() {
        return None;
    }

    let rest = &html[cursor..];
    let name_len = tag_name_len(rest)?;
    let tag = rest[..name_len].to_ascii_lowercase();
    cursor += name_len;

    let mut attrs: HashMap<String, String> = HashMap::new();
    let mut self_closing = false;

    while cursor < bytes.len() {
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            break;
        }
        if html[cursor..].starts_with('>') {
            cursor += 1;
            break;
        }
        if html[cursor..].starts_with("/>") {
            self_closing = true;
            cursor += 2;
            break;
        }

        let attr_rest = &html[cursor..];
        let attr_len = attr_name_len(attr_rest);
        if attr_len == 0 {
            cursor += 1;
            continue;
        }
        let attr_name = attr_rest[..attr_len].to_ascii_lowercase();
        cursor += attr_len;

        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let mut value = String::new();
        if cursor < bytes.len() && bytes[cursor] == b'=' {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor < bytes.len() {
                let quote = bytes[cursor];
                if quote == b'"' || quote == b'\'' {
                    cursor += 1;
                    let start_val = cursor;
                    while cursor < bytes.len() && bytes[cursor] != quote {
                        cursor += 1;
                    }
                    value = html[start_val..cursor].to_string();
                    if cursor < bytes.len() {
                        cursor += 1;
                    }
                } else {
                    let start_val = cursor;
                    while cursor < bytes.len()
                        && !bytes[cursor].is_ascii_whitespace()
                        && bytes[cursor] != b'>'
                    {
                        cursor += 1;
                    }
                    value = html[start_val..cursor].to_string();
                }
            }
        }
        attrs
            .entry(attr_name)
            .or_insert_with(|| decode_entities(&value));
    }

    let kind = if is_closing {
        TokenKind::Close
    } else if self_closing || void_tags().contains(tag.as_str()) {
        TokenKind::SelfClose
    } else {
        TokenKind::Open
    };

    Some((
        Token {
            kind,
            tag,
            attrs,
            text: String::new(),
        },
        cursor,
    ))
}

fn tag_name_len(s: &str) -> Option<usize> {
    let mut chars = s.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let mut len = first.len_utf8();
    for (i, ch) in chars {
        if ch.is_ascii_whitespace() || ch == '/' || ch == '>' {
            break;
        }
        len = i + ch.len_utf8();
    }
    Some(len)
}

fn attr_name_len(s: &str) -> usize {
    let mut len = 0usize;
    for (i, ch) in s.char_indices() {
        if ch.is_ascii_whitespace() || ch == '=' || ch == '/' || ch == '>' {
            break;
        }
        len = i + ch.len_utf8();
    }
    len
}

/// Parses a token stream into a small DOM tree.
///
/// Delegates to [`build_tree`], which tracks open elements by arena index.
/// An owned-`Node` stack cannot express descent: pushing a child onto its
/// parent and then onto the stack at once would need the child in two places.
pub fn parse_html(tokens: &[Token]) -> Node {
    build_tree(tokens)
}

/// Index-based tree builder. The stack holds arena indices representing the
/// open-element chain; each arena entry records its parent, and children are
/// folded back in once every token has been placed.
fn build_tree(tokens: &[Token]) -> Node {
    // Arena: each entry is (node, parent_index_in_arena).
    let mut arena: Vec<(Node, Option<usize>)> = Vec::new();
    arena.push((Node::root(), None));
    // Stack of arena indices representing the open-element chain.
    let mut stack: Vec<usize> = vec![0];

    for token in tokens {
        match token.kind {
            TokenKind::Text => {
                let parent = *stack.last().unwrap_or(&0);
                arena.push((Node::text_node(token.text.clone()), Some(parent)));
            }
            TokenKind::Close => {
                // Find matching open tag in stack (skip root at 0).
                if let Some(pos) = stack.iter().rposition(|&i| arena[i].0.tag == token.tag)
                    && pos > 0
                {
                    stack.truncate(pos);
                }
            }
            TokenKind::Open | TokenKind::SelfClose => {
                // Auto-close rules.
                auto_close_stack(&mut stack, &arena, &token.tag);
                let parent = *stack.last().unwrap_or(&0);
                let node = Node::element(token.tag.clone(), token.attrs.clone());
                let idx = arena.len();
                arena.push((node, Some(parent)));
                if token.kind == TokenKind::Open && stack.len() < 150 {
                    stack.push(idx);
                }
            }
        }
    }

    // Fold children into parents (reverse so indices stay valid).
    // Collect children lists per parent.
    let mut children_map: HashMap<usize, Vec<usize>> = HashMap::new();
    for (idx, (_node, parent)) in arena.iter().enumerate() {
        if let Some(p) = parent {
            children_map.entry(*p).or_default().push(idx);
        }
    }

    // Build nodes bottom-up by moving out of arena.
    // Since we need owned nodes, do a recursive assembly.
    fn assemble(
        idx: usize,
        arena: &mut Vec<(Node, Option<usize>)>,
        children_map: &HashMap<usize, Vec<usize>>,
    ) -> Node {
        let child_indices = children_map.get(&idx).cloned().unwrap_or_default();
        let mut children = Vec::with_capacity(child_indices.len());
        for child_idx in child_indices {
            children.push(assemble(child_idx, arena, children_map));
        }
        let mut node = std::mem::replace(&mut arena[idx].0, Node::root());
        node.children = children;
        node
    }

    assemble(0, &mut arena, &children_map)
}

fn auto_close_stack(stack: &mut Vec<usize>, arena: &[(Node, Option<usize>)], tag: &str) {
    let closes: &[&str] = match tag {
        "li" => &["li"],
        "dt" | "dd" => &["dt", "dd"],
        "p" => &["p"],
        "tr" => &["tr", "td", "th"],
        "td" | "th" => &["td", "th"],
        "option" => &["option"],
        "tbody" => &["thead", "tbody", "tfoot"],
        "thead" => &["tbody", "tfoot"],
        "tfoot" => &["tbody"],
        _ => return,
    };
    while stack.len() > 1 {
        let top = *stack.last().unwrap();
        let top_tag = arena[top].0.tag.as_str();
        if closes.contains(&top_tag) {
            stack.pop();
        } else {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_basic_tags_and_text() {
        let tokens = tokenize("<p>Hello <b>world</b></p>");
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Open && t.tag == "p")
        );
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Text && t.text.contains("Hello"))
        );
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == TokenKind::Close && t.tag == "b")
        );
    }

    #[test]
    fn parses_nested_structure() {
        let root = parse_html(&tokenize("<div><p>hi</p><p>there</p></div>"));
        assert_eq!(root.children.len(), 1);
        let div = &root.children[0];
        assert_eq!(div.tag, "div");
        assert_eq!(div.children.len(), 2);
        assert_eq!(div.children[0].tag, "p");
        assert_eq!(div.children[1].tag, "p");
    }

    /// Depth-first search by tag, for asserting where a node landed.
    fn find<'a>(node: &'a Node, tag: &str) -> Option<&'a Node> {
        if node.tag == tag {
            return Some(node);
        }
        node.children.iter().find_map(|c| find(c, tag))
    }

    /// `<li>` without a close tag must not nest the next `<li>` inside it.
    /// Real markup omits them constantly, so this is the common case.
    #[test]
    fn implicit_close_makes_li_tags_siblings() {
        let root = parse_html(&tokenize("<ul><li>a<li>b<li>c</ul>"));
        let ul = find(&root, "ul").expect("ul survives");
        let items: Vec<_> = ul.children.iter().filter(|c| c.tag == "li").collect();
        assert_eq!(items.len(), 3, "each <li> is a sibling, not nested");
        assert!(
            ul.children.iter().all(|c| c.tag == "li"),
            "no stray wrappers between the list and its items"
        );
    }

    #[test]
    fn implicit_close_makes_paragraphs_siblings() {
        let root = parse_html(&tokenize("<div><p>one<p>two</div>"));
        let div = find(&root, "div").expect("div survives");
        let paras: Vec<_> = div.children.iter().filter(|c| c.tag == "p").collect();
        assert_eq!(paras.len(), 2);
    }

    #[test]
    fn implicit_close_makes_table_cells_siblings() {
        let root = parse_html(&tokenize("<table><tr><td>a<td>b</tr></table>"));
        let row = find(&root, "tr").expect("tr survives");
        let cells: Vec<_> = row.children.iter().filter(|c| c.tag == "td").collect();
        assert_eq!(cells.len(), 2, "a second <td> closes the first");
    }

    #[test]
    fn explicit_close_still_wins_over_implicit_rules() {
        // Nested lists are legal: an inner <ul> must close the outer <li>
        // without the auto-close rules collapsing the whole chain.
        let root = parse_html(&tokenize("<ul><li>a<ul><li>b</ul></ul>"));
        let outer = find(&root, "ul").expect("outer ul survives");
        let inner = find(outer, "ul").expect("inner ul is nested inside");
        assert!(
            inner.children.iter().any(|c| c.tag == "li"),
            "the inner list keeps its own item"
        );
    }
}
