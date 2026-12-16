//! First-launch onboarding form: a friendly two-page modal. Page 1 collects
//! the user profile (name, age, gender, location, occupation, interests),
//! page 2 collects Pixy's own persona (age, gender, location, interests,
//! behavior, appearance). The state machine (`handle_key`) is pure and
//! unit-tested; drawing is separated so the event loop in `tui.rs` stays thin.

use crossterm::event::KeyCode;
use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
    Frame,
};

use crate::settings::{PixyProfile, Settings};
use crate::ui::{glyphs, theme};

/// Number of user-profile fields; everything after them is the pixy page.
const USER_FIELD_COUNT: usize = 6;

/// Gender choices; "skip" maps to `None` in the stored settings.
const GENDER_OPTIONS: [&str; 6] = [
    "skip",
    "male",
    "female",
    "nonbinary",
    "diverse",
    "prefer not to say",
];

/// What the surrounding event loop should do after a key press.
#[derive(Debug, PartialEq)]
pub enum FormAction {
    /// Keep showing the form.
    Continue,
    /// The user submitted: the profile is complete and ready to save.
    Submitted(Box<Settings>),
    /// The user pressed Esc: keep existing settings, save nothing.
    Skipped,
}

/// Editable value of a single field.
#[derive(Debug)]
enum FieldValue {
    /// Free text; `digits_only` restricts input to 0-9 (the age field).
    Text {
        buffer: String,
        max_len: usize,
        digits_only: bool,
    },
    /// Pick one of a fixed set of options with ← / →.
    Choice {
        options: Vec<String>,
        selected: usize,
    },
}

/// One labelled field of the form.
#[derive(Debug)]
struct Field {
    label: &'static str,
    /// Placeholder shown (dimmed) while the value is empty.
    placeholder: &'static str,
    value: FieldValue,
}

/// State of the first-launch profile form: page 1 = user fields, page 2 =
/// pixy persona fields, all in one flat list.
#[derive(Debug)]
pub struct OnboardingForm {
    fields: Vec<Field>,
    focus: usize,
    /// Transient message shown when a submit was rejected (e.g. empty name).
    error: Option<String>,
}

impl OnboardingForm {
    /// Build the form, prefilled from whatever is already stored.
    pub fn new(settings: &Settings) -> Self {
        let text = |value: Option<&str>, max_len: usize, digits_only: bool| FieldValue::Text {
            buffer: value.unwrap_or("").to_string(),
            max_len,
            digits_only,
        };
        let gender_selected = |value: Option<&str>| {
            value
                .and_then(|g| GENDER_OPTIONS.iter().position(|o| *o == g.trim()))
                .unwrap_or(0)
        };
        let gender_choice = || FieldValue::Choice {
            options: GENDER_OPTIONS.iter().map(|o| o.to_string()).collect(),
            selected: 0,
        };
        let pixy = &settings.pixy;
        let fields = vec![
            Field {
                label: "name",
                placeholder: "what should pixy call you? (required)",
                value: text(settings.user_name.as_deref(), 40, false),
            },
            Field {
                label: "age",
                placeholder: "how old are you? (optional)",
                value: text(settings.user_age.map(|a| a.to_string()).as_deref(), 3, true),
            },
            Field {
                label: "gender",
                placeholder: "",
                value: {
                    let mut choice = gender_choice();
                    if let FieldValue::Choice { selected, .. } = &mut choice {
                        *selected = gender_selected(settings.user_gender.as_deref());
                    }
                    choice
                },
            },
            Field {
                label: "location",
                placeholder: "where do you live? (optional)",
                value: text(settings.user_location.as_deref(), 40, false),
            },
            Field {
                label: "occupation",
                placeholder: "what do you do? (optional)",
                value: text(settings.user_occupation.as_deref(), 40, false),
            },
            Field {
                label: "interests",
                placeholder: "what do you love? (optional)",
                value: text(settings.user_interests.as_deref(), 80, false),
            },
            // --- page 2: Pixy's own persona ---
            Field {
                label: "age",
                placeholder: "how old is pixy? (optional)",
                value: text(pixy.age.map(|a| a.to_string()).as_deref(), 3, true),
            },
            Field {
                label: "gender",
                placeholder: "",
                value: {
                    let mut choice = gender_choice();
                    if let FieldValue::Choice { selected, .. } = &mut choice {
                        *selected = gender_selected(pixy.gender.as_deref());
                    }
                    choice
                },
            },
            Field {
                label: "location",
                placeholder: "where is pixy from? (optional)",
                value: text(pixy.location.as_deref(), 40, false),
            },
            Field {
                label: "interests",
                placeholder: "what does pixy love? (optional)",
                value: text(pixy.interests.as_deref(), 80, false),
            },
            Field {
                label: "behavior",
                placeholder: "how should pixy act? (optional)",
                value: text(pixy.behavior.as_deref(), 80, false),
            },
            Field {
                label: "appearance",
                placeholder: "how does pixy look? (optional)",
                value: text(pixy.appearance.as_deref(), 80, false),
            },
        ];
        Self {
            fields,
            focus: 0,
            error: None,
        }
    }

