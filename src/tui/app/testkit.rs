//! Shared builders for the view tests.

use crate::models::ThinkingMode;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;
use unicode_width::UnicodeWidthStr;

use super::model::{InputAction, ToolCard, ToolDiff, ToolImage, ToolStatus, TranscriptItem};
use super::App;
/// An app seeded with a small transcript so the chrome has something to draw.
pub(super) fn seeded_app() -> App {
    let mut app = App::new(
        "test-model".to_string(),
        "http://127.0.0.1:8080/v1".to_string(),
        crate::models::ThinkingMode::Off,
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
        std::fs::write(dir.join(crate::plan::PLAN_FILE), content).expect("write PLAN.md");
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
        crate::models::ThinkingMode::Off,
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

pub(super) fn session_config(home: &Path, workdir: &Path) -> crate::config::Config {
    crate::config::Config {
        base_url: "http://127.0.0.1:8080/v1".to_string(),
        model: "test-model".to_string(),
        thinking: ThinkingMode::Off,
        thinking_style: crate::models::ThinkingStyle::None,
        vision: crate::models::VisionMode::Auto,
        model_supports_images: false,
        vision_probe: None,
        token_profile: Default::default(),
        provider: Default::default(),
        api_key: None,
        workdir: workdir.to_path_buf(),
        home: home.to_path_buf(),
        initial_message: None,
        settings: crate::settings::Settings::default(),
        persona: crate::persona::Persona::default(),
        offline: false,
    }
}

impl App {
    pub(super) fn new(
        model: String,
        base_url: String,
        thinking: crate::models::ThinkingMode,
        workdir: PathBuf,
        home: PathBuf,
        server_context: Option<usize>,
    ) -> Self {
        Self::new_with_vision(
            model,
            base_url,
            thinking,
            crate::models::VisionMode::Auto,
            workdir,
            home,
            crate::persona::DEFAULT_USER_NAME.to_string(),
            server_context,
            false,
        )
    }
}
