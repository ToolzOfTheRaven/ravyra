//! Shared builders for the view tests.

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ravyra_infrastructure::models::ThinkingMode;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

use super::App;
use super::model::{InputAction, ToolCard, ToolDiff, ToolImage, ToolStatus, TranscriptItem};
/// An app seeded with a small transcript so the chrome has something to draw.
pub(super) fn seeded_app() -> App {
    let mut app = App::new(
        "test-model".to_string(),
        "http://127.0.0.1:8080/v1".to_string(),
        ravyra_infrastructure::models::ThinkingMode::Off,
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/.ravyra"),
        None,
    );
    app.transcript
        .push(TranscriptItem::User("hey ravyra".to_string()));
    app.transcript.push(TranscriptItem::Assistant {
        content: "hey there, what's up?".to_string(),
        cancelled: false,
        thinking_open: false,
    });
    app.transcript.push(TranscriptItem::Tool(ToolCard {
        id: 1,
        tool: "bash".to_string(),
        summary: "cargo test".to_string(),
        status: ToolStatus::Ok,
        output: "test result: ok. 1 passed".to_string(),
        diff: None,
        image: None,
        expanded: false,
        started: Instant::now(),
        finished: Some(Instant::now()),
    }));
    app.session_tokens = 1_000;
    app
}

/// Render `app` into an 80x24 test terminal and return one string per row.
pub(super) fn render_rows(app: &mut App) -> Vec<String> {
    render_rows_at(app, 80, 24)
}

/// Cells of one row that a terminal actually renders, with their x positions.
///
/// A double-width symbol (every emoji) occupies two cells. `Buffer::set_stringn`
/// resets the second one and ratatui's diff skips it, so the terminal never
/// draws it — the glyph itself covers both cells. Reading the raw grid instead
/// counts that cell as unpainted background and as a phantom space in row text,
/// so every grid view goes through here.
pub(super) fn rendered_symbols(
    buffer: &ratatui::buffer::Buffer,
    y: u16,
    left: u16,
    right: u16,
) -> Vec<(u16, &str)> {
    let mut out = Vec::new();
    let mut continuation = false;
    for x in left..right {
        if continuation {
            // Second half of the wide symbol at x-1: never painted, never drawn.
            continuation = false;
            continue;
        }
        let symbol: &str = buffer[(x, y)].symbol();
        out.push((x, symbol));
        continuation = symbol.width() > 1;
    }
    out
}

/// Render `app` into a `width`x`height` test terminal, one string per row.
pub(super) fn render_rows_at(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    {
        let mut frame = terminal.get_frame();
        app.render(&mut frame);
    }
    let buffer = terminal.current_buffer_mut();
    let area = buffer.area;
    (0..area.height)
        .map(|y| {
            rendered_symbols(buffer, y, area.x, area.right())
                .into_iter()
                .map(|(_, symbol)| symbol)
                .collect::<String>()
        })
        .collect()
}

/// Rendered cells per row: `(x, symbol)` for every cell a terminal draws.
///
/// Use this instead of a row string whenever a test cares about *which column*
/// something lands in. A row string cannot answer that once a wide symbol
/// (emoji) is on the line: the string is one char shorter than the columns it
/// came from, so indexing it by column reads the wrong cell.
pub(super) fn render_cells_at(app: &mut App, width: u16, height: u16) -> Vec<Vec<(u16, String)>> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    {
        let mut frame = terminal.get_frame();
        app.render(&mut frame);
    }
    let buffer = terminal.current_buffer_mut();
    let area = buffer.area;
    (0..area.height)
        .map(|y| {
            rendered_symbols(buffer, y, area.x, area.right())
                .into_iter()
                .map(|(x, symbol)| (x, symbol.to_string()))
                .collect()
        })
        .collect()
}

