//! Interactive modals for `/model`, `/themes` and `/sessions`.
//!
//! Mirrors the onboarding form's split between a pure `handle_key` state
//! machine and `draw`, so the TUI event loop stays thin. Settings dialogs are
//! prefilled with the current values, reviewable with ↑/↓, and committed with
//! Enter; Esc cancels without saving. The session picker lists only sessions
//! belonging to the current working directory.

use crossterm::event::KeyCode;
use ratatui::{
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
    Frame,
};

use crate::models::{is_local_base_url, normalize_base_url, ModelConfig, ThinkingMode, VisionMode};
use crate::session::SessionInfo;
use crate::ui::{glyphs, theme};

/// Thinking modes in the order offered by the dialog.
const THINKING_OPTIONS: [&str; 5] = ["off", "low", "medium", "high", "extra high"];

/// Vision/image-input modes in the order offered by the dialog.
const VISION_OPTIONS: [&str; 3] = ["auto", "on", "off"];

/// What the surrounding event loop should do after a key press.
#[derive(Debug, PartialEq)]
pub enum DialogAction {
    /// Keep the dialog open.
    Continue,
    /// The user cancelled; nothing was applied.
    Cancelled,
    /// Apply and persist this local model configuration.
    Model(ModelConfig),
    /// Preview a theme choice without saving it yet.
    Preview(theme::ThemeName),
    /// Apply and persist this theme (already previewed live).
    Theme(theme::ThemeName),
    /// Resume the chosen session (already loaded by the picker's owner).
    Restore(SessionInfo),
}

/// Editable value of one dialog field.
#[derive(Debug)]
enum FieldValue {
    /// Free text with a byte-safe character cursor.
    Text {
        buffer: String,
        max_len: usize,
        cursor: usize,
    },
    /// Pick one of a fixed set with ← / →.
    Choice {
        options: Vec<String>,
        selected: usize,
    },
}

/// One labelled field of the model dialog.
#[derive(Debug)]
struct Field {
    label: &'static str,
    placeholder: &'static str,
    value: FieldValue,
}

fn text_field(value: &str, max_len: usize) -> FieldValue {
    let buffer = value.to_string();
    FieldValue::Text {
        cursor: buffer.chars().count(),
        buffer,
        max_len,
    }
}

/// Local-model settings: inference URL, model id, thinking and vision mode.
#[derive(Debug)]
pub struct ModelDialog {
    fields: Vec<Field>,
    focus: usize,
    error: Option<String>,
}

impl ModelDialog {
    /// Prefill from the currently active configuration.
    pub fn new(cfg: &ModelConfig) -> Self {
        let selected = THINKING_OPTIONS
            .iter()
            .position(|label| ThinkingMode::from_name(label) == Some(cfg.thinking))
            .unwrap_or(0);
        let vision_selected = VISION_OPTIONS
            .iter()
            .position(|label| VisionMode::from_name(label) == Some(cfg.vision))
            .unwrap_or(0);
        let fields = vec![
            Field {
                label: "url",
                placeholder: "http://127.0.0.1:8080/v1",
                value: text_field(&cfg.base_url, 160),
            },
            Field {
                label: "model",
                placeholder: "model id served by the local backend (required)",
                value: text_field(&cfg.model, 160),
            },
            Field {
                label: "thinking",
                placeholder: "",
                value: FieldValue::Choice {
                    options: THINKING_OPTIONS.iter().map(|s| s.to_string()).collect(),
                    selected,
                },
            },
            Field {
                label: "vision",
                placeholder: "",
                value: FieldValue::Choice {
                    options: VISION_OPTIONS.iter().map(|s| s.to_string()).collect(),
                    selected: vision_selected,
                },
            },
        ];
        Self {
            fields,
            focus: 0,
            error: None,
        }
    }

