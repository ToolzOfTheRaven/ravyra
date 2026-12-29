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
mod tests;
