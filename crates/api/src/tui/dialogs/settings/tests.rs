use super::*;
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