    /// Apply one key press; returns what the event loop should do next.
    pub fn handle_key(&mut self, code: KeyCode) -> DialogAction {
        self.error = None;
        match code {
            KeyCode::Esc => DialogAction::Cancelled,
            KeyCode::Tab | KeyCode::Down | KeyCode::Enter => self.advance(),
            KeyCode::BackTab | KeyCode::Up => {
                self.focus = self.focus.saturating_sub(1);
                DialogAction::Continue
            }
            KeyCode::Left => self.move_cursor(-1),
            KeyCode::Right => self.move_cursor(1),
            KeyCode::Home => self.set_cursor(0),
            KeyCode::End => self.set_cursor(usize::MAX),
            KeyCode::Backspace => {
                if let FieldValue::Text { buffer, cursor, .. } = &mut self.fields[self.focus].value
                {
                    if *cursor > 0 {
                        let idx = char_byte_offset(buffer, *cursor - 1);
                        buffer.remove(idx);
                        *cursor -= 1;
                    }
                }
                DialogAction::Continue
            }
            KeyCode::Delete => {
                if let FieldValue::Text { buffer, cursor, .. } = &mut self.fields[self.focus].value
                {
                    let idx = char_byte_offset(buffer, *cursor);
                    if idx < buffer.len() {
                        buffer.remove(idx);
                    }
                }
                DialogAction::Continue
            }
            KeyCode::Char(c) => {
                if let FieldValue::Text {
                    buffer,
                    max_len,
                    cursor,
                } = &mut self.fields[self.focus].value
                {
                    if buffer.chars().count() < *max_len {
                        let idx = char_byte_offset(buffer, *cursor);
                        buffer.insert(idx, c);
                        *cursor += 1;
                    }
                }
                DialogAction::Continue
            }
            _ => DialogAction::Continue,
        }
    }

    /// Move the text cursor, or cycle a choice field.
    fn move_cursor(&mut self, delta: isize) -> DialogAction {
        match &mut self.fields[self.focus].value {
            FieldValue::Text { buffer, cursor, .. } => {
                let len = buffer.chars().count() as isize;
                *cursor = (*cursor as isize + delta).clamp(0, len) as usize;
            }
            FieldValue::Choice { options, selected } => {
                let len = options.len() as isize;
                *selected = (*selected as isize + delta).rem_euclid(len) as usize;
            }
        }
        DialogAction::Continue
    }

    fn set_cursor(&mut self, target: usize) -> DialogAction {
        if let FieldValue::Text { buffer, cursor, .. } = &mut self.fields[self.focus].value {
            *cursor = target.min(buffer.chars().count());
        }
        DialogAction::Continue
    }

    /// Advance to the next field; Enter on the last one validates + submits.
    fn advance(&mut self) -> DialogAction {
        if self.focus + 1 < self.fields.len() {
            self.focus += 1;
            return DialogAction::Continue;
        }
        match self.build_config() {
            Ok(cfg) => DialogAction::Model(cfg),
            Err(message) => {
                self.error = Some(message);
                DialogAction::Continue
            }
        }
    }

    /// Assemble the config, rejecting non-local URLs and blank model names.
    fn build_config(&self) -> Result<ModelConfig, String> {
        let field_text = |i: usize| match &self.fields[i].value {
            FieldValue::Text { buffer, .. } => buffer.trim().to_string(),
            FieldValue::Choice { .. } => String::new(),
        };
        let base_url = normalize_base_url(&field_text(0));
        if !is_local_base_url(&base_url) {
            return Err(format!(
                "local models only: '{base_url}' is not a loopback URL (use http://127.0.0.1:PORT/v1)"
            ));
        }
        let model = field_text(1);
        if model.is_empty() {
            return Err("model id is required".to_string());
        }
        let selected = match &self.fields[2].value {
            FieldValue::Choice { selected, .. } => *selected,
            FieldValue::Text { .. } => 0,
        };
        let thinking = THINKING_OPTIONS[selected.min(THINKING_OPTIONS.len() - 1)];
        let vision_selected = match &self.fields[3].value {
            FieldValue::Choice { selected, .. } => *selected,
            FieldValue::Text { .. } => 0,
        };
        let vision = VISION_OPTIONS[vision_selected.min(VISION_OPTIONS.len() - 1)];
        Ok(ModelConfig::new_with_vision(
            base_url,
            model,
            ThinkingMode::from_name(thinking).unwrap_or(ThinkingMode::Off),
            VisionMode::from_name(vision).unwrap_or(VisionMode::Auto),
        ))
    }
}

/// Theme picker: ←/→ previews a theme live, Enter saves, Esc restores.
#[derive(Debug)]
pub struct ThemesDialog {
    selected: usize,
}

