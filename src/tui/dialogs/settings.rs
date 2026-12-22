//! Interactive modals for `/model`, `/persona`, `/themes` and `/sessions`.
//!
//! Mirrors the persona form's split between a pure `handle_key` state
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

use crate::models::{
    is_local_base_url, normalize_base_url, ModelConfig, ThinkingMode, ThinkingStyle, VisionMode,
};
use crate::persona::Persona;
use crate::session::SessionInfo;
use crate::tokens::TokenProfile;
use crate::tui::chrome::{glyphs, theme};
use crate::tui::dialogs::persona::{self, PersonaForm};

/// Thinking modes in the order offered by the dialog.
const THINKING_OPTIONS: [&str; 5] = ["off", "low", "medium", "high", "extra high"];

/// Vision/image-input modes in the order offered by the dialog.
const VISION_OPTIONS: [&str; 3] = ["auto", "on", "off"];

/// Request shapes for the thinking field, in the order offered by the dialog
/// (M10). `none` is first and default: it sends no reasoning parameter at all,
/// which is the only shape every OpenAI-compatible server accepts.
const THINKING_STYLE_OPTIONS: [&str; 4] = ["none", "openai", "nested", "chat_template"];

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
    /// The persona form was submitted: persist these personas.
    Persona(Box<Persona>),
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
        let style_selected = THINKING_STYLE_OPTIONS
            .iter()
            .position(|label| ThinkingStyle::from_name(label) == Some(cfg.thinking_style))
            .unwrap_or(0);
        let profile_selected = TokenProfile::NAMES
            .iter()
            .position(|label| TokenProfile::from_name(label) == Some(cfg.token_profile))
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
                label: "thinking style",
                placeholder: "",
                value: FieldValue::Choice {
                    options: THINKING_STYLE_OPTIONS
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    selected: style_selected,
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
            Field {
                label: "tokenizer",
                placeholder: "",
                value: FieldValue::Choice {
                    options: TokenProfile::NAMES.iter().map(|s| s.to_string()).collect(),
                    selected: profile_selected,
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
    ///
    /// The error survives navigation: it is cleared only when a field's value
    /// actually changed, so arrow-keying through the form can't dismiss a
    /// validation message before it has been read (review H4).
    pub fn handle_key(&mut self, code: KeyCode) -> DialogAction {
        let before = self.form_signature();
        let action = match code {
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
        };
        if self.form_signature() != before {
            self.error = None;
        }
        action
    }

    /// Concatenated value of every field — the signature an edit must change
    /// before a validation error counts as addressed.
    fn form_signature(&self) -> String {
        self.fields
            .iter()
            .map(|field| match &field.value {
                FieldValue::Text { buffer, .. } => buffer.clone(),
                FieldValue::Choice { selected, .. } => format!("#{selected}"),
            })
            .collect::<Vec<_>>()
            .join("|")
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
        // The backend's request shape is its own field now (M10): one shape per
        // request, chosen explicitly instead of sending all three at once.
        let style_field = self
            .fields
            .iter()
            .position(|field| field.label == "thinking style")
            .ok_or_else(|| "model dialog lost its thinking-style field".to_string())?;
        let style_selected = match &self.fields[style_field].value {
            FieldValue::Choice { selected, .. } => *selected,
            FieldValue::Text { .. } => 0,
        };
        let style = THINKING_STYLE_OPTIONS
            .get(style_selected)
            .copied()
            .unwrap_or("none");
        let thinking_style = ThinkingStyle::from_name(style).unwrap_or(ThinkingStyle::None);
        let vision_selected = match &self.fields[3].value {
            FieldValue::Choice { selected, .. } => *selected,
            FieldValue::Text { .. } => 0,
        };
        let vision = VISION_OPTIONS[vision_selected.min(VISION_OPTIONS.len() - 1)];
        // M11: priced by label, not by position, so reordering the option list
        // cannot silently change which weights a saved config means.
        let profile_field = self
            .fields
            .iter()
            .position(|field| field.label == "tokenizer")
            .ok_or_else(|| "model dialog lost its tokenizer field".to_string())?;
        let profile_selected = match &self.fields[profile_field].value {
            FieldValue::Choice { selected, .. } => *selected,
            FieldValue::Text { .. } => 0,
        };
        let token_profile = TokenProfile::from_name(
            TokenProfile::NAMES
                .get(profile_selected)
                .copied()
                .unwrap_or(TokenProfile::Generic.label()),
        )
        .unwrap_or_default();
        Ok(ModelConfig {
            thinking_style,
            token_profile,
            ..ModelConfig::new_with_vision(
                base_url,
                model,
                ThinkingMode::from_name(thinking).unwrap_or(ThinkingMode::Off),
                VisionMode::from_name(vision).unwrap_or(VisionMode::Auto),
            )
        })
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
/// Long lists scroll: `set_visible_rows` tells the picker how many rows fit,
/// and the selection window (with PageUp/PageDown/Home/End) keeps the
/// highlighted entry visible so nothing below the fold is unreachable (H2).
#[derive(Debug)]
pub struct SessionPicker {
    sessions: Vec<SessionInfo>,
    selected: usize,
    /// Index of the first visible row in the scroll window.
    scroll: usize,
    /// Rows visible at once, refreshed by the draw pass.
    visible_rows: usize,
}

impl SessionPicker {
    pub fn new(sessions: Vec<SessionInfo>) -> Self {
        Self {
            sessions,
            selected: 0,
            scroll: 0,
            visible_rows: 1,
        }
    }

    /// Tell the picker how many list rows fit on screen (called by draw),
    /// then re-fit the scroll window to the selection.
    pub fn set_visible_rows(&mut self, rows: usize) {
        self.visible_rows = rows.max(1);
        self.fit_scroll();
    }

    /// Keep the selected row inside the `[scroll, scroll + visible)` window.
    fn fit_scroll(&mut self) {
        let visible = self.visible_rows.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + visible {
            self.scroll = self.selected + 1 - visible;
        }
    }

    /// Move the selection and keep the window in sync.
    fn select(&mut self, target: usize) {
        self.selected = target.min(self.sessions.len().saturating_sub(1));
        self.fit_scroll();
    }

    /// Page size for PageUp/PageDown: one screenful.
    fn page(&self) -> usize {
        self.visible_rows.max(1)
    }

    /// Apply one key press; Enter asks the app to load the highlighted session.
    pub fn handle_key(&mut self, code: KeyCode) -> DialogAction {
        match code {
            KeyCode::Esc => DialogAction::Cancelled,
            KeyCode::Up | KeyCode::Left | KeyCode::BackTab => {
                self.select(self.selected.saturating_sub(1));
                DialogAction::Continue
            }
            KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                self.select(self.selected + 1);
                DialogAction::Continue
            }
            KeyCode::PageUp => {
                self.select(self.selected.saturating_sub(self.page()));
                DialogAction::Continue
            }
            KeyCode::PageDown => {
                self.select(self.selected + self.page());
                DialogAction::Continue
            }
            KeyCode::Home => {
                self.select(0);
                DialogAction::Continue
            }
            KeyCode::End => {
                self.select(usize::MAX);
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

    /// Title with a position indicator (`sessions 3/17`) so an overflowing
    /// list is visibly not the whole list.
    pub fn title(&self) -> String {
        if self.sessions.is_empty() {
            " sessions ".to_string()
        } else {
            format!(" sessions {}/{} ", self.selected + 1, self.sessions.len())
        }
    }

    fn rows(&self) -> Vec<Line<'static>> {
        let end = (self.scroll + self.visible_rows).min(self.sessions.len());
        self.sessions[self.scroll..end]
            .iter()
            .enumerate()
            .map(|(offset, session)| {
                let i = self.scroll + offset;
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
    Persona(PersonaForm),
    Themes(ThemesDialog),
    Sessions(SessionPicker),
}

impl SettingsDialog {
    pub fn handle_key(&mut self, code: KeyCode) -> DialogAction {
        match self {
            Self::Model(form) => form.handle_key(code),
            Self::Themes(form) => form.handle_key(code),
            Self::Sessions(form) => form.handle_key(code),
            Self::Persona(form) => match form.handle_key(code) {
                persona::PersonaFormAction::Continue => DialogAction::Continue,
                persona::PersonaFormAction::Skipped => DialogAction::Cancelled,
                persona::PersonaFormAction::Submitted(settings) => DialogAction::Persona(settings),
            },
        }
    }

    /// Draw the dialog centered over `area` (the chat pane).
    ///
    /// Takes `&mut self` because the session picker refreshes its viewport
    /// size here before choosing which rows to draw.
    pub fn draw(&mut self, frame: &mut Frame, area: Rect) {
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
            Self::Persona(form) => persona::draw(frame, area, form),
            Self::Sessions(form) => {
                // Reserve two border rows plus the help line; whatever is
                // left is the list budget the picker scrolls within.
                let budget = area.height.saturating_sub(3) as usize;
                form.set_visible_rows(budget);
                draw_modal(
                    frame,
                    area,
                    &form.title(),
                    form.rows(),
                    " ↑/↓ choose · PgUp/PgDn/Home/End page · Enter resume · Esc cancel ",
                );
            }
        }
    }
}

impl ModelDialog {
    fn rows(&self) -> Vec<Line<'static>> {
        // The error leads the modal, not trails it: on a short terminal the
        // trailing slot is exactly what gets clipped below the fold (H4).
        let mut rows: Vec<Line<'static>> = Vec::new();
        if let Some(error) = &self.error {
            rows.push(Line::from(Span::styled(
                format!(" {error}"),
                theme::error_text(),
            )));
            rows.push(Line::from(""));
        }
        rows.extend(
            self.fields
                .iter()
                .enumerate()
                .map(|(i, field)| field_line(field, i == self.focus)),
        );
        rows.push(Line::from(""));
        rows.push(Line::from(Span::styled(
            " local models only · saved to ~/.ravyra/models.yaml ",
            theme::reasoning_gutter(),
        )));
        rows
    }
}

impl ModelDialog {
    /// Number of fields on the form. Callers that walk the form with Enter
    /// (the event loop's dialog tests) size their walk from this instead of a
    /// hand-counted constant, so adding a field cannot desync them.
    ///
    /// The UI itself never needs it, so the non-test build sees it as dead.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn field_count(&self) -> usize {
        self.fields.len()
    }

    /// Label of the focused field, for tests that walk the form by name.
    #[cfg(test)]
    fn focused_label(&self) -> Option<&str> {
        self.fields.get(self.focus).map(|field| field.label)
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
                let label = if *name == theme::ThemeName::default() {
                    format!("{} (default)", name.label())
                } else {
                    name.label().to_string()
                };
                Line::from(vec![
                    Span::styled(
                        format!(" {} ", if active { glyphs::user_marker() } else { " " }),
                        style,
                    ),
                    // Each row introduces itself with its own symbol, so the
                    // picker shows what you are choosing, not just its name.
                    Span::styled(format!("{} ", glyphs::mark_for(*name)), style),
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
            " saved to ~/.ravyra/settings.yaml ",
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
            path: PathBuf::from(format!("/tmp/.ravyra/sessions/{id}.jsonl")),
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
        // Enter walks the fields; the last one submits.
        let fields = dialog.fields.len();
        for _ in 0..fields - 1 {
            assert_eq!(dialog.handle_key(KeyCode::Enter), DialogAction::Continue);
        }
        assert!(matches!(
            dialog.handle_key(KeyCode::Enter),
            DialogAction::Model(saved)
                if saved.base_url == "http://127.0.0.1:8080/v1"
                    && saved.model == "local-model"
                    && saved.thinking == ThinkingMode::Medium
                    && saved.thinking_style == ThinkingStyle::None
        ));
    }

    #[test]
    fn model_dialog_rejects_non_local_urls() {
        let mut dialog = ModelDialog::new(&ModelConfig::new(
            "https://api.example.com/v1",
            "local-model",
            ThinkingMode::Off,
        ));
        let fields = dialog.fields.len();
        for _ in 0..fields {
            dialog.handle_key(KeyCode::Enter);
        }
        assert!(dialog.error.as_ref().unwrap().contains("local models only"));
    }

    #[test]
    fn model_dialog_edits_at_cursor_and_cycles_thinking() {
        let mut dialog = ModelDialog::new(&cfg());
        dialog.handle_key(KeyCode::Left); // move cursor back one char in the URL
        dialog.handle_key(KeyCode::Char('X'));
        // Walk to the thinking field by label, not by a hand-counted number of
        // Tabs: adding a field must not silently desync this walk.
        walk_to(&mut dialog, "thinking");
        assert_eq!(dialog.handle_key(KeyCode::Right), DialogAction::Continue);
        // Enter on the last field submits; walk the rest of the way there.
        let remaining = dialog.field_count() - dialog.focus - 1;
        for _ in 0..remaining {
            dialog.handle_key(KeyCode::Tab);
        }
        assert!(matches!(
            dialog.handle_key(KeyCode::Enter),
            DialogAction::Model(saved)
                if saved.thinking == ThinkingMode::High
                    && saved.base_url == "http://127.0.0.1:8080/vX1"
        ));
    }

    /// Tab forward until `label` holds focus.
    ///
    /// Rewinds to the first field before walking: Enter on the last field
    /// submits instead of wrapping, so a forward-only walk cannot reach a field
    /// that sits above the one focus already rests on.
    fn walk_to(dialog: &mut ModelDialog, label: &str) {
        for _ in 0..dialog.field_count() {
            dialog.handle_key(KeyCode::Up);
        }
        for _ in 0..dialog.field_count() {
            if dialog.focused_label() == Some(label) {
                return;
            }
            dialog.handle_key(KeyCode::Tab);
        }
        panic!("the model dialog has no field named {label}");
    }

    #[test]
    fn theme_dialog_asks_for_preview_then_cancel() {
        let mut dialog = ThemesDialog::new(theme::ThemeName::Cherry);
        assert_eq!(
            dialog.handle_key(KeyCode::Right),
            DialogAction::Preview(theme::ThemeName::Forest)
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
            DialogAction::Theme(theme::ThemeName::Ocean)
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
        let mut dialogs = [
            SettingsDialog::Model(ModelDialog::new(&cfg())),
            SettingsDialog::Themes(ThemesDialog::new(theme::ThemeName::Cherry)),
            SettingsDialog::Sessions(SessionPicker::new(vec![session("session-100")])),
        ];
        for dialog in dialogs.iter_mut() {
            terminal
                .draw(|frame| dialog.draw(frame, frame.area()))
                .expect("dialog draw must not panic");
        }
    }

    /// H4: navigation must not dismiss a validation error; editing a value
    /// must.
    #[test]
    fn model_dialog_error_survives_navigation_until_an_edit() {
        let mut dialog = ModelDialog::new(&ModelConfig::new(
            "https://api.example.com/v1",
            "local-model",
            ThinkingMode::Off,
        ));
        let fields = dialog.fields.len();
        for _ in 0..fields {
            dialog.handle_key(KeyCode::Enter);
        }
        assert!(dialog.error.is_some(), "submit must have failed");
        // Focus rests on the last (choice) field; step back to the model text
        // field. Focus changes and cursor moves alone must not clear.
        walk_to(&mut dialog, "model");
        dialog.handle_key(KeyCode::Right);
        dialog.handle_key(KeyCode::Home);
        assert!(
            dialog.error.is_some(),
            "navigation must not clear the error"
        );
        dialog.handle_key(KeyCode::Char('X')); // a real edit
        assert!(
            dialog.error.is_none(),
            "editing a value must clear the error"
        );
    }

    /// M11: the tokenizer profile must round-trip through the form, and must
    /// be chosen by label rather than by position — a reordered option list
    /// cannot silently change which weights a saved config means.
    #[test]
    fn model_dialog_round_trips_the_tokenizer_profile() {
        let mut saved_config = cfg();
        saved_config.token_profile = TokenProfile::Conservative;
        let mut dialog = ModelDialog::new(&saved_config);
        let fields = dialog.fields.len();
        for _ in 0..fields - 1 {
            dialog.handle_key(KeyCode::Enter);
        }
        assert!(
            matches!(
                dialog.handle_key(KeyCode::Enter),
                DialogAction::Model(saved) if saved.token_profile == TokenProfile::Conservative
            ),
            "a prefilled conservative profile must survive the form"
        );
    }

    /// H2: a long session list is reachable — PageDown/End scroll the window
    /// so the selection stays visible.
    #[test]
    fn session_picker_scrolls_to_reach_rows_below_the_fold() {
        let many: Vec<SessionInfo> = (0..20).map(|i| session(&format!("session-{i}"))).collect();
        let mut picker = SessionPicker::new(many);
        picker.set_visible_rows(4);
        for _ in 0..6 {
            picker.handle_key(KeyCode::Down);
        }
        assert_eq!(picker.selected, 6);
        assert!(picker.scroll > 0, "the window must follow the selection");
        picker.handle_key(KeyCode::PageUp);
        assert_eq!(picker.selected, 2);
        picker.handle_key(KeyCode::End);
        assert_eq!(picker.selected, 19);
        picker.handle_key(KeyCode::Home);
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.scroll, 0);
        assert!(matches!(
            picker.handle_key(KeyCode::Enter),
            DialogAction::Restore(first) if first.id == "session-0"
        ));
    }
}
