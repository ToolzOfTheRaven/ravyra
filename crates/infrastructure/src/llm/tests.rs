    use super::MAX_REDIRECTS;
    use super::{
        Config, LlmClient, WRAPPER_CLOSE, WRAPPER_OPEN, close_reasoning, corrective_hint,
        extract_tool_call, extract_tool_calls, finish_reason_warning, has_tool_block, human_size,
        json_object_in, message_from_value, open_reasoning, parse_model_supports_images,
        pick_catalog_model, rejected_tool_call_reason, salvage_live_tool_call, sorted_catalog,
        split_tool_block, text_without_tool_call, thinking_content, tool_args_summary_of,
        unparsable_tool_block_reason,
    };
    use scoville::types::ModelInfo;
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    /// The reasoning span opens once and closes when the answer starts, so the
    /// transcript and the streamed callback always agree.
    /// Only the awkward endings warn: a normal `Stop` or a `ToolCalls` end
    /// must not grow a transcript note, and a truncated (`Length`) or filtered
    /// reply must not pass as complete.
    #[test]
    fn finish_warnings_cover_only_the_awkward_endings() {
        use scoville::types::FinishReason;
        assert!(finish_reason_warning(None).is_none());
        assert!(finish_reason_warning(Some(&FinishReason::Stop)).is_none());
        assert!(finish_reason_warning(Some(&FinishReason::ToolCalls)).is_none());
        assert!(finish_reason_warning(Some(&FinishReason::Unknown)).is_none());

        let truncated = finish_reason_warning(Some(&FinishReason::Length)).expect("Length warns");
        assert!(truncated.contains("output limit"), "{truncated}");
        let filtered =
            finish_reason_warning(Some(&FinishReason::ContentFilter)).expect("ContentFilter warns");
        assert!(filtered.contains("content filter"), "{filtered}");
    }

    #[test]
    fn reasoning_span_opens_once_and_closes_on_the_answer() {
        let mut full = String::new();
        let mut open = false;
        let mut streamed = String::new();
        let mut emit = |piece: &str| streamed.push_str(piece);

        // Mirrors the stream fold: tags *and* content reach the callback.
        open_reasoning(&mut full, &mut open, &mut emit);
        open_reasoning(&mut full, &mut open, &mut emit); // no second tag
        emit("thought");
        full.push_str("thought");
        close_reasoning(&mut full, &mut open, &mut emit);
        emit("answer");
        full.push_str("answer");

        assert_eq!(full, "<thinking>thought</thinking>answer");
        assert_eq!(streamed, full, "the callback mirrors the transcript");
        assert!(!open);
    }

    #[test]
    fn closing_an_unopened_span_emits_nothing() {
        let mut full = String::new();
        let mut open = false;
        let mut streamed = String::new();
        close_reasoning(&mut full, &mut open, &mut |piece: &str| {
            streamed.push_str(piece)
        });
        assert_eq!(full, "");
        assert_eq!(streamed, "");
    }

    #[test]
    fn strips_every_closed_tool_block() {
        let content =
            "before ```tool {\"tool\":\"read\"}``` middle ```tool {\"tool\":\"bash\"}``` after";
        let prose = text_without_tool_call(content);
        assert!(prose.contains("before") && prose.contains("middle") && prose.contains("after"));
        assert!(!prose.contains("tool"));
    }

    #[test]
    fn strips_unclosed_trailing_tool_block() {
        let content = "prose ```tool {\"tool\":\"ba";
        assert_eq!(text_without_tool_call(content), "prose");
    }

    /// A model that quotes an example tool block in prose before making the
    /// real call must not lose the turn to the quoted example.
    #[test]
    fn extract_skips_prose_example_fence_and_takes_the_real_call() {
        let content =
            "Like ```tool {\"tool\": \"read\", \"file_path\": \"x.rs\"}``` now the real one.";
        assert_eq!(
            extract_tool_call(content),
            Some(json!({"tool": "read", "file_path": "x.rs"})),
            "with no better candidate, the first named call still wins"
        );

        let content = "example ```tool {\"tool\": \"not_a_tool\"}``` then ```tool {\"tool\": \"bash\", \"command\": \"ls\"}```";
        assert_eq!(
            extract_tool_call(content),
            Some(json!({"tool": "bash", "command": "ls"})),
            "the first fence that names a tool wins"
        );
    }

    /// An empty tool name is not a call, so a malformed example is skipped.
    #[test]
    fn extract_ignores_fence_with_empty_tool_name() {
        let content = "```tool {\"tool\": \"\"}``` then ```tool {\"tool\": \"read\", \"file_path\": \"a.rs\"}```";
        assert_eq!(
            extract_tool_call(content),
            Some(json!({"tool": "read", "file_path": "a.rs"}))
        );
    }

    #[test]
    fn split_extracts_closed_block_body_and_keeps_prose() {
        let content = "hi ```tool {\"tool\":\"bash\"}``` bye";
        let (prose, body) = split_tool_block(content);
        assert!(prose.contains("hi") && prose.contains("bye"));
        assert!(!prose.contains("tool"));
        assert_eq!(body.as_deref(), Some("{\"tool\":\"bash\"}"));
    }

    #[test]
    fn split_detects_partial_block_while_streaming() {
        let (prose, body) = split_tool_block("let me ```tool {\"tool\":\"bash\", \"par");
        assert_eq!(prose, "let me");
        assert_eq!(body.as_deref(), Some("{\"tool\":\"bash\", \"par"));
    }

    #[test]
    fn split_returns_none_without_fence() {
        let (prose, body) = split_tool_block("just prose");
        assert_eq!(prose, "just prose");
        assert_eq!(body, None);
    }

    #[test]
    fn salvage_reads_complete_json() {
        let live = salvage_live_tool_call(r#"{"tool": "bash", "command": "ls -la"}"#);
        assert_eq!(live.tool, "bash");
        assert_eq!(live.args_preview, "command=ls -la");
    }

    #[test]
    fn salvage_reads_tool_name_from_partial_json() {
        let live = salvage_live_tool_call("{\"tool\": \"bash\", \"comm");
        assert_eq!(live.tool, "bash");
        assert!(!live.args_preview.is_empty());
    }

    #[test]
    fn salvage_shows_write_target_without_payload() {
        // Partial stream: the unterminated content pair is dropped, so the
        // card shows just the path — never the file body.
        let live = salvage_live_tool_call(
            "{\"tool\": \"write\", \"file_path\": \"snakris.html\", \"content\": \"<!DOCTYPE ht",
        );
        assert_eq!(live.tool, "write");
        assert_eq!(live.args_preview, "snakris.html");
        assert!(!live.args_preview.contains('{'));
        assert!(!live.args_preview.contains("DOCTYPE"));
    }

    #[test]
    fn salvage_ignores_half_written_string_value() {
        // The trailing pair is unterminated, so only the first pair shows.
        let live = salvage_live_tool_call(
            "{\"tool\": \"write\", \"file_path\": \"a.txt\", \"content\": \"ab",
        );
        assert_eq!(live.args_preview, "a.txt");
    }

    #[test]
    fn write_summary_hides_content_behind_size_receipt() {
        let call = json!({
            "tool": "write",
            "file_path": "snakris.html",
            "content": "<!DOCTYPE html>",
        });
        assert_eq!(tool_args_summary_of(&call), "snakris.html · 15 B");
    }

    #[test]
    fn edit_summary_shows_path_only() {
        let live = salvage_live_tool_call(
            "{\"tool\": \"edit\", \"file_path\": \"notes.txt\", \"old_string\": \"old\", \"new_string\": \"new\"}",
        );
        assert_eq!(live.args_preview, "notes.txt");
        assert!(!live.args_preview.contains("old"));
    }

    #[test]
    fn tag_style_write_gets_size_receipt_too() {
        let live = salvage_live_tool_call(
            "<function=write><parameter=file_path>a.txt</parameter><parameter=content>hello</parameter></function>",
        );
        assert_eq!(live.tool, "write");
        assert_eq!(live.args_preview, "a.txt · 5 B");
    }

    #[test]
    fn human_size_formats_units() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2.0 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn salvage_handles_escaped_strings_in_values() {
        let live = salvage_live_tool_call("{\"tool\": \"bash\", \"command\": \"echo \\\"hi\\\"\"}");
        assert_eq!(live.args_preview, "command=echo \"hi\"");
    }

    #[test]
    fn salvage_reads_non_string_values() {
        let live = salvage_live_tool_call("{\"tool\": \"x\", \"limit\": 50, \"force\": true}");
        assert!(live.args_preview.contains("limit=50"));
        assert!(live.args_preview.contains("force=true"));
    }

    #[test]
    fn salvage_falls_back_to_question_mark() {
        let live = salvage_live_tool_call("{\"comm");
        assert_eq!(live.tool, "?");
    }

    #[test]
    fn extract_reads_tag_style_block() {
        let content = "prose <function=bash><parameter=command>ls -la</parameter></function> tail";
        let call = extract_tool_call(content).expect("tag block should parse");
        assert_eq!(call["tool"], "bash");
        assert_eq!(call["command"], "ls -la");
    }

    #[test]
    fn extract_reads_multiple_tag_parameters() {
        let content = "<function=write><parameter=file_path>a.txt</parameter><parameter=content>hi</parameter></function>";
        let call = extract_tool_call(content).unwrap();
        assert_eq!(call["tool"], "write");
        assert_eq!(call["file_path"], "a.txt");
        assert_eq!(call["content"], "hi");
    }

    #[test]
    fn extract_rejects_unclosed_tag_block() {
        assert_eq!(
            extract_tool_call("<function=bash><parameter=command>ls"),
            None
        );
    }

    #[test]
    fn extract_rejects_missing_tool_name() {
        assert_eq!(
            extract_tool_call("<function=><parameter=command>ls</parameter></function>"),
            None
        );
    }

    #[test]
    fn extract_skips_malformed_parameter_but_keeps_call() {
        let content = "<function=bash><parameter=command</parameter>x</function>";
        let call = extract_tool_call(content).expect("name + close tag are enough");
        assert_eq!(call["tool"], "bash");
    }

    /// A batch in tag style: two blocks in one message mean two calls. Taking
    /// only the first silently drops work the model asked for.
    #[test]
    fn it_collects_every_tag_style_block_in_order() {
        let content = "<function=bash><parameter=command>a</parameter></function>\
                       <function=bash><parameter=command>b</parameter></function>";
        let calls = extract_tool_calls(content);
        assert_eq!(calls.len(), 2, "both tag blocks are calls: {calls:?}");
        assert_eq!(calls[0]["command"].as_str(), Some("a"));
        assert_eq!(calls[1]["command"].as_str(), Some("b"));
    }

    /// The same rule the fence scan uses: an example quoting a tool that does
    /// not exist is prose, and must not run beside the real call.
    #[test]
    fn a_quoted_example_in_tag_style_does_not_join_the_batch() {
        let content = "Example: <function=nope><parameter=x>1</parameter></function>\
                       Real: <function=bash><parameter=command>ls</parameter></function>";
        let calls = extract_tool_calls(content);
        assert_eq!(calls.len(), 1, "only the real call: {calls:?}");
        assert_eq!(calls[0]["tool"].as_str(), Some("bash"));
    }

    /// But when nothing is known, every block survives: an unknown name still
    /// dispatches and reports itself, rather than vanishing without a word.
    #[test]
    fn an_all_unknown_tag_batch_is_kept_so_it_reports_itself() {
        let content = "<function=nope><parameter=x>1</parameter></function>\
                       <function=also_nope><parameter=y>2</parameter></function>";
        assert_eq!(extract_tool_calls(content).len(), 2);
    }

    #[test]
    fn it_collects_every_wrapper_style_block_in_order() {
        let content = format!(
            "{0}{{\"tool\":\"read\",\"file_path\":\"a.txt\"}}{1}\
             {0}{{\"tool\":\"read\",\"file_path\":\"b.txt\"}}{1}",
            WRAPPER_OPEN, WRAPPER_CLOSE
        );
        let calls = extract_tool_calls(&content);
        assert_eq!(calls.len(), 2, "both wrappers are calls: {calls:?}");
        assert_eq!(calls[0]["file_path"].as_str(), Some("a.txt"));
        assert_eq!(calls[1]["file_path"].as_str(), Some("b.txt"));
    }

    #[test]
    fn strips_tag_style_blocks_from_prose() {
        let content = "before <function=bash><parameter=command>ls</parameter></function> after";
        // Whitespace around the block is preserved (harmless in the transcript).
        assert_eq!(text_without_tool_call(content), "before  after");
    }

    #[test]
    fn strips_unclosed_trailing_tag_block() {
        assert_eq!(text_without_tool_call("prose <function=bash><par"), "prose");
    }

    /// Regression (session-1797530332): a `write` call whose content is a
    /// markdown document with its own ``` fences. The naive closer search cut
    /// the block at the first inner fence, dropping the call and mangling the
    /// transcript with a mid-document fragment.
    #[test]
    fn extract_reads_write_whose_content_contains_fences() {
        let content = "writing the review\n```tool\n{\"tool\": \"write\", \"file_path\": \"REVIEW.md\", \"content\": \"# Review\n\n```sh\nbefore: a.sh 750\nafter: a.sh 644\n```\n\nDone.\n\"}\n```\nafter prose";
        let call = extract_tool_call(content)
            .expect("fences inside the string must not truncate the block");
        assert_eq!(call["tool"], "write");
        assert_eq!(call["file_path"], "REVIEW.md");
        assert!(call["content"].as_str().unwrap().contains("```sh"));
    }

    /// Same collision with *raw* newlines inside the JSON string — strict
    /// `serde_json` rejects control characters, so the lenient parser must
    /// repair them before parsing.
    #[test]
    fn extract_reads_fence_block_with_raw_newlines_in_strings() {
        let content = concat!(
            "```tool\n",
            "{\"tool\": \"write\", \"file_path\": \"a.md\", \"content\": \"line1\n\n```\ncode\n```\nline2\"}\n",
            "```"
        );
        let call =
            extract_tool_call(content).expect("raw newlines inside strings must be repaired");
        assert_eq!(call["tool"], "write");
        assert_eq!(
            call["content"].as_str().unwrap(),
            "line1\n\n```\ncode\n```\nline2"
        );
    }

    /// The transcript keeps only the prose around a fence block whose content
    /// contains ``` fences — never a mangled mid-document fragment.
    #[test]
    fn strips_fence_block_with_inner_fences_cleanly() {
        let content =
            "before\n```tool\n{\"tool\": \"bash\", \"command\": \"echo ```\"}\n```\nafter";
        // Whitespace around the removed block is preserved (harmless).
        assert_eq!(text_without_tool_call(content), "before\n\nafter");
    }

    /// An unclosed fence block is still dropped entirely (partial payloads
    /// never reach the transcript), even when the object looks balanced.
    #[test]
    fn strips_unclosed_fence_block_whose_object_is_balanced() {
        let content = "prose ```tool {\"tool\": \"bash\"}";
        assert_eq!(text_without_tool_call(content), "prose");
    }

    /// The live-stream split sees the whole body, closer included after the
    /// balanced object — inner fences must not cut the preview short.
    #[test]
    fn split_keeps_full_body_with_inner_fences() {
        let content = "```tool\n{\"tool\": \"write\", \"content\": \"a```b\"}\n```\ntail";
        let (prose, body) = split_tool_block(content);
        assert_eq!(prose, "tail");
        let body = body.expect("tool block present");
        assert!(body.contains("a```b"), "body cut at inner fence: {body}");
    }

    #[test]
    fn salvage_reads_tag_header_without_parameters() {
        let live = salvage_live_tool_call("<function=write>");
        assert_eq!(live.tool, "write");
        assert!(!live.args_preview.is_empty());
    }

    #[test]
    fn extract_reads_json_body_inside_generic_function_tag() {
        // Qwen wrapper style: the call is a raw JSON object inside a
        // `<function=tool>` tag — the object's own tool name wins.
        let content = "<function=tool>{\"tool\":\"edit\",\"file_path\":\"a.txt\",\"old_string\":\"x\",\"new_string\":\"y\"}</function>";
        let call = extract_tool_call(content).expect("JSON body should parse");
        assert_eq!(call["tool"], "edit");
        assert_eq!(call["file_path"], "a.txt");
        assert_eq!(call["old_string"], "x");
        assert_eq!(call["new_string"], "y");
    }

    #[test]
    fn extract_json_body_tool_name_wins_over_tag_name() {
        let content = "<function=bash>{\"tool\":\"read\",\"file_path\":\"a.txt\"}</function>";
        assert_eq!(extract_tool_call(content).unwrap()["tool"], "read");
    }

    #[test]
    fn extract_reads_raw_json_inside_tool_call_wrapper() {
        // Wrapper without an inner `<function=` tag: the body is the call.
        let content = format!(
            "prefix {0}{{\"tool\":\"write\",\"file_path\":\"a.txt\",\"content\":\"hi\"}}{1} suffix",
            WRAPPER_OPEN, WRAPPER_CLOSE
        );
        let call = extract_tool_call(&content).expect("wrapper JSON should parse");
        assert_eq!(call["tool"], "write");
        assert_eq!(call["content"], "hi");
    }

    #[test]
    fn extract_wrapper_without_tool_name_fails_closed() {
        // A JSON object without a tool name is not a tool call.
        let content = format!(
            "prefix {0}{{\"command\":\"ls\"}}{1}",
            WRAPPER_OPEN, WRAPPER_CLOSE
        );
        assert_eq!(extract_tool_call(&content), None);
    }

    #[test]
    fn strips_tool_call_wrapper_blocks_from_prose() {
        // Real-session shape: wrapper around a generic function tag with a
        // mismatched `</parameter>` closer before the real `</function>`.
        let content = format!(
            "before {0}<function=tool>{{\"tool\":\"bash\",\"command\":\"ls\"}}</parameter></function>{1} after",
            WRAPPER_OPEN, WRAPPER_CLOSE
        );
        assert_eq!(text_without_tool_call(&content), "before  after");
    }

    #[test]
    fn strips_unclosed_trailing_tool_call_wrapper() {
        let content = format!("prose {0}{{\"tool\":\"ba", WRAPPER_OPEN);
        assert_eq!(text_without_tool_call(&content), "prose");
    }

    #[test]
    fn split_detects_wrapper_block_while_streaming() {
        let content = format!(
            "let me {0}<function=tool>{{\"tool\":\"bash\", \"par",
            WRAPPER_OPEN
        );
        let (prose, body) = split_tool_block(&content);
        assert_eq!(prose, "let me");
        assert_eq!(
            body.as_deref(),
            Some("<function=tool>{\"tool\":\"bash\", \"par")
        );
    }

    #[test]
    fn salvage_reads_partial_json_inside_function_tag() {
        // Stream stopped mid-pair: complete pairs show, the half pair does not.
        let live = salvage_live_tool_call(
            "<function=tool>{\"tool\":\"edit\",\"file_path\":\"notes.txt\",\"old_str",
        );
        assert_eq!(live.tool, "edit");
        assert_eq!(live.args_preview, "notes.txt");
    }

    #[test]
    fn salvage_reads_json_body_with_stray_closer() {
        // Real-session shape: a stray `</parameter>` follows the JSON body;
        // salvage still names the tool and shows its target.
        let live = salvage_live_tool_call(
            "<function=tool>{\"tool\":\"edit\",\"file_path\":\"tetris3d.html\",\"old_string\":\"a\",\"new_string\":\"b\"}</parameter>",
        );
        assert_eq!(live.tool, "edit");
        assert_eq!(live.args_preview, "tetris3d.html");
    }

    #[test]
    fn json_object_in_respects_strings_and_escapes() {
        assert_eq!(json_object_in(r#"x {"a":"}"}y"#), Some("{\"a\":\"}\"}"));
        assert_eq!(json_object_in(r#"{"a":"\""}"#), Some("{\"a\":\"\\\"\"}"));
        assert_eq!(
            json_object_in(r#"{"nested":{"b":1}}"#),
            Some("{\"nested\":{\"b\":1}}")
        );
        assert_eq!(json_object_in("{\"unterminated"), None);
    }

    /// A typed catalog entry from a raw `/models` object, for the picker tests.
    fn model_entry(entry: serde_json::Value) -> ModelInfo {
        ModelInfo::from_list_entry(entry).expect("entry with an id")
    }

    #[test]
    fn reads_context_window_for_configured_model() {
        let models = vec![
            model_entry(json!({"id": "other", "max_model_len": 8192})),
            model_entry(json!({"id": "mine", "max_model_len": 131072})),
        ];
        let picked = pick_catalog_model(&models, "mine").expect("configured model");
        assert_eq!(picked.context_window, Some(131_072));
    }

    #[test]
    fn falls_back_only_when_one_model_and_llama_cpp_fields() {
        let models = vec![model_entry(json!({"id": "x", "meta": {"n_ctx": 131072}}))];
        assert_eq!(
            pick_catalog_model(&models, "missing").and_then(|info| info.context_window),
            Some(131_072)
        );
    }

    #[test]
    fn does_not_borrow_a_context_window_from_an_unrelated_model() {
        let models = vec![
            model_entry(json!({"id": "other", "max_model_len": 8192})),
            model_entry(json!({"id": "third", "max_model_len": 131072})),
        ];
        assert!(pick_catalog_model(&models, "missing").is_none());
    }

    #[test]
    fn the_catalog_sorts_and_keeps_one_entry_per_id() {
        let catalog = vec![
            model_entry(json!({"id": "zeta"})),
            model_entry(json!({"id": "alpha", "max_output_tokens": 4096})),
            model_entry(json!({"id": "alpha"})),
        ];
        let sorted = sorted_catalog(catalog);
        let ids: Vec<&str> = sorted.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["alpha", "zeta"]);
        // The first duplicate wins, with its limits attached.
        assert_eq!(sorted[0].max_output_tokens, Some(4096));
    }

    #[test]
    fn none_when_server_reports_nothing() {
        let models = vec![model_entry(json!({"id": "x"}))];
        assert_eq!(
            pick_catalog_model(&models, "x").and_then(|info| info.context_window),
            None
        );
    }

    #[test]
    fn detects_image_input_from_strata_architecture_modalities() {
        // Real shape reported by the local strata/llama.cpp-style server:
        // capability lives under architecture.input_modalities.
        let body = json!({"data": [{
            "id": "qwen4-35b-a3b-ud-iq4_xs",
            "max_model_len": 131072,
            "architecture": {
                "input_modalities": ["text", "image"],
                "output_modalities": ["text"]
            }
        }]});
        assert_eq!(
            parse_model_supports_images(&body, "qwen4-35b-a3b-ud-iq4_xs"),
            Some(true)
        );
    }

    /// M4: a configured id that is absent from /models must not inherit the
    /// first entry's vision flag — that advertises `view_image` to a text-only
    /// endpoint and sends payloads it rejects.
    #[test]
    fn vision_probe_does_not_borrow_first_model_capability() {
        let body = json!({"data": [
            {"id": "vision-model", "supports_vision": true},
            {"id": "text-model", "supports_vision": false}
        ]});
        assert_eq!(parse_model_supports_images(&body, "typo-model"), None);
        assert_eq!(
            parse_model_supports_images(&body, "text-model"),
            Some(false)
        );
        assert_eq!(
            parse_model_supports_images(&body, "vision-model"),
            Some(true)
        );
    }

    /// With exactly one advertised model there is nothing to borrow from, so
    /// the single-entry exception still applies (mirrors `pick_catalog_model`).
    #[test]
    fn vision_probe_accepts_the_only_advertised_model() {
        let body = json!({"data": [{"id": "only", "supports_vision": true}]});
        assert_eq!(parse_model_supports_images(&body, "configured"), Some(true));
    }

    #[test]
    fn text_only_architecture_modalities_report_unsupported() {
        let body = json!({"data": [{
            "id": "m",
            "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}
        }]});
        assert_eq!(parse_model_supports_images(&body, "m"), None);
    }

    /// Live check against the local inference server (run with `--ignored`).
    #[tokio::test]
    #[ignore]
    async fn live_server_reports_context_window() {
        let config = Config {
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            model: "qwen4-35b-a3b-ud-iq4_xs".to_string(),
            thinking: crate::models::ThinkingMode::Off,
            thinking_style: Default::default(),
            vision: crate::models::VisionMode::Auto,
            model_supports_images: false,
            vision_probe: None,
            token_profile: Default::default(),
            api_key: None,
            workdir: std::env::current_dir().unwrap(),
            home: std::env::temp_dir(),
            initial_message: None,
            settings: Default::default(),
            persona: crate::persona::Persona::default(),
            offline: false,
            skills: Default::default(),
        };
        let client = LlmClient::new(config);
        let ctx = client.fetch_context_window().await;
        eprintln!("live context window: {ctx:?}");
        assert_eq!(ctx, Some(131_072));
    }

    /// A client pinned to one thinking mode and style, for request-shape tests.
    fn thinking_client(
        mode: crate::models::ThinkingMode,
        style: crate::models::ThinkingStyle,
    ) -> LlmClient {
        let mut client = LlmClient::new(stub_config("http://127.0.0.1:9/v1".to_string()));
        client.config.thinking = mode;
        client.config.thinking_style = style;
        client
    }

    /// M10: a request carries exactly one reasoning shape. Sending
    /// `reasoning_effort`, a nested `reasoning` object and llama.cpp's
    /// `chat_template_kwargs` together made the request unsendable to any
    /// server that validates its body — the opposite of "compatible".
    #[test]
    fn thinking_mode_sends_exactly_one_backend_shape() {
        for style in [
            crate::models::ThinkingStyle::OpenAi,
            crate::models::ThinkingStyle::Nested,
            crate::models::ThinkingStyle::ChatTemplate,
        ] {
            let client = thinking_client(crate::models::ThinkingMode::High, style);
            let request = client.build_request(&[]);

            let shapes = [
                request.reasoning.is_some(),
                request.extra.contains_key("reasoning_effort"),
                request.extra.contains_key("reasoning"),
                request.extra.contains_key("chat_template_kwargs"),
            ];
            assert_eq!(
                shapes.iter().filter(|present| **present).count(),
                1,
                "{style:?} must send one shape: {:?}",
                request.extra
            );
        }
    }

    /// 0.2.0: the effective window is declared on every request, so scoville
    /// echoes it back on `ContextUsage` and a caller can gauge remaining
    /// context without re-deriving it.
    #[test]
    fn the_tagged_context_window_rides_on_every_request() {
        let mut client = thinking_client(crate::models::ThinkingMode::Off, Default::default());
        assert!(
            client.build_request(&[]).context_window.is_none(),
            "nothing is tagged until a window is set"
        );

        client.set_context_window(Some(131_072));
        assert_eq!(client.build_request(&[]).context_window, Some(131_072));

        // A model switch re-tags rather than accumulating.
        client.set_context_window(Some(8_192));
        assert_eq!(client.build_request(&[]).context_window, Some(8_192));
    }

    /// Zero is not a window — it is the absence of one. Tagging it would make
    /// every gauge divide by zero or report an instantly full context.
    #[test]
    fn a_zero_or_cleared_window_is_not_tagged() {
        let mut client = thinking_client(crate::models::ThinkingMode::Off, Default::default());

        client.set_context_window(Some(0));
        assert!(
            client.build_request(&[]).context_window.is_none(),
            "a zero window must not be tagged"
        );

        client.set_context_window(Some(4_096));
        client.set_context_window(None);
        assert!(client.build_request(&[]).context_window.is_none());
    }

    /// `context_window` is `u32` in scoville and `usize` here. A window wider
    /// than `u32` must clamp to the maximum, not wrap: `u32::MAX + 1` truncates
    /// to `0`, which would report a context that is already full.
    #[test]
    fn an_absurd_window_clamps_instead_of_wrapping_to_zero() {
        let mut client = thinking_client(crate::models::ThinkingMode::Off, Default::default());

        client.set_context_window(Some(u32::MAX as usize + 1));
        assert_eq!(client.build_request(&[]).context_window, Some(u32::MAX));

        client.set_context_window(Some(usize::MAX));
        assert_eq!(client.build_request(&[]).context_window, Some(u32::MAX));
    }

    /// The default style sends nothing at all, which is the only shape every
    /// OpenAI-compatible server accepts — including the strict ones that reject
    /// unknown parameters.
    #[test]
    fn the_default_thinking_style_sends_no_reasoning_field() {
        let client = thinking_client(crate::models::ThinkingMode::ExtraHigh, Default::default());
        let request = client.build_request(&[]);
        assert!(
            request.reasoning.is_none(),
            "the default style sets no effort"
        );
        assert!(
            request.extra.is_empty(),
            "the default style sends nothing: {:?}",
            request.extra
        );

        // `Off` sends nothing under any style, too.
        for style in [
            crate::models::ThinkingStyle::None,
            crate::models::ThinkingStyle::OpenAi,
            crate::models::ThinkingStyle::Nested,
            crate::models::ThinkingStyle::ChatTemplate,
        ] {
            let client = thinking_client(crate::models::ThinkingMode::Off, style);
            let request = client.build_request(&[]);
            assert!(
                request.reasoning.is_none() && request.extra.is_empty(),
                "off under {style:?}"
            );
        }
    }

    /// The selected shape actually carries the selected effort, so a style is a
    /// transport detail and never silently changes the model's reasoning level.
    #[test]
    fn each_style_carries_the_selected_effort() {
        let openai = thinking_client(
            crate::models::ThinkingMode::Medium,
            crate::models::ThinkingStyle::OpenAi,
        );
        let request = openai.build_request(&[]);
        assert_eq!(
            request
                .reasoning
                .and_then(|reasoning| reasoning.effort)
                .map(|effort| effort.as_str().to_string()),
            Some("medium".to_string())
        );

        let nested = thinking_client(
            crate::models::ThinkingMode::Low,
            crate::models::ThinkingStyle::Nested,
        );
        let request = nested.build_request(&[]);
        assert_eq!(
            request.extra.get("reasoning"),
            Some(&json!({"effort": "low"}))
        );

        let template = thinking_client(
            crate::models::ThinkingMode::High,
            crate::models::ThinkingStyle::ChatTemplate,
        );
        let request = template.build_request(&[]);
        assert_eq!(
            request.extra.get("chat_template_kwargs"),
            Some(&json!({"enable_thinking": true}))
        );
    }

    /// Ravyra's `max` (ExtraHigh) has no scoville `ReasoningEffort` variant. It
    /// must travel through the passthrough rather than being rounded down to
    /// `high`, which would silently think less than the user asked for.
    #[test]
    fn extra_high_passes_through_instead_of_rounding_down() {
        let client = thinking_client(
            crate::models::ThinkingMode::ExtraHigh,
            crate::models::ThinkingStyle::OpenAi,
        );
        let request = client.build_request(&[]);
        assert!(request.reasoning.is_none(), "no variant exists for max");
        assert_eq!(request.extra.get("reasoning_effort"), Some(&json!("max")));
    }

    /// The harness speaks OpenAI-shaped JSON; scoville wants `Message`. The
    /// conversion must not lose the turn, and must carry vision payloads whole.
    #[test]
    fn message_conversion_keeps_text_and_vision_payloads() {
        let plain = message_from_value(&json!({"role": "user", "content": "hi"}));
        assert_eq!(
            serde_json::to_string(&plain).unwrap().matches("hi").count(),
            1
        );

        let vision = message_from_value(&json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA"}}
            ]
        }));
        let rendered = serde_json::to_string(&vision).unwrap();
        assert!(
            rendered.contains("data:image/png;base64,AA"),
            "the image survives: {rendered}"
        );
        assert!(rendered.contains("look"), "the text survives: {rendered}");

        // An assistant message carrying only tool calls has null content; the
        // literal string "null" would be sent to the server as if it were prose.
        let empty = message_from_value(&json!({"role": "assistant", "content": null}));
        assert!(!serde_json::to_string(&empty).unwrap().contains("null\""));
    }

    #[tokio::test]
    async fn cancel_watcher_returns_immediately_when_flag_set() {
        let flag = AtomicBool::new(true);
        tokio::time::timeout(Duration::from_secs(1), super::wait_for_cancel(&flag))
            .await
            .expect("flag already set — watcher must not sleep");
    }

    #[tokio::test]
    async fn cancel_watcher_resolves_when_flag_set_later() {
        let flag = Arc::new(AtomicBool::new(false));
        let setter = {
            let flag = flag.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                flag.store(true, Ordering::Relaxed);
            })
        };
        tokio::time::timeout(Duration::from_secs(5), super::wait_for_cancel(&flag))
            .await
            .expect("flag set after 20ms — watcher must wake well within 5s");
        setter.await.unwrap();
    }

    /// A config pointed at a stub server. Only `base_url` and `model` matter on
    /// the error path these tests exercise.
    fn stub_config(base_url: String) -> Config {
        Config {
            base_url,
            model: "stub-model".to_string(),
            thinking: crate::models::ThinkingMode::Off,
            thinking_style: Default::default(),
            vision: crate::models::VisionMode::Auto,
            model_supports_images: false,
            vision_probe: None,
            token_profile: Default::default(),
            api_key: None,
            workdir: std::env::temp_dir(),
            home: std::env::temp_dir(),
            initial_message: None,
            settings: Default::default(),
            persona: crate::persona::Persona::default(),
            offline: false,
            skills: Default::default(),
        }
    }

    /// A client whose provider failed to build must refuse requests instead of
    /// falling back to scoville's default: that default survives a failed
    /// re-registration, so it would answer from an endpoint the user already
    /// switched away from.
    #[test]
    fn a_client_without_a_provider_refuses_rather_than_falling_back() {
        let mut client = LlmClient::new(stub_config("http://127.0.0.1:9/v1".to_string()));
        client.provider_id.clear();
        let err = client.active_provider().unwrap_err().to_string();
        assert!(err.contains("no inference provider is registered"));
    }

    /// A server that answers 500, sends `body_len` bytes, then stalls forever.
    ///
    /// This is the shape that used to hang a turn: the request-level timeout
    /// covers only `.send()`, so once the headers arrive nothing bounds the
    /// body read. Returns a base URL to point a client at.
    async fn stalling_error_server(body_len: usize) -> String {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let Ok((mut socket, _peer)) = listener.accept().await else {
                return;
            };
            let head = format!(
                "HTTP/1.1 500 Internal Server Error\r\n\
                 Content-Type: text/plain\r\n\
                 Content-Length: {body_len}\r\n\r\n"
            );
            if socket.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            // Fill the declared body, then stop talking. A write error here is
            // the *pass* condition: it means the client stopped reading.
            let chunk = vec![b'x'; 4096];
            let mut sent = 0;
            while sent < body_len {
                let n = chunk.len().min(body_len - sent);
                if socket.write_all(&chunk[..n]).await.is_err() {
                    return;
                }
                sent += n;
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        format!("http://{addr}")
    }

    /// m1 end to end: `fetch_models` stays bounded and surfaces a stalled error
    /// body as an error instead of hanging the startup probe, and the HTTP status
    /// is named so a proxy's 502 is distinguishable from the model server's 500.
    #[tokio::test]
    async fn fetch_models_reports_a_stalled_error_body() {
        let base = stalling_error_server(2048).await;
        let client = LlmClient::new(stub_config(base));
        let cancel = AtomicBool::new(false);

        // METADATA_TIMEOUT (5s) bounds the stalled body on this path.
        let result = tokio::time::timeout(Duration::from_secs(20), client.fetch_models(&cancel))
            .await
            .expect("the probe must not hang past its bound");

        let error = result.expect_err("a 500 is an error, not a model list");
        // The full chain, not just the outermost context: `to_string()` on an
        // anyhow error hides the cause, and the cause is where the status lives.
        let chain = error
            .chain()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(!chain.is_empty(), "the failure is reported, not swallowed");
        // Since scoville 0.1.0-alpha.3 the status is checked before the body is
        // parsed, so a non-JSON error body still carries its status. Before that
        // the body was parsed as JSON first and the 500 was lost, which is why
        // this test only asserted that *a* failure surfaced.
        assert!(
            chain.contains("500"),
            "the status must survive a non-JSON error body: {chain}"
        );
    }

    /// A server that answers every request with a redirect to itself, counting
    /// every request it serves.
    ///
    /// The counter is the observation that matters: "the call eventually failed"
    /// proves nothing, because a client with *no* budget also fails — just later,
    /// at reqwest's default of 10. Counting hops separates the two.
    async fn redirect_loop_server() -> (String, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        let hops = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hops);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _peer)) = listener.accept().await else {
                    return;
                };
                // One connection may carry several requests if the client pools;
                // read until it hangs up, so the count is per request rather
                // than per connection.
                loop {
                    let mut head = [0u8; 1024];
                    // EOF is `Ok(0)`, not an error: treating it as one makes the
                    // counter spin on a hung-up peer and inflate the hop count.
                    match socket.read(&mut head).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    counter.fetch_add(1, Ordering::Relaxed);
                    let response = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/models\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    if socket.write_all(response.as_bytes()).await.is_err() {
                        break;
                    }
                    if socket.flush().await.is_err() {
                        break;
                    }
                }
            }
        });
        (format!("http://{addr}"), hops)
    }

    /// A looping endpoint is refused at the harness's redirect budget.
    ///
    /// `net::MAX_REDIRECTS` exists so the two transports cannot disagree: the
    /// Tor stack gives up at 5 hops, and before scoville 0.1.0-alpha.4 the model
    /// endpoint followed reqwest's default of 10 — the same looping URL was
    /// "refused" on one stack and "still working" on the other.
    ///
    /// Removing `.with_max_redirects(MAX_REDIRECTS)` from `register_provider`
    /// makes the server see 11 requests instead of 6 and this goes red, which is
    /// the only reason it asserts a count rather than merely an error.
    #[tokio::test]
    async fn a_redirect_loop_is_refused_at_the_shared_budget() {
        let (base, hops) = redirect_loop_server().await;
        let client = LlmClient::new(stub_config(base));
        let cancel = AtomicBool::new(false);

        let result = tokio::time::timeout(Duration::from_secs(30), client.fetch_models(&cancel))
            .await
            .expect("a redirect loop must terminate rather than hang");
        result.expect_err("a redirect loop is not a model list");

        let served = hops.load(Ordering::Relaxed);
        assert!(
            served <= MAX_REDIRECTS + 1,
            "the endpoint was followed {served} times; the shared budget is {MAX_REDIRECTS} hops"
        );
    }

    /// The diagnosis has to name the failure the model can actually act on.
    ///
    /// `is_tool_call` checks the name against the registry, so valid JSON naming
    /// an invented tool parses fine and still yields `None` from
    /// `extract_tool_call`. The old note said "resend valid JSON" — which the
    /// model had already sent — so it resent the same block until the loop guard
    /// stopped the turn. This is the case that fix exists for.
    #[test]
    fn an_invented_tool_name_is_named_with_the_real_registry() {
        let content = "```tool\n{\"tool\": \"run_command\", \"command\": \"ls\"}\n```";
        // The premise: the block is there, but no call comes out of it.
        assert!(has_tool_block(content));
        assert!(extract_tool_call(content).is_none());

        let reason = unparsable_tool_block_reason(content);
        assert!(reason.contains("run_command"), "actual: {reason}");
        assert!(
            reason.contains("Available tools:"),
            "the registry must be listed so recovery is one step: {reason}"
        );
        assert!(
            reason.contains("read") && reason.contains("bash"),
            "the listed tools must be the real ones: {reason}"
        );
    }

    /// A near-miss name gets the correction, not just a rejection: `read_file`
    /// is one edit away from `read`, and the hint is what makes that edit.
    #[test]
    fn a_near_miss_tool_name_suggests_the_real_one() {
        let reason = unparsable_tool_block_reason("```tool\n{\"tool\": \"read_file\"}\n```");
        assert!(reason.contains("read_file"), "actual: {reason}");
        assert!(
            reason.contains("Did you mean `read`?"),
            "a near miss must be corrected, not merely refused: {reason}"
        );
    }

    /// A truncated fence is a different failure with a different remedy: the
    /// arguments were cut off, so resending the same text cannot help.
    #[test]
    fn an_unclosed_fence_is_reported_as_truncated() {
        let content = "```tool\n{\"tool\": \"bash\", \"command\": \"ls\"";
        assert!(has_tool_block(content));
        let reason = unparsable_tool_block_reason(content);
        assert!(reason.contains("never closed"), "actual: {reason}");
    }

    /// A block whose body is not JSON at all must say so, rather than blaming
    /// the tool name.
    #[test]
    fn a_non_json_body_is_reported_as_a_parse_failure() {
        let reason = unparsable_tool_block_reason("```tool\nnot json at all\n```");
        assert!(reason.contains("did not parse"), "actual: {reason}");
    }

    /// A parsed object with no `tool` key is a shape error, and the remedy has
    /// to show the shape.
    #[test]
    fn a_missing_tool_field_shows_the_expected_shape() {
        let reason = unparsable_tool_block_reason("```tool\n{\"command\": \"ls\"}\n```");
        assert!(reason.contains("no \"tool\" field"), "actual: {reason}");
        assert!(
            reason.contains("\"tool\""),
            "the note must show the shape it wants: {reason}"
        );
    }

    /// An empty name is its own case: the field is present, so "no tool field"
    /// would be a lie.
    #[test]
    fn an_empty_tool_name_is_not_reported_as_a_missing_field() {
        let reason = unparsable_tool_block_reason("```tool\n{\"tool\": \"\", \"x\": 1}\n```");
        assert!(reason.contains("empty"), "actual: {reason}");
        assert!(
            !reason.contains("no \"tool\" field"),
            "the field is present; saying otherwise misdirects the retry: {reason}"
        );
    }

    /// The diagnosis must never fire on a call that actually works — a wrong
    /// complaint here would send the model to fix a call that already ran.
    #[test]
    fn a_working_tool_call_is_never_diagnosed_as_broken() {
        let content = "```tool\n{\"tool\": \"bash\", \"command\": \"ls\"}\n```";
        let call = extract_tool_call(content).expect("this call must parse");
        assert_eq!(call["tool"].as_str(), Some("bash"));
        // `rejected_tool_call_reason` is the gate; a known name must pass it.
        assert_eq!(rejected_tool_call_reason(&call), None);
    }

    /// A turn may carry several calls — "read these three files" is the case the
    /// fan-out exists for. They must come back in emission order.
    #[test]
    fn it_collects_every_call_in_order() {
        let content = "```tool\n{\"tool\": \"read\", \"file_path\": \"a.txt\"}\n```\n\
                       text\n\
                       ```tool\n{\"tool\": \"read\", \"file_path\": \"b.txt\"}\n```";
        let calls = extract_tool_calls(content);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["file_path"].as_str(), Some("a.txt"));
        assert_eq!(calls[1]["file_path"].as_str(), Some("b.txt"));
    }

    /// A single call must still yield exactly one, so the existing loop is
    /// unchanged for the common case.
    #[test]
    fn a_single_call_yields_one() {
        let content = "```tool\n{\"tool\": \"bash\", \"command\": \"ls\"}\n```";
        assert_eq!(extract_tool_calls(content).len(), 1);
    }

    /// Prose quoting an example must not inflate the batch.
    #[test]
    fn a_quoted_example_is_not_a_call() {
        let content = "Here is an example:\n```tool\n{\"tool\": \"not_a_real_tool\"}\n```\n\
                       ```tool\n{\"tool\": \"read\", \"file_path\": \"a.txt\"}\n```";
        assert_eq!(extract_tool_calls(content).len(), 1);
    }

    /// No call at all must yield an empty batch, not a panic.
    #[test]
    fn prose_yields_an_empty_batch() {
        assert!(extract_tool_calls("just prose, no tools here").is_empty());
    }

    /// A quoted example in prose must not be mistaken for the real failure.
    /// `extract_tool_call` scans past examples on purpose; the diagnosis has to
    /// agree, or it names a block the extractor already skipped.
    #[test]
    fn a_quoted_example_does_not_mask_the_real_call() {
        let content =
            "Here is an example:\n```tool\n{\"tool\": \"nope\", \"a\": 1}\n```\n\nNow:".to_string();
        // No real call follows, so the example is the only block: it is named.
        assert!(extract_tool_call(&content).is_none());
        let reason = unparsable_tool_block_reason(&content);
        assert!(reason.contains("nope"), "actual: {reason}");
    }

    /// A tag-style block never yields a call, and the fallback has to still say
    /// something actionable rather than an empty string.
    #[test]
    fn a_tag_block_that_yields_no_call_still_gets_a_reason() {
        let reason = unparsable_tool_block_reason("<function=bash><parameter=command>ls");
        assert!(
            !reason.trim().is_empty(),
            "the retry note must never be blank"
        );
        assert!(
            has_tool_block("<function=bash><parameter=command>ls"),
            "the premise: a marker is present"
        );
    }

    /// The reason is interpolated into a SYSTEM_NOTE the model reads, so it must
    /// stay one line — a newline would break the note's framing.
    #[test]
    fn the_reason_is_always_a_single_line() {
        let cases = [
            "```tool\n{\"tool\": \"run_command\"}\n```",
            "```tool\n{\"tool\": \"\"}\n```",
            "```tool\n{\"a\": 1}\n```",
            "```tool\n{\"tool\": \"bash\", \"command\": \"ls\"",
            "```tool\n{\"tool\": \"bash\", \"command\": \"line1\\nline2\"}\n```",
            "<function=bash><parameter=command>ls",
        ];
        for content in cases {
            let reason = unparsable_tool_block_reason(content);
            assert!(
                !reason.contains('\n'),
                "reason for {content:?} spans lines: {reason}"
            );
            assert!(!reason.trim().is_empty(), "blank reason for {content:?}");
        }
    }

    /// The gateway hands reasoning to the application as a typed field, so
    /// extraction must mirror the stripper: complete blocks only, canonical
    /// spelling, case-insensitive, empty blocks ignored.
    #[test]
    fn thinking_content_extracts_complete_blocks_only() {
        assert_eq!(thinking_content("plain text"), None);
        assert_eq!(
            thinking_content("<thinking>one</thinking>"),
            Some("one".to_string())
        );
        assert_eq!(
            thinking_content("a<thinking>one</thinking>b<thinking>two</thinking>"),
            Some("one\n\ntwo".to_string())
        );
        // Case-insensitive, mirroring text_without_thinking.
        assert_eq!(
            thinking_content("<THINKING>x</THINKING>"),
            Some("x".to_string())
        );
        // An unclosed trailing block is ignored, like the stripper.
        assert_eq!(thinking_content("<thinking>unclosed"), None);
        assert_eq!(thinking_content("<thinking></thinking>"), None);
    }

    /// A model id the server does not serve is the failure a first run hits,
    /// and it is the one error whose fix is a single command away.
    #[test]
    fn a_rejected_model_id_offers_the_corrective_action() {
        // llama.cpp's wording.
        assert!(
            corrective_hint(
                Some(404),
                "model 'qwen4-35b-a3b-ud-iq4_xs' is not found, try deleting it"
            )
            .is_some(),
            "llama.cpp wording must be recognised"
        );

        // vLLM's.
        assert!(
            corrective_hint(Some(400), "The model `foo` does not exist.").is_some(),
            "vLLM wording must be recognised"
        );

        // Case must not matter: servers capitalise differently.
        assert!(
            corrective_hint(Some(404), "Model not found").is_some(),
            "matching is case-insensitive"
        );
    }

    /// A 404 on the chat route is a bad base-url path or a bad model id, and
    /// nothing here can tell them apart — so the hint covers both.
    #[test]
    fn a_bare_404_offers_the_hint_without_a_model_mention() {
        assert!(
            corrective_hint(Some(404), "Not Found").is_some(),
            "a wrong /v1 path is the other half of this failure"
        );
    }

    /// The hint is noise when the model is fine and the server is merely busy.
    /// Naming a model is not enough on its own; it has to be *rejecting* it.
    #[test]
    fn a_busy_or_overloaded_model_gets_no_hint() {
        assert!(
            corrective_hint(Some(503), "model is overloaded, retry later").is_none(),
            "overload is not a configuration error"
        );
        assert!(
            corrective_hint(Some(400), "model context length exceeded").is_none(),
            "a context complaint is not a wrong model id"
        );
    }

    /// An unrelated failure must stay unrelated: a hint that fires on
    /// everything is a hint that teaches the reader to ignore errors.
    #[test]
    fn an_unrelated_error_gets_no_hint() {
        assert!(corrective_hint(Some(500), "internal server error").is_none());
        assert!(corrective_hint(Some(401), "invalid api key").is_none());
        assert!(corrective_hint(None, "stream ended early").is_none());
    }

    /// Some servers report a bad model mid-stream, with no status to read.
    /// The message alone has to be enough there.
    #[test]
    fn a_mid_stream_rejection_still_offers_the_hint() {
        assert!(
            corrective_hint(None, "model not found: qwen").is_some(),
            "status is optional, the wording carries it"
        );
    }
