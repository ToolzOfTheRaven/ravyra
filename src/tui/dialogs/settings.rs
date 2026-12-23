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
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
    Frame,
};

use crate::models::{
    normalize_base_url, ModelConfig, ProviderKind, ThinkingMode, ThinkingStyle, VisionMode,
};
use crate::persona::Persona;
use crate::session::SessionInfo;
use crate::tokens::TokenProfile;
use crate::tui::chrome::{glyphs, theme};
use crate::tui::dialogs::device_code::DeviceCodeDialog;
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
    /// The model picker committed this model id. Only the id changes: the
    /// provider, endpoint, key and request-shape knobs all stay as they were.
    PickModel(String),
    /// The provider picker named a provider to sign in to. The owner turns this
    /// into the `/login <provider>` command rather than a second code path.
    PickProvider(String),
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

/// Model settings: provider, inference URL, model id, thinking and vision mode.
#[derive(Debug)]
pub struct ModelDialog {
    fields: Vec<Field>,
    focus: usize,
    error: Option<String>,
    /// Carried through untouched. The form has no field for a secret, so it is
    /// neither shown nor edited here — but saving must not drop it.
    api_key: Option<String>,
}

impl ModelDialog {
    /// Prefill from the currently active configuration.
    pub fn new(cfg: &ModelConfig) -> Self {
        let provider_selected = ProviderKind::all()
            .iter()
            .position(|kind| *kind == cfg.provider)
            .unwrap_or(0);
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
            // First, because it decides the URL policy the rest of the form is
            // checked against.
            Field {
                label: "provider",
                placeholder: "",
                value: FieldValue::Choice {
                    options: ProviderKind::all()
                        .iter()
                        .map(|kind| kind.label().to_string())
                        .collect(),
                    selected: provider_selected,
                },
            },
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
            api_key: cfg.api_key.clone(),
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

        let provider = ProviderKind::all()
            .get(choice("provider")?)
            .copied()
            .unwrap_or_default();
        let base_url = normalize_base_url(&text("url")?);
        // The policy belongs to the provider, not to this dialog: the local kind
        // stays loopback-only, a hosted kind needs HTTPS or a loopback proxy.
        provider
            .validate_base_url(&base_url)
            .map_err(|err| err.to_string())?;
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
        // Provider and key belong to the config, not to the form. A struct
        // update suffix would have reset the provider to the local default and
        // dropped the key, so saving from `/model` silently moved a hosted
        // endpoint back to 127.0.0.1 and lost the credential with it.
        config.provider = provider;
        config.api_key = self.api_key.clone();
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
    models: Vec<String>,
    selected: usize,
    /// Index of the first visible row in the scroll window.
    scroll: usize,
    /// Rows visible at once, refreshed by the draw pass.
    visible_rows: usize,
    /// The model active when the picker opened, marked in the list.
    current: String,
}

impl ModelPicker {
    pub fn new(models: Vec<String>, current: impl Into<String>) -> Self {
        let current = current.into();
        // Open on the model already in use, so pressing Enter without moving
        // re-saves what is configured instead of silently switching to row 0.
        let selected = models
            .iter()
            .position(|model| *model == current)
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
        self.models.get(self.selected).map(String::as_str)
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
                .cloned()
                .map(DialogAction::PickModel)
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
                    Span::styled(model.clone(), style),
                ];
                // The model already in use is marked, so the list shows what a
                // change would actually change.
                if *model == self.current {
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

/// Provider picker: which hosted provider to sign in to.
///
/// A bare `/login` on a custom endpoint has nothing to authenticate against —
/// its credential is the key in `/customprovider` — so "sign in to whom?" is the
/// one question worth asking, and answering it here saves the user typing
/// `/login <provider>` by hand. The list is derived from
/// [`ProviderKind::has_signin_flow`] rather than written out, so a new hosted
/// kind appears here without this dialog knowing about it.
#[derive(Debug)]
pub struct ProviderPicker {
    providers: Vec<ProviderKind>,
    selected: usize,
    /// The provider active when the picker opened, marked in the list.
    current: ProviderKind,
}

impl ProviderPicker {
    /// Every kind with a vendor sign-in flow, opened on the active provider
    /// when it is one of them.
    pub fn new(current: ProviderKind) -> Self {
        let providers: Vec<ProviderKind> = ProviderKind::all()
            .iter()
            .copied()
            .filter(|kind| kind.has_signin_flow())
            .collect();
        // Open on the provider already configured, so Enter without moving
        // re-runs the flow for the one in use.
        let selected = providers
            .iter()
            .position(|kind| *kind == current)
            .unwrap_or(0);
        Self {
            providers,
            selected,
            current,
        }
    }

    /// The highlighted provider's label, for tests.
    #[cfg(test)]
    pub fn highlighted(&self) -> Option<&str> {
        self.providers.get(self.selected).map(|kind| kind.label())
    }

    /// Apply one key press; Enter commits the highlighted provider.
    pub fn handle_key(&mut self, code: KeyCode) -> DialogAction {
        match code {
            KeyCode::Esc => DialogAction::Cancelled,
            KeyCode::Up | KeyCode::Left | KeyCode::BackTab => {
                self.selected = self.selected.saturating_sub(1);
                DialogAction::Continue
            }
            KeyCode::Down | KeyCode::Right | KeyCode::Tab => {
                self.selected = (self.selected + 1).min(self.providers.len().saturating_sub(1));
                DialogAction::Continue
            }
            KeyCode::Home => {
                self.selected = 0;
                DialogAction::Continue
            }
            KeyCode::End => {
                self.selected = self.providers.len().saturating_sub(1);
                DialogAction::Continue
            }
            KeyCode::Enter => self
                .providers
                .get(self.selected)
                .map(|kind| DialogAction::PickProvider(kind.label().to_string()))
                .unwrap_or(DialogAction::Cancelled),
            _ => DialogAction::Continue,
        }
    }

    /// Title with a position indicator (`sign in 2/4`).
    pub fn title(&self) -> String {
        if self.providers.is_empty() {
            " sign in ".to_string()
        } else {
            format!(" sign in {}/{} ", self.selected + 1, self.providers.len())
        }
    }

    fn rows(&self) -> Vec<Line<'static>> {
        self.providers
            .iter()
            .enumerate()
            .map(|(i, kind)| {
                let active = i == self.selected;
                let style = if active {
                    theme::palette_selected()
                } else {
                    theme::body_text()
                };
                let marker = if active { glyphs::star() } else { " " };
                let mut spans = vec![
                    Span::styled(format!(" {marker} "), style),
                    Span::styled(kind.label().to_string(), style.add_modifier(Modifier::BOLD)),
                    // The endpoint the switch would point at, so the list shows
                    // what picking a row actually changes.
                    Span::styled(
                        format!("  {}", kind.default_base_url()),
                        theme::reasoning_gutter(),
                    ),
                ];
                // The provider already configured is marked, so the difference
                // between rows is visible instead of implied.
                if *kind == self.current {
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
    /// The `/login` provider picker.
    Providers(ProviderPicker),
    Persona(PersonaForm),
    Themes(ThemesDialog),
    Sessions(SessionPicker),
    /// A device-code sign-in waiting on the user (GitHub Copilot, Claude).
    ///
    /// Opened by the worker rather than by a key press: the code only exists
    /// once scoville has started the flow.
    DeviceCode(DeviceCodeDialog),
}

impl SettingsDialog {
    pub fn handle_key(&mut self, code: KeyCode) -> DialogAction {
        match self {
            Self::Model(form) => form.handle_key(code),
            Self::Themes(form) => form.handle_key(code),
            Self::Sessions(form) => form.handle_key(code),
            Self::Models(form) => form.handle_key(code),
            Self::Providers(form) => form.handle_key(code),
            Self::DeviceCode(form) => form.handle_key(code),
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
            Self::DeviceCode(form) => draw_modal(
                frame,
                area,
                " sign in ",
                form.rows(),
                " Esc to abandon — the sign-in keeps waiting until it does ",
            ),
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
            // No scroll window here: the list is one row per hosted provider,
            // which is short enough that a fold is not a real risk.
            Self::Providers(form) => draw_modal(
                frame,
                area,
                &form.title(),
                form.rows(),
                " ↑/↓ choose · Enter sign in · Esc cancel ",
            ),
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
            " saved to ~/.ravyra/models.yaml · the URL policy follows the provider ",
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
        assert!(dialog
            .error
            .as_ref()
            .unwrap()
            .contains("refusing non-local"));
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

    /// The picker draws every hosted provider, marks the configured one, and
    /// leaves the custom kind out: the rows are the part the user reads, so they
    /// are worth asserting on rather than trusting `handle_key` alone.
    #[test]
    fn provider_picker_draws_hosted_providers_and_marks_the_active_one() {
        use ratatui::{backend::TestBackend, Terminal};

        let mut dialog = SettingsDialog::Providers(ProviderPicker::new(ProviderKind::CopilotCli));
        let mut terminal = Terminal::new(TestBackend::new(72, 16)).expect("test terminal");
        terminal
            .draw(|frame| dialog.draw(frame, frame.area()))
            .expect("draw");

        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<Vec<_>>()
            .join("");

        for kind in ProviderKind::all().iter().filter(|k| k.has_signin_flow()) {
            assert!(
                rendered.contains(kind.label()),
                "{} must be offered in the picker",
                kind.label()
            );
        }
        assert!(
            !rendered.contains(ProviderKind::OpenAiCompatible.label()),
            "the custom kind has no sign-in flow and must not be offered"
        );
        assert!(
            rendered.contains('◀'),
            "the configured provider must be marked as active"
        );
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
                vec!["alpha".to_string(), "beta".to_string()],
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

    /// The picker commits exactly one id: a request names one model, so there
    /// is no multi-select to get wrong, and Enter is the whole commit.
    #[test]
    fn model_picker_commits_one_selected_id() {
        let mut picker = ModelPicker::new(
            vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()],
            "alpha",
        );
        assert_eq!(picker.handle_key(KeyCode::Down), DialogAction::Continue);
        assert_eq!(
            picker.handle_key(KeyCode::Enter),
            DialogAction::PickModel("beta".to_string())
        );

        // Up from the top stays at the top rather than wrapping or underflowing.
        let mut picker = ModelPicker::new(vec!["alpha".to_string()], "alpha");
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
        let catalog = vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()];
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
        let picker = ModelPicker::new(vec!["alpha".to_string()], "not-in-catalog");
        assert_eq!(picker.highlighted(), Some("alpha"));
    }

    /// H2 for the model picker: a catalog runs to hundreds of ids, so the window
    /// has to follow the selection or most of the list is unreachable.
    #[test]
    fn model_picker_scrolls_to_reach_rows_below_the_fold() {
        let catalog: Vec<String> = (0..40).map(|i| format!("model-{i}")).collect();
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
        let mut picker = ModelPicker::new(vec!["alpha".to_string(), "beta".to_string()], "alpha");
        picker.handle_key(KeyCode::Down);
        assert!(matches!(
            picker.handle_key(KeyCode::Esc),
            DialogAction::Cancelled
        ));
    }

    /// The provider and its key must survive the form. A struct-update suffix
    /// would have reset the provider to the local default and dropped the key,
    /// so saving from `/model` moved a hosted endpoint back to 127.0.0.1.
    #[test]
    fn model_dialog_keeps_the_provider_and_its_key() {
        let mut current = cfg();
        current.provider = ProviderKind::OpenRouter;
        current.base_url = "https://openrouter.ai/api/v1".to_string();
        current.api_key = Some("sk-test".to_string());
        let mut dialog = ModelDialog::new(&current);
        let fields = dialog.fields.len();
        for _ in 0..fields - 1 {
            dialog.handle_key(KeyCode::Enter);
        }
        assert!(matches!(
            dialog.handle_key(KeyCode::Enter),
            DialogAction::Model(saved)
                if saved.provider == ProviderKind::OpenRouter
                    && saved.base_url == "https://openrouter.ai/api/v1"
                    && saved.api_key.as_deref() == Some("sk-test")
        ));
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

    /// Choosing a hosted provider is accepted, and the URL is checked against
    /// that provider's policy rather than the form's old loopback-only rule.
    #[test]
    fn choosing_a_hosted_provider_accepts_its_https_endpoint() {
        let mut dialog = ModelDialog::new(&cfg());
        walk_to(&mut dialog, "provider");
        dialog.handle_key(KeyCode::Right); // openai_compatible -> anthropic
        walk_to(&mut dialog, "url");
        for _ in 0..200 {
            dialog.handle_key(KeyCode::Backspace);
        }
        for c in "https://api.anthropic.com".chars() {
            dialog.handle_key(KeyCode::Char(c));
        }
        let remaining = dialog.field_count() - dialog.focus - 1;
        for _ in 0..remaining {
            dialog.handle_key(KeyCode::Tab);
        }
        assert!(matches!(
            dialog.handle_key(KeyCode::Enter),
            DialogAction::Model(saved)
                if saved.provider == ProviderKind::Anthropic
                    && saved.base_url == "https://api.anthropic.com"
        ));
    }
}