    /// Which page the focused field belongs to (0 = user, 1 = pixy).
    fn page(&self) -> usize {
        usize::from(self.focus >= USER_FIELD_COUNT)
    }

    /// Field indices belonging to the focused page.
    fn page_range(&self) -> std::ops::Range<usize> {
        match self.page() {
            0 => 0..USER_FIELD_COUNT,
            _ => USER_FIELD_COUNT..self.fields.len(),
        }
    }

    /// Apply one key press; returns what the event loop should do next.
    pub fn handle_key(&mut self, code: KeyCode) -> FormAction {
        self.error = None;
        match code {
            KeyCode::Esc => FormAction::Skipped,
            KeyCode::Tab | KeyCode::Down | KeyCode::Enter => self.advance(),
            KeyCode::BackTab | KeyCode::Up => {
                self.focus = self.focus.saturating_sub(1);
                FormAction::Continue
            }
            KeyCode::Left => self.cycle(-1),
            KeyCode::Right => self.cycle(1),
            KeyCode::Backspace => {
                if let FieldValue::Text { buffer, .. } = &mut self.fields[self.focus].value {
                    buffer.pop();
                }
                FormAction::Continue
            }
            KeyCode::Char(c) => self.insert(c),
            _ => FormAction::Continue,
        }
    }

    /// Insert a character into the focused text field (respecting the
    /// digits-only rule and the length cap).
    fn insert(&mut self, c: char) -> FormAction {
        if let FieldValue::Text {
            buffer,
            max_len,
            digits_only,
        } = &mut self.fields[self.focus].value
        {
            let allowed = !*digits_only || c.is_ascii_digit();
            if allowed && buffer.chars().count() < *max_len {
                buffer.push(c);
            }
        }
        FormAction::Continue
    }

    /// Cycle the focused choice field; wraps around at both ends.
    fn cycle(&mut self, delta: isize) -> FormAction {
        if let FieldValue::Choice { options, selected } = &mut self.fields[self.focus].value {
            let len = options.len() as isize;
            *selected = (*selected as isize + delta).rem_euclid(len) as usize;
        }
        FormAction::Continue
    }

    /// Move to the next field; crossing the last user field advances to the
    /// pixy page, and submitting happens on the last pixy field. A blank
    /// name blocks submission with an error instead of silently discarding it.
    fn advance(&mut self) -> FormAction {
        let last_of_page = match self.page() {
            0 => USER_FIELD_COUNT - 1,
            _ => self.fields.len() - 1,
        };
        if self.focus < last_of_page {
            self.focus += 1;
            return FormAction::Continue;
        }
        if self.page() == 0 {
            self.focus = USER_FIELD_COUNT;
            return FormAction::Continue;
        }
        match self.build_settings() {
            Some(settings) => FormAction::Submitted(Box::new(settings)),
            None => {
                self.focus = 0;
                self.error = Some("pixy needs at least a name~".to_string());
                FormAction::Continue
            }
        }
    }

    /// Assemble the profile from the field buffers; `None` when the required
    /// name is blank.
    fn build_settings(&self) -> Option<Settings> {
        let field_text = |i: usize| -> Option<String> {
            match &self.fields[i].value {
                FieldValue::Text { buffer, .. } => {
                    let trimmed = buffer.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_string())
                }
                FieldValue::Choice { .. } => None,
            }
        };
        let choice_text = |i: usize| -> Option<String> {
            match &self.fields[i].value {
                FieldValue::Choice { options, selected } if options[*selected] != "skip" => {
                    Some(options[*selected].clone())
                }
                _ => None,
            }
        };
        let user_name = field_text(0)?;
        let pixy = PixyProfile {
            age: field_text(6).and_then(|s| s.parse().ok()),
            gender: choice_text(7),
            location: field_text(8),
            interests: field_text(9),
            behavior: field_text(10),
            appearance: field_text(11),
        };
        Some(Settings {
            user_name: Some(user_name),
            user_age: field_text(1).and_then(|s| s.parse().ok()),
            user_gender: choice_text(2),
            user_location: field_text(3),
            user_occupation: field_text(4),
            user_interests: field_text(5),
            theme: None,
            pixy,
            pixy_setup_done: true,
        })
    }
}