impl ThemesDialog {
    pub fn new(current: theme::ThemeName) -> Self {
        let selected = theme::ThemeName::ALL
            .iter()
            .position(|t| *t == current)
            .unwrap_or(0);
        Self { selected }
    }

    /// Apply one key press. Cycling asks the app to preview the new theme;
    /// Esc asks it to restore the one active when the dialog opened.
    pub fn handle_key(&mut self, code: KeyCode) -> DialogAction {
        match code {
            KeyCode::Esc => DialogAction::Cancelled,
            KeyCode::Left | KeyCode::Up | KeyCode::BackTab => self.cycle(-1),
            KeyCode::Right | KeyCode::Down | KeyCode::Tab => self.cycle(1),
            KeyCode::Enter => DialogAction::Theme(theme::ThemeName::ALL[self.selected]),
            _ => DialogAction::Continue,
        }
    }

    fn cycle(&mut self, delta: isize) -> DialogAction {
        let len = theme::ThemeName::ALL.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
        DialogAction::Preview(theme::ThemeName::ALL[self.selected])
    }
}

/// Session picker: ↑/↓ choose a saved conversation, Enter resume, Esc cancel.
///
/// The list is built by `Session::list_for_workdir`, so only sessions whose
/// stored working directory matches the current folder ever appear here.
#[derive(Debug)]
pub struct SessionPicker {
    sessions: Vec<SessionInfo>,
    selected: usize,
}

impl SessionPicker {
    pub fn new(sessions: Vec<SessionInfo>) -> Self {
        Self {
            sessions,
            selected: 0,
        }
    }

    /// Apply one key press; Enter asks the app to load the highlighted session.
    pub fn handle_key(&mut self, code: KeyCode) -> DialogAction {
        match code {
            KeyCode::Esc => DialogAction::Cancelled,
            KeyCode::Up | KeyCode::Left | KeyCode::BackTab => {
                self.selected = self.selected.saturating_sub(1);
                DialogAction::Continue
            }
            KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                self.selected = (self.selected + 1).min(self.sessions.len().saturating_sub(1));
                DialogAction::Continue
            }
            KeyCode::Enter => self
                .sessions
                .get(self.selected)
                .cloned()
                .map(DialogAction::Restore)
                .unwrap_or(DialogAction::Cancelled),
            _ => DialogAction::Continue,
        }
    }

    fn rows(&self) -> Vec<Line<'static>> {
        self.sessions
            .iter()
            .enumerate()
            .map(|(i, session)| {
                let active = i == self.selected;
                let style = if active {
                    theme::palette_selected()
                } else {
                    theme::body_text()
                };
                let marker = if active { glyphs::star() } else { " " };
                Line::from(vec![
                    Span::styled(format!(" {marker} "), style),
                    Span::styled(
                        format!("{} ", session.id),
                        style.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!("({} msgs) ", session.message_count),
                        theme::reasoning_gutter(),
                    ),
                    Span::styled(session.preview.clone(), style),
                ])
            })
            .collect()
    }
}

/// Either modal dialog, held by the app while it is open.
#[derive(Debug)]
pub enum SettingsDialog {
    Model(ModelDialog),
    Themes(ThemesDialog),
    Sessions(SessionPicker),
}

impl SettingsDialog {
    pub fn handle_key(&mut self, code: KeyCode) -> DialogAction {
        match self {
            Self::Model(form) => form.handle_key(code),
            Self::Themes(form) => form.handle_key(code),
            Self::Sessions(form) => form.handle_key(code),
        }
    }

    /// Draw the dialog centered over `area` (the chat pane).
    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        match self {
            Self::Model(form) => draw_modal(
                frame,
                area,
                " local model settings ",
                form.rows(),
                " Tab/↓ next · ↑/BackTab back · ←/→ move/choose · Enter save · Esc cancel ",
            ),
            Self::Themes(form) => draw_modal(
                frame,
                area,
                " color theme ",
                form.rows(),
                " ←/→ preview · Enter save · Esc cancel ",
            ),
            Self::Sessions(form) => draw_modal(
                frame,
                area,
                " sessions for this folder ",
                form.rows(),
                " ↑/↓ choose · Enter resume · Esc cancel ",
            ),
        }
    }
}