/// Text of the conversation pane only: the chat area's interior rows, without
/// borders, the header or the side panel. Soft wrapping shows up as row
/// breaks here, so this is the right view for content-integrity checks.
pub(super) fn chat_pane_text(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    {
        let mut frame = terminal.get_frame();
        app.render(&mut frame);
    }
    let buffer = terminal.current_buffer_mut();
    let area = buffer.area;
    let input_height = app.input_pane_height(super::layout::input_width(area));
    let chat = super::layout::pane_layout(area, input_height).chat;
    let top = chat.y + 1;
    let bottom = chat.bottom().saturating_sub(1);
    let left = chat.x + 1;
    let right = chat.right().saturating_sub(1);
    (top..bottom)
        .map(|y| {
            rendered_symbols(buffer, y, left, right)
                .into_iter()
                .map(|(_, symbol)| symbol)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// App with one image-carrying tool card, for placeholder/anchor tests.
pub(super) fn image_app(w: u32, h: u32) -> App {
    let mut app = seeded_app();
    app.transcript.clear();
    app.transcript.push(TranscriptItem::Tool(ToolCard {
        id: 42,
        tool: "view_image".to_string(),
        summary: "x.png".to_string(),
        status: ToolStatus::Ok,
        output: "ok".to_string(),
        diff: None,
        image: Some(Box::new(ToolImage {
            png: vec![0; 8],
            width: w,
            height: h,
            label: "view_image: /tmp/x.png".to_string(),
        })),
        expanded: false,
        started: Instant::now(),
        finished: Some(Instant::now()),
    }));
    app
}

pub(super) fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

pub(super) fn temp_home(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after the epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("ravyra-{tag}-{nanos}"));
    std::fs::create_dir_all(&path).expect("create temp ravyra home");
    path
}

/// A fresh empty workdir, optionally seeded with PLAN.md content.
fn temp_workdir(tag: &str, plan: Option<&str>) -> PathBuf {
    let dir = temp_home(&format!("{tag}-workdir"));
    if let Some(content) = plan {
        std::fs::write(dir.join(ravyra_infrastructure::plan::PLAN_FILE), content)
            .expect("write PLAN.md");
    }
    dir
}

pub(super) fn plan_app(tag: &str, plan: Option<&str>) -> App {
    App::new(
        "test-model".to_string(),
        "http://127.0.0.1:8080/v1".to_string(),
        ThinkingMode::Off,
        temp_workdir(tag, plan),
        temp_home(tag),
        None,
    )
}

pub(super) fn type_command(app: &mut App, command: &str) {
    app.input = command.to_string();
    app.cursor = app.input.len();
    assert!(matches!(
        app.handle_key(key(KeyCode::Enter)),
        InputAction::None
    ));
}

pub(super) fn palette_app(tag: &str) -> App {
    App::new(
        "test-model".to_string(),
        "http://127.0.0.1:8080/v1".to_string(),
        ThinkingMode::Off,
        PathBuf::from("/tmp"),
        temp_home(tag),
        None,
    )
}

pub(super) fn mouse_app(tag: &str) -> App {
    let mut app = App::new(
        "test-model".to_string(),
        "http://127.0.0.1:8080/v1".to_string(),
        ravyra_infrastructure::models::ThinkingMode::Off,
        PathBuf::from("/tmp"),
        temp_home(tag),
        None,
    );
    app.chat_area = Rect {
        x: 0,
        y: 0,
        width: 60,
        height: 20,
    };
    app.view_scroll = 0;
    app.transcript
        .push(TranscriptItem::User("hello world".to_string()));
    app
}

pub(super) fn tool_app(tag: &str, id: u64) -> App {
    let mut app = mouse_app(tag);
    app.transcript.clear();
    app.transcript.push(TranscriptItem::Tool(ToolCard {
        id,
        tool: "bash".to_string(),
        summary: "echo hi".to_string(),
        status: ToolStatus::Ok,
        output: "hi".to_string(),
        diff: None,
        image: None,
        expanded: false,
        started: Instant::now(),
        finished: Some(Instant::now()),
    }));
    app
}

pub(super) fn card_expanded(app: &App, id: u64) -> bool {
    app.transcript
        .iter()
        .find_map(|item| match item {
            TranscriptItem::Tool(card) if card.id == id => Some(card.expanded),
            _ => None,
        })
        .expect("tool card exists")
}

pub(super) fn ctrl(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}

/// App whose transcript ends with a write card carrying a diff.
pub(super) fn diff_app(tag: &str) -> App {
    let mut app = tool_app(tag, 11);
    let card = app
        .transcript
        .last_mut()
        .and_then(|item| match item {
            TranscriptItem::Tool(card) => Some(card),
            _ => None,
        })
        .expect("tool_app seeds one tool card");
    card.tool = "write".to_string();
    card.diff = Some(ToolDiff {
        path: "game.py".to_string(),
        old: String::new(),
        new: "def main():\n    print('hi')\n".to_string(),
    });
    app
}

pub(super) fn session_config(home: &Path, workdir: &Path) -> ravyra_infrastructure::config::Config {
    ravyra_infrastructure::config::Config {
        base_url: "http://127.0.0.1:8080/v1".to_string(),
        model: "test-model".to_string(),
        thinking: ThinkingMode::Off,
        thinking_style: ravyra_infrastructure::models::ThinkingStyle::None,
        vision: ravyra_infrastructure::models::VisionMode::Auto,
        model_supports_images: false,
        vision_probe: None,
        token_profile: Default::default(),
        api_key: None,
        workdir: workdir.to_path_buf(),
        home: home.to_path_buf(),
        initial_message: None,
        settings: ravyra_infrastructure::settings::Settings::default(),
        persona: ravyra_infrastructure::persona::Persona::default(),
        offline: false,
        ignore_robots: false,
        skills: Default::default(),
    }
}

impl App {
    pub(super) fn new(
        model: String,
        base_url: String,
        thinking: ravyra_infrastructure::models::ThinkingMode,
        workdir: PathBuf,
        home: PathBuf,
        server_context: Option<usize>,
    ) -> Self {
        Self::new_with_vision(
            model,
            base_url,
            thinking,
            ravyra_infrastructure::models::VisionMode::Auto,
            workdir,
            home,
            ravyra_infrastructure::persona::DEFAULT_USER_NAME.to_string(),
            server_context,
            false,
        )
    }
}

/// Terminal grid as an SVG, faithful to the real cell colors.
///
/// README screenshot generator. It renders through the same `App::render` path a
/// real frame takes, so the picture cannot drift from the UI it documents.
/// Rasterise with `magick target/tui-screenshot.svg assets/tui-screenshot.png`.
///
/// Color emoji do not survive librsvg's rasterisation, so the theme's identity
/// marks come out blank in the PNG even though the font stack asks for them.
fn render_svg(app: &mut App, width: u16, height: u16) -> String {
    const CELL_W: u32 = 9;
    const CELL_H: u32 = 18;
    const FONT_PX: u32 = 15;

    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    {
        let mut frame = terminal.get_frame();
        app.render(&mut frame);
    }
    let buffer = terminal.current_buffer_mut();
    let area = buffer.area;
    let total_w = area.width as u32 * CELL_W;
    let total_h = area.height as u32 * CELL_H;

    let mut out = String::new();
    out.push_str(&format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{total_w}" height="{total_h}" viewBox="0 0 {total_w} {total_h}">"#
    ));
    out.push('\n');
    out.push_str(&format!(
        r##"<rect width="{total_w}" height="{total_h}" fill="#1a0f18"/>"##
    ));
    out.push('\n');
    out.push_str(&format!(
        r#"<g font-family="Noto Sans Mono, Noto Color Emoji, DejaVu Sans Mono, monospace" font-size="{FONT_PX}" xml:space="preserve">"#
    ));
    out.push('\n');

    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(bg) = color_hex(buffer[(x, y)].bg) {
                out.push_str(&format!(
                    r#"<rect x="{}" y="{}" width="{CELL_W}" height="{CELL_H}" fill="{bg}"/>"#,
                    x as u32 * CELL_W,
                    y as u32 * CELL_H
                ));
                out.push('\n');
            }
        }
    }

    for y in area.y..area.bottom() {
        let mut continuation = false;
        for x in area.x..area.right() {
            if continuation {
                continuation = false;
                continue;
            }
            let symbol = buffer[(x, y)].symbol();
            continuation = symbol.width() > 1;
            let fg = color_hex(buffer[(x, y)].fg).unwrap_or_else(|| "#eeeeec".to_string());
            out.push_str(&format!(
                r#"<text x="{}" y="{}" fill="{fg}">{}</text>"#,
                x as u32 * CELL_W,
                y as u32 * CELL_H + FONT_PX,
                escape_xml(symbol)
            ));
            out.push('\n');
        }
    }

    out.push_str("</g>\n</svg>\n");
    out
}