/// Draw the onboarding modal centered over `area`; only the focused page's
/// fields are rendered, with a page indicator in the title.
pub fn draw(frame: &mut Frame, area: Rect, form: &OnboardingForm) {
    let range = form.page_range();
    let height = (range.len() as u16 + 5).min(area.height); // fields + blank + error + help + borders
    let width = area.width.clamp(56, 72).min(area.width);
    let modal = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    let (page_label, subject) = match form.page() {
        0 => (" (1/2)", "yourself"),
        _ => (" (2/2)", "pixy"),
    };
    let block = Block::default()
        .title(Span::styled(
            format!(
                " {} tell pixy about {subject}{page_label} {} ",
                glyphs::heart(),
                glyphs::heart()
            ),
            theme::modal_title(),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::modal_border());

    let mut lines: Vec<Line> = range
        .map(|i| field_line(&form.fields[i], i == form.focus))
        .collect();
    lines.push(Line::from(""));
    if let Some(error) = &form.error {
        lines.push(Line::from(Span::styled(
            format!(" {error}"),
            theme::error_text(),
        )));
    }
    lines.push(Line::from(Span::styled(
        " Tab/↓ next · ↑/BackTab back · ←/→ choose · Enter save · Esc skip ",
        theme::reasoning_text(),
    )));

    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(lines).block(block), modal);
}