impl ModelDialog {
    fn rows(&self) -> Vec<Line<'static>> {
        let mut rows: Vec<Line<'static>> = self
            .fields
            .iter()
            .enumerate()
            .map(|(i, field)| field_line(field, i == self.focus))
            .collect();
        rows.push(Line::from(""));
        if let Some(error) = &self.error {
            rows.push(Line::from(Span::styled(
                format!(" {error}"),
                theme::error_text(),
            )));
        }
        rows.push(Line::from(Span::styled(
            " local models only · saved to ~/.pixy/models.yaml ",
            theme::reasoning_gutter(),
        )));
        rows
    }
}

impl ThemesDialog {
    fn rows(&self) -> Vec<Line<'static>> {
        let mut rows: Vec<Line<'static>> = theme::ThemeName::ALL
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let active = i == self.selected;
                let style = if active {
                    theme::palette_selected()
                } else {
                    theme::body_text()
                };
                let label = if *name == theme::ThemeName::Cherry {
                    format!("{} (default)", name.label())
                } else {
                    name.label().to_string()
                };
                Line::from(vec![
                    Span::styled(
                        format!(" {} ", if active { glyphs::user_marker() } else { " " }),
                        style,
                    ),
                    Span::styled(label, style),
                    if active {
                        Span::styled("  ◀ previewing", style.add_modifier(Modifier::ITALIC))
                    } else {
                        Span::raw("")
                    },
                ])
            })
            .collect();
        rows.push(Line::from(""));
        rows.push(Line::from(Span::styled(
            " saved to ~/.pixy/settings.yaml ",
            theme::reasoning_gutter(),
        )));
        rows
    }
}

/// Centered modal: clear the chat pane, then draw a rounded box with rows.
fn draw_modal(frame: &mut Frame, area: Rect, title: &str, rows: Vec<Line<'static>>, help: &str) {
    if area.width < 8 || area.height < 5 {
        return;
    }
    let mut lines = rows;
    lines.push(Line::from(Span::styled(help, theme::reasoning_text())));
    let height = (lines.len() as u16 + 2).min(area.height);
    let width = area.width.min(76);
    let modal = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    let block = Block::default()
        .title(Span::styled(title.to_string(), theme::modal_title()))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::modal_border());
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block), modal);
}

/// One field row: label, editable value, block cursor on the focused row.
fn field_line(field: &Field, focused: bool) -> Line<'static> {
    let row_style = if focused {
        theme::palette_selected()
    } else {
        theme::body_text()
    };
    let marker = if focused { glyphs::star() } else { " " };
    let mut spans = vec![
        Span::styled(format!("{marker} "), row_style),
        Span::styled(format!("{}: ", field.label), row_style),
    ];
    match &field.value {
        FieldValue::Text { buffer, cursor, .. } => {
            if buffer.is_empty() {
                spans.push(Span::styled(
                    field.placeholder.to_string(),
                    theme::tagline(),
                ));
                if focused {
                    spans.push(Span::styled("█", theme::cursor()));
                }
            } else {
                let chars: Vec<char> = buffer.chars().collect();
                let cursor = (*cursor).min(chars.len());
                spans.push(Span::styled(
                    chars[..cursor].iter().collect::<String>(),
                    row_style,
                ));
                let current: String = chars
                    .get(cursor)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "█".to_string());
                if focused {
                    spans.push(Span::styled(current, theme::cursor()));
                } else {
                    spans.push(Span::styled(current, row_style));
                }
                if cursor < chars.len() {
                    spans.push(Span::styled(
                        chars[cursor + 1..].iter().collect::<String>(),
                        row_style,
                    ));
                }
            }
        }
        FieldValue::Choice { options, selected } => {
            spans.push(Span::styled(
                format!("‹ {} ›", options[*selected]),
                row_style.add_modifier(Modifier::BOLD),
            ));
        }
    }
    Line::from(spans)
}

