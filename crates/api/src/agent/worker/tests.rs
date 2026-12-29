use super::*;
    use super::super::prompt::init_session;
    use super::super::turn::{CompactionGate, settle_compaction};
    use super::*;
    use crate::agent::testutil::{CONTRACT_VALID_SUMMARY, no_interjections, temp_config};
    use ravyra_infrastructure::compaction::{CompactionOutcome, compact_session, count_tokens};
    use ravyra_infrastructure::llm::LlmClient;
    use ravyra_infrastructure::tools::ToolContext;
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU32;

    /// Only tools that write a durable store announce a change. A `journal` read
    /// is the common case and must stay silent.
    #[test]
    fn only_durable_writes_are_announced() {
        assert!(wrote_durable_store("remember", &json!({"fact": "a"})));
        assert!(wrote_durable_store("journal", &json!({"action": "append"})));
        assert!(
            !wrote_durable_store("journal", &json!({"action": "read_recent"})),
            "a journal read changes nothing on disk"
        );
        assert!(
            !wrote_durable_store("journal", &json!({})),
            "default is a read"
        );
        assert!(!wrote_durable_store("read", &json!({"file_path": "x"})));
    }

    /// M1: a restore must tear down the outgoing context's OS resources.
    /// Dropping a `Child` does not kill the process, so without an explicit
    /// teardown every `/sessions` switch leaves a job reparented to init.
    #[test]
    fn restoring_session_reaps_jobs_and_stops_relay() {
        let (config, _dir) = temp_config();
        let (events, _received) = mpsc::unbounded_channel();
        let mut worker = Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: CompactionGate::default(),
            evicted: Vec::new(),
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject: no_interjections(),
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
        };

        // Spawned the way the bash tool spawns: its own process group, so this
        // exercises the group kill rather than falling through to `child.kill()`.
        let mut command = std::process::Command::new("sleep");
        tools::own_process_group(&mut command);
        let child = command
            .arg("30")
            .spawn()
            .expect("spawning the background job");
        let pid = child.id() as i32;
        worker.tools.jobs.insert(
            "job-1".to_string(),
            tools::JobRecord {
                command: "sleep 30".to_string(),
                child,
                out_path: _dir.join("job-1.out"),
                poll_offset: 0,
            },
        );

        let mut restored = Session::new(&config).unwrap();
        restored.push("user", "switch me").unwrap();
        worker.restore_session(restored);

        assert!(worker.tools.jobs.is_empty(), "the old job registry is gone");
        // Give the signal a moment to land, then confirm the process is dead.
        std::thread::sleep(std::time::Duration::from_millis(300));
        // `kill(pid, 0)` probes liveness without sending a signal. Probing the
        // pid directly, not the group: after `child.wait()` reaps it the pid is
        // gone either way, so this pins "the job died" — it does *not* by itself
        // prove the whole group was signalled.
        // SAFETY: `kill` is async-signal-safe; signal 0 performs error checking
        // only and delivers nothing.
        let alive = unsafe { libc::kill(pid, 0) == 0 };
        assert!(!alive, "job {pid} must not survive the restore");
    }

    #[tokio::test]
    async fn toggling_plan_mode_refreshes_the_context_meter() {
        let (config, _dir) = temp_config();
        let (commands, cmd_rx) = mpsc::unbounded_channel();
        let (events, mut received) = mpsc::unbounded_channel();
        let handle = tokio::spawn(worker(
            LlmClient::new(config.clone()),
            ToolContext::new(config.clone()),
            init_session(&config).unwrap(),
            32_768,
            WorkerPorts {
                commands: cmd_rx,
                events,
                interject: no_interjections(),
            },
            Arc::new(AtomicBool::new(false)),
        ));
        commands.send(WorkerCommand::SetPlanMode(true)).unwrap();
        commands.send(WorkerCommand::Shutdown).unwrap();
        handle.await.unwrap();

        let mut usages = Vec::new();
        while let Ok(event) = received.try_recv() {
            if let UiEvent::ContextUsage { tokens } = event {
                usages.push(tokens);
            }
        }
        assert_eq!(usages.len(), 2, "startup and plan-toggle measurements");
        assert!(
            usages[1] > usages[0],
            "the reminder is part of the next request: {:?}",
            usages
        );
    }

    #[test]
    fn restoring_a_session_resets_the_compaction_gate_and_reports_usage() {
        let (config, _dir) = temp_config();
        let (events, mut received) = mpsc::unbounded_channel();
        let mut worker = Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: {
                let mut gate = CompactionGate::default();
                gate.give_up();
                gate
            },
            evicted: Vec::new(),
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject: no_interjections(),
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
        };
        assert!(worker.compaction_gate.exhausted(), "gate starts exhausted");

        let mut restored = Session::new(&config).unwrap();
        restored.push("user", "hello again").unwrap();
        worker.restore_session(restored);

        assert!(
            !worker.compaction_gate.exhausted(),
            "a different session must compact normally"
        );
        assert!(
            received
                .try_recv()
                .is_ok_and(|event| matches!(event, UiEvent::Note(_))),
            "restore note is still sent"
        );
        assert!(
            matches!(received.try_recv(), Ok(UiEvent::ContextUsage { tokens }) if tokens > 0),
            "the UI gets the real size of the restored request"
        );
    }

    /// Review Bug 1: a compaction that leaves usage at the trigger line must
    /// close the gate, so the tool loop stops paying for summarizer calls that
    /// free nothing. Before, the trigger re-fired every round, forever.
    #[tokio::test]
    async fn compaction_stops_when_it_cannot_free_enough() {
        let (config, dir) = temp_config();
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        let mut session = init_session(&config).unwrap();
        // A system prompt that alone sits above the trigger line: no summary can
        // shrink it, so every compaction is a no-op and the trigger re-fires.
        // Sized through the estimator itself, so this fixture does not break
        // when the token costing changes.
        let sample = "x".repeat(1_000);
        let sample_tokens = compaction::estimate_tokens(&sample);
        let huge = sample.repeat((policy.trigger_hi + 1).div_ceil(sample_tokens));
        assert!(
            compaction::estimate_tokens(&huge) > policy.trigger_hi,
            "the fixture must actually sit above the trigger line"
        );
        session.messages[0]["content"] = json!(huge);
        session.push("user", "keep going").unwrap();
        session.push("assistant", "ok").unwrap();
        let mut gate = CompactionGate::default();
        let transcript = dir.join("session.jsonl");

        // The summarizer counts its calls: a looping implementation would be
        // called once per round.
        let calls = AtomicU32::new(0);
        let mut rounds_without_compaction = 0usize;
        for _round in 0..5 {
            if gate.exhausted() {
                rounds_without_compaction += 1;
                continue;
            }
            if !policy.should_compact(count_tokens(&session.messages)) {
                rounds_without_compaction += 1;
                continue;
            }
            let outcome = compact_session(
                &mut compaction::SessionView {
                    transcript_path: &transcript,
                    messages: &mut session.messages,
                },
                &policy,
                |_prompt: String| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Ok(CONTRACT_VALID_SUMMARY.to_string()))
                },
            )
            .await
            .unwrap();
            let settled =
                settle_compaction(policy, count_tokens(&session.messages), &mut gate, outcome);
            assert!(
                settled
                    .note
                    .contains("compaction disabled for this session"),
                "the outcome says the session is full: {}",
                settled.note
            );
        }

        assert!(
            calls.load(Ordering::SeqCst) <= 1,
            "at most one summarizer call, not one per round (zero when there is no new history to summarise)"
        );
        assert!(gate.exhausted(), "the gate is closed");
        assert_eq!(
            rounds_without_compaction, 4,
            "rounds 2..5 skip the pipeline"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A compaction that *does* get under the trigger line leaves the gate open,
    /// so later compactions still happen.
    #[test]
    fn compaction_that_helps_keeps_the_gate_open() {
        let policy = CompactionPolicy::for_window(131_072).unwrap();
        let mut gate = CompactionGate::default();
        let below = vec![json!({"role": "user", "content": "small"})];
        let outcome = settle_compaction(
            policy,
            count_tokens(&below),
            &mut gate,
            CompactionOutcome {
                tokens_freed: 5_000,
                note: "llm summary".to_string(),
            },
        );
        assert!(!gate.exhausted());
        assert_eq!(outcome.tokens_freed, 5_000);
        assert!(
            !outcome.note.contains("disabled"),
            "no give-up note: {}",
            outcome.note
        );
    }
    /// M3: an attachment error must not swallow the user's message. The TUI has
    /// already rendered it, so the transcript needs a plain-text copy or the
    /// model and any later `/sessions` restore never see the request.
    #[tokio::test]
    async fn image_validation_failure_still_persists_user_text() {
        let (config, dir) = temp_config();
        let shot = dir.join("shot.png");
        std::fs::write(&shot, b"not really a png").unwrap();
        let (events, _received) = mpsc::unbounded_channel();
        let mut worker = Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: CompactionGate::default(),
            evicted: Vec::new(),
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject: no_interjections(),
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
        };
        worker.tools.config.model_supports_images = false;

        worker.run_turn("compare @shot.png for me").await.unwrap();

        let last = worker.session.messages.last().unwrap();
        let content = last["content"].as_str().unwrap();
        assert_eq!(last["role"], json!("user"));
        assert!(content.contains("compare"), "prose was lost: {content}");
        assert!(content.contains("attachment not sent"), "{content}");
    }

    /// Read a request's headers and declared body, then discard both.
    async fn drain_request(socket: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buffer[..end]).to_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if buffer.len() >= end + 4 + length {
                    return String::from_utf8_lossy(&buffer[end + 4..end + 4 + length]).to_string();
                }
            }
            match tokio::time::timeout(
                std::time::Duration::from_millis(500),
                socket.read(&mut chunk),
            )
            .await
            {
                Ok(Ok(0)) | Err(_) => return String::from_utf8_lossy(&buffer).to_string(),
                Ok(Ok(read)) => buffer.extend_from_slice(&chunk[..read]),
                Ok(Err(_)) => return String::from_utf8_lossy(&buffer).to_string(),
            }
        }
    }

    /// Request bodies a stub server recorded, shared with the test that asserts
    /// on them.
    type RecordedRequests = Arc<std::sync::Mutex<Vec<String>>>;

    /// A server that answers one tool call, then prose: exactly one tool round.
    ///
    /// Interjection tests need the real tool loop. The boundary they exercise is
    /// *inside* `stream_rounds`, so no unit-level call to
    /// [`Worker::weave_in_interjections`] can reach it — and a test that calls
    /// the helper directly would still pass if the call site were deleted.
    ///
    /// Every request body is recorded, because the claim worth testing is what
    /// the *next model call* carried, not merely that the session changed.
    async fn tool_then_answer_server(target: &str) -> (String, RecordedRequests) {
        use tokio::io::AsyncWriteExt;

        let first =
            format!("<tool_call>{{\"tool\": \"read\", \"file_path\": \"{target}\"}}</tool_call>");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        let recorded: RecordedRequests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let serving = Arc::clone(&recorded);
        tokio::spawn(async move {
            let mut round = 0;
            loop {
                let Ok((mut socket, _peer)) = listener.accept().await else {
                    return;
                };
                let body = drain_request(&mut socket).await;
                serving.lock().unwrap().push(body);
                let content = if round == 0 {
                    first.clone()
                } else {
                    "done".to_string()
                };
                round += 1;
                let payload = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"choices": [{"delta": {"content": content}}]})
                );
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                );
                if socket.write_all(head.as_bytes()).await.is_err()
                    || socket.write_all(payload.as_bytes()).await.is_err()
                {
                    return;
                }
                let _ = socket.shutdown().await;
                if round > 1 {
                    return;
                }
            }
        });
        (format!("http://{addr}"), recorded)
    }

    /// The real fix: a message typed mid-turn joins the conversation *during* the
    /// turn, not after it.
    ///
    /// The stub server records every request body, so this asserts the claim that
    /// was actually broken — that the *next model call* carried the user's
    /// correction. Checking only the session would pass even if the model never
    /// saw it, which is the whole point of the fix.
    #[tokio::test]
    async fn a_message_typed_mid_turn_is_woven_in_before_the_next_model_call() {
        let (config, dir) = temp_config();
        let target = dir.join("notes.txt");
        std::fs::write(&target, "hello").unwrap();
        let (base, recorded) = tool_then_answer_server(target.to_str().unwrap()).await;

        let mut config = config;
        config.base_url = base;
        config.model = "stub-model".to_string();

        let (interject_tx, interject) = mpsc::unbounded_channel();
        let (events, mut received) = mpsc::unbounded_channel();
        let mut worker = Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: CompactionGate::default(),
            evicted: Vec::new(),
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject,
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
        };

        // Typed while the turn is running, before any tool has finished.
        interject_tx
            .send("actually, ignore the file".to_string())
            .unwrap();
        worker.run_turn("read the notes").await.unwrap();

        // The model made two calls: the tool round and the final answer.
        let bodies = recorded.lock().unwrap();
        assert_eq!(bodies.len(), 2, "expected one tool round plus the answer");
        assert!(
            !bodies[0].contains("actually, ignore the file"),
            "the first call predates the interruption"
        );
        assert!(
            bodies[1].contains("actually, ignore the file"),
            "the model answered without ever seeing the interruption: {}",
            bodies[1]
        );
        drop(bodies);

        // … and the UI is told, so the staged copy leaves the queue.
        let mut told = false;
        while let Ok(event) = received.try_recv() {
            told |= matches!(event, UiEvent::Interjection { woven: true, .. });
        }
        assert!(told, "the TUI must hear that the message was woven in");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A server that answers with one tool block per path in a single message,
    /// then prose.
    ///
    /// The claim under test is the round-trip count: a batch that costs two model
    /// calls is not a batch. Bodies are recorded so the count is measured rather
    /// than assumed.
    async fn batch_then_answer_server(calls: &[Value]) -> (String, RecordedRequests) {
        use tokio::io::AsyncWriteExt;

        // One message, several tool calls — the batch the worker has to split.
        let blocks: String = calls
            .iter()
            .map(|call| format!("<tool_call>{call}</tool_call>\n"))
            .collect();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        let recorded: RecordedRequests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let serving = Arc::clone(&recorded);
        tokio::spawn(async move {
            let mut round = 0;
            loop {
                let Ok((mut socket, _peer)) = listener.accept().await else {
                    return;
                };
                let body = drain_request(&mut socket).await;
                serving.lock().unwrap().push(body);
                let content = if round == 0 {
                    blocks.clone()
                } else {
                    "done".to_string()
                };
                round += 1;
                let payload = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"choices": [{"delta": {"content": content}}]})
                );
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                );
                if socket.write_all(head.as_bytes()).await.is_err()
                    || socket.write_all(payload.as_bytes()).await.is_err()
                {
                    return;
                }
                let _ = socket.shutdown().await;
                if round > 1 {
                    return;
                }
            }
        });
        (format!("http://{addr}"), recorded)
    }

    /// Two independent reads in one message cost one model round trip, and both
    /// results come back in the order they were issued.
    ///
    /// The round-trip count is the whole claim: before the fan-out these two
    /// reads cost two calls, because the prompt forbade emitting them together.
    /// Three recorded bodies would mean the batch collapsed back to sequential.
    #[tokio::test]
    async fn a_batch_of_reads_costs_one_round_trip_and_returns_in_order() {
        let (config, dir) = temp_config();
        let first = dir.join("first.txt");
        let second = dir.join("second.txt");
        std::fs::write(&first, "alpha").unwrap();
        std::fs::write(&second, "beta").unwrap();

        let calls = vec![
            json!({"tool": "read", "file_path": first.to_str().unwrap()}),
            json!({"tool": "read", "file_path": second.to_str().unwrap()}),
        ];
        let (base, recorded) = batch_then_answer_server(&calls).await;
        let mut config = config;
        config.base_url = base;
        config.model = "stub-model".to_string();

        let (events, _received) = mpsc::unbounded_channel();
        let mut worker = stub_worker(config, events);
        worker.run_turn("read both").await.unwrap();

        let bodies = recorded.lock().unwrap();
        assert_eq!(
            bodies.len(),
            2,
            "one batched round trip plus the answer — not one call per read"
        );
        drop(bodies);

        // Order is the other half: an out-of-order result set makes the model
        // lose the thread, which costs more than the parallelism saves.
        let results: Vec<String> = worker
            .session
            .messages
            .iter()
            .filter_map(|m| m["content"].as_str().map(str::to_string))
            .filter(|content| content.starts_with("TOOL_RESULT:"))
            .collect();
        assert_eq!(results.len(), 2, "both reads answered: {results:?}");
        assert!(results[0].contains("alpha"), "{results:?}");
        assert!(results[1].contains("beta"), "{results:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// **The ordering guarantee stage 2 exists for.** A `cd` and a read in the
    /// same message must resolve in issue order: the read has to see the
    /// directory the `cd` left, not the one before it.
    ///
    /// Before the independence check the worker ran every read-only call first,
    /// so this read would have looked in the *original* directory and failed —
    /// a wrong answer dressed up as a missing file. `deep.txt` exists only
    /// inside `inner`, so the two outcomes cannot be confused.
    #[tokio::test]
    async fn a_cd_in_a_batch_takes_effect_before_the_read_that_follows_it() {
        let (config, dir) = temp_config();
        let inner = dir.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("deep.txt"), "deep").unwrap();

        let calls = vec![
            json!({"tool": "bash", "command": "cd inner"}),
            json!({"tool": "read", "file_path": "deep.txt"}),
        ];
        let (base, _recorded) = batch_then_answer_server(&calls).await;
        let mut config = config;
        config.base_url = base;
        config.model = "stub-model".to_string();

        let (events, _received) = mpsc::unbounded_channel();
        let mut worker = stub_worker(config, events);
        worker.run_turn("look in inner").await.unwrap();

        let results: Vec<String> = worker
            .session
            .messages
            .iter()
            .filter_map(|m| m["content"].as_str().map(str::to_string))
            .filter(|content| content.starts_with("TOOL_RESULT:"))
            .collect();
        assert_eq!(results.len(), 2, "both calls answered: {results:?}");
        assert!(
            results[1].contains("deep"),
            "the read ran after the cd, so it found the file in the new              directory: {results:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The receipt: a batch that ran one call at a time says which one, and why.
    ///
    /// Without this a dropped parallelism looks like a bug — the turn is slower
    /// and nothing explains itself. The note names the call and its cause.
    #[tokio::test]
    async fn a_serialized_call_says_why_in_the_receipt() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("plain.txt"), "alpha").unwrap();

        // A read and a bash in one message: the bash moves the working directory,
        // so the read cannot run beside it.
        let calls = vec![
            json!({"tool": "read", "file_path": "plain.txt"}),
            json!({"tool": "bash", "command": "pwd"}),
        ];
        let (base, _recorded) = batch_then_answer_server(&calls).await;
        let mut config = config;
        config.base_url = base;
        config.model = "stub-model".to_string();

        let (events, mut received) = mpsc::unbounded_channel();
        let mut worker = stub_worker(config, events);
        worker.run_turn("look around").await.unwrap();

        let mut notes = Vec::new();
        while let Ok(event) = received.try_recv() {
            if let UiEvent::Note(text) = event {
                notes.push(text);
            }
        }
        assert!(
            notes
                .iter()
                .any(|note| note.contains("ran alone") && note.contains("working directory")),
            "the receipt must name the call and its cause: {notes:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A batch beyond `MAX_BATCH` is truncated, and the overflow is *named*.
    ///
    /// An untested ceiling is a ceiling someone will delete as dead code, and a
    /// silently shrinking batch is indistinguishable from a model that emitted
    /// fewer calls than it did.
    #[tokio::test]
    async fn a_batch_beyond_the_cap_is_truncated_and_named() {
        let (config, dir) = temp_config();
        let total = fanout::MAX_BATCH + 2;
        for index in 0..total {
            std::fs::write(dir.join(format!("f{index}.txt")), "x").unwrap();
        }
        let calls: Vec<Value> = (0..total)
            .map(|index| json!({"tool": "read", "file_path": format!("f{index}.txt")}))
            .collect();
        let (base, _recorded) = batch_then_answer_server(&calls).await;
        let mut config = config;
        config.base_url = base;
        config.model = "stub-model".to_string();

        let (events, mut received) = mpsc::unbounded_channel();
        let mut worker = stub_worker(config, events);
        worker.run_turn("read them all").await.unwrap();

        let mut notes = Vec::new();
        while let Ok(event) = received.try_recv() {
            if let UiEvent::Note(text) = event {
                notes.push(text);
            }
        }
        let ran: Vec<String> = worker
            .session
            .messages
            .iter()
            .filter_map(|m| m["content"].as_str().map(str::to_string))
            .filter(|content| content.starts_with("TOOL_RESULT:"))
            .collect();
        assert_eq!(
            ran.len(),
            fanout::MAX_BATCH,
            "only the ceiling ran, not all {total}"
        );
        assert!(
            notes
                .iter()
                .any(|note| note.contains(&total.to_string()) && note.contains("tool calls")),
            "the overflow must be named, not silently dropped: {notes:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A failed call keeps its slot inside a real batch.
    ///
    /// `run_safe`'s own test proves the helper; this proves the wiring. If a
    /// failure were skipped rather than answered, every later result would shift
    /// one place left and the model would read the answer to a different call —
    /// a silent wrong answer, which is worse than a loud error.
    #[tokio::test]
    async fn a_failing_call_keeps_its_slot_inside_a_batch() {
        let (config, dir) = temp_config();
        std::fs::write(dir.join("real.txt"), "alpha").unwrap();

        let calls = vec![
            json!({"tool": "read", "file_path": "missing.txt"}),
            json!({"tool": "read", "file_path": "real.txt"}),
        ];
        let (base, _recorded) = batch_then_answer_server(&calls).await;
        let mut config = config;
        config.base_url = base;
        config.model = "stub-model".to_string();

        let (events, _received) = mpsc::unbounded_channel();
        let mut worker = stub_worker(config, events);
        worker.run_turn("read both").await.unwrap();

        let results: Vec<String> = worker
            .session
            .messages
            .iter()
            .filter_map(|m| m["content"].as_str().map(str::to_string))
            .filter(|content| content.starts_with("TOOL_RESULT:"))
            .collect();
        assert_eq!(results.len(), 2, "both calls answered: {results:?}");
        assert!(
            results[0].contains("\"ok\": false") || results[0].contains("\"ok\":false"),
            "the first call failed and said so: {results:?}"
        );
        assert!(
            results[1].contains("alpha"),
            "the second result did not shift into the first slot: {results:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A server that never stops: tool call, progress update, tool call, …
    ///
    /// The model alternates a tool round with "let me look further", so it never
    /// produces a real final answer. Every tool call reads a *different* file on
    /// purpose — identical repeats would trip `LoopGuard` and stop the turn for
    /// the wrong reason, hiding the nudge budget this test is about.
    async fn progress_forever_server(dir: &std::path::Path) -> String {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        let dir = dir.to_path_buf();
        tokio::spawn(async move {
            let mut round = 0u32;
            loop {
                let Ok((mut socket, _peer)) = listener.accept().await else {
                    return;
                };
                let _body = drain_request(&mut socket).await;
                let content = if round.is_multiple_of(2) {
                    let path = dir.join(format!("probe{round}.txt"));
                    std::fs::write(&path, "data").ok();
                    format!(
                        "<tool_call>{{\"tool\": \"read\", \"file_path\": \"{}\"}}</tool_call>",
                        path.display()
                    )
                } else {
                    "Let me look further into this.".to_string()
                };
                round += 1;
                let payload = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"choices": [{"delta": {"content": content}}]})
                );
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                );
                if socket.write_all(head.as_bytes()).await.is_err()
                    || socket.write_all(payload.as_bytes()).await.is_err()
                {
                    return;
                }
                let _ = socket.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    /// A server that emits a malformed tool block `bad_blocks` times, then
    /// answers for real.
    ///
    /// The JSON inside the tag is deliberately broken, so `has_tool_block` sees
    /// a block while extraction fails — the exact path under test. Serving five
    /// means the turn only completes if it survives past the old limit of two.
    async fn unparsable_then_answer_server(bad_blocks: usize) -> String {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let mut round = 0u32;
            loop {
                let Ok((mut socket, _peer)) = listener.accept().await else {
                    return;
                };
                let _body = drain_request(&mut socket).await;
                let content = if round < bad_blocks as u32 {
                    "<tool_call>{\"tool\": \"read\", \"file_path\": }</tool_call>".to_string()
                } else {
                    "done".to_string()
                };
                round += 1;
                let payload = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"choices": [{"delta": {"content": content}}]})
                );
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                );
                if socket.write_all(head.as_bytes()).await.is_err()
                    || socket.write_all(payload.as_bytes()).await.is_err()
                {
                    return;
                }
                let _ = socket.shutdown().await;
                if round > bad_blocks as u32 {
                    return;
                }
            }
        });
        format!("http://{addr}")
    }

    /// The nudge budget is per turn, so a model that keeps announcing progress
    /// gets nudged `MAX_MID_TASK_NUDGES` times and then has to be believed.
    ///
    /// This is an endless loop the loop guard cannot see: the guard watches tool
    /// calls, and the nudged replies carry none. When the counter reset on every
    /// tool round, this server held the turn open forever — the worker would keep
    /// asking "is the task complete?" for a task that never completed. The
    /// timeout is the assertion that matters: without the fix this test hangs
    /// instead of failing.
    #[tokio::test]
    async fn a_model_that_only_announces_progress_is_nudged_a_bounded_number_of_times() {
        let (config, dir) = temp_config();
        let base = progress_forever_server(&dir).await;

        let mut config = config;
        config.base_url = base;
        config.model = "stub-model".to_string();

        let (events, mut received) = mpsc::unbounded_channel();
        let mut worker = Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: CompactionGate::default(),
            evicted: Vec::new(),
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject: no_interjections(),
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
        };

        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            worker.run_turn("keep going"),
        )
        .await
        .expect("the turn must end: an endless progress-update loop never returns")
        .unwrap();

        // Exactly the budget spent, then the progress update stands as the answer.
        assert_eq!(
            worker.nudge_count, MAX_MID_TASK_NUDGES,
            "the nudge budget must be spent exactly once per turn"
        );

        let mut nudges = 0;
        while let Ok(event) = received.try_recv() {
            if let UiEvent::Note(note) = event
                && note.contains("requesting continuation")
            {
                nudges += 1;
            }
        }
        assert_eq!(
            nudges, MAX_MID_TASK_NUDGES,
            "the TUI must see exactly {MAX_MID_TASK_NUDGES} continuation nudges"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A malformed tool block must not end the turn: the old
    /// worker stopped at the third and discarded it over a formatting
    /// mistake.
    #[tokio::test]
    async fn an_unparsable_tool_call_does_not_end_the_turn() {
        let (config, dir) = temp_config();
        let mut config = config;
        config.base_url = unparsable_then_answer_server(5).await;
        config.model = "stub-model".to_string();
        let (events, mut received) = mpsc::unbounded_channel();
        let mut worker = stub_worker(config, events);
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            worker.run_turn("read it"),
        )
        .await
        .expect("the turn must end")
        .expect("a formatting mistake must not fail the turn");
        assert_eq!(
            worker.session.messages.last().unwrap()["content"],
            json!("done")
        );
        let mut retries = 0;
        let mut errored = false;
        while let Ok(event) = received.try_recv() {
            match event {
                UiEvent::Error(_) => errored = true,
                UiEvent::Note(note) if note.contains("requesting retry") => {
                    retries += 1;
                }
                _ => {}
            }
        }
        assert!(!errored, "the turn must not end over bad markup");
        assert_eq!(retries, 5, "every rejected block is reported to the UI");
        let escalated = worker.session.messages.iter().any(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("times now"))
        });
        assert!(escalated, "past the retry budget the note must escalate");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A worker pointed at a stub endpoint, with an empty interjection inbox.
    fn stub_worker(
        config: ravyra_infrastructure::config::Config,
        events: mpsc::UnboundedSender<UiEvent>,
    ) -> Worker {
        Worker {
            client: LlmClient::new(config.clone()),
            tools: ToolContext::new(config.clone()),
            session: init_session(&config).unwrap(),
            policy: None,
            plan_mode: false,
            compaction_gate: CompactionGate::default(),
            evicted: Vec::new(),
            token_meter: TokenMeter::new(config.token_profile),
            events,
            interject: no_interjections(),
            cancel: Arc::new(AtomicBool::new(false)),
            next_tool_id: 1,
            nudge_count: 0,
        }
    }

    /// The gauge is the gate: silent reports and unknown windows fall through
    /// to the raw reader, and a typed report with cached buckets is what the
    /// meter learns from.
    #[test]
    fn reported_tokens_fold_the_typed_report_through_the_gauge() {
        let typed = Usage {
            prompt_tokens: Some(100),
            cache_read_tokens: Some(40),
            ..Default::default()
        };
        // Typed report wins when the window is known: cached buckets added back.
        assert_eq!(
            reported_context_tokens(Some(&typed), Some(7), 1_000),
            Some(140)
        );
        // A silent report is not a calibration signal — raw reader wins.
        assert_eq!(
            reported_context_tokens(Some(&Usage::default()), Some(7), 1_000),
            Some(7)
        );
        // Unknown window (degenerate policy): no gauge, raw reader only.
        assert_eq!(reported_context_tokens(Some(&typed), Some(7), 0), Some(7));
        // Nothing typed at all: raw reader only.
        assert_eq!(reported_context_tokens(None, Some(7), 1_000), Some(7));
    }

    /// The headroom cap reserves compaction's own output budget, so prompt +
    /// reply stay inside `usable_budget` — and a room below the floor is
    /// declined rather than shipped as a truncation apology.
    #[test]
    fn output_cap_reserves_the_compaction_headroom() {
        let policy = CompactionPolicy::for_window(32_768).unwrap();
        // usable_budget = 32768 − 4096; the reply gets what is left of it.
        assert_eq!(output_cap(1_000, &policy), Some(28_672 - 1_000));
        // Nearly full: remaining room is below the floor — compaction's
        // territory, not a capped turn.
        assert_eq!(output_cap(policy.usable_budget, &policy), None);
        // An overshooting estimate saturates to zero room, never wraps.
        assert_eq!(output_cap(100_000, &policy), None);
    }
