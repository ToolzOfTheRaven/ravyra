use super::*;
    use serde_json::json;

    /// A well-formed summary satisfying the whole contract.
    fn valid_summary() -> String {
        "1. OBJECTIVE: fix the build\n\
         2. ENVIRONMENT: cwd /repo, rust 1.75\n\
         3. STATE: edited src/main.rs\n\
         4. DECISIONS: chose tombstones over deletion\n\
         5. ERRORS & LESSONS: fmt failed once, fixed\n\
         6. USER FACTS: user likes terse answers\n\
         7. VOICE: \"That build broke. Let me look — I do not guess at errors.\"\n\
         8. SELF NOTES: I liked the tombstone approach; I dislike silent retries.\n\
         9. NEXT STEP: run cargo test\n\
         10. OPEN QUESTIONS: none"
            .to_string()
    }

    /// A TOOL_RESULT user message wrapping a plain `output` field.
    fn tool_result_message(output: &str) -> Value {
        json!({"role": "user", "content": format!("{TOOL_RESULT_PREFIX}{{\"ok\": true, \"output\": \"{output}\"}}")})
    }

    /// Base64 of a well-formed PNG header describing `width` x `height`.
    /// Only IHDR matters to the estimator, so the payload stops there.
    fn png_data_url_payload(width: u32, height: u32) -> String {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        bytes.extend_from_slice(&[0, 0, 0, 13]); // IHDR length
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    /// Base64 of a JPEG whose start-of-frame marker describes `width` x
    /// `height`, preceded by an APP0 segment so the scan has to walk one.
    fn jpeg_data_url_payload(width: u32, height: u32) -> String {
        let mut bytes = vec![0xFF, 0xD8];
        // APP0/JFIF segment: 14 bytes of payload plus its own 2-byte length.
        bytes.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00]);
        bytes.extend_from_slice(&[0; 9]);
        // SOF0: length, precision, height, width.
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&(height as u16).to_be_bytes());
        bytes.extend_from_slice(&(width as u16).to_be_bytes());
        bytes.extend_from_slice(&[0; 3]);
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn context_window_override_accepts_only_positive_integers() {
        assert_eq!(
            parse_context_window_override(Some(" 65536 ".to_string())),
            Some(65_536)
        );
        for garbage in [
            "",
            "0",
            "-1",
            "1.5",
            "NaN",
            "inf",
            "999999999999999999999999999999999999",
        ] {
            assert_eq!(
                parse_context_window_override(Some(garbage.to_string())),
                None,
                "{garbage} must be ignored"
            );
        }
        assert_eq!(parse_context_window_override(None), None);
    }

    #[test]
    fn estimate_tokens_rounds_up() {
        assert_eq!(estimate_tokens(""), 0);
        // Four letters = 860 thousandths, rounded up to one token.
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        // 1000 letters = 215_000 thousandths.
        assert_eq!(estimate_tokens(&"x".repeat(1_000)), 215);
    }

    /// Review 3.2: the estimate is per character, so multibyte text is not
    /// inflated by its UTF-8 encoding.
    #[test]
    fn estimate_tokens_counts_characters_not_bytes() {
        // One accented letter is charged its own weight, not two bytes' worth.
        assert_eq!(estimate_tokens("ä"), 2);
        let german = "äöü".repeat(400); // 1200 chars, 2400 bytes
        assert_eq!(estimate_tokens(&german), 1260);
        assert_ne!(estimate_tokens(&german), 2400 / 4);
    }

    /// The point of the class weights: a single divisor is wrong in both
    /// directions, so each class has to be priced on its own.
    #[test]
    fn estimate_tokens_prices_hard_classes_above_letters() {
        let letters = estimate_tokens(&"a".repeat(100));
        let digits = estimate_tokens(&"1".repeat(100));
        let punctuation = estimate_tokens(&"|".repeat(100));
        let cjk = estimate_tokens(&"漢字".repeat(50));

        assert!(digits > letters, "digits must cost more than letters");
        assert!(
            punctuation > letters,
            "punctuation must cost more than letters"
        );
        // CJK: 100 ideographs at ~0.49 tokens each.
        assert_eq!(cjk, 49);
    }

    /// Whitespace is priced separately: a newline is its own token in most
    /// chat templates, while a space is absorbed into the next word.
    #[test]
    fn estimate_tokens_prices_newlines_above_spaces() {
        assert_eq!(estimate_tokens("\n"), 2);
        assert_eq!(estimate_tokens(&" ".repeat(100)), 12);
        assert!(estimate_tokens(&"\n".repeat(100)) > estimate_tokens(&" ".repeat(100)));
    }

    /// M11: the endpoint's profile must actually change the price, otherwise
    /// the configured knob is decoration.
    #[test]
    fn token_meter_prices_with_its_configured_profile() {
        let messages = vec![json!({"role": "user", "content": "x".repeat(1_000)})];
        let generic = TokenMeter::new(TokenProfile::Generic).messages(&messages);
        let conservative = TokenMeter::new(TokenProfile::Conservative).messages(&messages);
        assert!(
            conservative > generic,
            "the conservative profile must price higher: {generic} vs {conservative}"
        );
    }

    /// M11: an uncalibrated meter is the plain heuristic, so a server that
    /// never reports usage behaves exactly as before this change.
    #[test]
    fn token_meter_without_calibration_matches_the_plain_count() {
        let messages = vec![
            json!({"role": "system", "content": "you are ravyra"}),
            json!({"role": "user", "content": "hi"}),
        ];
        let meter = TokenMeter::new(TokenProfile::Generic);
        assert_eq!(meter.messages(&messages), count_tokens(&messages));
    }

    /// M11: once the server reports its own count twice, the meter trusts it.
    /// This is the whole point — the trigger must fire on the number the server
    /// means, not on the harness's guess.
    #[test]
    fn token_meter_follows_the_servers_reported_count() {
        let messages = vec![json!({"role": "user", "content": "x".repeat(1_000)})];
        let mut meter = TokenMeter::new(TokenProfile::Generic);
        let estimated = meter.messages(&messages);
        // One report seeds the correction but stays gated (MIN_SAMPLES), so the
        // count is untouched; the second report activates it.
        meter.observe(estimated, estimated * 2);
        assert_eq!(
            meter.messages(&messages),
            estimated,
            "a single report must not move the count"
        );
        meter.observe(estimated, estimated * 2);
        assert!(
            meter.messages(&messages) > estimated,
            "a server reporting more tokens must raise the estimate"
        );
    }

    /// Review 3.1: a real attachment is charged the vision constant, not the
    /// length of the `[image]` placeholder.
    #[test]
    fn image_attachments_are_charged_the_vision_constant() {
        let big_image = format!("data:image/png;base64,{}", "A".repeat(50_000));
        let with_image = json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "what is this?"},
                {"type": "image_url", "image_url": {"url": big_image}},
            ]
        });
        let text_only = json!({"role": "user", "content": "what is this?"});

        let counted = message_content_tokens(with_image.get("content"));
        let plain = message_content_tokens(text_only.get("content"));
        assert_eq!(counted, plain + IMAGE_TOKENS);
        assert!(counted > 1_000, "an image must not cost ~2 tokens");
    }

    /// Two images in one message are charged twice.
    #[test]
    fn each_image_attachment_is_charged_separately() {
        let url = format!("data:image/png;base64,{}", "B".repeat(50_000));
        let content = json!([
            {"type": "image_url", "image_url": {"url": url}},
            {"type": "image_url", "image_url": {"url": url}},
        ]);
        assert_eq!(message_content_tokens(Some(&content)), 2 * IMAGE_TOKENS);
    }

    /// A tiny placeholder data URL stays cheap — not every `image_url` is a
    /// full-resolution screenshot.
    #[test]
    fn tiny_image_placeholders_are_not_charged_the_vision_constant() {
        let content = json!([
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
        ]);
        assert_eq!(
            message_content_tokens(Some(&content)),
            estimate_tokens("[image]")
        );
    }

    /// A short HTTP URL is still a whole image in the model's window; a
    /// missing or malformed URL must not be treated as a tiny placeholder.
    #[test]
    fn non_inline_image_urls_are_charged_the_vision_constant() {
        for image in [
            json!({"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}),
            json!({"type": "image_url", "image_url": {}}),
            json!({"type": "image_url", "image_url": {"url": 7}}),
        ] {
            let content = json!([image]);
            assert_eq!(
                message_content_tokens(Some(&content)),
                IMAGE_TOKENS,
                "every real/unknown image costs a full image: {content}"
            );
        }
    }

    /// A PNG attachment is charged from its real pixel count. This is the
    /// overflow that killed a session: 26 attachments priced at the flat
    /// constant while the server measured ~4_246 tokens each.
    #[test]
    fn png_images_are_charged_from_their_pixel_count() {
        let url = format!("data:image/png;base64,{}", png_data_url_payload(664, 1024));
        let counted = image_tokens_from_url(&url);
        assert_eq!(counted, (664 * 1024) / PIXELS_PER_IMAGE_TOKEN);
        assert!(
            counted > IMAGE_TOKENS,
            "a tall image costs more than the flat constant: {counted}"
        );
    }

    /// Cost scales with area, so an icon and a screenshot are no longer priced
    /// identically — the flat constant priced them the same.
    #[test]
    fn image_cost_scales_with_area() {
        let icon = image_tokens_from_url(&format!(
            "data:image/png;base64,{}",
            png_data_url_payload(128, 128)
        ));
        let screenshot = image_tokens_from_url(&format!(
            "data:image/png;base64,{}",
            png_data_url_payload(1888, 1028)
        ));
        assert!(
            icon < screenshot,
            "area drives cost: {icon} vs {screenshot}"
        );
    }

    /// Tiny images stay cheap but never free; huge ones cannot make a single
    /// message look bigger than the whole window.
    #[test]
    fn image_cost_is_clamped_to_a_floor_and_a_ceiling() {
        let tiny = image_tokens_from_url(&format!(
            "data:image/png;base64,{}",
            png_data_url_payload(1, 1)
        ));
        assert_eq!(tiny, IMAGE_TOKENS_MIN);
        let huge = image_tokens_from_url(&format!(
            "data:image/png;base64,{}",
            png_data_url_payload(8_192, 8_192)
        ));
        assert_eq!(huge, IMAGE_TOKENS_MAX);
    }

    /// JPEG dimensions come from the start-of-frame marker, so a JPEG
    /// attachment is measured instead of falling back.
    #[test]
    fn jpeg_images_are_charged_from_their_pixel_count() {
        let url = format!("data:image/jpeg;base64,{}", jpeg_data_url_payload(800, 600));
        assert_eq!(
            image_tokens_from_url(&url),
            (800 * 600) / PIXELS_PER_IMAGE_TOKEN
        );
    }

    /// Unparseable and truncated payloads must never be cheaper than the flat
    /// constant: under-counting is what overflows the window.
    #[test]
    fn unmeasurable_images_never_cost_less_than_the_flat_constant() {
        let truncated: String = png_data_url_payload(64, 64).chars().take(8).collect();
        for url in [
            format!("data:image/png;base64,{truncated}"),
            "data:image/png;base64,not-base64!!".to_string(),
            "data:text/plain;base64,aGVsbG8=".to_string(),
        ] {
            assert!(
                image_tokens_from_url(&url) >= IMAGE_TOKENS,
                "{url} must fall back to the constant"
            );
        }
        // A remote URL has no pixels to read, so it takes the constant.
        assert_eq!(
            image_tokens_from_url("https://example.com/a.png"),
            IMAGE_TOKENS
        );
    }

    /// The summarizer must see the text of a vision turn. `as_str()` on an
    /// array of parts returned "", so every image turn was summarized as an
    /// empty message and its content vanished from the summary.
    #[test]
    fn summarizer_sees_the_text_of_image_turns() {
        let history = vec![json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "look at this drawing"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
            ]
        })];
        let prompt = summarizer_prompt(&history, None, 2_048);
        assert!(
            prompt.contains("look at this drawing"),
            "image-turn text reaches the summarizer"
        );
        assert!(
            !prompt.contains("AAAA"),
            "raw base64 never reaches the summarizer"
        );
    }

    /// The fallback's STATE line must count the turns actually being
    /// summarised, not `history.len() - tail.len()` (which undercounted when
    /// the tail was longer than the pruned prefix).
    #[test]
    fn fallback_summary_counts_the_pruned_history() {
        let history = vec![
            json!({"role": "user", "content": "first task"}),
            json!({"role": "assistant", "content": "working"}),
            json!({"role": "user", "content": "continue"}),
        ];
        let summary = fallback_summary_text(&history, None);
        assert!(
            summary.contains("3 earlier turns were pruned"),
            "history length is the pruned count: {summary}"
        );
    }

    /// When the summarizer is unavailable, the mechanical fallback must still
    /// carry the sticky sections verbatim instead of writing "none carried".
    #[test]
    fn fallback_summary_carries_sticky_sections() {
        let history = vec![json!({"role": "user", "content": "new task"})];
        let sticky = concat!(
            "4. DECISIONS: keep the old design\n",
            "5. ERRORS & LESSONS: fmt failed once\n",
            "6. USER FACTS: terse answers\n",
        );
        let summary = fallback_summary_text(&history, Some(sticky));
        assert!(summary.contains("4. DECISIONS: keep the old design"));
        assert!(summary.contains("5. ERRORS & LESSONS: fmt failed once"));
        assert!(summary.contains("6. USER FACTS: terse answers"));
        assert!(check_summary_contract(&summary).is_ok());
    }

    /// Review 2.3: the fallback summary must not panic on a long multibyte
    /// first line — byte offset 117 lands mid-character in both cases here.
    #[test]
    fn fallback_summary_survives_long_multibyte_first_lines() {
        for line in [
            "ä".repeat(200),
            "漢".repeat(200),
            "a".repeat(200),
            "x".repeat(117),
            "x".repeat(118),
            "kurz".to_string(),
        ] {
            let history = vec![json!({"role": "user", "content": line})];
            let summary = fallback_summary_text(&history, None);
            assert!(check_summary_contract(&summary).is_ok(), "line of {line:?}");
        }
        // 118–120 chars used to be clipped without any truncation marker.
        let clipped =
            fallback_summary_text(&[json!({"role": "user", "content": "x".repeat(118)})], None);
        assert!(clipped.contains("..."), "clipped text is marked: {clipped}");
    }

    /// Review 2.4: two archives claimed in the same second get distinct names
    /// and each keeps its own content.
    #[test]
    fn archive_names_do_not_collide_within_one_second() {
        let dir = scratch_dir("archive-collision");
        let transcript = dir.join("session-x.jsonl");
        let first = vec![json!({"role": "user", "content": "first"})];
        let second = vec![json!({"role": "user", "content": "second"})];

        let path_a = archive_messages(&transcript, &first).unwrap();
        let path_b = archive_messages(&transcript, &second).unwrap();

        assert_ne!(path_a, path_b, "same-second archives must not share a name");
        assert_eq!(read_jsonl(&path_a)[0]["content"], json!("first"));
        assert_eq!(read_jsonl(&path_b)[0]["content"], json!("second"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn count_tokens_adds_per_message_overhead() {
        let messages = vec![
            json!({"role": "system", "content": "abcd"}),
            json!({"role": "user", "content": "efgh"}),
        ];
        // 1 + 4 overhead per message.
        assert_eq!(count_tokens(&messages), 10);
        assert_eq!(count_tokens(&[]), 0);
    }

    #[test]
    fn policy_for_typical_window_matches_doc_shape() {
        let policy = CompactionPolicy::for_window(131_072).unwrap();
        assert_eq!(policy.usable_budget, 131_072 - OUTPUT_RESERVE);
        // Margin is the uncapped formula here: (4096 + 8192) * 6/5 = 14_745.
        assert_eq!(policy.trigger_hi, policy.usable_budget - 14_745);
        assert_eq!(policy.release_lo, policy.usable_budget / 2);
        assert_eq!(policy.tail_budget, policy.usable_budget / 4);
    }

    #[test]
    fn policy_caps_margin_on_small_windows_and_keeps_band_valid() {
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        // Margin capped at usable/4 = 7_168 instead of the raw 14_745.
        assert_eq!(
            policy.trigger_hi,
            policy.usable_budget - policy.usable_budget / 4
        );
        // Hysteresis invariant: release below trigger, tail + summary fit
        // under the release line so a compaction always lands clear of it.
        assert!(policy.release_lo < policy.trigger_hi);
        assert!(policy.tail_budget + policy.summary_budget < policy.release_lo);
    }

    #[test]
    fn policy_rejects_tiny_windows() {
        assert!(CompactionPolicy::for_window(MIN_WINDOW - 1).is_none());
        assert!(CompactionPolicy::for_window(MIN_WINDOW).is_some());
    }

    #[test]
    fn trigger_fires_at_hi_and_not_below() {
        let policy = CompactionPolicy::for_window(131_072).unwrap();
        assert!(!policy.should_compact(policy.trigger_hi - 1));
        assert!(policy.should_compact(policy.trigger_hi));
        assert!(policy.should_compact(policy.trigger_hi + 50_000));
    }

    /// Review Bug 2: the overload verdict is measured against T_hi — the line
    /// the message actually names — not T_lo. A normal compaction lands between
    /// the two, and must not be reported as structural overload.
    #[test]
    fn overload_is_measured_against_the_trigger_line_not_the_release_line() {
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        // Between T_lo and T_hi: usage grew, but the trigger is not re-armed.
        assert!(policy.release_lo < policy.trigger_hi);
        assert!(policy.overload_note(policy.trigger_hi - 1, 0).is_none());
        // At or above T_hi: the trigger would fire again, so warn.
        let note = policy
            .overload_note(policy.trigger_hi, 9_000)
            .expect("overloaded at T_hi");
        assert!(note.contains("T_hi"), "names the tested line: {note}");
        assert!(note.contains("fixed cost"), "reports fixed costs: {note}");
        assert!(note.contains("9000"), "names the fixed cost: {note}");
    }

    /// Review Bug 2, numeric: with a realistic system prompt (6–10k tokens)
    /// plus a full summary, a *normal* compaction of a 32k window lands above
    /// the old T_lo check — which is why the warning used to fire every time.
    #[test]
    fn realistic_system_prompt_does_not_trigger_a_false_overload_warning() {
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let system_prompt = 8_000;
        let summary = SUMMARY_BUDGET;
        // A tail that fills its own budget, plus the fixed costs.
        let used_after = policy.tail_budget + system_prompt + summary + 500;
        assert!(
            used_after > policy.release_lo,
            "the old T_lo check would have warned here"
        );
        assert!(
            used_after < policy.trigger_hi,
            "...but the session is still under the trigger line"
        );
        assert!(
            policy
                .overload_note(used_after, system_prompt + summary)
                .is_none()
        );
    }

    #[test]
    fn tombstone_masks_old_results_but_keeps_recent_verbatim() {
        let big = "x".repeat(2_000); // ~500 tokens each
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            tool_result_message(&big),
            tool_result_message(&big),
            tool_result_message("latest observation"),
        ];
        let saved = tombstone_stale_tool_results(&mut messages, 1);

        assert!(saved > 800, "both stale big results masked, saved={saved}");
        // Review Bug 4: the tombstone keeps the tool-result marker, so masked
        // messages are still recognised as tool results.
        for index in [1, 2] {
            let content = messages[index]["content"].as_str().unwrap();
            assert!(content.starts_with(TOOL_RESULT_PREFIX));
            assert!(is_tombstone(&messages[index]));
            assert!(is_tool_result(&messages[index]));
        }
        // Most recent result stays verbatim; system prompt untouched.
        assert!(
            messages[3]["content"]
                .as_str()
                .unwrap()
                .starts_with(TOOL_RESULT_PREFIX)
        );
        assert_eq!(messages[0]["content"], "sys");
    }

    #[test]
    fn tombstone_leaves_small_old_results_alone() {
        let mut messages = vec![tool_result_message("ok"), tool_result_message("also ok")];
        let saved = tombstone_stale_tool_results(&mut messages, 1);
        assert_eq!(saved, 0);
        assert!(
            messages[0]["content"]
                .as_str()
                .unwrap()
                .starts_with(TOOL_RESULT_PREFIX)
        );
    }

    /// Review Bug 4: a tombstoned result must still be dropped from the front
    /// of the tail. Before, the mask replaced the `TOOL_RESULT: ` marker, so
    /// `is_tool_result` no longer saw it and the orphan survived the cut.
    #[test]
    fn tombstoned_tool_result_is_still_dropped_from_the_tail_front() {
        let big = "x".repeat(2_000);
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "assistant", "content": "call tool"}),
            tool_result_message(&big),
            json!({"role": "user", "content": "next question"}),
            json!({"role": "assistant", "content": "final"}),
        ];
        tombstone_stale_tool_results(&mut messages, 0);
        assert!(is_tombstone(&messages[2]));

        let budget = message_tokens(&messages[2])
            + message_tokens(&messages[3])
            + message_tokens(&messages[4]);
        let kept = truncate_to_tail(&messages, budget);
        assert!(
            !kept.iter().any(is_tool_result),
            "no orphaned (even tombstoned) tool result in the tail"
        );
        assert_eq!(kept.last().unwrap()["content"], "final");
    }

    #[test]
    fn tombstone_preview_shows_first_output_line_and_archive_hint() {
        let big = format!("hello world{}", "y".repeat(2_000));
        let mut messages = vec![tool_result_message(&big)];
        tombstone_stale_tool_results(&mut messages, 0);
        let tombstone = messages[0]["content"].as_str().unwrap();
        assert!(tombstone.contains("hello world"));
        assert!(tombstone.contains("session transcript"));
    }

    #[test]
    fn tombstone_is_idempotent() {
        let big = "x".repeat(2_000);
        let mut messages = vec![tool_result_message(&big), tool_result_message("recent")];
        let first_pass = tombstone_stale_tool_results(&mut messages, 1);
        let snapshot = messages.clone();
        let second_pass = tombstone_stale_tool_results(&mut messages, 1);
        assert!(first_pass > 0);
        assert_eq!(second_pass, 0);
        assert_eq!(messages, snapshot);
    }

    #[test]
    fn truncate_keeps_system_and_recent_tail() {
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "old ".repeat(500)}),
            json!({"role": "assistant", "content": "tail answer"}),
        ];
        let kept = truncate_to_tail(&messages, 100);
        assert_eq!(kept[0]["role"], "system");
        assert_eq!(kept.last().unwrap()["content"], "tail answer");
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn contract_accepts_well_formed_summary() {
        assert!(check_summary_contract(&valid_summary()).is_ok());
    }

    #[test]
    fn contract_rejects_missing_section_by_name() {
        let broken = valid_summary().replace("4. DECISIONS: chose tombstones over deletion\n", "");
        let error = check_summary_contract(&broken).unwrap_err();
        assert!(
            error.contains("DECISIONS"),
            "error names the section: {error}"
        );
    }

    #[test]
    fn contract_rejects_empty_next_step() {
        let broken = valid_summary().replace("9. NEXT STEP: run cargo test", "9. NEXT STEP:");
        let error = check_summary_contract(&broken).unwrap_err();
        assert!(
            error.contains("NEXT STEP"),
            "error names the section: {error}"
        );
    }

    #[test]
    fn section_text_stops_at_next_header() {
        assert_eq!(
            section_text(&valid_summary(), 1, "OBJECTIVE"),
            Some(" fix the build\n")
        );
        assert_eq!(
            section_text(&valid_summary(), 10, "OPEN QUESTIONS"),
            Some(" none")
        );
        assert_eq!(section_text(&valid_summary(), 2, "NOPE"), None);
    }

    #[test]
    fn sticky_extraction_carries_sections_4_to_8_verbatim() {
        let sticky = sticky_sections_from(&valid_summary()).unwrap();
        assert!(sticky.contains("4. DECISIONS: chose tombstones over deletion"));
        assert!(sticky.contains("5. ERRORS & LESSONS: fmt failed once, fixed"));
        assert!(sticky.contains("6. USER FACTS: user likes terse answers"));
        // The persona travels with the facts, so a voice
        // established early in a session is never paraphrased away.
        assert!(sticky.contains("7. VOICE:"));
        assert!(sticky.contains("8. SELF NOTES:"));
        assert!(!sticky.contains("OBJECTIVE"));
        // The carried block re-parses as the same sections.
        assert_eq!(
            section_text(&sticky, 4, "DECISIONS"),
            Some(" chose tombstones over deletion\n")
        );
    }

    #[test]
    fn sticky_extraction_returns_none_without_content() {
        assert!(sticky_sections_from("no sections here").is_none());
        let empty = valid_summary()
            .replace(
                "4. DECISIONS: chose tombstones over deletion\n",
                "4. DECISIONS: none\n",
            )
            .replace(
                "5. ERRORS & LESSONS: fmt failed once, fixed\n",
                "5. ERRORS & LESSONS: none\n",
            )
            .replace(
                "6. USER FACTS: user likes terse answers\n",
                "6. USER FACTS: none\n",
            );
        assert!(sticky_sections_from(&empty).is_some()); // "none" is content
    }

    #[test]
    fn summarizer_prompt_contains_contract_turns_and_sticky() {
        let history = vec![
            json!({"role": "system", "content": "SECRET SYSTEM PROMPT"}),
            json!({"role": "user", "content": "fix the build"}),
            json!({"role": "assistant", "content": "done"}),
        ];
        let prompt = summarizer_prompt(&history, Some("4. DECISIONS: tombstones\n"), 2_048);
        assert!(prompt.contains("1. OBJECTIVE ..."));
        assert!(prompt.contains("10. OPEN QUESTIONS ..."));
        // The persona sections are part of the contract, not an afterthought.
        assert!(prompt.contains("7. VOICE ..."));
        assert!(prompt.contains("8. SELF NOTES ..."));
        assert!(prompt.contains("fix the build"));
        assert!(prompt.contains("4. DECISIONS: tombstones"));
        assert!(prompt.contains("2,048") || prompt.contains("2048"));
        // The static system prompt is never summarized.
        assert!(!prompt.contains("SECRET SYSTEM PROMPT"));
    }

    // -- pipeline (async, file-backed) --------------------------------------

    /// A unique scratch directory for one pipeline test.
    fn scratch_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ravyra-compact-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A conversation whose body far exceeds any tail budget: each turn is
    /// ~1k tokens, so `pairs` pairs total ~2·pairs k tokens (60k for 30).
    fn padded_conversation(pairs: usize) -> Vec<Value> {
        let mut messages = vec![json!({ "role": "system", "content": "you are ravyra" })];
        for i in 0..pairs {
            let pad = "x".repeat(4_000);
            messages.push(json!({ "role": "user", "content": format!("turn {i}: {pad}") }));
            messages.push(json!({ "role": "assistant", "content": format!("reply {i}: {pad}") }));
        }
        messages
    }

    fn read_jsonl(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn pipeline_archives_applies_summary_and_journals() {
        let dir = scratch_dir("happy");
        let transcript = dir.join("session-x.jsonl");
        let mut messages = padded_conversation(30);
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let summary = valid_summary();
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            move |_prompt: String| {
                let body = summary.clone();
                async move { Ok(body) }
            },
        )
        .await
        .unwrap();

        assert!(outcome.tokens_freed > 0);
        // Applied shape: system head + summary message + verbatim tail.
        assert_eq!(messages[0]["role"], json!("system"));
        let summary_content = messages[1]["content"].as_str().unwrap();
        assert!(summary_content.starts_with(SUMMARY_PREFIX));
        assert!(summary_content.contains("OBJECTIVE"));
        // The tail ends with the most recent message, verbatim.
        assert!(
            messages.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .starts_with("reply 29:")
        );
        assert!(messages.len() < 61);
        // Archive holds the full pre-compaction state (R5).
        let archive = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("compaction-"))
            })
            .expect("archive file written");
        assert_eq!(read_jsonl(&archive).len(), 61);
        // Journal recorded the event (R6).
        let journal = read_jsonl(&dir.join("compactions.jsonl"));
        assert_eq!(journal[0]["llm_summary"], json!(true));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn pipeline_falls_back_when_summarizer_fails() {
        let dir = scratch_dir("fallback");
        let transcript = dir.join("session-x.jsonl");
        let mut messages = padded_conversation(30);
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            |_prompt: String| async { Err("server down".to_string()) },
        )
        .await
        .unwrap();

        assert!(outcome.tokens_freed > 0);
        // Still compacted: the fallback summary is contract-shaped.
        let summary = messages
            .iter()
            .find(|m| {
                m["content"]
                    .as_str()
                    .is_some_and(|c| c.starts_with(SUMMARY_PREFIX))
            })
            .expect("fallback summary injected");
        let text = summary["content"].as_str().unwrap();
        assert!(check_summary_contract(text).is_ok());
        assert!(text.contains("fallback"));
        // The journal records the failure with the error messages.
        let journal = read_jsonl(&dir.join("compactions.jsonl"));
        assert_eq!(journal[0]["llm_summary"], json!(false));
        let note = journal[0]["note"].as_str().unwrap();
        assert!(
            note.contains("server down"),
            "note carries the error: {note}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// With no new turns to condense, compaction must carry the existing
    /// summary forward instead of paying for summarizer calls that only add
    /// tokens — and must not drop the only summary in the session.
    #[tokio::test]
    async fn pipeline_carries_the_previous_summary_when_there_is_no_new_history() {
        let dir = scratch_dir("carry-summary");
        let transcript = dir.join("session-x.jsonl");
        let old = format!("{SUMMARY_PREFIX}{}", valid_summary());
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": old.clone()}),
            json!({"role": "assistant", "content": "still working"}),
        ];
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let calls = std::cell::Cell::new(0usize);
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            |_prompt: String| {
                calls.set(calls.get() + 1);
                async { Ok(valid_summary()) }
            },
        )
        .await
        .unwrap();

        assert_eq!(calls.get(), 0, "no summarizer call without new history");
        assert!(outcome.note.contains("carried previous summary"));
        let summaries: Vec<&str> = messages
            .iter()
            .filter_map(|m| m["content"].as_str())
            .filter(|c| c.starts_with(SUMMARY_PREFIX))
            .collect();
        assert_eq!(summaries.len(), 1, "exactly one summary survives");
        assert_eq!(summaries[0], old);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A journal write is observability, not part of the compaction contract.
    /// Failing it after the session was rewritten must not surface as
    /// "compaction skipped" and must not undo the rewrite.
    #[tokio::test]
    async fn journal_write_failure_does_not_undo_compaction() {
        let dir = scratch_dir("journal-fail");
        let transcript = dir.join("session-x.jsonl");
        std::fs::create_dir_all(dir.join("compactions.jsonl")).unwrap();
        let mut messages = padded_conversation(30);
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            |_prompt: String| async { Ok(valid_summary()) },
        )
        .await
        .expect("journal failure is logged, not fatal");

        assert!(outcome.tokens_freed > 0);
        assert!(
            messages.iter().any(is_summary_message),
            "the rewritten session survives a journal failure"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// M8: compaction used to rewrite only the in-memory message list, so a
    /// restore re-loaded the superseded history and paid for another summarizer
    /// round. The checkpoint appended to the transcript must carry exactly the
    /// compacted context, and the raw pre-compaction lines must stay for audit.
    #[tokio::test]
    async fn compaction_checkpoints_the_compacted_context_into_the_transcript() {
        let dir = scratch_dir("checkpoint");
        let transcript = dir.join("session-x.jsonl");
        let mut raw = padded_conversation(30);
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut raw,
            },
            &policy,
            |_prompt: String| async { Ok(valid_summary()) },
        )
        .await
        .unwrap();

        let records = read_jsonl(&transcript);
        let checkpoints: Vec<&Value> = records
            .iter()
            .filter(|record| record["type"].as_str() == Some(crate::session::CHECKPOINT_TYPE))
            .collect();
        assert_eq!(
            checkpoints.len(),
            1,
            "exactly one checkpoint per compaction"
        );
        let checkpoint = checkpoints[0];
        let stored = checkpoint["messages"]
            .as_array()
            .expect("checkpoint messages");
        assert_eq!(
            stored.len(),
            raw.len(),
            "the checkpoint is the compacted context"
        );
        assert_eq!(stored[0]["role"], json!("system"));
        assert!(stored.iter().any(is_summary_message));
        assert_eq!(checkpoint["tokens_freed"], json!(outcome.tokens_freed));
        // The archive still holds the full pre-compaction state (R5).
        let archive = read_jsonl(Path::new(checkpoint["archive"].as_str().unwrap()));
        assert_eq!(archive.len(), 61);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn pipeline_retries_once_on_contract_violation() {
        let dir = scratch_dir("retry");
        let transcript = dir.join("session-x.jsonl");
        let mut messages = padded_conversation(30);
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let summary = valid_summary();
        let calls = std::cell::Cell::new(0usize);
        let outcome = compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            {
                move |prompt: String| {
                    assert!(prompt.contains("Raw turns"));
                    calls.set(calls.get() + 1);
                    let body = if calls.get() == 1 {
                        "garbage, no sections".to_string()
                    } else {
                        summary.clone()
                    };
                    async move { Ok(body) }
                }
            },
        )
        .await
        .unwrap();

        assert!(
            outcome.note.contains("retry"),
            "note marks the retry: {}",
            outcome.note
        );
        let journal = read_jsonl(&dir.join("compactions.jsonl"));
        assert_eq!(journal[0]["llm_summary"], json!(true));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Review Bug 3: tool results are also `role: "user"`, so the fallback
    /// summary must skip them (and tombstones) when it looks for the objective.
    /// Otherwise the most important section becomes a tool dump exactly when
    /// the summarizer is down.
    #[test]
    fn fallback_objective_skips_tool_results_and_tombstones() {
        let mut history = vec![
            tool_result_message(&"x".repeat(2_000)),
            json!({"role": "assistant", "content": "running the tool"}),
            json!({"role": "user", "content": "TOOL_RESULT: [pruned 900 tokens: ok:true]"}),
            json!({"role": "user", "content": format!("{SUMMARY_PREFIX}1. OBJECTIVE: old")}),
            json!({"role": "assistant", "content": "noted"}),
            json!({"role": "user", "content": "the real task: fix the build"}),
        ];
        tombstone_stale_tool_results(&mut history, 0);
        let summary = fallback_summary_text(&history, None);
        assert!(
            summary.contains("1. OBJECTIVE: the real task: fix the build"),
            "objective is the first real user turn: {summary}"
        );
        assert!(!summary.contains("[pruned"), "no tombstone text: {summary}");
        assert!(!summary.contains("TOOL_RESULT"), "no tool dump: {summary}");
        assert!(check_summary_contract(&summary).is_ok());
    }

    /// With nothing but tool results in range, the objective stays `(unknown)`
    /// rather than inventing one from a tool dump.
    #[test]
    fn fallback_objective_is_unknown_when_only_tool_results_exist() {
        let history = vec![tool_result_message(&"x".repeat(2_000))];
        let summary = fallback_summary_text(&history, None);
        assert!(summary.contains("1. OBJECTIVE: (unknown)"), "{summary}");
    }

    /// Review Bug 6: a previous summary inside the tail must not survive next
    /// to the new one — two overlapping `[CONTEXT SUMMARY]` blocks make the
    /// model work out which is current.
    #[tokio::test]
    async fn pipeline_drops_the_previous_summary_from_the_tail() {
        let dir = scratch_dir("dup-summary");
        let transcript = dir.join("session-x.jsonl");
        let mut messages = padded_conversation(30);
        // An old summary sitting inside the tail budget (i.e. near the end).
        let old = format!("{SUMMARY_PREFIX}1. OBJECTIVE: stale old summary\n");
        messages.insert(
            messages.len() - 2,
            json!({ "role": "user", "content": old }),
        );
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let summary = valid_summary();
        compact_session(
            &mut SessionView {
                transcript_path: &transcript,
                messages: &mut messages,
            },
            &policy,
            move |_prompt: String| {
                let body = summary.clone();
                async move { Ok(body) }
            },
        )
        .await
        .unwrap();

        let summaries: Vec<&Value> = messages
            .iter()
            .filter(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|content| content.starts_with(SUMMARY_PREFIX))
            })
            .collect();
        assert_eq!(
            summaries.len(),
            1,
            "exactly one summary message survives: {:?}",
            summaries.len()
        );
        assert!(
            !messages.iter().any(|m| m["content"]
                .as_str()
                .is_some_and(|c| c.contains("stale old summary"))),
            "the stale summary is gone"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A summary is injected as a user message. If the verbatim tail also
    /// starts with a user turn, merge them so the model never sees two
    /// consecutive user messages after compaction.
    #[test]
    fn compaction_merges_the_summary_into_a_user_starting_tail() {
        let system = vec![json!({"role": "system", "content": "sys"})];
        let tail = vec![
            json!({"role": "user", "content": "new question"}),
            json!({"role": "assistant", "content": "answer"}),
        ];
        let compacted = apply_compacted_messages(system, Some(valid_summary()), tail);
        let roles: Vec<&str> = compacted
            .iter()
            .map(|m| m["role"].as_str().unwrap_or("?"))
            .collect();
        assert_eq!(roles, ["system", "user", "assistant"]);
        let merged = compacted[1]["content"].as_str().unwrap();
        assert!(
            merged.starts_with(SUMMARY_PREFIX),
            "summary stays detectable"
        );
        assert!(merged.contains("new question"), "tail turn is preserved");
    }

    #[test]
    fn truncate_never_starts_tail_with_orphaned_tool_result() {
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "assistant", "content": "call tool"}),
            tool_result_message("fine output"),
            json!({"role": "user", "content": "next question"}),
            json!({"role": "assistant", "content": "final"}),
        ];
        // Budget exactly fits the last three messages, cutting between the
        // assistant call and its result.
        let budget = message_tokens(&messages[2])
            + message_tokens(&messages[3])
            + message_tokens(&messages[4]);
        let kept = truncate_to_tail(&messages, budget);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[1]["role"], "user");
        assert!(
            !kept[1]["content"]
                .as_str()
                .unwrap()
                .starts_with(TOOL_RESULT_PREFIX)
        );
        assert_eq!(kept[2]["content"], "final");
    }