/// Byte offset of the `idx`-th character in `s` (or the end when past it).
fn char_byte_offset(s: &str, idx: usize) -> usize {
    s.char_indices().nth(idx).map_or(s.len(), |(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn cfg() -> ModelConfig {
        ModelConfig::new(
            "http://127.0.0.1:8080/v1",
            "local-model",
            ThinkingMode::Medium,
        )
    }

    fn session(id: &str) -> SessionInfo {
        SessionInfo {
            path: PathBuf::from(format!("/tmp/.pixy/sessions/{id}.jsonl")),
            id: id.to_string(),
            created_at: 100,
            workdir: PathBuf::from("/work/here"),
            message_count: 2,
            preview: "hello".to_string(),
        }
    }

    #[test]
    fn model_dialog_prefills_and_submits() {
        let mut dialog = ModelDialog::new(&cfg());
        assert_eq!(dialog.handle_key(KeyCode::Enter), DialogAction::Continue);
        assert_eq!(dialog.handle_key(KeyCode::Enter), DialogAction::Continue);
        assert_eq!(dialog.handle_key(KeyCode::Enter), DialogAction::Continue);
        assert!(matches!(
            dialog.handle_key(KeyCode::Enter),
            DialogAction::Model(saved)
                if saved.base_url == "http://127.0.0.1:8080/v1"
                    && saved.model == "local-model"
                    && saved.thinking == ThinkingMode::Medium
        ));
    }

    #[test]
    fn model_dialog_rejects_non_local_urls() {
        let mut dialog = ModelDialog::new(&ModelConfig::new(
            "https://api.example.com/v1",
            "local-model",
            ThinkingMode::Off,
        ));
        for _ in 0..4 {
            dialog.handle_key(KeyCode::Enter);
        }
        assert_eq!(dialog.handle_key(KeyCode::Enter), DialogAction::Continue);
        assert!(dialog.error.as_ref().unwrap().contains("local models only"));
    }

    #[test]
    fn model_dialog_edits_at_cursor_and_cycles_thinking() {
        let mut dialog = ModelDialog::new(&cfg());
        dialog.handle_key(KeyCode::Left); // move cursor back one char in the URL
        dialog.handle_key(KeyCode::Char('X'));
        dialog.handle_key(KeyCode::Tab); // model field
        dialog.handle_key(KeyCode::Tab); // thinking field
        assert_eq!(dialog.handle_key(KeyCode::Right), DialogAction::Continue);
        dialog.handle_key(KeyCode::Tab); // vision field
        assert!(matches!(
            dialog.handle_key(KeyCode::Enter),
            DialogAction::Model(saved)
                if saved.thinking == ThinkingMode::High
                    && saved.base_url == "http://127.0.0.1:8080/vX1"
        ));
    }

    #[test]
    fn theme_dialog_asks_for_preview_then_cancel() {
        let mut dialog = ThemesDialog::new(theme::ThemeName::Cherry);
        assert_eq!(
            dialog.handle_key(KeyCode::Right),
            DialogAction::Preview(theme::ThemeName::Purple)
        );
        assert_eq!(dialog.handle_key(KeyCode::Esc), DialogAction::Cancelled);
    }

    #[test]
    fn theme_dialog_submits_selected_theme() {
        let mut dialog = ThemesDialog::new(theme::ThemeName::Cherry);
        dialog.handle_key(KeyCode::Right);
        dialog.handle_key(KeyCode::Right);
        assert_eq!(
            dialog.handle_key(KeyCode::Enter),
            DialogAction::Theme(theme::ThemeName::Green)
        );
    }

    #[test]
    fn session_picker_navigates_and_restores_highlighted_session() {
        let first = session("session-100");
        let second = session("session-200");
        let mut picker = SessionPicker::new(vec![first.clone(), second.clone()]);
        assert_eq!(picker.handle_key(KeyCode::Down), DialogAction::Continue);
        assert_eq!(picker.handle_key(KeyCode::Up), DialogAction::Continue);
        assert_eq!(
            picker.handle_key(KeyCode::Enter),
            DialogAction::Restore(first)
        );
        assert_eq!(picker.handle_key(KeyCode::Down), DialogAction::Continue);
        assert_eq!(
            picker.handle_key(KeyCode::Enter),
            DialogAction::Restore(second)
        );
    }

    #[test]
    fn draw_renders_all_dialogs_without_panicking() {
        use ratatui::backend::TestBackend;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).expect("test backend");
        let model = SettingsDialog::Model(ModelDialog::new(&cfg()));
        let themes = SettingsDialog::Themes(ThemesDialog::new(theme::ThemeName::Cherry));
        let sessions = SettingsDialog::Sessions(SessionPicker::new(vec![session("session-100")]));
        for dialog in [&model, &themes, &sessions] {
            terminal
                .draw(|frame| dialog.draw(frame, frame.area()))
                .expect("dialog draw must not panic");
        }
    }
}
