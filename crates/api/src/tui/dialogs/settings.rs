//! Interactive modals for `/models`, `/customprovider`, `/persona`, `/themes`
//! and `/sessions`.
//!
//! Mirrors the persona form's split between a pure `handle_key` state
//! machine and `draw`, so the TUI event loop stays thin. Settings dialogs are
//! prefilled with the current values, reviewable with ↑/↓, and committed with
//! Enter; Esc cancels without saving. The session picker lists only sessions
//! belonging to the current working directory.

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
};

use scoville::types::ModelInfo;

use crate::tui::chrome::{glyphs, theme};
use crate::tui::dialogs::persona::{self, PersonaForm};
use ravyra_domain::tokens::TokenProfile;
use ravyra_infrastructure::models::{
    ModelConfig, ThinkingMode, ThinkingStyle, VisionMode, is_local_base_url, normalize_base_url,
};
use ravyra_infrastructure::persona::Persona;
use ravyra_infrastructure::session::SessionInfo;

/// Thinking modes in the order offered by the dialog.
const THINKING_OPTIONS: [&str; 5] = ["off", "low", "medium", "high", "extra high"];

/// Vision/image-input modes in the order offered by the dialog.
const VISION_OPTIONS: [&str; 3] = ["auto", "on", "off"];

/// Request shapes for the thinking field, in the order offered by the dialog
/// (M10). `none` is first and default: it sends no reasoning parameter at all,
/// which is the only shape every OpenAI-compatible server accepts.
const THINKING_STYLE_OPTIONS: [&str; 4] = ["none", "openai", "nested", "chat_template"];

/// Glyph drawn over every character of a secret field, so the value stays
/// invisible while its length still reads.
const MASK_CHAR: char = '•';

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
    /// The model picker committed this model id. Only the id changes: the
    /// provider, endpoint, key and request-shape knobs all stay as they were.
    PickModel(String),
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
    /// A secret: the value is kept and submitted, but drawn as dots so it does
    /// not stay on screen — or in a screenshot — after the dialog closes.
    secret: bool,
}

fn text_field(value: &str, max_len: usize) -> FieldValue {
    let buffer = value.to_string();
    FieldValue::Text {
        cursor: buffer.chars().count(),
        buffer,
        max_len,
    }
}

/// A plain text field, prefilled from the active configuration.
fn text_entry(
    label: &'static str,
    placeholder: &'static str,
    value: &str,
    max_len: usize,
) -> Field {
    Field {
        label,
        placeholder,
        value: text_field(value, max_len),
        secret: false,
    }
}

/// A secret text field: same editing, dots instead of characters.
fn secret_entry(
    label: &'static str,
    placeholder: &'static str,
    value: &str,
    max_len: usize,
) -> Field {
    Field {
        label,
        placeholder,
        value: text_field(value, max_len),
        secret: true,
    }
}

/// A choice field cycled with ← / →.
fn choice_entry(label: &'static str, value: FieldValue) -> Field {
    Field {
        label,
        placeholder: "",
        value,
        secret: false,
    }
}

