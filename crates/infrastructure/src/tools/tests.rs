use super::*;
    use super::*;

    #[tokio::test]
    async fn mcp_tools_are_dynamic_in_the_registry_schemas_and_dispatch() {
        let _guard = crate::mcp::registry::TEST_LOCK.lock().await;
        crate::mcp::registry::publish(vec![crate::mcp::manager::McpToolInfo {
            name: "mcp__demo__echo".into(),
            server: "demo".into(),
            tool: "echo".into(),
            description: "Echo a word".into(),
            input_schema: json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}),
        }]);
        assert!(is_known_tool("mcp__demo__echo"));
        assert!(!is_known_tool("mcp__demo__missing"));
        let (mut probe_ctx, probe_dir) = test_tool_context();
        let schemas = tool_schemas(&probe_ctx.config);
        probe_ctx.shutdown().await;
        std::fs::remove_dir_all(probe_dir).unwrap();
        assert!(
            schemas
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["tool"] == "mcp__demo__echo")
        );
        let reason = crate::llm::unparsable_tool_block_reason(
            "```tool\n{\"tool\": \"mcp__demo__missing\"}\n```",
        );
        assert!(reason.contains("mcp__demo__echo"), "reason: {reason}");

        // Flat parameters (the schema shown to the model) and MCP's native
        // `arguments` object both work; mixing them fails closed.
        assert_eq!(
            mcp_arguments(
                "mcp__demo__echo",
                &json!({"tool": "mcp__demo__echo", "text": "hi"})
            )
            .unwrap(),
            json!({"text": "hi"})
        );
        assert_eq!(
            mcp_arguments(
                "mcp__demo__echo",
                &json!({"tool": "mcp__demo__echo", "arguments": {"text": "hi"}})
            )
            .unwrap(),
            json!({"text": "hi"})
        );
        assert!(
            mcp_arguments(
                "mcp__demo__echo",
                &json!({"tool": "mcp__demo__echo", "text": "hi", "arguments": {}})
            )
            .is_err()
        );

        // Dispatch refuses a call to an unstarted MCP tool with a remedy.
        let (mut ctx, dir) = test_tool_context();
        let error = dispatch(&mut ctx, &json!({"tool": "mcp__demo__echo", "text": "hi"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown MCP tool 'mcp__demo__echo'"));
        crate::mcp::registry::publish(Vec::new());
        ctx.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn dispatches_a_call_to_a_live_mcp_server() {
        let _guard = crate::mcp::registry::TEST_LOCK.lock().await;
        let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("id") is None:
        continue
    method = msg.get("method")
    if method == "initialize":
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "demo", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}]}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": msg["params"]["arguments"]["text"].upper()}]}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}) + "\n")
    sys.stdout.flush()
"#;
        let mut cfg = crate::mcp::McpConfig::default();
        cfg.servers.insert(
            "demo".into(),
            crate::mcp::config::McpServerConfig {
                command: "python3".into(),
                args: vec!["-c".into(), script.into()],
                env: Default::default(),
                enabled: true,
            },
        );
        let (mut ctx, dir) = test_tool_context();
        ctx.mcp = crate::mcp::McpManager::start_all(cfg).await;
        assert!(ctx.mcp.warnings().is_empty());

        let result = dispatch(
            &mut ctx,
            &json!({"tool": "mcp__demo__echo", "text": "hello"}),
        )
        .await
        .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["content"], "HELLO");
        assert_eq!(result["tool"], "mcp__demo__echo");

        ctx.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn tor_client_requires_the_startup_connection() {
        // Every read and write of the guarded bootstrap state happens under
        // the lock; the guard ends before the shutdown awaits so the std
        // Mutex is never held across an await point. That is safe here:
        // `shutdown` only writes the guarded state through `mark_closed`,
        // which needs an installed Tor client — and this context has none.
        let (mut ctx, dir) = {
            let _guard = internet::STATUS_TEST_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            internet::set_bootstrap_state("not started", false);
            let (ctx, dir) = test_tool_context();
            let error = match ctx.tor_client() {
                Ok(_) => panic!("a fresh context must not have a Tor connection"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("Tor connection is not established"));
            (ctx, dir)
        };
        // Shutdown is idempotent even when no connection was installed.
        ctx.shutdown().await;
        ctx.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tor_client_reports_offline_mode_with_a_retry_remedy() {
        let _guard = internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        internet::set_offline_reason(internet::OFFLINE_NO_CONNECTION);
        let (ctx, dir) = test_tool_context();
        let error = match ctx.tor_client() {
            Ok(_) => panic!("offline mode must not have a Tor connection"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("Offline Mode"));
        // Case-insensitive: this asserts the remedy is present, not its casing.
        assert!(
            error.to_lowercase().contains("restart ravyra"),
            "offline remedy must say how to retry: {error}"
        );
        std::fs::remove_dir_all(dir).unwrap();
        internet::set_bootstrap_state("not started", false);
    }

    /// B3: a failed Tor bootstrap is offline too, and the remedy must name the
    /// actual reason instead of claiming "no internet connection".
    #[test]
    fn tor_client_reports_a_bootstrap_failure_with_its_reason() {
        let _guard = internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        internet::set_offline_reason("Offline Mode — Tor unavailable: consensus blocked");
        let (ctx, dir) = test_tool_context();
        let error = match ctx.tor_client() {
            Ok(_) => panic!("a failed bootstrap must not have a Tor connection"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("Offline Mode"));
        assert!(error.contains("consensus blocked"), "{error}");
        assert!(
            error.to_lowercase().contains("restart ravyra"),
            "offline remedy must say how to retry: {error}"
        );
        std::fs::remove_dir_all(dir).unwrap();
        internet::set_bootstrap_state("not started", false);
    }

    /// An unbootstrapped client: real Arti structure, zero network traffic.
    /// Enough to prove who the side panel samples, which never needs a circuit.
    #[cfg(test)]
    fn offline_tor_client(
        tag: &str,
    ) -> Arc<arti_client::TorClient<tor_rtcompat::PreferredRuntime>> {
        let dir =
            std::env::temp_dir().join(format!("ravyra-tor-slot-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::tools::internet::tor::tor_config_for_test(&dir);
        let client = arti_client::TorClient::builder()
            .config(config)
            .create_unbootstrapped()
            .expect("an unbootstrapped client needs no network");
        std::fs::remove_dir_all(&dir).ok();
        client
    }

    /// The client the side panel samples is the one its *owner* installed, and
    /// it stops being sampled the moment that owner lets go.
    ///
    /// This is the invariant `bootstrap` used to break by registering itself:
    /// building a client is not owning one, and a client that only existed in a
    /// test hijacked the panel for the whole process.
    #[tokio::test]
    async fn the_panel_samples_the_owned_client_and_stops_when_it_is_taken() {
        let _guard = internet::STATUS_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (mut ctx, dir) = test_tool_context();
        assert!(
            internet::tor::live_info().is_none(),
            "a context that owns nothing must leave the panel empty"
        );

        let client = offline_tor_client("installed");
        ctx.set_tor(client.clone());
        assert!(
            internet::tor::live_info().is_some(),
            "installing a client must make the panel sample it"
        );

        assert!(
            ctx.take_tor().is_some(),
            "take_tor must hand the client back"
        );
        assert!(
            internet::tor::live_info().is_none(),
            "a taken client must leave the panel, or a late frame samples a dropped client"
        );
        internet::tor::unregister();
        std::fs::remove_dir_all(dir).ok();
    }

    /// Review 1.2: rewriting an existing executable must not strip its
    /// executable bit — `rename` replaces the inode, so the temp file has to
    /// carry the original mode.
    #[test]
    fn atomic_write_preserves_the_executable_bit() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = std::env::temp_dir().join(format!("ravyra-aw-mode-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let script = dir.join("script.sh");
            std::fs::write(&script, "#!/bin/sh\necho old\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

            atomic_write(&script, b"#!/bin/sh\necho new\n").unwrap();

            let mode = std::fs::metadata(&script).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "executable bit was stripped");
            assert_eq!(
                std::fs::read_to_string(&script).unwrap(),
                "#!/bin/sh\necho new\n"
            );

            // A genuinely new file still gets the default (non-executable) mode.
            let fresh = dir.join("fresh.sh");
            atomic_write(&fresh, b"new\n").unwrap();
            assert_eq!(
                std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o111,
                0,
                "new files must not be executable by default"
            );

            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Collect non-target file names in `dir` (for temp-leftover checks).
    fn dir_entries(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn atomic_write_replaces_content_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "ravyra-atomic-write-test-{}-{:x}",
            std::process::id(),
            nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("note.txt");
        atomic_write(&target, b"old content").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old content");
        atomic_write(&target, b"new content").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new content");
        let leftovers: Vec<_> = dir_entries(&dir)
            .into_iter()
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temp leftovers: {leftovers:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn wait_cancelled_resolves_when_the_flag_is_set() {
        let (mut ctx, dir) = test_tool_context();
        let cancel = Arc::new(AtomicBool::new(false));
        ctx.set_cancel(cancel.clone());
        let setter = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            cancel.store(true, Ordering::Relaxed);
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), ctx.wait_cancelled())
            .await
            .expect("the watcher must wake when the flag flips");
        setter.await.unwrap();
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn unknown_tool_error_lists_valid_tools_and_suggests_near_miss() {
        let (mut ctx, dir) = test_tool_context();
        let err = dispatch(&mut ctx, &json!({"tool": "readdir"}))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("read"), "names the near miss: {msg}");
        assert!(msg.contains("write, edit"), "lists valid tools: {msg}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn unknown_tool_without_near_miss_lists_valid_tools() {
        let (mut ctx, dir) = test_tool_context();
        let err = dispatch(&mut ctx, &json!({"tool": "glob"}))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Available tools"), "lists valid tools: {msg}");
        assert!(
            !msg.contains("Did you mean"),
            "no misleading suggestion: {msg}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn empty_file_path_is_rejected_explicitly() {
        let (mut ctx, dir) = test_tool_context();
        let err = dispatch(&mut ctx, &json!({"tool": "read", "file_path": ""}))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("'file_path' is empty"),
            "explicit remedy: {}",
            err
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// M5: the prompt-side cap must truncate the body on a char boundary while
    /// keeping every caller annotation *after* the cut, so a huge single-line
    /// output still tells the model what happened.
    #[test]
    fn compose_prompt_output_keeps_notes_after_the_cut() {
        let body = "é".repeat(MAX_PROMPT_OUTPUT_BYTES); // > 256 KB in bytes
        let notes = vec!["[Output exceeded 8 MiB]".to_string()];
        let (text, capped) =
            compose_prompt_output(&body, &notes, " Full output saved to /x — use read.");
        assert!(capped);
        assert!(text.len() <= MAX_PROMPT_OUTPUT_BYTES + 256);
        assert!(text.contains("[Output exceeded 8 MiB]"));
        assert!(text.contains("Full output saved to /x"));
        assert!(text.contains("256 KB"));
        assert!(text.is_char_boundary(text.find('\n').unwrap_or(text.len())));
    }

    /// N3: allocating a job id reaps exited children so unpolled jobs cannot
    /// accumulate as zombies. Guard: without `reap_finished_jobs`, `/proc/<pid>`
    /// still reports state `Z` after `next_job_id`.
    #[test]
    #[cfg(target_os = "linux")]
    fn next_job_id_reaps_exited_background_children() {
        let (mut ctx, dir) = test_tool_context();
        let child = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let pid = child.id();
        ctx.jobs.insert(
            "job-1".to_string(),
            JobRecord {
                command: "true".into(),
                child,
                out_path: dir.join("job.out"),
                poll_offset: 0,
            },
        );
        // Wait for the child to exit but stay unreaped (zombie).
        for _ in 0..100 {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            if stat.contains(") Z ") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(ctx.next_job_id(), "job-2");
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}/stat")).exists(),
            "exited background child must be reaped by next_job_id, not left as a zombie"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn gutter_numbers_lines_from_first_line() {
        let out = render_guttered("a\nb\nc", 5);
        assert_eq!(out, "     5\ta\n     6\tb\n     7\tc\n");
    }

    #[test]
    fn truncate_output_leaves_short_text_untouched() {
        let text = "one\ntwo\nthree";
        assert_eq!(truncate_output(text), text);
    }

    #[test]
    fn truncate_output_keeps_head_and_tail_with_marker() {
        let text: String = (1..=2000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = truncate_output(&text);
        assert!(out.starts_with("line 1\n"));
        assert!(out.contains("line 1000\n[... 500 lines truncated"));
        assert!(out.ends_with("line 2000"));
    }

    #[test]
    fn truncate_output_report_counts_hidden_lines() {
        let text: String = (1..=2000)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (_, hidden) = truncate_output_report(&text);
        assert_eq!(hidden, Some(500));
        let (_, hidden) = truncate_output_report("short\noutput");
        assert_eq!(hidden, None);
    }

    /// Review 3.4: relative escapes and absolute paths outside the workdir
    /// are refused, while anything inside (including a nested subdir) passes.
    #[test]
    fn file_paths_are_confined_to_the_workdir() {
        let (ctx, dir) = test_tool_context();
        for raw in ["../etc/passwd", "../../etc/shadow", "/etc/shadow", "/tmp"] {
            let err = ctx.resolve_file_path(raw).unwrap_err().to_string();
            assert!(
                err.contains("outside the working directory"),
                "{raw}: {err}"
            );
            assert!(err.contains("bash"), "{raw} names the escape hatch");
        }
        assert!(ctx.resolve_file_path("src/main.rs").is_ok());
        assert!(ctx.resolve_file_path("a/b/c.txt").is_ok());
        assert!(
            ctx.resolve_file_path(dir.join("x.txt").to_str().unwrap())
                .is_ok()
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// The persistent bash cwd, not the startup workdir, anchors relative
    /// paths: after `cd sub`, `read sub/x.txt` must not look for `sub/sub/x.txt`
    /// at the workdir root and report a file that plainly exists as missing.
    #[test]
    fn relative_paths_follow_the_persistent_cwd() {
        let (mut ctx, dir) = test_tool_context();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/x.txt"), "hi").unwrap();

        // Before the drift both anchors agree, so the plain path resolves.
        assert!(ctx.resolve_file_path("sub/x.txt").is_ok());

        // Adopt the cwd a bash call left behind, exactly as bash.rs does.
        ctx.cwd = dir.join("sub");
        assert_eq!(
            ctx.resolve_file_path("x.txt").unwrap(),
            dir.join("sub/x.txt")
        );
        // A nested path is now relative to the cwd too, not to the workdir root.
        std::fs::create_dir_all(dir.join("sub/deep")).unwrap();
        assert_eq!(ctx.resolve_file_path("deep").unwrap(), dir.join("sub/deep"));
        std::fs::remove_dir_all(dir).ok();
    }

    /// A cwd that drifted outside the workdir makes "pass a relative path"
    /// unactionable, so the refusal has to name the drift instead.
    #[test]
    fn drifted_cwd_outside_the_workdir_explains_itself() {
        let (mut ctx, dir) = test_tool_context();
        ctx.cwd = std::env::temp_dir();
        let err = ctx.resolve_file_path("x.txt").unwrap_err().to_string();
        assert!(
            err.contains("has drifted outside the workdir"),
            "names the real cause: {err}"
        );
        assert!(
            err.contains(&ctx.cwd.display().to_string()),
            "shows where it drifted to: {err}"
        );
        assert!(
            err.contains(&dir.display().to_string()),
            "shows the workdir to return to: {err}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// A symlink out of the workdir is caught even when the target exists.
    #[test]
    #[cfg(unix)]
    fn symlinks_cannot_escape_the_workdir() {
        let (ctx, dir) = test_tool_context();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write("/tmp/ravyra-outside-target.txt", "x").unwrap();
        std::os::unix::fs::symlink("/tmp/ravyra-outside-target.txt", dir.join("sub/link.txt"))
            .unwrap();
        let err = ctx
            .resolve_file_path("sub/link.txt")
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside the working directory"), "{err}");
        std::fs::remove_file("/tmp/ravyra-outside-target.txt").ok();
        std::fs::remove_dir_all(dir).ok();
    }

    /// M6: a symlinked parent inside the workdir that points outside must not
    /// let a not-yet-created leaf be written through it. Full canonicalization
    /// fails on the missing leaf, so the ancestor walk is what has to catch it.
    #[test]
    #[cfg(unix)]
    fn symlinked_parent_with_missing_leaf_is_rejected() {
        let (ctx, dir) = test_tool_context();
        let outside = std::env::temp_dir().join(format!(
            "ravyra-m6-outside-{}-{:x}",
            std::process::id(),
            nanos()
        ));
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();

        let err = ctx
            .resolve_file_path("link/new.txt")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("outside the working directory"),
            "a missing leaf under a symlinked parent must fail closed: {err}"
        );
        assert!(err.contains("bash"), "{err}");
        assert!(
            !outside.join("new.txt").exists(),
            "nothing may be created through the escaping symlink"
        );

        // A genuinely new file under a real directory still resolves.
        std::fs::create_dir_all(dir.join("real")).unwrap();
        assert!(ctx.resolve_file_path("real/new.txt").is_ok());

        std::fs::remove_dir_all(&outside).ok();
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn remember_rejects_empty_and_overlong_facts() {
        let (mut ctx, dir) = test_tool_context();
        let err = remember(&mut ctx, &json!({"fact":"   "})).unwrap_err();
        assert!(err.to_string().contains("non-empty"));
        let err = remember(&mut ctx, &json!({"fact":"x".repeat(501)})).unwrap_err();
        assert!(err.to_string().contains("too long"));
        std::fs::remove_dir_all(dir).ok();
    }

    /// The claim `kill_process_group` exists to make: a *grandchild* dies with
    /// the shell. `Child::kill` only signals the direct child, so a
    /// `bash -c 'npm start'` teardown used to leave npm — and its children —
    /// running forever, reparented to init.
    #[cfg(unix)]
    #[test]
    fn killing_a_process_group_reaches_grandchildren() {
        let dir = std::env::temp_dir().join(format!(
            "ravyra-group-kill-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");

        // The `npm start` shape: bash backgrounds a child and then waits, so the
        // sleep is a child of the shell and a grandchild of this test.
        let mut command = std::process::Command::new("bash");
        command
            .arg("-c")
            .arg(format!("sleep 30 & echo $! > {}; wait", pid_file.display()));
        super::own_process_group(&mut command);
        let mut child = command.spawn().expect("spawning the shell");

        // Wait for the grandchild to record its pid, so the kill is not racing
        // the spawn and asserting against an empty group.
        let grandchild = wait_for_recorded_pid(&pid_file);
        super::kill_process_group(&mut child);

        assert!(
            !pid_survives(grandchild, std::time::Duration::from_secs(2)),
            "grandchild {grandchild} outlived its process group"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Block until `path` holds a pid, or fail loudly. Polling beats a fixed
    /// sleep: the shell may not have forked yet.
    #[cfg(unix)]
    fn wait_for_recorded_pid(path: &std::path::Path) -> i32 {
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                return pid;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the shell never recorded its grandchild's pid");
    }

    /// True if `pid` is still around at the end of `budget`.
    ///
    /// The poll is not laziness: a just-signalled grandchild is reparented to
    /// init, which reaps it a moment later — and a zombie still answers
    /// `kill(pid, 0)` as alive, so one check would be a race.
    ///
    /// Returning early on death and only returning `true` once the budget burns
    /// down matters: a grandchild that ignores SIGTERM must report as *surviving*.
    /// Checking `elapsed >= budget` in the same condition as `kill != 0` would
    /// fold "still alive after two seconds" into "dead", and the test would pass
    /// against the very leak it exists to catch.
    #[cfg(unix)]
    fn pid_survives(pid: i32, budget: std::time::Duration) -> bool {
        let started = std::time::Instant::now();
        loop {
            // SAFETY: `kill` is async-signal-safe and signal 0 only performs
            // error checking — it delivers nothing.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return false; // gone: signalled, and init has reaped it
            }
            if started.elapsed() >= budget {
                return true; // alive for the whole budget: the leak
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
