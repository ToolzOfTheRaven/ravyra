//! Persona form: a friendly two-page modal, used by the first-launch gate in
//! `tui/onboarding.rs` and the `/persona` dialog in the TUI. Page 1 collects
//! the user profile (name, age, gender, location, occupation, interests),
//! page 2 collects Ravyra's own persona (age, gender, location, interests,
//! behavior, appearance, wants). The state machine (`handle_key`) is pure and
//! unit-tested; drawing is separated so the event loop stays thin.

use crossterm::event::KeyCode;
use ratatui::{
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph},
    Frame,
};

use crate::persona::{Persona, RavyraProfile};
use crate::tui::chrome::{glyphs, theme};
use crate::tui::render::textfield::TextField;

/// Number of user-profile fields; everything after them is the ravyra page.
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
pub enum PersonaFormAction {
    /// Keep showing the form.
    Continue,
    /// The user submitted: the profile is complete and ready to save.
    Submitted(Box<Persona>),
    /// The user pressed Esc: keep existing settings, save nothing.
    Skipped,
}

/// Editable value of a single field.
#[derive(Debug)]
enum FieldValue {
    /// Free text with a character cursor (Home/End/Left/Right/Delete work).
    Text(TextField),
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

/// State of the persona profile form: page 1 = user fields, page 2 =
/// ravyra persona fields, all in one flat list.
#[derive(Debug)]
pub struct PersonaForm {
    fields: Vec<Field>,
    focus: usize,
    /// Transient message shown when a submit was rejected (e.g. empty name).
    error: Option<String>,
}

impl PersonaForm {
    /// Build the form, prefilled from whatever is already stored.
    pub fn new(persona: &Persona) -> Self {
        let text = |value: Option<&str>, max_len: usize, digits_only: bool| {
            FieldValue::Text(TextField::with_digits(
                value.unwrap_or(""),
                max_len,
                digits_only,
            ))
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
        let ravyra = &persona.ravyra;
        let fields = vec![
            Field {
                label: "name",
                placeholder: "what should ravyra call you? (required)",
                value: text(persona.user_name.as_deref(), 40, false),
            },
            Field {
                label: "age",
                placeholder: "how old are you? (optional)",
                value: text(persona.user_age.map(|a| a.to_string()).as_deref(), 3, true),
            },
            Field {
                label: "gender",
                placeholder: "",
                value: {
                    let mut choice = gender_choice();
                    if let FieldValue::Choice { selected, .. } = &mut choice {
                        *selected = gender_selected(persona.user_gender.as_deref());
                    }
                    choice
                },
            },
            Field {
                label: "location",
                placeholder: "where do you live? (optional)",
                value: text(persona.user_location.as_deref(), 40, false),
            },
            Field {
                label: "occupation",
                placeholder: "what do you do? (optional)",
                value: text(persona.user_occupation.as_deref(), 40, false),
            },
            Field {
                label: "interests",
                placeholder: "what do you love? (optional)",
                value: text(persona.user_interests.as_deref(), 80, false),
            },
            // --- page 2: Ravyra's own persona ---
            Field {
                label: "age",
                placeholder: "how old is ravyra? (optional)",
                value: text(ravyra.age.map(|a| a.to_string()).as_deref(), 3, true),
            },
            Field {
                label: "gender",
                placeholder: "",
                value: {
                    let mut choice = gender_choice();
                    if let FieldValue::Choice { selected, .. } = &mut choice {
                        *selected = gender_selected(ravyra.gender.as_deref());
                    }
                    choice
                },
            },
            Field {
                label: "location",
                placeholder: "where is ravyra from? (optional)",
                value: text(ravyra.location.as_deref(), 40, false),
            },
            Field {
                label: "interests",
                placeholder: "what does ravyra love? (optional)",
                value: text(ravyra.interests.as_deref(), 80, false),
            },
            Field {
                label: "behavior",
                placeholder: "how should ravyra act? (optional)",
                value: text(ravyra.behavior.as_deref(), 80, false),
            },
            Field {
                label: "appearance",
                placeholder: "how does ravyra look? (optional)",
                value: text(ravyra.appearance.as_deref(), 80, false),
            },
            Field {
                label: "wants",
                placeholder: "what does ravyra want? (optional)",
                value: text(ravyra.wants.as_deref(), 160, false),
            },
        ];
        Self {
            fields,
            focus: 0,
            error: None,
        }
    }

    /// Which page the focused field belongs to (0 = user, 1 = ravyra).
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
    ///
    /// Navigation does not clear validation errors; only an edit does (H4).
    pub fn handle_key(&mut self, code: KeyCode) -> PersonaFormAction {
        let before = self.form_signature();
        let action = match code {
            KeyCode::Esc => PersonaFormAction::Skipped,
            KeyCode::Tab | KeyCode::Down | KeyCode::Enter => self.advance(),
            KeyCode::BackTab | KeyCode::Up => {
                self.focus = self.focus.saturating_sub(1);
                PersonaFormAction::Continue
            }
            KeyCode::Left => self.move_or_cycle(-1),
            KeyCode::Right => self.move_or_cycle(1),
            KeyCode::Home => {
                if let FieldValue::Text(tf) = &mut self.fields[self.focus].value {
                    tf.set_cursor(0);
                }
                PersonaFormAction::Continue
            }
            KeyCode::End => {
                if let FieldValue::Text(tf) = &mut self.fields[self.focus].value {
                    tf.set_cursor(usize::MAX);
                }
                PersonaFormAction::Continue
            }
            KeyCode::Backspace => {
                if let FieldValue::Text(tf) = &mut self.fields[self.focus].value {
                    tf.backspace();
                }
                PersonaFormAction::Continue
            }
            KeyCode::Delete => {
                if let FieldValue::Text(tf) = &mut self.fields[self.focus].value {
                    tf.delete();
                }
                PersonaFormAction::Continue
            }
            KeyCode::Char(c) => {
                if let FieldValue::Text(tf) = &mut self.fields[self.focus].value {
                    tf.insert(c);
                }
                PersonaFormAction::Continue
            }
            _ => PersonaFormAction::Continue,
        };
        if self.form_signature() != before {
            self.error = None;
        }
        action
    }

    /// Signature of all field values, used to decide when an edit clears an error.
    fn form_signature(&self) -> String {
        self.fields
            .iter()
            .map(|f| match &f.value {
                FieldValue::Text(tf) => tf.value().to_string(),
                FieldValue::Choice { selected, .. } => format!("#{selected}"),
            })
            .collect::<Vec<_>>()
            .join("|")
    }

    /// Left/Right: move the cursor inside text fields, cycle choice fields.
    fn move_or_cycle(&mut self, delta: isize) -> PersonaFormAction {
        match &mut self.fields[self.focus].value {
            FieldValue::Text(tf) => tf.move_cursor(delta),
            FieldValue::Choice { options, selected } => {
                let len = options.len() as isize;
                *selected = (*selected as isize + delta).rem_euclid(len) as usize;
            }
        }
        PersonaFormAction::Continue
    }

    /// Move to the next field; crossing the last user field advances to the
    /// ravyra page, and submitting happens on the last ravyra field. A blank
    /// name blocks submission with an error instead of silently discarding it.
    fn advance(&mut self) -> PersonaFormAction {
        let last_of_page = match self.page() {
            0 => USER_FIELD_COUNT - 1,
            _ => self.fields.len() - 1,
        };
        if self.focus < last_of_page {
            self.focus += 1;
            return PersonaFormAction::Continue;
        }
        if self.page() == 0 {
            self.focus = USER_FIELD_COUNT;
            return PersonaFormAction::Continue;
        }
        match self.build_persona() {
            Some(persona) => PersonaFormAction::Submitted(Box::new(persona)),
            None => {
                self.focus = 0;
                self.error = Some("ravyra needs at least a name~".to_string());
                PersonaFormAction::Continue
            }
        }
    }

    /// Assemble the profile from the field buffers; `None` when the required
    /// name is blank.
    fn build_persona(&self) -> Option<Persona> {
        let field_text = |i: usize| -> Option<String> {
            match &self.fields[i].value {
                FieldValue::Text(tf) => {
                    let trimmed = tf.trimmed();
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
        let ravyra = RavyraProfile {
            age: field_text(6).and_then(|s| s.parse().ok()),
            gender: choice_text(7),
            location: field_text(8),
            interests: field_text(9),
            behavior: field_text(10),
            appearance: field_text(11),
            wants: field_text(12),
        };
        Some(Persona {
            user_name: Some(user_name),
            user_age: field_text(1).and_then(|s| s.parse().ok()),
            user_gender: choice_text(2),
            user_location: field_text(3),
            user_occupation: field_text(4),
            user_interests: field_text(5),
            ravyra,
            setup_done: true,
        })
    }
}

/// Draw the persona modal centered over `area`; only the focused page's
/// fields are rendered, with a page indicator in the title.
pub fn draw(frame: &mut Frame, area: Rect, form: &PersonaForm) {
    let range = form.page_range();
    let height = (range.len() as u16 + 6).min(area.height); // fields + blank + error + hint + help + borders
    let width = area.width.clamp(56, 72).min(area.width);
    let modal = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };
    let (page_label, subject) = match form.page() {
        0 => (" (1/2)", "yourself"),
        _ => (" (2/2)", "ravyra"),
    };
    let block = Block::default()
        .title(Span::styled(
            format!(
                " {} tell ravyra about {subject}{page_label} {} ",
                glyphs::mark(),
                glyphs::mark()
            ),
            theme::modal_title(),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::modal_border());

    // Error goes first (H4): on a short terminal the bottom is what clips.
    let mut lines: Vec<Line> = Vec::new();
    if let Some(error) = &form.error {
        lines.push(Line::from(Span::styled(
            format!(" {error}"),
            theme::error_text(),
        )));
        lines.push(Line::from(""));
    }
    lines.extend(range.map(|i| field_line(&form.fields[i], i == form.focus)));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " stored locally in ~/.ravyra/persona.yaml · Esc to skip setup ",
        theme::reasoning_gutter(),
    )));
    lines.push(Line::from(Span::styled(
        " Tab/↓ next · ↑/BackTab back · ←/→ move/choose · Home/End · Enter save · Esc skip setup ",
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
        FieldValue::Text(tf) => {
            let buffer = tf.value().to_string();
            let cursor = tf.cursor();
            if buffer.is_empty() {
                spans.push(Span::styled(
                    field.placeholder.to_string(),
                    theme::tagline(),
                ));
                if focused {
                    spans.push(Span::styled("█".to_string(), theme::cursor()));
                }
            } else {
                let chars: Vec<char> = buffer.chars().collect();
                let cursor = cursor.min(chars.len());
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
                row_style.add_modifier(ratatui::style::Modifier::BOLD),
            ));
        }
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(form: &mut PersonaForm, text: &str) {
        for c in text.chars() {
            form.handle_key(KeyCode::Char(c));
        }
    }

    #[test]
    fn draw_renders_without_panicking() {
        use ratatui::backend::TestBackend;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).expect("test backend");
        let mut form = PersonaForm::new(&Persona::default());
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
    fn next_field(form: &mut PersonaForm, n: usize) {
        for _ in 0..n {
            form.handle_key(KeyCode::Tab);
        }
    }

    #[test]
    fn esc_skips_without_saving() {
        let mut form = PersonaForm::new(&Persona::default());
        assert_eq!(form.handle_key(KeyCode::Esc), PersonaFormAction::Skipped);
    }

    #[test]
    fn blank_name_blocks_submit_with_error() {
        let mut form = PersonaForm::new(&Persona::default());
        // Tab past every field triggers a submit attempt on the last one.
        next_field(&mut form, 13);
        assert_eq!(form.focus, 0);
        assert!(form.error.is_some());
    }

    #[test]
    fn tab_on_last_user_field_crosses_to_ravyra_page() {
        let mut form = PersonaForm::new(&Persona::default());
        next_field(&mut form, 5); // focus = last user field (interests)
        let action = form.handle_key(KeyCode::Tab);
        assert_eq!(action, PersonaFormAction::Continue);
        assert_eq!(form.focus, USER_FIELD_COUNT);
        assert_eq!(form.page(), 1);
    }

    #[test]
    fn age_field_rejects_letters_and_caps_length() {
        let mut form = PersonaForm::new(&Persona::default());
        next_field(&mut form, 1); // focus = age
        typed(&mut form, "3ab0");
        let FieldValue::Text(tf) = &form.fields[1].value else {
            panic!("age must be a text field");
        };
        assert_eq!(tf.value(), "30"); // letters rejected, 3-char cap
                                      // The cap really holds: fill to 3 digits, one more is rejected.
        typed(&mut form, "789");
        let FieldValue::Text(tf) = &form.fields[1].value else {
            panic!("age must be a text field");
        };
        assert_eq!(tf.value(), "307");
    }

    #[test]
    fn gender_choice_cycles_and_wraps() {
        let mut form = PersonaForm::new(&Persona::default());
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
    fn full_submit_builds_persona() {
        let mut form = PersonaForm::new(&Persona::default());
        typed(&mut form, "Alex");
        next_field(&mut form, 1);
        typed(&mut form, "30");
        next_field(&mut form, 1); // gender
        form.handle_key(KeyCode::Right); // male
        next_field(&mut form, 1);
        typed(&mut form, "Testville");
        next_field(&mut form, 1);
        typed(&mut form, "game dev");
        next_field(&mut form, 1);
        typed(&mut form, "synthwave");
        // Tab across the untouched ravyra page and submit on its last field.
        let action = next_and_submit(&mut form);
        let PersonaFormAction::Submitted(persona) = action else {
            panic!("expected submission, got {action:?}");
        };
        assert_eq!(persona.user_name.as_deref(), Some("Alex"));
        assert_eq!(persona.user_age, Some(30));
        assert_eq!(persona.user_gender.as_deref(), Some("male"));
        assert_eq!(persona.user_location.as_deref(), Some("Testville"));
        assert_eq!(persona.user_occupation.as_deref(), Some("game dev"));
        assert_eq!(persona.user_interests.as_deref(), Some("synthwave"));
        assert_eq!(persona.ravyra, RavyraProfile::default());
        assert!(persona.setup_done);
    }

    #[test]
    fn ravyra_fields_build_into_profile() {
        let mut form = PersonaForm::new(&Persona::default());
        typed(&mut form, "Alex");
        next_field(&mut form, 6); // onto the ravyra page
        typed(&mut form, "22"); // age
        next_field(&mut form, 1);
        form.handle_key(KeyCode::Right); // skip → male
        next_field(&mut form, 1);
        typed(&mut form, "Testville");
        next_field(&mut form, 1);
        typed(&mut form, "neon rain");
        next_field(&mut form, 1);
        typed(&mut form, "calm and dry");
        next_field(&mut form, 1);
        typed(&mut form, "gothic");
        next_field(&mut form, 1);
        typed(&mut form, "to be asked for");
        let action = form.handle_key(KeyCode::Enter);
        let PersonaFormAction::Submitted(persona) = action else {
            panic!("expected submission, got {action:?}");
        };
        assert_eq!(persona.ravyra.age, Some(22));
        assert_eq!(persona.ravyra.gender.as_deref(), Some("male"));
        assert_eq!(persona.ravyra.location.as_deref(), Some("Testville"));
        assert_eq!(persona.ravyra.interests.as_deref(), Some("neon rain"));
        assert_eq!(persona.ravyra.behavior.as_deref(), Some("calm and dry"));
        assert_eq!(persona.ravyra.appearance.as_deref(), Some("gothic"));
        assert_eq!(persona.ravyra.wants.as_deref(), Some("to be asked for"));
        assert!(persona.setup_done);
    }

    /// Desires are editable, not a hand-written YAML secret: what the form
    /// collects must survive a save/load round trip untouched.
    #[test]
    fn wants_round_trip_through_the_form() {
        let existing = Persona {
            user_name: Some("Jo".to_string()),
            ravyra: RavyraProfile {
                wants: Some("to build things nobody asked for".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let form = PersonaForm::new(&existing);
        let FieldValue::Text(tf) = &form.fields[12].value else {
            panic!("wants must be a text field");
        };
        assert_eq!(tf.value(), "to build things nobody asked for");

        let dir = std::env::temp_dir().join(format!("ravyra-wants-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        existing.save(&dir).unwrap();
        let loaded = Persona::load(&dir).unwrap();
        assert_eq!(
            loaded.ravyra.wants.as_deref(),
            Some("to build things nobody asked for")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gender_skip_stores_none() {
        let mut form = PersonaForm::new(&Persona::default());
        typed(&mut form, "Jo");
        let action = next_and_submit(&mut form);
        let PersonaFormAction::Submitted(persona) = action else {
            panic!("expected submission");
        };
        assert_eq!(persona.user_gender, None);
        assert_eq!(persona.user_age, None);
    }

    #[test]
    fn prefills_from_existing_persona() {
        let existing = Persona {
            user_name: Some("Alex".to_string()),
            user_age: Some(30),
            user_gender: Some("female".to_string()),
            ravyra: RavyraProfile {
                age: Some(22),
                behavior: Some("chaotic".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let form = PersonaForm::new(&existing);
        let FieldValue::Text(tf) = &form.fields[0].value else {
            panic!("name must be a text field");
        };
        assert_eq!(tf.value(), "Alex");
        let FieldValue::Choice { options, selected } = &form.fields[2].value else {
            panic!("gender must be a choice field");
        };
        assert_eq!(options[*selected], "female");
        // Ravyra page prefill:
        let FieldValue::Text(tf) = &form.fields[6].value else {
            panic!("ravyra age must be a text field");
        };
        assert_eq!(tf.value(), "22");
        let FieldValue::Text(tf) = &form.fields[10].value else {
            panic!("ravyra behavior must be a text field");
        };
        assert_eq!(tf.value(), "chaotic");
        // An unset desire stays empty rather than being filled with filler.
        let FieldValue::Text(tf) = &form.fields[12].value else {
            panic!("ravyra wants must be a text field");
        };
        assert_eq!(tf.value(), "");
    }

    /// Tab through all remaining fields from the current position and submit.
    fn next_and_submit(form: &mut PersonaForm) -> PersonaFormAction {
        let remaining = form.fields.len() - form.focus - 1;
        next_field(form, remaining);
        form.handle_key(KeyCode::Enter)
    }
}