/// Model settings: provider, inference URL, model id, API key, thinking and
/// vision mode.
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
            text_entry("url", "http://127.0.0.1:8080/v1", &cfg.base_url, 160),
            text_entry(
                "model",
                "model id served by the local backend (required)",
                &cfg.model,
                160,
            ),
            // The key is editable here: an empty field means *no key*, which is
            // what most local servers want and what `--no-apikey` means.
            secret_entry(
                "api key",
                "leave empty to send no key",
                cfg.api_key.as_deref().unwrap_or(""),
                256,
            ),
            choice_entry(
                "thinking",
                FieldValue::Choice {
                    options: THINKING_OPTIONS.iter().map(|s| s.to_string()).collect(),
                    selected,
                },
            ),
            choice_entry(
                "thinking style",
                FieldValue::Choice {
                    options: THINKING_STYLE_OPTIONS
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    selected: style_selected,
                },
            ),
            choice_entry(
                "vision",
                FieldValue::Choice {
                    options: VISION_OPTIONS.iter().map(|s| s.to_string()).collect(),
                    selected: vision_selected,
                },
            ),
            choice_entry(
                "tokenizer",
                FieldValue::Choice {
                    options: TokenProfile::NAMES.iter().map(|s| s.to_string()).collect(),
                    selected: profile_selected,
                },
            ),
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
                    && *cursor > 0
                {
                    let idx = char_byte_offset(buffer, *cursor - 1);
                    buffer.remove(idx);
                    *cursor -= 1;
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
                    && buffer.chars().count() < *max_len
                {
                    let idx = char_byte_offset(buffer, *cursor);
                    buffer.insert(idx, c);
                    *cursor += 1;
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

    /// Assemble the config, rejecting a URL that breaks the selected provider's
    /// policy and a blank model name.
    ///
    /// Every field is addressed by *label*. Positional indexing is how the vision
    /// selector once read the thinking-style field instead of its own: inserting
    /// a field shifted the numbers, and nothing noticed until two separate
    /// controls turned out to be the same control.
    fn build_config(&self) -> Result<ModelConfig, String> {
        let text = |label: &str| -> Result<String, String> {
            self.fields
                .iter()
                .find(|field| field.label == label)
                .ok_or_else(|| format!("model dialog lost its {label} field"))
                .map(|field| match &field.value {
                    FieldValue::Text { buffer, .. } => buffer.trim().to_string(),
                    FieldValue::Choice { .. } => String::new(),
                })
        };
        let choice = |label: &str| -> Result<usize, String> {
            self.fields
                .iter()
                .find(|field| field.label == label)
                .ok_or_else(|| format!("model dialog lost its {label} field"))
                .map(|field| match &field.value {
                    FieldValue::Choice { selected, .. } => *selected,
                    FieldValue::Text { .. } => 0,
                })
        };

        let base_url = normalize_base_url(&text("url")?);
        // Local-only, unconditionally: the harness serves local models only,
        // so there is no provider policy left to consult.
        if !is_local_base_url(&base_url) {
            return Err(format!(
                "refusing non-local model base URL '{}'. The harness is local-only (http://127.0.0.1/..., http://localhost/..., http://[::1]/...).",
                base_url
            ));
        }
        let model = text("model")?;
        if model.is_empty() {
            return Err("model id is required".to_string());
        }
        let thinking = THINKING_OPTIONS[choice("thinking")?.min(THINKING_OPTIONS.len() - 1)];
        // The backend's request shape is its own field (M10): one shape per
        // request, chosen explicitly instead of sending all three at once.
        let style = THINKING_STYLE_OPTIONS
            .get(choice("thinking style")?)
            .copied()
            .unwrap_or("none");
        let thinking_style = ThinkingStyle::from_name(style).unwrap_or(ThinkingStyle::None);
        let vision = VISION_OPTIONS[choice("vision")?.min(VISION_OPTIONS.len() - 1)];
        // M11: priced by label, not by position, so reordering the option list
        // cannot silently change which weights a saved config means.
        let token_profile = TokenProfile::from_name(
            TokenProfile::NAMES
                .get(choice("tokenizer")?)
                .copied()
                .unwrap_or(TokenProfile::Generic.label()),
        )
        .unwrap_or_default();

        let mut config = ModelConfig::new_with_vision(
            base_url,
            model,
            ThinkingMode::from_name(thinking).unwrap_or(ThinkingMode::Off),
            VisionMode::from_name(vision).unwrap_or(VisionMode::Auto),
        );
        config.thinking_style = thinking_style;
        config.token_profile = token_profile;
        // An empty field means *no key*: the endpoint gets no Authorization
        // header at all, rather than a blank one it would reject.
        let api_key = text("api key")?;
        config.api_key = (!api_key.is_empty()).then_some(api_key);
        Ok(config)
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

/// Model picker: one model out of the active provider's catalog.
///
/// Single-select on purpose — a request names exactly one model, so there is
/// no such thing as a multi-selection to get wrong. The list is the provider's
/// own `/models` response, which is the only honest source: a hand-written list
/// would offer ids the endpoint does not serve.
///
/// Scrolling works like the session picker's: `set_visible_rows` says how many
/// rows fit and the window follows the selection, so a long catalog is
/// reachable instead of truncated at the fold.
#[derive(Debug)]
pub struct ModelPicker {
    models: Vec<ModelInfo>,
    selected: usize,
    /// Index of the first visible row in the scroll window.
    scroll: usize,
    /// Rows visible at once, refreshed by the draw pass.
    visible_rows: usize,
    /// The model active when the picker opened, marked in the list.
    current: String,
}

impl ModelPicker {
    pub fn new(models: Vec<ModelInfo>, current: impl Into<String>) -> Self {
        let current = current.into();
        // Open on the model already in use, so pressing Enter without moving
        // re-saves what is configured instead of silently switching to row 0.
        let selected = models
            .iter()
            .position(|model| model.id == current)
            .unwrap_or(0);
        Self {
            models,
            selected,
            scroll: 0,
            visible_rows: 1,
            current,
        }
    }

    /// Tell the picker how many list rows fit on screen (called by draw).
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

    fn select(&mut self, target: usize) {
        self.selected = target.min(self.models.len().saturating_sub(1));
        self.fit_scroll();
    }

    /// Page size for PageUp/PageDown: one screenful.
    fn page(&self) -> usize {
        self.visible_rows.max(1)
    }

    /// The highlighted model id, for tests.
    #[cfg(test)]
    pub fn highlighted(&self) -> Option<&str> {
        self.models
            .get(self.selected)
            .map(|model| model.id.as_str())
    }

    /// Apply one key press; Enter commits the highlighted model.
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
                .models
                .get(self.selected)
                .map(|model| DialogAction::PickModel(model.id.clone()))
                .unwrap_or(DialogAction::Cancelled),
            _ => DialogAction::Continue,
        }
    }

    /// Title with a position indicator (`models 3/42`) so an overflowing list
    /// is visibly not the whole list.
    pub fn title(&self) -> String {
        if self.models.is_empty() {
            " models ".to_string()
        } else {
            format!(" models {}/{} ", self.selected + 1, self.models.len())
        }
    }

    fn rows(&self) -> Vec<Line<'static>> {
        let end = (self.scroll + self.visible_rows).min(self.models.len());
        self.models[self.scroll..end]
            .iter()
            .enumerate()
            .map(|(offset, model)| {
                let i = self.scroll + offset;
                let active = i == self.selected;
                let style = if active {
                    theme::palette_selected()
                } else {
                    theme::body_text()
                };
                let marker = if active { glyphs::star() } else { " " };
                let mut spans = vec![
                    Span::styled(format!(" {marker} "), style),
                    Span::styled(model.id.clone(), style),
                ];
                // The server's published output ceiling, when it publishes one:
                // a switch to a small-cap model should be visible before Enter,
                // not after a first reply that stops mid-sentence.
                if let Some(cap) = model.max_output_tokens {
                    spans.push(Span::styled(format!("  · out {cap}"), theme::dim()));
                }
                // The model already in use is marked, so the list shows what a
                // change would actually change.
                if model.id == self.current {
                    spans.push(Span::styled(
                        "  ◀ active",
                        style.add_modifier(Modifier::ITALIC),
                    ));
                }
                Line::from(spans)
            })
            .collect()
    }
}

