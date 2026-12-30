//! CommonMark → ratatui rendering: a pulldown-cmark event stream turned into
//! styled `Line`s. Fenced code gets syntect highlighting; finished blocks are
//! cached so that during streaming only the tail block re-lays out per frame.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Style as SynStyle, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;
use syntect::util::LinesWithEndings;
use unicode_width::UnicodeWidthStr;

use crate::tui::chrome::{glyphs, theme};

/// A rendered line plus the styled prefix (quote bar / list marker) that
/// wrapped continuation lines must repeat, so text hangs under its paragraph
/// instead of drifting to column 0. Empty `hanging` = plain line.
#[derive(Clone)]
pub struct RenderedLine {
    pub line: Line<'static>,
    pub hanging: Vec<Span<'static>>,
}

impl RenderedLine {
    /// A line with no hanging prefix (paragraphs, code, rules, tables).
    fn plain(line: Line<'static>) -> Self {
        Self {
            line,
            hanging: Vec::new(),
        }
    }
}

/// Finished renders are memoized so unchanged transcript blocks cost nothing.
const CACHE_LIMIT: usize = 256;

type CacheKey = (String, Style);

/// One cached render plus the tick of its most recent use, which is the order
/// the cache evicts by.
type CacheValue = (Vec<RenderedLine>, u64);

/// Bounded least-recently-used cache of finished renders.
///
/// Overflow evicts the single least recently used entry. Clearing the whole
/// cache instead would be wrong for the case this cache exists for: a reader
/// scrolling back through a long session keeps returning to the same blocks,
/// and a full clear makes every one of them re-render on the next frame.
struct RenderCache {
    entries: HashMap<CacheKey, CacheValue>,
    /// Monotonic use counter. Every hit and every insert takes the next value,
    /// so the entry holding the lowest tick is the one untouched longest.
    tick: u64,
}

impl RenderCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// Cached render for `text`, marked as just used.
    fn get(&mut self, text: &str, base: Style) -> Option<Vec<RenderedLine>> {
        let tick = self.next_tick();
        let (lines, last_used) = self.entries.get_mut(&(text.to_string(), base))?;
        *last_used = tick;
        Some(lines.clone())
    }

    /// Store a render, evicting the least recently used entry when full.
    fn put(&mut self, text: &str, base: Style, lines: Vec<RenderedLine>) {
        let tick = self.next_tick();
        if self.len() >= CACHE_LIMIT
            // Ticks are unique, so this drops exactly the oldest entry.
            && let Some(oldest) = self.entries.values().map(|(_, used)| *used).min()
        {
            self.entries.retain(|_, (_, used)| *used != oldest);
        }
        self.entries.insert((text.to_string(), base), (lines, tick));
    }
}

static RENDER_CACHE: std::sync::LazyLock<Mutex<RenderCache>> =
    std::sync::LazyLock::new(|| Mutex::new(RenderCache::new()));

/// Render a finished markdown block (cached).
pub fn render(text: &str) -> Vec<RenderedLine> {
    render_with_base(text, theme::body_text())
}

/// Render a finished markdown block with a different base style for plain
/// text, used by labelled info rows (notes stay dim, errors stay red). Headings,
/// inline code, links and code fences keep their own theme styles.
pub fn render_with_base(text: &str, base: Style) -> Vec<RenderedLine> {
    if let Some(hit) = cache_get(text, base) {
        return hit;
    }
    let lines = render_inner(text, base);
    cache_put(text, base, lines.clone());
    lines
}

/// Render during streaming — never cached, the tail re-lays out every frame.
pub fn render_live(text: &str) -> Vec<RenderedLine> {
    render_inner(text, theme::body_text())
}

fn render_inner(text: &str, base: Style) -> Vec<RenderedLine> {
    let mut options = Options::empty();
    options.insert(
        Options::ENABLE_TABLES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_FOOTNOTES
            | Options::ENABLE_TASKLISTS,
    );
    let mut renderer = Renderer::new(base);
    for event in Parser::new_ext(text, options) {
        renderer.push(event);
    }
    renderer.finish()
}

