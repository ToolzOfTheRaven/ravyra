use super::*;
    use super::*;

    #[test]
    fn glob_keeps_single_stars_inside_a_segment() {
        let re = Regex::new(&glob_to_regex("*.rs")).unwrap();
        assert!(re.is_match("main.rs"));
        assert!(re.is_match("crates/domain/src/lib.rs"));
        assert!(!re.is_match("crates/domain/src/lib.py"));
    }

    #[test]
    fn glob_lets_double_stars_cross_segments() {
        let re = Regex::new(&glob_to_regex("crates/**/tools/*")).unwrap();
        assert!(re.is_match("crates/infrastructure/src/tools/seek.rs"));
        assert!(!re.is_match("crates/infrastructure/src/lib.rs"));
    }

    /// `**/` means zero or more segments, so a leading `**/` must still match a
    /// file sitting at the root. Compiling it as `.*/` made `**/*.md` skip every
    /// root-level file while still reporting success on the nested ones — the
    /// partial answer is what made this worth a test of its own.
    #[test]
    fn a_leading_double_star_matches_files_at_the_root() {
        let re = Regex::new(&glob_to_regex("**/*.md")).unwrap();
        assert!(re.is_match("README.md"), "root file must match **/*.md");
        assert!(re.is_match("AGENTS.md"));
        assert!(re.is_match("docs/architecture.md"));
        assert!(re.is_match("crates/api/src/lib.rs".replace("rs", "md").as_str()));
        assert!(!re.is_match("docs/notes.txt"));
    }

    /// The same zero-segment rule applies in the middle: `crates/**/*.rs` has to
    /// reach `crates/lib.rs`, not just files one directory down.
    #[test]
    fn a_middle_double_star_matches_no_intermediate_directory() {
        let re = Regex::new(&glob_to_regex("crates/**/*.rs")).unwrap();
        assert!(re.is_match("crates/lib.rs"), "direct child must match");
        assert!(re.is_match("crates/domain/src/lib.rs"));
        assert!(!re.is_match("docs/lib.rs"));
    }

    #[test]
    fn rust_definitions_are_found_and_classified() {
        let source = "pub async fn run_tool() -> Result<()> {}\nstruct Registry { }\ntrait Port {}\nimpl Port for Registry {}\nconst MAX: usize = 1;";
        let path = Path::new("x.rs");
        let lines: Vec<&str> = source.split('\n').collect();
        let symbols = symbols_for(path, &lines);
        let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"run_tool"), "{names:?}");
        assert!(names.contains(&"Registry"), "{names:?}");
        assert!(names.contains(&"Port"), "{names:?}");
        assert!(names.contains(&"MAX"), "{names:?}");
    }

    #[test]
    fn comments_do_not_count_as_definitions() {
        // The whole reason `def` exists: `rg 'fn foo'` matches this line.
        let lines = vec!["// TODO: rewrite fn important_thing later"];
        let symbols = symbols_for(Path::new("x.rs"), &lines);
        assert!(symbols.is_empty(), "{symbols:?}");
    }

    #[test]
    fn definition_hits_outrank_mentions() {
        let mention = vec![Hit {
            line: 1,
            text: "// see resolve_path".into(),
            is_definition: false,
        }];
        let definition = vec![Hit {
            line: 1,
            text: "pub fn resolve_path() {}".into(),
            is_definition: true,
        }];
        let rel = Path::new("src/a.rs");
        let terms = vec!["resolve_path".to_string()];
        let symbols = Vec::new();
        assert!(
            score_file(rel, &definition, &symbols, &terms).total()
                > score_file(rel, &mention, &symbols, &terms).total()
        );
    }

    #[test]
    fn source_beats_tests_and_shallow_beats_deep() {
        let hits = vec![Hit {
            line: 1,
            text: "x".into(),
            is_definition: false,
        }];
        let symbols = Vec::new();
        let terms = vec!["x".to_string()];
        let src = score_file(Path::new("src/lib.rs"), &hits, &symbols, &terms).total();
        let test = score_file(Path::new("tests/it.rs"), &hits, &symbols, &terms).total();
        let deep = score_file(Path::new("a/b/c/d/e/f.rs"), &hits, &symbols, &terms).total();
        assert!(src > test, "src {src} should beat tests {test}");
        assert!(src > deep, "shallow {src} should beat deep {deep}");
    }

    #[test]
    fn subsequence_matching_ranks_tighter_first() {
        let hay: Vec<char> = "crates/infrastructure/src/tools/seek.rs".chars().collect();
        let tight: Vec<char> = "seek".chars().collect();
        let loose: Vec<char> = "skr".chars().collect();
        let tight_span = subsequence_span(&tight, &hay).unwrap();
        let loose_span = subsequence_span(&loose, &hay).unwrap();
        assert!(
            tight_span < loose_span,
            "tight {tight_span} < loose {loose_span}"
        );
        let missing: Vec<char> = "zzz".chars().collect();
        assert!(subsequence_span(&missing, &hay).is_none());
    }

    #[test]
    fn block_comments_and_doc_lines_are_not_definitions() {
        let lines: Vec<&str> = vec![
            "/*",
            "fn in_block() {}",
            "*/",
            "/// Doc prose about fn in_docs()",
            "//! Module prose about fn in_mod_docs()",
            "fn real() {}",
        ];
        let syms = symbols_for(Path::new("a.rs"), &lines);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["real"], "prose posed as a definition: {syms:?}");
    }

    #[test]
    fn a_comment_marker_inside_a_string_is_not_a_comment() {
        // The naive fix — delete everything after `//` — would destroy this line
        // and lose a real definition.
        let lines: Vec<&str> = vec![
            "const URL: &str = \"https://x.dev/a\";",
            "fn after_url() {}",
        ];
        let syms = symbols_for(Path::new("a.rs"), &lines);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"after_url"), "{names:?}");
    }

    #[test]
    fn python_docstrings_are_not_definitions() {
        let lines: Vec<&str> = vec![
            "\"\"\"",
            "def in_docstring():",
            "\"\"\"",
            "# def in_comment():",
            "def real():",
        ];
        let syms = symbols_for(Path::new("a.py"), &lines);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["real"], "{syms:?}");
    }

    #[test]
    fn markdown_headings_survive_because_hash_is_content_there() {
        let lines: Vec<&str> = vec!["# A Heading", "## Sub", "<!-- fn not_a_heading() -->"];
        let syms = symbols_for(Path::new("a.md"), &lines);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["A Heading", "Sub"], "{syms:?}");
    }

    #[test]
    fn long_lines_are_cut_so_one_file_cannot_eat_the_budget() {
        let long = "x".repeat(500);
        let cut = truncate_line(&long);
        assert!(
            cut.chars().count() <= 201,
            "got {} chars",
            cut.chars().count()
        );
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn context_lines_are_printed_once_and_do_not_count_as_hits() {
        let lines: Vec<String> = (1..=10).map(|n| format!("line {n}")).collect();
        let file = FileResult {
            rel: Path::new("src/a.rs").to_path_buf(),
            hits: vec![
                Hit {
                    line: 5,
                    text: "line 5".into(),
                    is_definition: false,
                },
                Hit {
                    line: 6,
                    text: "line 6".into(),
                    is_definition: false,
                },
            ],
            lines,
            score: Score::default(),
        };
        let request = Request {
            root: PathBuf::from("."),
            base: PathBuf::from("."),
            terms: vec!["line".into()],
            pattern: None,
            filter: None,
            glob: None,
            word: false,
            context: 1,
            max_hits: 40,
            max_bytes: DEFAULT_MAX_BYTES,
            hidden: false,
        };
        let out = render_grep(&[file], &request, 1, 100, 1, std::time::Duration::ZERO);
        // Hits at 5 and 6 with context=1 leave scaffolding only at 4 and 7.
        assert!(out.contains("     4- line 4"), "{out}");
        assert!(out.contains("     7- line 7"), "{out}");
        // The hits keep their hit marker instead of being swallowed by context.
        assert!(out.contains("     5  line 5"), "{out}");
        assert!(out.contains("     6  line 6"), "{out}");
        assert_eq!(out.matches("line 5").count(), 1, "{out}");
        assert!(
            out.contains("2 hit(s)"),
            "context must not inflate the hit count: {out}"
        );
    }

    #[test]
    fn definition_hits_keep_their_marker_even_with_context() {
        let lines: Vec<String> = (1..=4).map(|n| format!("line {n}")).collect();
        let file = FileResult {
            rel: Path::new("src/a.rs").to_path_buf(),
            hits: vec![Hit {
                line: 2,
                text: "line 2".into(),
                is_definition: true,
            }],
            lines,
            score: Score::default(),
        };
        let request = Request {
            root: PathBuf::from("."),
            base: PathBuf::from("."),
            terms: vec!["line".into()],
            pattern: None,
            filter: None,
            glob: None,
            word: false,
            context: 1,
            max_hits: 40,
            max_bytes: DEFAULT_MAX_BYTES,
            hidden: false,
        };
        let out = render_grep(&[file], &request, 1, 100, 1, std::time::Duration::ZERO);
        assert!(
            out.contains("     2> line 2"),
            "definition marker lost: {out}"
        );
        assert!(out.contains("     1- line 1"), "{out}");
        assert!(out.contains("     3- line 3"), "{out}");
    }

    #[test]
    fn kind_rank_puts_functions_first() {
        assert!(kind_rank("fn") < kind_rank("struct"));
        assert!(kind_rank("struct") < kind_rank("trait"));
        assert!(kind_rank("trait") < kind_rank("const"));
    }

    #[test]
    fn the_exact_name_outranks_a_name_that_only_contains_it() {
        // `def run` used to answer with the truncated-name function: "run" is
        // inside "truncated", and both are `fn`s, so kind could not separate them.
        let lines = vec![
            "fn marker_quotes_are_stripped_not_truncated() {}",
            "fn run() {}",
            "fn runtime() {}",
        ];
        let mut found: Vec<(PathBuf, Symbol)> = symbols_for(Path::new("x.rs"), &lines)
            .into_iter()
            .filter(|s| s.name.to_lowercase().contains("run"))
            .map(|s| (PathBuf::from("x.rs"), s))
            .collect();
        rank_definitions(&mut found, "run");

        let names: Vec<&str> = found.iter().map(|f| f.1.name.as_str()).collect();
        assert_eq!(
            names[0], "run",
            "the exact name must take the first line: {names:?}"
        );
        assert_eq!(names[1], "runtime", "a prefix beats a substring: {names:?}");
    }

    #[test]
    fn the_budget_names_the_constraint_that_actually_stopped_it() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        for name in ["a", "b"] {
            std::fs::write(dir.join(name).join("w.rs"), "fn widget() {}\n").unwrap();
        }

        // A generous byte budget with a tight hit cap: only `max_hits` can bind.
        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "query": "widget", "max_hits": 1, "max_bytes": 100000}),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("max_hits"),
            "must name the binding constraint: {body}"
        );
        assert!(
            !body.contains("byte budget"),
            "must not blame a budget that never bound: {body}"
        );
    }

    #[test]
    fn the_budget_does_not_offer_a_lever_already_pulled() {
        let (ctx, dir) = super::super::test_tool_context();
        let many: String = (0..200)
            .map(|i| format!("fn widget_{i}() {{}}\n"))
            .collect();
        std::fs::write(dir.join("many.rs"), many).unwrap();

        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "query": "widget", "word": true, "max_hits": 2}),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(
            !body.contains("`word=true`"),
            "re-advising a flag the caller set reads as ignoring its argument: {body}"
        );
    }

    #[test]
    fn a_glob_that_matches_nothing_is_reported_as_a_glob_problem() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("crates/domain/src")).unwrap();
        std::fs::write(
            dir.join("crates/domain/src/compaction.rs"),
            "fn truncate_to_tail() {}\n",
        )
        .unwrap();

        // '*' stays inside one segment, so this filter selects no file at all and
        // the query never runs against anything.
        let out = super::run(
            &ctx,
            &json!({
                "tool": "seek",
                "query": "truncate_to_tail",
                "glob": "crates/domain/*.rs"
            }),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("crates/domain/*.rs"),
            "must quote the filter back: {body}"
        );
        assert!(
            !body.contains("fewer terms"),
            "blaming the query sends the caller the wrong way: {body}"
        );
    }

    #[test]
    fn unknown_extensions_yield_no_symbols_instead_of_failing() {
        assert!(symbols_for(Path::new("data.json"), &["{}", ""]).is_empty());
    }

    // ---- End-to-end over a real filesystem -------------------------------
    //
    // Everything above tests pure functions. These exercise the parts that can
    // only be wrong in situ: the tree walk, root resolution, the read/size
    // guards, and the budget as the caller actually sees it.

    #[test]
    fn grep_walks_a_real_tree_and_finds_the_hit() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn widget() {}\n").unwrap();

        let out = super::run(&ctx, &json!({"tool": "seek", "query": "widget"})).unwrap();
        assert_eq!(out["files_matched"].as_u64(), Some(1), "{}", out["result"]);
        assert!(
            out["result"].as_str().unwrap().contains("src/lib.rs"),
            "{}",
            out["result"]
        );
    }

    #[test]
    fn build_output_is_never_searched() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("target/junk.rs"), "pub fn widget() {}\n").unwrap();

        let out = super::run(&ctx, &json!({"tool": "seek", "query": "widget"})).unwrap();
        assert_eq!(out["files_matched"].as_u64(), Some(0), "{}", out["result"]);
    }

    /// The end-to-end form of the bug the unit tests caught: `def` must point at
    /// the declaration, not at the comment describing it.
    #[test]
    fn def_reports_the_declaration_not_the_comment() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::write(
            dir.join("a.rs"),
            "// TODO: rewrite fn widget later\npub fn widget() {}\n",
        )
        .unwrap();

        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "def", "query": "widget"}),
        )
        .unwrap();
        assert_eq!(
            out["definitions_found"].as_u64(),
            Some(1),
            "{}",
            out["result"]
        );
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("a.rs:2:"),
            "must point at the declaration: {body}"
        );
    }

    #[test]
    fn the_budget_says_what_it_hid_instead_of_looking_exhaustive() {
        let (ctx, dir) = super::super::test_tool_context();
        let many: String = (0..200)
            .map(|i| format!("fn widget_{i}() {{}}\n"))
            .collect();
        std::fs::write(dir.join("many.rs"), many).unwrap();

        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "query": "widget", "max_bytes": 300}),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("hidden by the"),
            "silent truncation reads as 'there is nothing else': {body}"
        );
        assert!(
            out["hits_matched"].as_u64().unwrap_or(0) > 40,
            "the total must stay honest about what exists"
        );
    }

    #[test]
    fn files_finds_paths_by_subsequence() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("src/tools")).unwrap();
        std::fs::write(dir.join("src/tools/seek.rs"), "").unwrap();
        std::fs::write(dir.join("src/tools/other.rs"), "").unwrap();

        // Contiguous: s(10) e(11) e(12) k(13) in "src/tools/seek.rs".
        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "files", "query": "seek"}),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(body.contains("src/tools/seek.rs"), "{body}");
        assert!(
            !body.contains("other.rs"),
            "a path missing one of the letters must not match: {body}"
        );

        // Non-contiguous: s(0) t(4) s(8) e(10) e(11) k(12) — scattered across
        // directories, which is the entire point of `files` over a plain glob.
        let fuzzy = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "files", "query": "stseek"}),
        )
        .unwrap();
        assert!(
            fuzzy["result"]
                .as_str()
                .unwrap()
                .contains("src/tools/seek.rs"),
            "{}",
            fuzzy["result"]
        );
    }

    #[test]
    fn outline_lists_the_symbols_of_one_file() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::write(dir.join("a.rs"), "pub struct Thing;\npub fn go() {}\n").unwrap();

        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "outline", "file_path": "a.rs"}),
        )
        .unwrap();
        assert_eq!(out["symbols"].as_u64(), Some(2), "{}", out["result"]);
    }

    /// `SUPPORTED_EXTS` exists to be named in an error message, so a drift from
    /// what `patterns_for` actually indexes would be a quiet lie in the one place
    /// the caller is already confused.
    #[test]
    fn supported_extensions_match_the_indexer() {
        for ext in SUPPORTED_EXTS {
            assert!(patterns_for(ext).is_some(), "{ext} claimed but not indexed");
        }
        assert!(patterns_for("json").is_none());
        assert!(patterns_for("toml").is_none());
    }

    #[test]
    fn indent_depth_counts_four_columns_a_level() {
        assert_eq!(indent_depth("fn top() {}"), 0);
        assert_eq!(indent_depth("    fn nested() {}"), 1);
        assert_eq!(indent_depth("        fn deeper() {}"), 2);
        assert_eq!(indent_depth("\tfn tabbed() {}"), 1);
    }

    /// The bug this replaced: `outline` on a path that does not exist blamed the
    /// extension, sending the caller to debug a suffix on a file that was never
    /// there.
    #[test]
    fn outline_names_a_missing_file_instead_of_blaming_the_extension() {
        let (ctx, _dir) = super::super::test_tool_context();
        let err = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "outline", "file_path": "nope.rs"}),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no such file"), "{err}");
        assert!(
            err.contains("action=files"),
            "must offer a way forward: {err}"
        );
        assert!(!err.contains("unsupported extension"), "{err}");
    }

    #[test]
    fn outline_names_the_unsupported_extension_and_what_is_supported() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::write(dir.join("data.json"), "{\"a\": 1}\n").unwrap();
        let err = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "outline", "file_path": "data.json"}),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("json"),
            "must name the offending extension: {err}"
        );
        assert!(
            err.contains("supported: "),
            "must name what it does support: {err}"
        );
    }

    #[test]
    fn outline_points_a_directory_at_grep() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let err = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "outline", "file_path": "src"}),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("is a directory"), "{err}");
        assert!(
            err.contains("action=grep"),
            "must offer the alternative: {err}"
        );
    }

    /// An empty `files` result used to be an empty string, which reads as "the
    /// tree is empty" — the same lie silent truncation tells.
    #[test]
    fn files_says_what_to_try_when_nothing_matches() {
        let (ctx, _dir) = super::super::test_tool_context();
        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "files", "query": "xyzqq"}),
        )
        .unwrap();
        assert_eq!(out["matches"].as_u64(), Some(0));
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("Try:"),
            "an empty result must carry a remedy: {body}"
        );
    }

    /// `path` narrows the search, not the coordinate system. A result the caller
    /// has to mentally re-root before pasting into `read` is a small tax paid on
    /// every narrowed search.
    #[test]
    fn results_stay_relative_to_the_working_directory_not_the_search_root() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("crates/inner/src/tools")).unwrap();
        std::fs::write(
            dir.join("crates/inner/src/tools/seek.rs"),
            "pub fn widget() {}\n",
        )
        .unwrap();

        let out = super::run(
            &ctx,
            &json!({
                "tool": "seek",
                "query": "widget",
                "path": "crates/inner/src/tools",
            }),
        )
        .unwrap();
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("crates/inner/src/tools/seek.rs"),
            "a narrowed `path` must not change how results are printed: {body}"
        );
    }

    /// The same glob has to mean the same thing whatever `path` is, or narrowing a
    /// search silently changes which files it matches.
    #[test]
    fn a_glob_still_matches_when_the_search_is_narrowed() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::create_dir_all(dir.join("crates/inner/src/tools")).unwrap();
        std::fs::write(
            dir.join("crates/inner/src/tools/seek.rs"),
            "pub fn widget() {}\n",
        )
        .unwrap();

        let out = super::run(
            &ctx,
            &json!({
                "tool": "seek",
                "query": "widget",
                "path": "crates/inner/src/tools",
                "glob": "crates/**/tools/*",
            }),
        )
        .unwrap();
        assert_eq!(
            out["files_matched"].as_u64(),
            Some(1),
            "the glob is working-directory-relative: {}",
            out["result"]
        );
    }

    #[test]
    fn outline_indents_nested_symbols_and_reports_the_top_level_count() {
        let (ctx, dir) = super::super::test_tool_context();
        std::fs::write(
            dir.join("a.rs"),
            "pub struct Top;\n\nmod tests {\n    fn nested() {}\n}\n",
        )
        .unwrap();

        let out = super::run(
            &ctx,
            &json!({"tool": "seek", "action": "outline", "file_path": "a.rs"}),
        )
        .unwrap();
        assert_eq!(out["symbols"].as_u64(), Some(3), "{}", out["result"]);
        assert_eq!(out["top_level"].as_u64(), Some(2), "{}", out["result"]);
        let body = out["result"].as_str().unwrap();
        assert!(
            body.contains("  fn nested"),
            "nested symbol must be indented: {body}"
        );
    }

    #[test]
    fn an_unknown_action_names_the_ones_that_exist() {
        let (ctx, dir) = super::super::test_tool_context();
        let err = super::run(&ctx, &json!({"tool": "seek", "action": "grepk"})).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("grep") && msg.contains("outline"), "{msg}");
        let _ = dir;
    }