/// Cell color as `#rrggbb`; `None` for the terminal default background.
fn color_hex(color: ratatui::style::Color) -> Option<String> {
    use ratatui::style::Color;
    match color {
        Color::Reset => None,
        Color::Rgb(r, g, b) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
        other => Some(ansi_hex(named_index(other))),
    }
}

fn named_index(color: ratatui::style::Color) -> u8 {
    use ratatui::style::Color::*;
    match color {
        Black => 0,
        Red => 1,
        Green => 2,
        Yellow => 3,
        Blue => 4,
        Magenta => 5,
        Cyan => 6,
        Gray => 7,
        DarkGray => 8,
        LightRed => 9,
        LightGreen => 10,
        LightYellow => 11,
        LightBlue => 12,
        LightMagenta => 13,
        LightCyan => 14,
        White => 15,
        _ => 7,
    }
}

fn ansi_hex(index: u8) -> String {
    const PALETTE: [&str; 16] = [
        "#000000", "#cc0000", "#4e9a06", "#c4a000", "#3465a4", "#75507b", "#06989a", "#d3d7cf",
        "#555753", "#ef2929", "#8ae234", "#fce94f", "#729fcf", "#ad7fa8", "#34e2e2", "#eeeeec",
    ];
    PALETTE[(index as usize) % PALETTE.len()].to_string()
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[test]
#[ignore = "writes target/tui-screenshot.svg for the README; run it manually"]
fn the_readme_screenshot() {
    let mut app = seeded_app();
    app.transcript.clear();
    app.transcript.push(TranscriptItem::User(
        "hey ravyra, does the suite still pass?".to_string(),
    ));
    app.transcript.push(TranscriptItem::Assistant {
        content: "of course~ let me check~ \u{2661}".to_string(),
        cancelled: false,
        thinking_open: false,
    });
    app.transcript.push(TranscriptItem::Tool(ToolCard {
        id: 1,
        tool: "bash".to_string(),
        summary: "cargo test --release".to_string(),
        status: ToolStatus::Ok,
        output: "test result: ok. 973 passed; 0 failed; 7 ignored".to_string(),
        diff: None,
        image: None,
        expanded: false,
        started: Instant::now(),
        finished: Some(Instant::now()),
    }));
    app.session_tokens = 41_000;
    let svg = render_svg(&mut app, 104, 30);
    std::fs::write("target/tui-screenshot.svg", svg).expect("write the screenshot");
}