fn cache_get(text: &str, base: Style) -> Option<Vec<RenderedLine>> {
    lock().get(text, base)
}

fn cache_put(text: &str, base: Style, value: Vec<RenderedLine>) {
    lock().put(text, base, value);
}

fn lock() -> std::sync::MutexGuard<'static, RenderCache> {
    RENDER_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------- renderer

/// One nested list level: ordered-ness and the next number to print.
#[derive(Clone)]
struct ListState {
    ordered: bool,
    next: u64,
}

/// A fenced code block being accumulated.
struct CodeBlock {
    lang: String,
    body: String,
}

/// A markdown table under construction: finished rows plus the open row/cell.
#[derive(Default)]
struct TableBuf {
    rows: Vec<Vec<Vec<Span<'static>>>>,
    row: Vec<Vec<Span<'static>>>,
    cell: Vec<Span<'static>>,
}

/// Event-driven markdown renderer holding block/inline state.
struct Renderer {
    lines: Vec<RenderedLine>,
    current: Vec<Span<'static>>,
    inline: Vec<Style>,
    heading: Option<HeadingLevel>,
    lists: Vec<ListState>,
    quote: usize,
    code: Option<CodeBlock>,
    table: Option<TableBuf>,
    /// True right after pushing a list marker: the item's first paragraph
    /// continues the marker's line instead of splitting marker from text.
    pending_marker: bool,
    /// The current line's list marker, kept so wrapped continuation lines
    /// (soft breaks inside the item) repeat it as a hanging indent.
    line_marker: Option<Span<'static>>,
    /// Base style for plain text; specialized markdown styles patch over it.
    base: Style,
}

impl Renderer {
    fn new(base: Style) -> Self {
        Self {
            lines: Vec::new(),
            current: Vec::new(),
            inline: Vec::new(),
            heading: None,
            lists: Vec::new(),
            quote: 0,
            code: None,
            table: None,
            pending_marker: false,
            line_marker: None,
            base,
        }
    }