/// Either modal dialog, held by the app while it is open.
#[derive(Debug)]
pub enum SettingsDialog {
    Model(ModelDialog),
    /// The `/models` single-select picker.
    Models(ModelPicker),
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
            Self::Models(form) => form.handle_key(code),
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
                " custom provider ",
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
            Self::Models(form) => {
                // Same budget as the session picker: a catalog can run to
                // hundreds of ids, so this one scrolls too.
                let budget = area.height.saturating_sub(3) as usize;
                form.set_visible_rows(budget);
                draw_modal(
                    frame,
                    area,
                    &form.title(),
                    form.rows(),
                    " ↑/↓ choose · PgUp/PgDn/Home/End page · Enter select · Esc cancel ",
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
        // The advisory sits directly under the fields it describes: a warning
        // at the very bottom is the first thing clipped on a short terminal.
        if let Some((hint, warning)) = self.thinking_advisory() {
            let style = if warning {
                theme::error_text()
            } else {
                theme::reasoning_gutter()
            };
            rows.push(Line::from(Span::styled(format!(" {hint}"), style)));
        }
        rows.push(Line::from(""));
        rows.push(Line::from(Span::styled(
            " saved to ~/.ravyra/models.yaml · local-only endpoint ",
            theme::reasoning_gutter(),
        )));
        rows
    }

    /// The option currently selected in a choice field, looked up by label.
    fn selected_option(&self, label: &str, options: &[&'static str]) -> Option<&'static str> {
        self.fields
            .iter()
            .find(|field| field.label == label)
            .and_then(|field| match &field.value {
                FieldValue::Choice { selected, .. } => options.get(*selected).copied(),
                _ => None,
            })
    }

    /// What the two thinking fields actually put on the wire, as
    /// `(message, is_warning)`.
    ///
    /// The level and the style are two fields where the request carries one
    /// parameter. A level chosen with style `none` sends *nothing* — the safe
    /// default quietly discards it — and `chat_template` collapses every level
    /// onto the same `enable_thinking: true`. Both are legal configurations, so
    /// neither is rejected; but a form reading `thinking high` while sending no
    /// reasoning field at all is misleading, and this is where that gets said.
    fn thinking_advisory(&self) -> Option<(&'static str, bool)> {
        let mode = ThinkingMode::from_name(self.selected_option("thinking", &THINKING_OPTIONS)?)?;
        if mode == ThinkingMode::Off {
            // No reasoning asked for, so nothing to contradict.
            return None;
        }
        let style = ThinkingStyle::from_name(
            self.selected_option("thinking style", &THINKING_STYLE_OPTIONS)?,
        )?;
        match style {
            ThinkingStyle::None => Some((
                "level not sent — style `none` puts no reasoning on the wire",
                true,
            )),
            ThinkingStyle::ChatTemplate => Some((
                "level ignored — chat_template sends one boolean for every level",
                false,
            )),
            ThinkingStyle::OpenAi | ThinkingStyle::Nested => None,
        }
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

    /// The value held by a text field, for tests.
    #[cfg(test)]
    fn text_value(&self, label: &str) -> Option<String> {
        self.fields
            .iter()
            .find(|field| field.label == label)
            .and_then(|field| match &field.value {
                FieldValue::Text { buffer, .. } => Some(buffer.clone()),
                FieldValue::Choice { .. } => None,
            })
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
            // A secret keeps its value but not its characters on screen: every
            // position draws the same glyph, so the length still reads.
            let chars: Vec<char> = if field.secret {
                vec![MASK_CHAR; buffer.chars().count()]
            } else {
                buffer.chars().collect()
            };
            if buffer.is_empty() {
                spans.push(Span::styled(
                    field.placeholder.to_string(),
                    theme::tagline(),
                ));
                if focused {
                    spans.push(Span::styled("█", theme::cursor()));
                }
            } else {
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
        assert!(
            dialog
                .error
                .as_ref()
                .unwrap()
                .contains("refusing non-local")
        );
    }

    #[test]
    fn model_dialog_edits_at_cursor_and_cycles_thinking() {
        let mut dialog = ModelDialog::new(&cfg());
        walk_to(&mut dialog, "url");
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
            SettingsDialog::Models(ModelPicker::new(
                vec![catalog_model("alpha", None), catalog_model("beta", None)],
                "alpha",
            )),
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

    /// A catalog entry as the server publishes it: an id plus, when the server
    /// says, an output ceiling.
    fn catalog_model(id: &str, max_output: Option<u32>) -> ModelInfo {
        ModelInfo {
            id: id.to_string(),
            display_name: None,
            context_window: None,
            max_output_tokens: max_output,
            capabilities: Vec::new(),
            owned_by: None,
            raw: None,
        }
    }

    /// The picker commits exactly one id: a request names one model, so there
    /// is no multi-select to get wrong, and Enter is the whole commit.
    #[test]
    fn model_picker_commits_one_selected_id() {
        let mut picker = ModelPicker::new(
            vec![
                catalog_model("alpha", None),
                catalog_model("beta", None),
                catalog_model("gamma", None),
            ],
            "alpha",
        );
        assert_eq!(picker.handle_key(KeyCode::Down), DialogAction::Continue);
        assert_eq!(
            picker.handle_key(KeyCode::Enter),
            DialogAction::PickModel("beta".to_string())
        );

        // Up from the top stays at the top rather than wrapping or underflowing.
        let mut picker = ModelPicker::new(vec![catalog_model("alpha", None)], "alpha");
        picker.handle_key(KeyCode::Up);
        assert_eq!(picker.highlighted(), Some("alpha"));
        // Down past the end clamps instead of running off the list.
        picker.handle_key(KeyCode::End);
        assert_eq!(picker.highlighted(), Some("alpha"));
        assert!(matches!(
            picker.handle_key(KeyCode::Enter),
            DialogAction::PickModel(id) if id == "alpha"
        ));
    }

    /// The picker opens on the model already in use, so pressing Enter without
    /// moving re-saves the current model instead of silently switching to row 0.
    #[test]
    fn model_picker_opens_on_the_model_in_use() {
        let catalog = vec![
            catalog_model("alpha", None),
            catalog_model("beta", None),
            catalog_model("gamma", None),
        ];
        let mut picker = ModelPicker::new(catalog, "gamma");
        assert_eq!(picker.highlighted(), Some("gamma"));
        assert!(
            matches!(
                picker.handle_key(KeyCode::Enter),
                DialogAction::PickModel(id) if id == "gamma"
            ),
            "Enter without moving must keep the current model"
        );

        // A model the catalog does not contain must not panic or mis-select.
        let picker = ModelPicker::new(vec![catalog_model("alpha", None)], "not-in-catalog");
        assert_eq!(picker.highlighted(), Some("alpha"));
    }

    /// H2 for the model picker: a catalog runs to hundreds of ids, so the window
    /// has to follow the selection or most of the list is unreachable.
    #[test]
    fn model_picker_scrolls_to_reach_rows_below_the_fold() {
        let catalog: Vec<ModelInfo> = (0..40)
            .map(|i| catalog_model(&format!("model-{i}"), None))
            .collect();
        let mut picker = ModelPicker::new(catalog, "model-0");
        picker.set_visible_rows(4);
        for _ in 0..6 {
            picker.handle_key(KeyCode::Down);
        }
        assert_eq!(picker.selected, 6);
        assert!(picker.scroll > 0, "the window must follow the selection");
        picker.handle_key(KeyCode::PageUp);
        assert_eq!(picker.selected, 2);
        picker.handle_key(KeyCode::End);
        assert_eq!(picker.selected, 39);
        picker.handle_key(KeyCode::Home);
        assert_eq!(picker.selected, 0);
        assert_eq!(picker.scroll, 0);
        assert!(matches!(
            picker.handle_key(KeyCode::Enter),
            DialogAction::PickModel(id) if id == "model-0"
        ));
    }

    /// Esc abandons the picker without committing anything.
    #[test]
    fn model_picker_esc_cancels_without_committing() {
        let mut picker = ModelPicker::new(
            vec![catalog_model("alpha", None), catalog_model("beta", None)],
            "alpha",
        );
        picker.handle_key(KeyCode::Down);
        assert!(matches!(
            picker.handle_key(KeyCode::Esc),
            DialogAction::Cancelled
        ));
    }

    /// The picker shows the server's published output ceiling next to the id,
    /// so a switch to a small-cap model is visible before Enter — the cap is
    /// exactly what a truncated first reply would have revealed too late.
    #[test]
    fn model_picker_rows_show_the_published_output_cap() {
        let mut picker = ModelPicker::new(
            vec![
                catalog_model("capped", Some(4096)),
                catalog_model("silent", None),
            ],
            "silent",
        );
        // The draw pass tells the picker how many rows fit; without it the
        // window shows a single row and the second model is not rendered.
        picker.set_visible_rows(2);
        let rows: Vec<String> = picker
            .rows()
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert!(rows[0].contains("capped"), "{:?}", rows[0]);
        assert!(rows[0].contains("out 4096"), "{:?}", rows[0]);
        assert!(!rows[1].contains("out "), "{:?}", rows[1]);
    }

    /// Walk the form to the end and commit it.
    ///
    /// Enter advances every field and submits on the last one, so pressing it
    /// `field_count` times always lands on a commit — or panics, which is the
    /// failure mode a hand-counted loop hides.
    fn submit(mut dialog: ModelDialog) -> ModelConfig {
        for _ in 0..dialog.field_count() {
            if let DialogAction::Model(saved) = dialog.handle_key(KeyCode::Enter) {
                return saved;
            }
        }
        panic!("the model dialog did not commit");
    }

    /// The key is editable now, and a blank field means *no key*: the endpoint
    /// is asked without an Authorization header instead of being handed an
    /// empty one it would reject.
    #[test]
    fn model_dialog_carries_the_api_key_and_reads_blank_as_none() {
        let mut configured = cfg();
        configured.api_key = Some("sk-local".to_string());
        assert_eq!(
            submit(ModelDialog::new(&configured)).api_key.as_deref(),
            Some("sk-local"),
            "a prefilled key must survive the form"
        );

        let mut dialog = ModelDialog::new(&configured);
        walk_to(&mut dialog, "api key");
        for _ in 0..dialog
            .text_value("api key")
            .map_or(0, |v| v.chars().count())
        {
            dialog.handle_key(KeyCode::End);
            dialog.handle_key(KeyCode::Backspace);
        }
        assert_eq!(dialog.text_value("api key").as_deref(), Some(""));
        assert_eq!(
            submit(dialog).api_key,
            None,
            "an empty key field must mean no key, not a blank one"
        );
    }

    /// A secret field keeps its value but never its characters: the row draws
    /// dots, so the key does not outlive the dialog on screen.
    #[test]
    fn the_api_key_field_draws_dots_instead_of_the_key() {
        let mut configured = cfg();
        configured.api_key = Some("sk-super-secret".to_string());
        let dialog = ModelDialog::new(&configured);
        let field = dialog
            .fields
            .iter()
            .find(|field| field.label == "api key")
            .expect("the dialog has an api key field");
        assert!(field.secret, "the key field must be marked secret");

        let drawn: String = field_line(field, false)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(drawn.contains(MASK_CHAR), "the row must be masked");
        assert!(
            !drawn.contains("sk-super-secret"),
            "the key itself must never be drawn"
        );
        // Masked on screen, intact underneath: submitting still carries it.
        assert_eq!(
            dialog.text_value("api key").as_deref(),
            Some("sk-super-secret")
        );
    }

    /// The level and the style are two fields where the request carries one
    /// parameter. The form says so, instead of showing `thinking high` while
    /// sending no reasoning field at all.
    #[test]
    fn the_form_warns_when_the_thinking_level_never_reaches_the_wire() {
        // Default configuration: a level with style `none` sends nothing.
        let dialog = ModelDialog::new(&cfg());
        let (hint, warning) = dialog
            .thinking_advisory()
            .expect("style `none` with a level must say something");
        assert!(warning, "a discarded level is a warning, not a footnote");
        assert!(hint.contains("not sent"), "got: {hint}");

        // `chat_template` does send reasoning, but collapses every level onto
        // one boolean — worth saying, not worth alarming about.
        let mut dialog = ModelDialog::new(&cfg());
        walk_to(&mut dialog, "thinking style");
        for _ in 0..3 {
            dialog.handle_key(KeyCode::Right);
        }
        let (hint, warning) = dialog
            .thinking_advisory()
            .expect("chat_template must say something");
        assert!(!warning, "chat_template still reasons, it just cannot vary");
        assert!(hint.contains("ignored"), "got: {hint}");

        // A style that carries the level: nothing to warn about.
        let mut dialog = ModelDialog::new(&cfg());
        walk_to(&mut dialog, "thinking style");
        dialog.handle_key(KeyCode::Right);
        assert!(dialog.thinking_advisory().is_none());

        // `off` asks for no reasoning, so there is nothing to contradict.
        let mut dialog = ModelDialog::new(&cfg());
        walk_to(&mut dialog, "thinking");
        dialog.handle_key(KeyCode::Left);
        dialog.handle_key(KeyCode::Left);
        assert_eq!(dialog.text_value("thinking"), None);
        assert!(dialog.thinking_advisory().is_none());
    }

    /// The advisory has to reach the *screen*, not just the return value: a
    /// hint that is computed but never drawn is the same silence it exists to
    /// break, and no other test would notice.
    #[test]
    fn the_advisory_is_rendered_into_the_dialog() {
        use ratatui::backend::TestBackend;
        let mut configured = cfg(); // thinking Medium, style none — the trap.
        configured.thinking = ThinkingMode::High;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).expect("backend");
        let mut dialog = SettingsDialog::Model(ModelDialog::new(&configured));
        terminal
            .draw(|frame| dialog.draw(frame, frame.area()))
            .expect("draw");

        let buffer = terminal.backend().buffer();
        let drawn: String = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            drawn.contains("not sent"),
            "the warning must be visible, not merely computed"
        );
    }

    /// The vision selector reads its own field. It used to read the
    /// thinking-style field by position, so the style choice decided vision.
    #[test]
    fn model_dialog_reads_vision_from_the_vision_field() {
        let mut dialog = ModelDialog::new(&cfg());
        walk_to(&mut dialog, "vision");
        // Two steps right from `auto` lands on `off`.
        dialog.handle_key(KeyCode::Right);
        dialog.handle_key(KeyCode::Right);
        let remaining = dialog.field_count() - dialog.focus - 1;
        for _ in 0..remaining {
            dialog.handle_key(KeyCode::Tab);
        }
        assert!(matches!(
            dialog.handle_key(KeyCode::Enter),
            DialogAction::Model(saved)
                if saved.vision == VisionMode::Off
                    && saved.thinking_style == ThinkingStyle::None
        ));
    }
}