/// One field row: marker, label, value (or placeholder), block cursor when
/// focused; the whole row inverts on the focused field.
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
        FieldValue::Text { buffer, .. } if buffer.is_empty() => {
            spans.push(Span::styled(
                field.placeholder.to_string(),
                theme::tagline(),
            ));
            if focused {
                spans.push(Span::styled("█".to_string(), theme::cursor()));
            }
        }
        FieldValue::Text { buffer, .. } => {
            spans.push(Span::styled(buffer.clone(), row_style));
            if focused {
                spans.push(Span::styled("█".to_string(), theme::cursor()));
            }
        }
        FieldValue::Choice { options, selected } => {
            spans.push(Span::styled(
                format!("‹ {} ›", options[*selected]),
                row_style.add_modifier(ratatui::style::Modifier::BOLD),
            ));
        }
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(form: &mut OnboardingForm, text: &str) {
        for c in text.chars() {
            form.handle_key(KeyCode::Char(c));
        }
    }

    #[test]
    fn draw_renders_without_panicking() {
        use ratatui::backend::TestBackend;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).expect("test backend");
        let mut form = OnboardingForm::new(&Settings::default());
        typed(&mut form, "Alex");
        form.handle_key(KeyCode::Tab); // move focus so all fields render
        terminal
            .draw(|frame| draw(frame, frame.area(), &form))
            .expect("draw must not panic");
        // Page 2 must render without panicking too.
        next_field(&mut form, 6);
        terminal
            .draw(|frame| draw(frame, frame.area(), &form))
            .expect("page 2 must not panic");
    }

    /// Move focus forward `n` fields (Enter/Tab both advance).
    fn next_field(form: &mut OnboardingForm, n: usize) {
        for _ in 0..n {
            form.handle_key(KeyCode::Tab);
        }
    }

    #[test]
    fn esc_skips_without_saving() {
        let mut form = OnboardingForm::new(&Settings::default());
        assert_eq!(form.handle_key(KeyCode::Esc), FormAction::Skipped);
    }

    #[test]
    fn blank_name_blocks_submit_with_error() {
        let mut form = OnboardingForm::new(&Settings::default());
        // Tab past every field triggers a submit attempt on the last one.
        next_field(&mut form, 12);
        assert_eq!(form.focus, 0);
        assert!(form.error.is_some());
    }

    #[test]
    fn tab_on_last_user_field_crosses_to_pixy_page() {
        let mut form = OnboardingForm::new(&Settings::default());
        next_field(&mut form, 5); // focus = last user field (interests)
        let action = form.handle_key(KeyCode::Tab);
        assert_eq!(action, FormAction::Continue);
        assert_eq!(form.focus, USER_FIELD_COUNT);
        assert_eq!(form.page(), 1);
    }

    #[test]
    fn age_field_rejects_letters_and_caps_length() {
        let mut form = OnboardingForm::new(&Settings::default());
        next_field(&mut form, 1); // focus = age
        typed(&mut form, "3ab0");
        let FieldValue::Text { buffer, .. } = &form.fields[1].value else {
            panic!("age must be a text field");
        };
        assert_eq!(buffer, "30"); // letters rejected, 3-char cap
                                  // The cap really holds: fill to 3 digits, one more is rejected.
        typed(&mut form, "789");
        let FieldValue::Text { buffer, .. } = &form.fields[1].value else {
            panic!("age must be a text field");
        };
        assert_eq!(buffer, "307");
    }

    #[test]
    fn gender_choice_cycles_and_wraps() {
        let mut form = OnboardingForm::new(&Settings::default());
        next_field(&mut form, 2); // focus = gender
        form.handle_key(KeyCode::Right);
        form.handle_key(KeyCode::Right);
        form.handle_key(KeyCode::Left);
        let FieldValue::Choice { options, selected } = &form.fields[2].value else {
            panic!("gender must be a choice field");
        };
        assert_eq!(options[*selected], "male");
        // Wrap-around backwards: male → skip → last option.
        form.handle_key(KeyCode::Left);
        form.handle_key(KeyCode::Left);
        let FieldValue::Choice { options, selected } = &form.fields[2].value else {
            panic!("gender must be a choice field");
        };
        assert_eq!(options[*selected], "prefer not to say");
    }

    #[test]
    fn full_submit_builds_settings() {
        let mut form = OnboardingForm::new(&Settings::default());
        typed(&mut form, "Alex");
        next_field(&mut form, 1);
        typed(&mut form, "30");
        next_field(&mut form, 1); // gender
        form.handle_key(KeyCode::Right); // male
        next_field(&mut form, 1);
        typed(&mut form, "Berlin");
        next_field(&mut form, 1);
        typed(&mut form, "game dev");
        next_field(&mut form, 1);
        typed(&mut form, "synthwave");
        // Tab across the untouched pixy page and submit on its last field.
        let action = next_and_submit(&mut form);
        let FormAction::Submitted(settings) = action else {
            panic!("expected submission, got {action:?}");
        };
        assert_eq!(settings.user_name.as_deref(), Some("Alex"));
        assert_eq!(settings.user_age, Some(30));
        assert_eq!(settings.user_gender.as_deref(), Some("male"));
        assert_eq!(settings.user_location.as_deref(), Some("Berlin"));
        assert_eq!(settings.user_occupation.as_deref(), Some("game dev"));
        assert_eq!(settings.user_interests.as_deref(), Some("synthwave"));
        assert_eq!(settings.pixy, PixyProfile::default());
        assert!(settings.pixy_setup_done);
    }

    #[test]
    fn pixy_fields_build_into_profile() {
        let mut form = OnboardingForm::new(&Settings::default());
        typed(&mut form, "Alex");
        next_field(&mut form, 6); // onto the pixy page
        typed(&mut form, "22"); // age
        next_field(&mut form, 1);
        form.handle_key(KeyCode::Right); // skip → male
        next_field(&mut form, 1);
        typed(&mut form, "Berlin");
        next_field(&mut form, 1);
        typed(&mut form, "neon rain");
        next_field(&mut form, 1);
        typed(&mut form, "flirty");
        next_field(&mut form, 1);
        typed(&mut form, "gothic");
        let action = form.handle_key(KeyCode::Enter);
        let FormAction::Submitted(settings) = action else {
            panic!("expected submission, got {action:?}");
        };
        assert_eq!(settings.pixy.age, Some(22));
        assert_eq!(settings.pixy.gender.as_deref(), Some("male"));
        assert_eq!(settings.pixy.location.as_deref(), Some("Berlin"));
        assert_eq!(settings.pixy.interests.as_deref(), Some("neon rain"));
        assert_eq!(settings.pixy.behavior.as_deref(), Some("flirty"));
        assert_eq!(settings.pixy.appearance.as_deref(), Some("gothic"));
        assert!(settings.pixy_setup_done);
    }

    #[test]
    fn gender_skip_stores_none() {
        let mut form = OnboardingForm::new(&Settings::default());
        typed(&mut form, "Jo");
        let action = next_and_submit(&mut form);
        let FormAction::Submitted(settings) = action else {
            panic!("expected submission");
        };
        assert_eq!(settings.user_gender, None);
        assert_eq!(settings.user_age, None);
    }

    #[test]
    fn prefills_from_existing_settings() {
        let existing = Settings {
            user_name: Some("Alex".to_string()),
            user_age: Some(30),
            user_gender: Some("female".to_string()),
            pixy: PixyProfile {
                age: Some(22),
                behavior: Some("chaotic".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let form = OnboardingForm::new(&existing);
        let FieldValue::Text { buffer, .. } = &form.fields[0].value else {
            panic!("name must be a text field");
        };
        assert_eq!(buffer, "Alex");
        let FieldValue::Choice { options, selected } = &form.fields[2].value else {
            panic!("gender must be a choice field");
        };
        assert_eq!(options[*selected], "female");
        // Pixy page prefill:
        let FieldValue::Text { buffer, .. } = &form.fields[6].value else {
            panic!("pixy age must be a text field");
        };
        assert_eq!(buffer, "22");
        let FieldValue::Text { buffer, .. } = &form.fields[10].value else {
            panic!("pixy behavior must be a text field");
        };
        assert_eq!(buffer, "chaotic");
    }

    /// Tab through all remaining fields from the current position and submit.
    fn next_and_submit(form: &mut OnboardingForm) -> FormAction {
        let remaining = form.fields.len() - form.focus - 1;
        next_field(form, remaining);
        form.handle_key(KeyCode::Enter)
    }
}