    fn push(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.text(&text),
            Event::Code(code) => self.inline_code(&code),
            Event::SoftBreak | Event::HardBreak => self.flush_line(),
            Event::Rule => {
                self.block_break();
                self.lines.push(RenderedLine::plain(Line::styled(
                    glyphs::rule().repeat(24),
                    theme::rule(),
                )));
            }
            Event::TaskListMarker(done) => {
                let marker = if done {
                    glyphs::task_done()
                } else {
                    glyphs::task_open()
                };
                self.push_span(Span::styled(marker.to_string(), theme::list_marker()));
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                // A paragraph opening directly after an item marker
                // continues that line instead of splitting marker from text.
                if !self.pending_marker {
                    self.block_break();
                }
                self.pending_marker = false;
            }
            Tag::Heading { level, .. } => {
                self.block_break();
                self.heading = Some(level);
            }
            Tag::BlockQuote(_) => {
                self.block_break();
                self.quote += 1;
            }
            Tag::CodeBlock(kind) => {
                self.block_break();
                let lang = match kind {
                    CodeBlockKind::Fenced(lang) => lang.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some(CodeBlock {
                    lang,
                    body: String::new(),
                });
            }
            Tag::HtmlBlock => self.block_break(),
            Tag::List(start) => {
                self.block_break();
                self.lists.push(ListState {
                    ordered: start.is_some(),
                    next: start.unwrap_or(1),
                });
            }
            Tag::Item => {
                self.flush_line();
                let indent = "  ".repeat(self.lists.len().saturating_sub(1));
                let marker = match self.lists.last_mut() {
                    Some(state) => {
                        let marker = if state.ordered {
                            format!("{}. ", state.next)
                        } else {
                            glyphs::bullet().to_string()
                        };
                        state.next += 1;
                        marker
                    }
                    None => glyphs::bullet().to_string(),
                };
                let marker_span = Span::styled(format!("{indent}{marker}"), theme::list_marker());
                self.line_marker = Some(marker_span.clone());
                self.current.push(marker_span);
                self.pending_marker = true;
            }
            Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition => self.block_break(),
            Tag::Table(_) => {
                self.block_break();
                self.table = Some(TableBuf::default());
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.row = Vec::new();
                }
            }
            Tag::TableCell => {
                if let Some(table) = &mut self.table {
                    table.cell = Vec::new();
                }
            }
            Tag::Emphasis => self
                .inline
                .push(Style::new().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.inline.push(Style::new().add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self
                .inline
                .push(Style::new().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { .. } => self.inline.push(theme::link()),
            Tag::Image { .. } | Tag::MetadataBlock(_) => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.block_break(),
            TagEnd::Heading(_) => {
                self.heading = None;
                self.block_break();
            }
            TagEnd::BlockQuote(_) => {
                self.quote = self.quote.saturating_sub(1);
                self.block_break();
            }
            TagEnd::CodeBlock => {
                if let Some(block) = self.code.take() {
                    self.lines.extend(
                        code_lines(&block.lang, &block.body)
                            .into_iter()
                            .map(RenderedLine::plain),
                    );
                    self.lines.push(RenderedLine::plain(Line::default()));
                }
            }
            TagEnd::HtmlBlock => {}
            TagEnd::List(_) => {
                self.lists.pop();
                self.block_break();
            }
            TagEnd::Item => {
                self.flush_line();
                self.pending_marker = false;
            }
            TagEnd::FootnoteDefinition
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition => {}
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.lines
                        .extend(render_table(table).into_iter().map(RenderedLine::plain));
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                if let Some(table) = &mut self.table
                    && !table.row.is_empty()
                {
                    table.rows.push(std::mem::take(&mut table.row));
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    table.row.push(std::mem::take(&mut table.cell));
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link => {
                self.inline.pop();
            }
            TagEnd::Image | TagEnd::MetadataBlock(_) => {}
        }
    }

    fn text(&mut self, content: &str) {
        if let Some(code) = &mut self.code {
            code.body.push_str(content);
            return;
        }
        let style = self.text_style();
        self.push_span(Span::styled(content.to_string(), style));
    }

    fn inline_code(&mut self, content: &str) {
        if let Some(code) = &mut self.code {
            code.body.push_str(content);
            return;
        }
        self.push_span(Span::styled(content.to_string(), theme::inline_code()));
    }

    /// Where a fresh inline span lands: table cell, code body, or line buffer.
    fn push_span(&mut self, span: Span<'static>) {
        self.pending_marker = false;
        if let Some(table) = &mut self.table {
            table.cell.push(span);
        } else {
            self.current.push(span);
        }
    }

    /// Base style for plain text: heading color when inside a heading, plus
    /// every active inline modifier (emphasis/strong/link stack).
    fn text_style(&self) -> Style {
        let base = match self.heading {
            Some(level) => theme::heading(level as u8),
            None => self.base,
        };
        self.inline
            .iter()
            .fold(base, |style, add| style.patch(*add))
    }

    /// End the current line (quote bars are attached here). The hanging
    /// prefix repeats the quote bar and any list marker on wrapped
    /// continuation lines.
    fn flush_line(&mut self) {
        if self.current.is_empty() {
            return;
        }
        let mut spans = Vec::with_capacity(self.current.len() + 2);
        let mut hanging = Vec::new();
        if self.quote > 0 {
            let bar = Span::styled(glyphs::quote_bar().repeat(self.quote), theme::quote_bar());
            spans.push(bar.clone());
            hanging.push(bar);
        }
        if let Some(marker) = &self.line_marker {
            hanging.push(marker.clone());
        }
        spans.append(&mut self.current);
        self.lines.push(RenderedLine {
            line: Line::from(spans),
            hanging,
        });
    }

    /// Finish the current line and insert a blank separator line.
    fn block_break(&mut self) {
        if self.table.is_some() {
            return; // table cells are inline-only
        }
        self.flush_line();
        self.line_marker = None;
        // Inside a list, block boundaries (e.g. the paragraphs of a loose
        // list) must not insert blank separators — items stay tight.
        if !self.lists.is_empty() {
            return;
        }
        let needs_blank = self
            .lines
            .last()
            .is_some_and(|rendered| !rendered.line.spans.is_empty());
        if needs_blank {
            self.lines.push(RenderedLine::plain(Line::default()));
        }
    }

    fn finish(mut self) -> Vec<RenderedLine> {
        self.flush_line();
        while self
            .lines
            .last()
            .is_some_and(|rendered| rendered.line.spans.is_empty())
        {
            self.lines.pop();
        }
        self.lines
    }
}

// ------------------------------------------------------------------ tables

/// Render a table buffer as padded rows; the first row is treated as header.
fn render_table(table: TableBuf) -> Vec<Line<'static>> {
    let columns = table.rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; columns];
    for row in &table.rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell_width(cell));
        }
    }

    let mut lines = Vec::new();
    for (index, row) in table.rows.into_iter().enumerate() {
        let mut spans = Vec::new();
        for (i, mut cell) in row.into_iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" │ ", theme::table_border()));
            }
            let pad = widths
                .get(i)
                .copied()
                .unwrap_or(0)
                .saturating_sub(cell_width(&cell));
            if pad > 0 {
                cell.push(Span::styled(" ".repeat(pad), Style::new()));
            }
            if index == 0 {
                cell = cell
                    .into_iter()
                    .map(|span| Span::styled(span.content, span.style.patch(theme::table_header())))
                    .collect();
            }
            spans.extend(cell);
        }
        lines.push(Line::from(spans));
        if index == 0 && columns > 0 {
            let total: usize = widths.iter().sum::<usize>() + 3 * columns.saturating_sub(1);
            lines.push(Line::styled(
                glyphs::rule().repeat(total.min(96)),
                theme::rule(),
            ));
        }
    }
    lines
}

fn cell_width(cell: &[Span<'static>]) -> usize {
    cell.iter()
        .map(|span| UnicodeWidthStr::width(&*span.content))
        .sum()
}

// ------------------------------------------------------------------- code

/// Syntax-highlight `code` for `lang`; unknown languages fall back to plain.
/// Public so the full-preview overlay (`ui/preview.rs`) can reuse the exact
/// same highlighting as fenced transcript code blocks (DRY).
pub fn code_lines(lang: &str, code: &str) -> Vec<Line<'static>> {
    if !theme::colors_enabled() {
        return code
            .lines()
            .map(|line| {
                Line::from(Span::styled(
                    line.trim_end().to_string(),
                    theme::body_text(),
                ))
            })
            .collect();
    }
    let syntaxes = syntax_set();
    let syntax = if lang.is_empty() {
        syntaxes.find_syntax_plain_text()
    } else {
        syntaxes
            .find_syntax_by_token(lang)
            .unwrap_or_else(|| syntaxes.find_syntax_plain_text())
    };
    let theme = highlight_theme();
    let mut highlighter = HighlightLines::new(syntax, theme);

    LinesWithEndings::from(code)
        .map(|line| match highlighter.highlight_line(line, syntaxes) {
            Ok(ranges) => Line::from(
                ranges
                    .into_iter()
                    .map(|(style, text)| {
                        Span::styled(text.trim_end().to_string(), to_ratatui(style))
                    })
                    .collect::<Vec<_>>(),
            ),
            Err(_) => Line::from(vec![Span::styled(
                line.trim_end().to_string(),
                theme::body_text(),
            )]),
        })
        .collect()
}

/// Map a syntect style onto a ratatui style (foreground + font modifiers).
fn to_ratatui(style: SynStyle) -> Style {
    let color = style.foreground;
    let mut out = Style::new().fg(Color::Rgb(color.r, color.g, color.b));
    let bits = style.font_style.bits();
    if bits & 1 != 0 {
        out = out.add_modifier(Modifier::BOLD);
    }
    if bits & 2 != 0 {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    if bits & 4 != 0 {
        out = out.add_modifier(Modifier::ITALIC);
    }
    out
}

fn syntax_set() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn highlight_theme() -> &'static Theme {
    static THEME: OnceLock<Theme> = OnceLock::new();
    THEME.get_or_init(|| {
        let set = ThemeSet::load_defaults();
        set.themes
            .get("base16-ocean.dark")
            .cloned()
            .unwrap_or_else(|| {
                set.themes
                    .values()
                    .next()
                    .cloned()
                    .expect("syntect ships at least one theme")
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Concatenated span text of each rendered line.
    fn line_texts(lines: &[RenderedLine]) -> Vec<String> {
        lines
            .iter()
            .map(|rendered| {
                rendered
                    .line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    /// Concatenated span text of a hanging prefix.
    fn hanging_texts(lines: &[RenderedLine]) -> Vec<String> {
        lines
            .iter()
            .map(|rendered| {
                rendered
                    .hanging
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    /// A loose list (blank lines between items) must render tight:
    /// no blank separator lines inside the list.
    #[test]
    fn loose_list_items_stay_tight() {
        let lines = render("1. alpha\n\n2. beta\n");
        let texts = line_texts(&lines);

        assert_eq!(texts.len(), 2, "blank line inside list: {texts:?}");
        assert!(texts[0].contains("1. alpha"));
        assert!(texts[1].contains("2. beta"));
    }

    /// Paragraphs outside lists keep their blank separator line.
    #[test]
    fn paragraphs_outside_lists_keep_blank_separator() {
        let lines = render("alpha\n\nbeta\n");
        let texts = line_texts(&lines);

        assert_eq!(texts.len(), 3, "missing separator: {texts:?}");
        assert_eq!(texts[1], "");
    }

    /// List items carry their marker as hanging prefix; plain paragraphs
    /// carry none.
    ///
    /// The expected marker comes from `glyphs`, not a literal: the glyph mode
    /// is locale-driven global state, so a hardcoded "• " would only pass on a
    /// UTF-8 locale. This test owns the *wiring* — that the marker reaches the
    /// hanging prefix at all; `glyphs` owns which character it is.
    #[test]
    fn list_items_report_their_marker_as_hanging_prefix() {
        let lines = render("- alpha\n\nplain paragraph\n");
        let hanging = hanging_texts(&lines);

        assert_eq!(
            hanging[0],
            glyphs::bullet(),
            "list marker must repeat on wrap"
        );
        assert!(hanging.iter().skip(1).all(String::is_empty));
    }

    /// Blockquote lines carry the quote bar as hanging prefix, and the bar is
    /// part of the visible line too — not only the hang.
    #[test]
    fn blockquotes_report_their_bar_as_hanging_prefix() {
        let bar = glyphs::quote_bar();
        let lines = render("> quoted words\n");

        assert_eq!(line_texts(&lines), vec![format!("{bar}quoted words")]);
        assert_eq!(hanging_texts(&lines)[0], bar);
    }

    /// A full cache must evict the least recently used entry, not all of them:
    /// the block a reader keeps returning to has to survive the pressure that
    /// evicts one they have moved past.
    #[test]
    fn a_full_cache_evicts_the_least_recently_used_entry() {
        let mut cache = RenderCache::new();
        for i in 0..CACHE_LIMIT {
            cache.put(&format!("block {i}"), Style::new(), Vec::new());
        }
        assert_eq!(cache.len(), CACHE_LIMIT);
        // Touch the oldest block, so it is no longer the least recently used.
        assert!(cache.get("block 0", Style::new()).is_some());
        cache.put("overflow", Style::new(), Vec::new());

        assert_eq!(cache.len(), CACHE_LIMIT, "the cache must stay bounded");
        assert!(
            cache.get("block 0", Style::new()).is_some(),
            "the block touched just before the overflow was evicted"
        );
        assert!(
            cache.get("block 1", Style::new()).is_none(),
            "the least recently used block should be the one evicted"
        );
        assert!(cache.get("overflow", Style::new()).is_some());
    }

    /// Re-rendering a block must replace its entry rather than grow past the
    /// bound, or a long session would evict everything else to keep one copy.
    #[test]
    fn re_rendering_a_block_does_not_grow_the_cache() {
        let mut cache = RenderCache::new();
        for _ in 0..3 {
            cache.put("same block", Style::new(), Vec::new());
        }
        assert_eq!(cache.len(), 1);
    }
}
