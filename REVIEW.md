# `pixy` harness — architecture and deep code review

**Date:** 2026-12-20  
**Scope:** full source tree (`src/**/*.rs`), CLI/config, agent loop, LLM/SSE layer, tool layer, TUI/UI, compaction/session/persistence, dependency and documentation surface.  
**Method:** parallel module reviews plus targeted cross-checks of call sites and contracts. As written, no source behavior was changed; this document was the only addition. Source changes since then are recorded in *Remediation status*.

**Status:** all three P0 blockers (B1–B3) are **fixed and covered by regression tests**. M1–M12 are fixed too, as are m1–m7; m8–m16 remain open. See *Remediation status* below.

## Validation baseline

| Check | Result |
|---|---|
| `cargo test` | `470 passed; 0 failed; 4 ignored` (474 tests total) |
| `cargo clippy --all-targets` | clean |
| `cargo fmt --all -- --check` | clean |
| Rust source size | `33,669` lines across `src/**/*.rs` |

*These are the counts as of the original review. Current counts are in* Remediation status.

| `git status --short` before this review | clean |

A clean test/lint run is a good baseline, but the blockers below were behavioral and integration-level: they were not covered by the inline suite at the time of the review. That is no longer true for B1–B3 — each now has named regression tests.

---

## Remediation status

The three P0 blockers are fixed in place, every major issue (M1–M12) is closed, and the minor cluster is being worked from the top: m1–m4 are done, m5–m16 remain.

| Check | Result after remediation |
|---|---|
| `cargo test` | `546 passed; 0 failed; 4 ignored` (550 tests total) |
| `cargo clippy --all-targets` | clean |
| `cargo fmt --check` | clean |

| Blocker | Status | Regression tests |
|---|---|---|
| B1 — attachment span panic / swallowed prose | **Fixed** | 5 added |
| B2 — Esc does not cancel an in-flight turn | **Fixed** | 2 added |
| B3 — Tor bootstrap failure aborts startup | **Fixed** | 5 added |

| Major | Status | Regression tests |
|---|---|---|
| M1 — session restore leaks jobs and the SOCKS relay | **Fixed** | 1 added |
| M2 — streamed UTF-8 decoded per arbitrary chunk | **Fixed** | 3 added |
| M3 — user message lost when image validation fails | **Fixed** | 1 added |
| M4 — vision probe borrows capability from an unrelated model | **Fixed** | 2 added |
| M5 — full-output pruning deletes fresh truncation-recovery files | **Fixed** | 1 added |
| M6 — workdir confinement bypassed via an existing symlinked parent | **Fixed** | 1 added |
| M7 — background-job output read into memory without a cap | **Fixed** | 1 added |
| M8 — compaction is not checkpointed | **Fixed** | 3 added |
| M9 — source-of-truth documentation has drifted materially | **Fixed** | n/a |
| M10 — thinking mode sends three nonstandard fields at once | **Fixed** | 3 added |
| M11 — context token accounting is calibrated to one server/model | **Fixed** | 3 added |
| M12 — two HTTP/TLS stacks coexist | **Fixed** | 2 added |

| Minor | Status | Regression tests |
|---|---|---|
| m1 — unbounded error-body read | **Fixed** | 3 added |
| m2 — worker diagnostics write into the alternate screen | **Fixed** | n/a (wiring) |
| m3 — explicit CLI defaults cannot override `models.yaml` | **Fixed** | 1 added |
| m4 — loop-cycle labels are always `"?"` | **Fixed** | 1 added |

Verified end to end on the built binary: `pixy --no-internet "hi"` starts in Offline Mode with no probe and no Tor bootstrap, and still answers. `--no-internet=true` and `PIXY_OFFLINE=true` behave identically.

---

## Executive summary

The harness is architecturally coherent: one worker owns the session/tools/model client, the TUI communicates through channels, tools follow a deliberate ergonomics contract, sessions are append-only, and compaction is archive-first with a no-progress gate. The test suite and lint/fmt state are healthy.

Three blockers undermined core user-facing guarantees. **All three are now fixed**, each with regression tests:

1. **Multi-image attachment parsing could panic the worker** and silently dropped prose before a single marker. — *fixed*
2. **Esc did not actually cancel an in-flight turn**; it only changed the UI locally while the stream and side-effectful tools kept running. — *fixed*
3. **A successful internet probe followed by failed Tor bootstrap aborted the entire binary**, even for users who never call `internet`. — *fixed*

Resource cleanup on session restore, UTF-8-safe SSE decoding, durable user messages on image errors, capability-probe consistency, path-confinement hardening, bounded background-job output and documentation sync are all fixed. The three architectural items — compaction checkpointing, portable token accounting and the duplicated HTTP policy — are closed too. In the minor cluster, m1 (a stalled error body could hang a turn), m2 (worker diagnostics corrupting frames), m3 (an explicit CLI endpoint losing to `models.yaml`) and m4 (loop-cycle labels rendering as `"?"`) are fixed; m5–m16 remain: localized correctness, observability and maintainability defects with straightforward fixes.

---

## How the harness works

### Main architecture

```mermaid
flowchart TD
  CLI["CLI + env<br/>main.rs → Config"] --> RUN["agent::run<br/>startup"]

  RUN --> NET{"internet_available()?"}
  NET -- yes --> TOR["bootstrap Arti Tor<br/>ToolContext owns client"]
  NET -- no --> OFF["Offline Mode<br/>internet tool disabled"]

  TOR --> MODE{"initial_message?"}
  OFF --> MODE

  MODE -- one-shot --> ONE["one_shot()<br/>context/vision probes<br/>buffered conversation_loop"]
  MODE -- TUI --> TUIINIT["tui::run_tui<br/>raw + alternate screen<br/>panic hook restores terminal"]

  TUIINIT --> EV["event_loop<br/>fetch context + vision<br/>spawn worker + App + channels"]
  EV --> APP["App state<br/>transcript, tool cards, input,<br/>slash palette, queue"]
  EV --> WORKER["agent::worker<br/>owns Session, ToolContext, LlmClient"]

  APP -- "WorkerCommand" --> WORKER
  WORKER -- "UiEvent" --> APP

  ONE --> LOOP["Turn loop"]
  WORKER --> LOOP

  LOOP --> COMP["compaction check<br/>archive → tombstone → summarize → tail"]
  COMP --> LLM["LlmClient.chat_stream<br/>SSE, reasoning tags, tool-block parser"]
  LLM --> TOOL{"tool block?"}

  TOOL -- yes --> DISPATCH["tools::dispatch<br/>read/write/edit/bash/jobs/remember/<br/>internet/draw_picture/view_image"]
  DISPATCH --> CTX["ToolContext<br/>read-state, cwd, jobs,<br/>cancel flag, Tor client"]
  CTX --> FILES["workdir files<br/>sessions/memory/settings/persona/models"]
  CTX --> NETTOOL["Tor / SOCKS<br/>search/fetch/download"]
  DISPATCH --> RESULT["TOOL_RESULT user message<br/>LoopGuard checks repetition"]
  RESULT --> LOOP

  TOOL -- no --> VIS["visible reply<br/>stdout or streamed UiEvent::Delta"]
  VIS --> SESS["append-only JSONL session"]
  COMP --> ARCHIVE["compaction-*.jsonl<br/>+ compactions.jsonl"]
```

### Data flow in one turn

```mermaid
sequenceDiagram
  participant U as User / TUI
  participant A as App
  participant W as Worker
  participant L as LlmClient
  participant T as Tools
  participant S as Session

  U->>A: Enter message
  A->>W: WorkerCommand::Message(text)
  W->>S: append user turn
  W->>W: compaction check (hysteresis + gate)
  W->>L: chat_stream(messages, cancel)
  L-->>W: deltas → UiEvent::Delta / AssistantTurn

  alt assistant emitted a tool block
    W->>T: dispatch(tool call, ToolContext)
    T-->>W: JSON result (+ optional image payload)
    W->>S: append TOOL_RESULT as user message
    W->>W: LoopGuard verdict
    W->>L: next model round
  else final answer
    W->>S: append assistant turn (thinking stripped)
    W-->>A: UiEvent::TurnDone
  end
```

**Note:** the `Cancel` arrow used to be broken end-to-end (Blocker B2). It is wired now: `InputAction::Cancel` sets the shared `AtomicBool` directly, which is what `chat_stream` races.

### Key invariants worth preserving

- **Single writer:** the worker task owns `Session`, `ToolContext`, and `LlmClient`; the UI never mutates them directly.
- **Append-only truth:** session JSONL is crash-safe; compaction changes the in-memory working context, not the archive on disk.
- **Text tool protocol:** tools are ```tool JSON blocks in assistant text, not OpenAI native function calls; exactly one call per assistant message is executed.
- **Fail-closed tool guards:** empty paths, ambiguous edits, unseen files and capability mismatches fail with a remedy instead of guessing.
- **Capability gating:** `view_image` is advertised only to models resolved as image-capable.
- **Memory as data:** stored facts are fenced as `<untrusted_memory>` and explicitly labelled non-instructional.

---

## Strengths

- **Clean concurrency boundary.** `tui.rs` and `agent.rs` communicate exclusively via `WorkerCommand`/`UiEvent`; shutdown is bounded and the panic hook restores the terminal.
- **Strong tool ergonomics.** The `read`/`write`/`edit`/`bash`/`jobs` contracts largely implement the documented P1–P8 principles: familiar gutters, bounded observations, receipts, read-before-mutation, fail-closed uniqueness, and actionable errors.
- **Robust tool-call parsing.** Fenced blocks, tag wrappers, balanced-JSON scanning, embedded-fence tolerance, raw-control-character repair, and streaming salvage are well tested.
- **Compaction safety.** Archive-first mutation, hysteresis, tombstoning, contract-verified summaries, sticky carry-forward, fallback, journal, and a gate that closes when compaction cannot make progress.
- **Prompt-injection hygiene.** Durable memory is injected as untrusted data, not instructions.
- **Vision discipline.** One `resolve_image_support` rule, probes before session seeding, conditional schema advertisement, and a test guarding seed order.
- **Good lifecycle hygiene on the normal path.** Explicit shutdown reaps jobs and closes Tor; one-shot mode reaps even on error.
- **Healthy engineering baseline.** 550 tests, clean clippy, clean rustfmt, inline tests next to the code they cover.

---

## Severity model

- **Blocker:** breaks a core guarantee, crashes the process/task, or makes the harness unusable in a plausible normal setup.
- **Major:** data loss/corruption, resource leak, security boundary weakness, significant cost/performance issue, or materially wrong external contract.
- **Minor:** localized correctness, observability, compatibility, or maintainability defect with a straightforward workaround or small fix.

---

## Blockers

### B1 — Two `@image` markers on one line panic the agent worker

**Status: FIXED.**

Marker spans now record their own `[at, at + 1 + consumed]` offsets instead of sharing `line_start`, so the second slice can no longer invert and panic the worker. `remaining` counts as prose only when it contains an alphanumeric, so `compare a.png and @b.png` keeps the user's wording instead of being replaced by the generic attachment prompt. `longest_image_span` stops at the first `@`.

Two further defects surfaced while writing the required tests, and both are fixed:

- **Duplicate candidate for a single file.** `(@shot.png)` produced two candidates: the bare-token pass tested whether the *whole token* sat inside a claimed span, so the overlapping cleaned span slipped through. It now tests overlap on the cleaned span.
- **Trailing prose punctuation.** `(@shot.png)` and a sentence-final `logo.png.` failed the extension check and resolved to nothing. `trim_path_punct` strips trailing punctuation from both the marker path and the longest image span.

**Tests:** `two_image_markers_on_one_line_do_not_panic_and_preserve_prose`, `prose_before_a_marker_is_not_swallowed`, `marker_adjacent_to_punctuation_claims_only_the_path`, `cjk_and_emoji_before_a_marker_keep_byte_offsets`, `marker_path_stops_at_the_next_marker`.

**Evidence:** `src/agent.rs:1321-1333`, `src/agent.rs:1344-1360`, `src/agent.rs:1415-1432`, `src/agent.rs:1527-1530`; worker panic path via `src/tui.rs:182` and `src/tui.rs:414-422`.

`parse_user_attachments()` records each claimed marker span as `[line_start, marker_end]` instead of `[at, marker_end]`:

```rust
claimed.push((line_start, line_start + at + 1 + consumed));
```

With two image markers on the same line this creates two spans with the same start and different ends. After sorting, the second slice becomes `text[end1..line_start]` — start greater than end — which panics. The worker task dies, the event channel disconnects, and the TUI reports `WORKER_DEAD`.

The same root cause causes quieter corruption with one marker: prose before the marker is swallowed, so `compare a.png and @b.png` loses `compare a.png and` and is replaced by the generic attachment prompt.

**Fix:** use `claimed.push((at, at + 1 + consumed))`; defensively merge/skip overlapping spans when building `remaining`; make `longest_image_span` stop at the first `@`.

**Required regression tests:** two markers on one line; prose before a marker; marker adjacent to punctuation; CJK/emoji before a marker.

---

### B2 — Esc does not cancel an in-flight turn

**Status: FIXED.**

`InputAction::Cancel` now calls `request_cancel()`, which sets the shared `AtomicBool` **before** queueing `WorkerCommand::Cancel`. That flag is exactly what the `chat_stream` cancel watcher and the pre-mutation guard race, so Esc during a stalled stream wakes it immediately instead of waiting out the 300 s idle timeout, and `bash`/`write`/`edit` no longer execute after the user pressed Esc. The flag is reset by `reset_cancel()` when a new message starts, and `ToolContext` shares the same instance, so in-flight children are still killed.

**Tests:** `esc_sets_shared_cancel_during_stream_and_before_mutation`, `esc_on_dead_worker_flags_death_and_sets_cancel`.

**Evidence:** `src/tui.rs:178-190`, `src/tui.rs:308-315`, `src/tui.rs:374`, `src/agent.rs:231-244`, `src/agent.rs:317`, `src/agent.rs:419-421`, `src/agent.rs:638-644`, `src/ui/app.rs:1176-1209`, `src/llm.rs:192-199`.

The TUI owns an `Arc<AtomicBool>` and passes it to the worker, but the Esc path only sends `WorkerCommand::Cancel`. The worker is a single task: while `run_turn()` awaits the stream or a tool, it is not polling `commands.recv()`, so the cancel command is not processed until the turn finishes. The flag is set directly only by quit (`shutdown_worker`) and by `WorkerCommand::Cancel` inside the same blocked loop.

Consequences:

- `chat_stream`’s cancel watcher never wakes on Esc; only the 300 s idle timeout is a backstop.
- The “Esc before mutation” guard in `agent.rs` can never fire in time; `bash`, `write`, and `edit` still execute after the user pressed Esc.
- `App::stop_now()` shows “session stopped” locally while the model and tools keep running.

This breaks the documented interrupt contract and can surprise users with post-cancel side effects.

**Fix:** set the shared cancel flag directly in `InputAction::Cancel` in `tui.rs`, or race `run_turn()` against `commands.recv()` with `tokio::select!`. Reset the flag only when starting a new message after the previous turn has actually ended. Ensure `ToolContext` sees the same flag so in-flight children are killed.

**Required regression tests:** Esc during a stalled stream; Esc immediately before a `write`; Esc during a background tool; new message after cancel resets the flag.

---

### B3 — Tor bootstrap failure aborts startup despite a working network

**Status: FIXED.**

`agent::run()` now calls `setup_internet()`, which folds the reachability probe and the bootstrap result into one pure decision function, `classify_internet_start()`. A bootstrap failure degrades to Offline Mode carrying the real cause instead of aborting the binary — the harness, the file tools and local-model chat all keep working. `--no-internet` / `PIXY_OFFLINE` skips the probe and Tor entirely.

Also done: `OFFLINE_NO_CONNECTION` is a shared constant so the startup log and the side panel cannot drift apart; `offline_reason()` derives the cause instead of hardcoding "no internet connection"; the `internet` and `video` remedies now name the actual cause.

Getting the flag to parse took two attempts — `--no-internet` initially swallowed the following message argument, so `require_equals = true` makes the bare flag non-greedy while `--no-internet=true` and `PIXY_OFFLINE=true` still work.

**Tests:** `tor_bootstrap_failure_degrades_to_offline_mode`, `a_successful_bootstrap_leaves_internet_ready`, `no_reachability_is_offline_mode`, `the_offline_override_skips_the_probe_and_reports_itself`, `tor_client_reports_a_bootstrap_failure_with_its_reason`.

**Evidence:** `src/agent.rs:49-67`, `src/tools/internet/tor.rs:31`, `src/tools/internet/connectivity.rs`.

`agent::run()` probes general reachability with short TCP connects. If that probe succeeds, it immediately `await?s` `tor::bootstrap(...)`; any failure aborts startup before one-shot or TUI mode branches. Many corporate, university, and captive networks allow ordinary TCP/HTTPS but block Tor directory/relay traffic.

The user gets no harness at all — not even offline file editing or local-model chat — and no override short of changing code or network conditions.

**Fix:** make Tor lazy on first `internet` call, or degrade to Offline Mode with a visible note when bootstrap fails. Add an explicit `--no-internet` / `PIXY_OFFLINE=1` override as a minimum escape hatch.

**Required regression tests:** reachable-network + bootstrap-failure path continues in Offline Mode; one-shot and TUI both start; `internet` calls fail with the reconnect/restart remedy.

---

## Major issues

### M1 — Session restore leaks background jobs and the SOCKS relay

**Status: FIXED.** `ToolContext::release_session()` reaps every background job and stops the relay while leaving the agent-owned pieces (Tor client, cancel flag, drawing store) intact. `restore_session()` calls it before replacing the context, so repeated `/sessions` switches no longer accumulate reparented jobs or orphaned loopback listeners. `stop_relay()` is now a named method shared by `shutdown()` and `release_session()`, keeping the "relay stops before the client it relays through" ordering in one place.

**Test:** `restoring_session_reaps_jobs_and_stops_relay`.

**Evidence:** `src/agent.rs:452-467`, `src/tools/mod.rs:221-252`, `src/tools/internet/socks.rs:61-86`.

`restore_session()` takes the Tor client, then replaces the entire `ToolContext` with a new one. It intentionally keeps Tor and the cancel flag, but it never calls `shutdown_jobs()` or stops `tor_proxy`. Dropping a `tokio::process::Child` does not kill the process, and the relay handle has no `Drop` implementation.

Repeated `/sessions` restores can therefore leave background jobs reparented to init and orphaned loopback SOCKS listeners/ports. Read-state/cwd reset is intended; process and listener cleanup is not.

**Fix:** before replacing the context, call `shutdown_jobs()` and stop the proxy, or move the retained pieces out and call `shutdown()` on the old context. Consider `impl Drop for ToolContext` as a final safety net.

---

### M2 — Streamed UTF-8 is decoded per arbitrary chunk

**Status: FIXED.** `chat_stream` buffers raw bytes in a `Vec<u8>` and decodes only complete lines through `take_complete_lines()`. Newlines are ASCII, so a multi-byte character can never straddle a *line* boundary — the corruption came from decoding at *chunk* boundaries. The tail after EOF is still lossy-decoded, so a server that closes without a final newline keeps its last chunk.

**Tests:** `sse_chunk_split_multibyte_character_is_not_corrupted`, `take_complete_lines_holds_a_partial_line_back`, `take_complete_lines_reassembles_a_one_byte_at_a_time_stream`.

**Evidence:** `src/llm.rs:187-228`, `src/llm.rs:242-266`.

`bytes_stream()` yields arbitrary HTTP frame chunks. Each chunk is independently passed through `String::from_utf8_lossy`. If a multi-byte character straddles a boundary, both halves become U+FFFD. The corruption enters `full`, streamed `UiEvent::Delta`s, the persisted transcript, and potentially tool arguments such as `write` content.

This is especially likely with the persona’s `♡`/`♥`, CJK locales, emoji, and box-drawing characters.

**Fix:** accumulate raw bytes in `Vec<u8>`; decode only complete lines with an incremental UTF-8 decoder; carry trailing incomplete bytes into the next iteration. Test with forcibly split multibyte sequences.

---

### M3 — User message is lost when image validation fails

**Status: FIXED.** Both early-return paths in `run_turn()` now persist the user's prose as a plain-text turn with an explicit `[attachment not sent: <cause>]` note before returning, so the durable transcript matches what the TUI showed and the model sees the request on the next turn. `persist_attachment_error()` is the single place that builds that record.

**Test:** `image_validation_failure_still_persists_user_text`.

**Evidence:** `src/agent.rs:429-462`, `src/agent.rs:1517-1548`.

If images are attached but the model is not image-capable, or if `build_user_message()` fails (too many images, >8 MB, invalid payload), `run_turn()` emits an error and returns `Ok(())` before `session.push_message()`. The TUI already displayed the user text, so UI and durable transcript diverge; the model never sees the request, and `/sessions` restore loses it.

**Fix:** persist a plain-text user message with an explicit attachment-error note before returning, or return `Err` so the UI does not mark the turn cleanly done.

---

### M4 — Vision probe borrows capability from an unrelated model

**Status: FIXED.** `parse_model_supports_images()` now resolves the configured id only, with the same single-advertised-model exception `parse_context_window()` uses. An absent id returns `None`, so `resolve_image_support()` falls back to its conservative default instead of advertising `view_image` to a text-only endpoint. `VisionMode::On/Off` remains the explicit override.

**Tests:** `vision_probe_does_not_borrow_first_model_capability`, `vision_probe_accepts_the_only_advertised_model`.

**Evidence:** `src/llm.rs:267-272`, `src/llm.rs:354-360`, `src/tui.rs:162-172`, `src/agent.rs:79-86`.

`parse_context_window()` deliberately refuses to borrow from an unrelated model unless exactly one model is advertised. `parse_model_supports_images()` instead falls back to `data.first()` for any missing configured id. A typo or stale alias can therefore mark a text-only endpoint as image-capable, advertise `view_image`, and send image payloads that the server rejects.

**Fix:** return `None` when the configured id is absent, or mirror the single-entry exception only. Keep `VisionMode::On/Off` as the explicit override path.

---

### M5 — Full-output pruning deletes fresh truncation-recovery files

**Status: FIXED.** Age is now `SystemTime::now() - mtime` (`full_output_age()`), compared against `TTL + FULL_OUTPUT_GRACE_SECS` (60 s). An unreadable or future mtime returns `None` and the file is kept, never deleted. The sweep is split into `prune_full_output_files_in(dir)` so the retention rule is testable without touching the real temp dir.

**Test:** `fresh_full_output_file_survives_pruning` — a fresh file and a file inside the grace window both survive, a file past TTL + grace is swept, and unrelated names are out of scope.

**Evidence:** `src/tools/bash.rs:264-292`, `src/tools/bash.rs:190-201`.

`prune_full_output_files()` computes “age” as `mtime.duration_since(UNIX_EPOCH)`, which for any real file is decades, then deletes when `age > cutoff`. Every matching `pixy-full-*.out` is deleted on the next bash invocation, including one just written for the previous truncated command.

That file is the advertised remedy for bounded output. The model is told to read the full output at a path that is already gone.

**Fix:** compare `SystemTime::now().duration_since(mtime)` against the cutoff, add a short grace window, and add a test that a freshly created file survives pruning while an old one is removed.

---

### M6 — Workdir confinement can be bypassed through an existing symlinked parent

**Status: FIXED.** When full canonicalization fails, `resolve_through_ancestors()` canonicalizes the longest existing ancestor (`longest_existing_ancestor()`), verifies *that* is inside the workdir, then re-joins the not-yet-created tail and re-checks. `workdir/link/new.txt` with `link -> /outside` now resolves to `/outside/new.txt` and fails closed. Lexical normalization stays as defense in depth; every refusal branch shares `confinement_error()` so the remedy cannot drift.

**Test:** `symlinked_parent_with_missing_leaf_is_rejected` — the escape is refused, nothing is created through the symlink, and a genuinely new file under a real directory still resolves.

**Evidence:** `src/tools/mod.rs:187-200`, `src/tools/mod.rs:283-307`.

`confine_to_workdir()` canonicalizes only when the whole path exists. For a non-existent target such as `workdir/link/new.txt`, where `workdir/link -> /outside` already exists, full canonicalization fails; the lexical fallback sees a path under the workdir and accepts it. The subsequent `write`/`edit`/`read` follows the symlink and operates on `/outside/new.txt`.

The file tools are documented as confined to the workdir; `bash` is the sanctioned escape hatch. This is a confinement violation with both disclosure and mutation impact.

**Fix:** when full canonicalization fails, canonicalize the longest existing ancestor, verify that ancestor is inside the workdir, then re-join the remaining tail and re-check. Keep lexical `..` normalization as defense in depth.

---

### M7 — Background-job output is read into memory without a cap

**Status: FIXED.** `tail_output()` now goes through `read_bounded_output()` — the same 8 MiB ceiling the foreground bash path uses — instead of `read_to_string()`. It returns a `JobOutput { text, capped, total_bytes }`, and both `list` and `poll` report `output_capped` and `output_total_bytes` so a cut observation is visible rather than looking complete. The cap marker is *prepended* to the windowed text: a huge output usually still has more than `OUTPUT_TAIL_LINES` lines, so the byte reader's mid-file marker would be windowed away and the tail would silently stand in for gigabytes. Invalid UTF-8 is replaced by that reader instead of collapsing to an empty string via `unwrap_or_default()`.

**Test:** `jobs_poll_uses_bounded_output` — a 12 MiB single-line file yields a bounded observation that reports itself capped and names the ceiling.

**Evidence:** `src/tools/jobs.rs:107-155`, `src/tools/mod.rs:400-439`.

**Original finding:**

**Evidence:** `src/tools/jobs.rs:30-116`, `src/tools/mod.rs:314-369`.

Foreground bash output uses `read_bounded_output()` with an 8 MiB ceiling. `jobs list/poll` instead calls `read_to_string()` on the whole output file. A background `yes`, log generator, or recursive `find` can produce gigabytes; one poll can OOM the harness. Non-UTF-8 output also becomes an empty string via `unwrap_or_default()`.

**Fix:** reuse the bounded reader (or add a tail-aware bounded reader) with lossy UTF-8 decode and an explicit “capped / total bytes” marker. — *done*

---

### M8 — Compaction is not checkpointed, so restore re-pays for it

**Evidence:** `src/compaction.rs:798-925`, `src/session.rs:1-8`, `src/agent.rs:382-416`.

Compaction rewrites only the in-memory `Vec<Value>`. The session file keeps the full pre-compaction history; the injected `[CONTEXT SUMMARY]` message is not appended. On `/sessions` restore the worker loads the full transcript, re-seeds the system prompt, and resets `CompactionGate`, so the first turn runs the summarizer again. The UI also replays the old uncompacted transcript.

This is intentional for crash-safety and audit, but it turns every restore of a long session into a paid summarization round and makes the visible transcript disagree with the actual request payload.

**Fix:** persist a compaction checkpoint (summary + tail boundary + archive pointer) and replay it on restore, while retaining the append-only raw log for audit. Alternatively, append the compacted working context as a derived record and have restore prefer the latest checkpoint. — *done*

**Status: FIXED.** Compaction now appends a `compaction_checkpoint` record to the session transcript carrying the compacted working context (`session::append_checkpoint`, called from `compact_session`). `Session::load` replays from the latest checkpoint: everything before it is superseded, messages after it stay live. The append-only raw log is untouched, so the pre-compaction history is still on disk for audit; the checkpoint is excluded from the picker's message count and preview. Covered by `compaction_checkpoints_the_compacted_context_into_the_transcript`, `load_replays_the_latest_checkpoint_instead_of_the_superseded_history` and `checkpoint_records_do_not_inflate_the_picker_count`.

---

### M9 — Source-of-truth documentation has drifted materially

**Status: FIXED.** Every stale claim listed below is corrected: the test and line counts now match the code (492 tests, ~34,500 lines), `chars/4` is replaced by the calibrated `ClassWeights` heuristic with its calibration target stated, the SSE/reasoning gotcha describes what `llm.rs` actually does, the tool-round claim states both halves (no round cap, `LoopGuard` stops no-progress cycles), and the README tool list plus security note now cover `internet`, `draw_picture`, `view_image`, the `git push` exception and the real Esc semantics. `AGENTS.md` also gained a recount snippet, because a number in prose is a number that rots.

**Evidence:** `AGENTS.md:31`, `AGENTS.md:149`, `AGENTS.md:152`, `AGENTS.md:175`, `AGENTS.md:192`, `AGENTS.md:560-561`, `AGENTS.md:629`; `README.md:27-29`, `README.md:66`.

Stale or contradictory claims include:

- “342 inline unit tests” and “98 tests” — actual count is 474.
- “~7200 lines of Rust” — actual is 33,669.
- “chars/4 token estimate” — implementation uses calibrated per-character-class weights.
- “no reasoning-token or native-tool-delta handling exists yet” — reasoning fields are parsed and synthesized into `<thinking>` blocks.
- “no artificial tool-round limit” — true in the narrow sense, but `LoopGuard` warns and stops repeated no-progress cycles.
- `README` tool list omits `internet`, `draw_picture`, and `view_image`; its security note omits the “internet only via `internet`, except `git push`” policy.

Because `AGENTS.md` is the contract future agents read, drift here can cause incorrect changes.

**Fix:** generate counts from CI or a small script, and treat documentation sync as part of each capability change. Update the README tool list, security model, and cancellation semantics. — *done; the recount snippet is the interim version of the CI check*

**Original finding:**

---

### M10 — Thinking mode sends three nonstandard request fields at once

**Evidence:** `src/llm.rs:252-264`, `src/models.rs:125-135`.

For any non-`Off` thinking mode, `apply_thinking_mode()` sets `reasoning_effort`, nested `reasoning.effort`, and `chat_template_kwargs.enable_thinking` simultaneously. The comment says this avoids breaking servers that reject unknown parameters, but sending three vendor-specific shapes does the opposite for strict OpenAI-compatible servers.

**Fix:** make the request shape configurable per backend profile (OpenAI-style, llama.cpp-style, vLLM-style), or send one field at a time with a retry/fallback. Add a test with a strict server stub that rejects unknown keys. — *done*

**Status: FIXED.** `models::ThinkingStyle` (`none` | `openai` | `nested` | `chat_template`) selects exactly one request shape, persisted as `thinking_style` in `models.yaml` and set from the `/model` dialog's `thinking style` field or `/model style …`. `apply_thinking_mode()` now matches on the style and sends a single field; the default `none` sends no reasoning parameter at all, which is the only shape every OpenAI-compatible server accepts. Covered by `thinking_mode_sends_exactly_one_backend_shape`, `the_default_thinking_style_sends_no_reasoning_field` and `each_style_carries_the_selected_effort`.

---

### M11 — Context token accounting is calibrated to one server/model

**Evidence:** `src/compaction.rs:15-61`, `src/compaction.rs:148-160`.

`ClassWeights` are explicitly “measured against the live server’s own `usage.prompt_tokens`” with roughly 10% margin. The harness otherwise accepts any OpenAI-compatible endpoint. A different tokenizer can under-count and overflow the real window, or over-count and compact far too early. Image token constants are likewise back-solved from one observed 131k overflow.

**Fix:** use server-reported usage when available, expose model-specific calibration profiles, or integrate a real tokenizer where feasible. Keep the heuristic as fallback and document its calibration target. — *done*

**Status: FIXED.** Three parts, because one of them alone would not have been honest:

1. **Server-reported usage is now the primary signal.** `LlmClient` parses `usage.prompt_tokens` off the SSE stream (top-level *and* nested under the choice, since the field name differs across the ecosystem — `prompt_tokens`, `input_tokens`, `prompt_eval_count`, `prompt_eval_length`, `input_token_count` all recognised) and carries it on `AssistantTurn.prompt_tokens`. A usage-only chunk with no content delta is read by its own parser, so it is not mistaken for "nothing arrived" and dropped.
2. **`TokenCalibration` learns the correction.** The worker pairs its estimate with the server's count via `TokenMeter::observe` and applies the learned ratio to every later estimate. Deliberately **asymmetric**: an under-count is corrected in full (that is the failure that overflows the window and gets the request rejected), an over-count only half-way (chasing downward corrections aggressively is how a harness starts under-counting on the next, differently-shaped request). Moving average, two samples before it moves at all, clamped to 0.5×–4×, and a ±5% noise band is treated as "already right" rather than stored as drift. This also folds in what a per-character heuristic can never see: image tiles, chat-template overhead and tokenizer quirks become one measured number instead of a guess.
3. **The heuristic is the documented fallback, with a profile knob.** `models::TokenProfile` (`generic` | `conservative`) is persisted as `token_profile` in `models.yaml` (`#[serde(default)]`, so existing files load unchanged) and set from the `/model` dialog's `tokenizer` field. `conservative` prices every class 25% above `generic` for an endpoint whose tokenizer is unknown — derived from `GENERIC` by a test rather than hand-fitted, so the two tables cannot drift. The calibration target is stated in the module docs: **one** OpenAI-compatible server serving a Qwen-family MoE model, which is exactly why calibration exists.

The meter is reset on a model switch (`Worker::apply_model_config`): a correction measured against the wrong tokenizer is worse than no correction at all. The trigger, the exhaustion check and the UI meter all price off the same corrected number, so they cannot disagree. The compaction inputs were also bundled into a `CompactionCheck` struct, which replaced an 8-argument function.

**Tests:** `token_meter_prices_with_its_configured_profile`, `token_meter_without_calibration_matches_the_plain_count`, `token_meter_follows_the_servers_reported_count`, `model_dialog_round_trips_the_tokenizer_profile`, plus the `tokens.rs` suite (`under_counting_is_corrected_upward`, `over_counting_is_corrected_only_half_way`, `a_report_inside_the_noise_band_does_not_move_the_count`, `the_correction_is_clamped_to_a_sane_band`, `zero_estimates_and_zero_reports_are_ignored`, `the_corrected_count_rounds_up`, `the_conservative_weights_are_the_generic_ones_scaled_up`, `every_spelling_of_prompt_tokens_is_recognised`, `a_usage_object_nested_under_the_choice_is_found`).

---

### M12 — Two HTTP/TLS stacks coexist

**Evidence:** `Cargo.toml:13`, `Cargo.toml:23-28`, `src/llm.rs`, `src/tools/internet/http.rs`, `src/tools/internet/tor.rs`.

`reqwest` handles `/models` and `/chat/completions`; the `internet` tool hand-rolls HTTP/1.1 over Tor `DataStream`s using `tokio-rustls`/`rustls`. Some duplication is unavoidable because Arti streams are not reqwest transports, but the harness now maintains two sets of headers, redirects, timeouts, body limits, TLS trust decisions, and error shapes.

**Fix:** keep Arti for circuit isolation but funnel ordinary HTTPS through one client abstraction where possible; at minimum centralize timeout/error/body-limit policy so the two stacks cannot drift. — *done*

**Status: FIXED.** The policy is centralized in a new `src/net.rs` and the duplication that remains is the duplication that *has* to remain. Both stacks now read one number for: the redirect budget (`MAX_REDIRECTS`), the response-head cap (`MAX_HEAD_BYTES`), the zip-bomb rule (`compressed_body_limit` + `GZIP_RAW_MULTIPLIER`), the connect/header/stream-idle/metadata timeouts, and the error-body cap. `is_redirect`, `is_endpoint_failure` and `classify_status` are shared, and `StatusVerdict` (`Success` | `Endpoint` | `Refused`) replaces the two private, differently-named predicates (`is_exit_failure` in the Tor stack, an inline `status >= 400` in the model client) that used to encode the same distinction twice.

The two transports stay separate on purpose, and that is now documented rather than accidental: an Arti `DataStream` is not a reqwest transport, so they cannot share a client. The TLS trust decisions stay separate too — the model endpoint is usually plain HTTP to a local server while `internet` verifies against the Mozilla root set through Tor. That difference is the *reason* for two stacks, not an oversight to paper over. A test pins the shared redirect budget so the two cannot silently diverge again.

**Tests:** `the_shared_redirect_budget_is_one_number`, `the_status_verdicts_split_below_400_from_endpoint_from_refused`, `only_an_endpoint_failure_is_worth_retrying`, `redirects_and_endpoint_failures_are_disjoint`, `the_compressed_body_cap_is_the_decoded_cap_times_the_multiplier`, `the_timeouts_are_ordered_from_connect_to_stream_silence`.

---

## Minor issues

- **m1 — Unbounded error-body read.** `src/llm.rs:167-185`: the header timeout covers `.send()` but `response.text().await` has no timeout or cancel watcher. A server that returns an error status and stalls its body hangs the turn. Wrap the body read in a timeout and race it with cancel.

  **Status: FIXED.** `bounded_error_text()` replaces the `response.text().await` on both error paths (`chat_stream` and `fetch_models`). The body is read chunk by chunk off `bytes_stream()`, so the cap is applied *while* reading rather than after — the old order let a 500 MB error page enter memory whole before being truncated. The read races two things: the cancel flag (this path had none at all before, so a wedged body swallowed the turn and Esc could not break out) and `STREAM_IDLE_TIMEOUT` of silence. What arrived before Esc or the timeout is kept, because a broken body is still a diagnosis; the truncation marker is cut on a character boundary, which a long German or CJK error page would otherwise split. `fetch_models` now takes the cancel flag so the startup probe cannot outlive Esc either.

  **Tests:** `stalled_error_body_stops_at_the_cap_instead_of_hanging`, `cancel_breaks_out_of_a_stalled_error_body`, `fetch_models_reports_a_stalled_error_body` — the first two drive a stub server that answers 500, sends its body and then stalls for 60 s. The cap test returns in well under a second, which is what proves the *cap* ended the read rather than the 300 s idle bound firing behind it.

- **m2 — Worker diagnostics write into the alternate screen.** `src/agent.rs:872`, `src/agent.rs:895`, `src/compaction.rs:923`, `src/models.rs:74`, `src/ui/kitty.rs:254`, `src/tools/internet/socks.rs:171,350`, `src/tools/internet/mod.rs:247`. Some occur before TUI init, but compaction/model/graphic warnings occur inside raw mode and corrupt frames. Send `UiEvent::Note`/`Error` or buffer startup messages until after restore.

  **Status: FIXED.** A new `src/notify.rs` holds one sink: a `OnceLock<Mutex<Option<UnboundedSender<String>>>>`. `notify::note()` sends to the sink when the TUI registered one and falls back to stderr otherwise, so every call site is a single line and works in both modes. All eleven `eprintln!` diagnostic sites now route through it — the vision warning, both compaction journal/checkpoint failures, the inline-image write failure, the Tor bootstrap and circuit-rotation notes, the SOCKS relay's accept-loop end and target refusal, the internet circuit retry, and the two yt-dlp messages.

  The TUI registers the sink in `run_tui()` *before* the startup probes, so `warn_if_vision_unknown` and the offline note — both of which fire before the worker exists — land in the transcript instead of on the alternate screen. `event_loop` takes a `diag_rx` and drains it through `drain_diagnostics()`, which forwards each message as `UiEvent::Note`. Diagnostics are drained **before** agent events each tick, so a note raised by the code that just ran appears above the events it produced rather than after them, and they are drained unconditionally rather than only while the worker is alive: a note from a tool that outlived the worker is the one message that explains why the turn stopped. `notify::clear_sink()` runs after the terminal is restored, so a late note goes back to stderr instead of into a channel nobody reads.

- **m3 — Explicit CLI defaults cannot override `models.yaml`.** `src/config.rs:37-55`: saved values win whenever the CLI value equals the built-in default and the env var is unset. Use clap value sources to distinguish “defaulted” from “explicitly passed”.

  **Status: FIXED.** `ArgSources::from_matches()` reads clap's own `ValueSource` for each endpoint argument, and `resolve_endpoint()` lets the saved config win only for arguments the user did not supply. `main()` parses into `ArgMatches` rather than `Cli::parse()`, because the latter discards the origin. The manual `std::env::var("PIXY_BASE_URL")`/`PIXY_MODEL` probes are gone: an env var already arrives as clap's `EnvVariable` source, so the origin check covers flag and env in one rule instead of two mechanisms that could disagree. `resolve_endpoint` is a free function, so the precedence rule is testable without touching the real home directory.

  **Test:** `explicit_default_cli_value_overrides_models_yaml` — with a fixture `models.yaml`, omitting the flags takes the saved endpoint while passing the built-in default explicitly keeps the CLI value. The fixture is reached through `--home`, so a stray real `~/.pixy/models.yaml` cannot satisfy the assertions.

- **m4 — Loop-cycle labels are always `"?"`.** `src/agent.rs:940-944`, `src/agent.rs:1123-1128`: signatures are `"{call_json}\0{result_hash}"`, but `short_sig_label()` parses the whole string as JSON. Split on `\0` before parsing the call part.

  **Status: FIXED.** `short_sig_label()` splits on the separator and labels only the call half, so a cycle warning now names the calls it is warning about. The separator is the `SIG_SEP` constant rather than an inline `\u{0}` literal in both `check()` and the parser, so the writer and the reader cannot drift apart again. NUL is a safe boundary because JSON escapes it as `\u0000` — an argument can never contain a raw one.

  **Test:** `stored_signature_labels_as_its_call_not_a_question_mark` — a stored signature labels as `bash cargo test`, matches what the live call produces, survives an argument containing the separator character, and still degrades to `"?"` on unparsable input.

- **m5 — User-attached images are not downscaled.** `src/agent.rs:1517-1548`: the 8 MB cap is enforced, but original bytes are sent. `view_image` already downsizes to 1568 px; reuse that path before base64 encoding to avoid server vision-limit rejections.

  **Status: FIXED.** `view_image::downscale_for_vision()` is now the single vision-boundary resize, exported from the tool module and called by `agent::vision_payload()` before base64 encoding. Both paths share one number (`view_image::MAX_EDGE`, 1568) and one decode policy: `load_image()` was split into a bytes-level `load_image_from_bytes_named()` so attachments get the same byte cap, dimension cap and format whitelist instead of a second copy that can drift.

  The helper returns the MIME the *returned* bytes carry, because the two outcomes differ: an image already inside the bound is passed through byte-identical (re-encoding through RGBA would blur detail the model may need, for no saving) and keeps its own MIME, while a resampled image is re-encoded as PNG. An earlier version stamped `image/png` on both, which would have mislabeled every small JPEG. Undecodable input falls back to the original bytes plus the sniffed MIME rather than failing the turn — an oversized GIF still reaches the model.

  Writing the test surfaced a real bug in `fit_inside()`, which is why the review item was worth more than a one-line fix. The long edge was scaled in `f64`: `3000 * (1568/3000)` is 1567.9999…, and flooring it returned **1567**, silently losing a pixel of the bound on every image whose ratio landed that way. It is now integer math — `dim * bound / long` — so the long edge divides out to exactly `max_edge` and only the short edge rounds.

  **Tests:** `oversized_attachments_are_resized_to_the_shared_bound` (3000x500 -> 1568x261, re-decoded to confirm the payload is the smaller image), `small_attachments_pass_through_byte_identical`, `undecodable_attachments_report_an_error_instead_of_panicking`.

- **m6 — HTTP client builder failure silently drops connect timeout.** `src/llm.rs:44-47`: `unwrap_or_else(|_| reqwest::Client::new())` replaces the configured client with one that has default connect behavior. Propagate the error or log the degraded state.

  **Status: FIXED.** The builder result is matched instead of unwrapped: the fallback client is still used (a client without a connect bound beats no client), but `notify::note()` now reports that the `CONNECT_TIMEOUT` is not applied and what that means — an unreachable server may hang the turn instead of failing fast. Returning `Result` was the other option the review allowed, and it was rejected deliberately: ten call sites construct an `LlmClient`, and a builder failure is not reachable through any input, so a `Result` would add ten `?` and no coverage.

  **Test:** none, and that is stated rather than faked. `reqwest::Client::builder()` only fails on TLS-backend initialization, which no test input can force, so there is no honest way to drive this branch. The fix is reviewed by inspection: the branch is four lines and the note is the whole behavior.

- **m7 — Invalid saved theme is silently ignored.** `src/main.rs:53-55`: `let _ = set_theme_name(theme)`. A typo in `settings.yaml` leaves the default palette with no feedback. Surface a warning and list valid names.

  **Status: FIXED.** `main()` reports an unknown name through `notify::note()` and lists the valid ones from the new `ui::theme::all_names()`, which renders `ThemeName::ALL` rather than a hand-maintained string, so the list cannot drift from the enum. The fallback still happens — a bad theme name must not stop the program — but it is no longer invisible. `notify` is the right sink here because it falls back to stderr before the TUI registers one, and this runs during startup.

  **Test:** `all_names_lists_every_theme` asserts the exact list and round-trips every name it prints through `ThemeName::from_name`, so the message cannot advertise a theme that does not resolve.

- **m8 — Tool extraction can pick JSON from prose after a malformed fence.** `src/llm.rs:829-845`: `json_object_in(body)` scans the entire remainder after the first ```tool marker. Constrain the scan to the block region and require a plausible `tool` field.

- **m9 — `jobs kill` double-waits and can lose exit status.** `src/tools/jobs.rs:60-78,97-104`, `src/tools/mod.rs:40-55`: `job_status()` may reap via `try_wait()`, then `kill_process_group()` waits again, then `job_status()` runs once more. Store the status from a single reap path.

- **m10 — Persistent cwd is not adopted on timeout/cancel.** `src/tools/bash.rs:158-173,236-242`: the `pwd` capture file is written only at the end of the script, so a killed `cd /tmp; sleep 600` leaves `ctx.cwd` stale. Document this in the result or include the observed cwd explicitly.

- **m11 — Edit verify-by-return can highlight the wrong occurrence.** `src/tools/edit.rs:291-305`: `updated.find(new_text)` may find an earlier identical insertion. Track replacement offsets during application instead of re-searching from the start.

- **m12 — Atomic temp names are collision-prone.** `src/tools/mod.rs:542-575,565-582`: names use pid + nanos with no `create_new`, and nanos can fall back to 0. Add a random/counter suffix and open with `create_new` in a loop.

- **m13 — `remember` append has no lock or flush guarantee.** `src/tools/mod.rs:612-642`: concurrent runs sharing a home can interleave records; a crash can lose the last one. The loader already skips malformed lines, so impact is low, but append under a lock and flush explicitly.

- **m14 — `draw_picture save` bypasses the generic atomic-write path.** `src/tools/draw_picture/store.rs:2007-2040` uses direct `std::fs::write` after confinement, while its state file uses `atomic_write` at line 2130. A failed PNG write can leave a truncated file. Reuse the atomic path.

- **m15 — Unbounded channels provide no backpressure.** `src/tui.rs:176-177`: streaming deltas and tool events are sent through `mpsc::unbounded_channel`. A slow/frozen UI can accumulate unbounded memory. Consider bounded channels with a drop/coalesce policy for deltas.

- **m16 — SSE parser requires exact `data: ` prefix.** `src/llm.rs:411-412`: servers that emit `data:` without a space are silently ignored. Accept both forms while still rejecting non-SSE lines.

---

## Prioritized improvement plan

### P0 — Fix before any new capability work ✅ complete

1. ~~**B1:** correct attachment span math and add multi-marker/prose tests.~~ — done, 5 tests.
2. ~~**B2:** wire the shared cancel flag to Esc and verify no mutation starts after cancel.~~ — done, 2 tests.
3. ~~**B3:** make Tor startup non-fatal or add an explicit offline override.~~ — done, 5 tests.

### P1 — Correctness, security, and cost

1. ~~**M2:** incremental UTF-8 SSE decoding.~~ — done, 3 tests.
2. ~~**M3:** never drop a user turn on attachment errors.~~ — done, 1 test.
3. ~~**M4:** stop borrowing vision capability from unrelated models.~~ — done, 2 tests.
4. ~~**M5:** invert the temp-file age check correctly.~~ — done, 1 test.
5. ~~**M6:** canonicalize the longest existing ancestor before accepting non-existent targets.~~ — done, 1 test.
6. ~~**M7:** bound background-job output reads.~~ — done, 1 test.
7. ~~**M1:** explicit teardown on session restore.~~ — done, 1 test.
8. ~~**M9:** sync `AGENTS.md` and `README.md` with current behavior.~~ — done.

### P2 — Architecture hardening

1. **M8:** checkpoint compaction and replay summaries on restore. — *done*
2. ~~**M10/M11:** backend-aware thinking fields and portable token accounting.~~ — done: one request shape (`ThinkingStyle`), plus server-reported usage, live calibration and a `TokenProfile` knob.
3. ~~**M12:** consolidate HTTP/TLS policy across the reqwest and Tor paths.~~ — done: shared `src/net.rs` policy; only the transports and their TLS trust stay separate, deliberately.
4. Fix the minor cluster m1–m16 in batches, with focused tests for each contract. — *in progress: m1–m4 are done (5 tests added); m5–m16 remain, and this is the highest-value work left*

### P3 — Roadmap items already implied by the design

- Native OpenAI function-calling as a fallback to text tool blocks.
- Structured `glob`/`grep` tools with bounded, ignore-file-aware output so `bash` stops being the search path.
- Recall/search over `memory.jsonl`; session-start injection already exists.
- `--session <path>` CLI resume in addition to the TUI picker.
- Tool-ergonomics telemetry: recovery rate, error-class histogram, post-edit re-read rate, observation token share.
- Hover tooltips and OSC 8 clickable paths for the TUI.
- Per-model capability/context profiles instead of ad-hoc server parsing.

---

## Recommended regression tests

Add these to the existing inline `mod tests` blocks. The first three (the P0 blockers) are **implemented**:

- `two_image_markers_on_one_line_do_not_panic_and_preserve_prose` ✅
- `esc_sets_shared_cancel_during_stream_and_before_mutation` ✅
- `tor_bootstrap_failure_degrades_to_offline_mode` ✅
- `restoring_session_reaps_jobs_and_stops_relay` ✅
- `sse_chunk_split_multibyte_character_is_not_corrupted` ✅
- `image_validation_failure_still_persists_user_text` ✅
- `vision_probe_does_not_borrow_first_model_capability` ✅
- `fresh_full_output_file_survives_pruning` ✅
- `symlinked_parent_with_missing_leaf_is_rejected` ✅
- `jobs_poll_uses_bounded_output` ✅
- `compaction_checkpoints_the_compacted_context_into_the_transcript` ✅
- `load_replays_the_latest_checkpoint_instead_of_the_superseded_history` ✅
- `thinking_mode_sends_exactly_one_backend_shape` ✅
- `compaction_checkpoints_the_compacted_context_into_the_transcript` ✅
- `token_meter_prices_with_its_configured_profile` ✅
- `token_meter_follows_the_servers_reported_count` ✅
- `under_counting_is_corrected_upward` ✅
- `over_counting_is_corrected_only_half_way` ✅
- `the_shared_redirect_budget_is_one_number` ✅
- `the_status_verdicts_split_below_400_from_endpoint_from_refused` ✅
- `stalled_error_body_stops_at_the_cap_instead_of_hanging` ✅
- `cancel_breaks_out_of_a_stalled_error_body` ✅
- `fetch_models_reports_a_stalled_error_body` ✅
- `explicit_default_cli_value_overrides_models_yaml` ✅
- `stored_signature_labels_as_its_call_not_a_question_mark` ✅
- `sse_accepts_data_without_space`

---

## Accepted design trade-offs (not counted as defects)

- **`bash` is intentionally unsandboxed.** The single-user local threat model is documented. No approval prompts should be added without an explicit user request.
- **“Internet only via `internet`” is policy, not a sandbox.** `bash` can still make network calls; `git push` is an explicit standing exception. This should be stated clearly in user docs, but it is not a bug.
- **Append-only session history.** Keeping the full transcript is a deliberate crash-safety/audit choice. M8 was the consequence, and it is now handled by appending a derived checkpoint record rather than rewriting the log — audit history and durable restore are no longer in tension.
- **No artificial tool-round cap.** `LoopGuard` is targeted no-progress protection, not a round limit. The docs should say both halves.

---

## Conclusion

The harness has a solid skeleton and unusually thoughtful tool contracts for a project of this size. The three blockers were concentrated in narrow integration seams — attachment parsing, Esc cancellation wiring, and Tor startup policy — and were fixed without redesigning the worker model, which is the strongest signal that the architecture underneath is sound.

P0, P1 and P2 are all complete. State teardown and the path/output boundaries are hardened (M1, M5, M6, M7), the documentation matches the code (M9), compaction is durable (M8), the reasoning request shape is backend-aware (M10), token accounting is portable (M11 — server-reported usage as the primary signal, live calibration against it, a documented fallback with a profile knob), and the HTTP policy is centralized (M12 — shared `src/net.rs`, with only the transports and their TLS trust remaining separate by design).

The highest-value remaining work is the minor cluster m5–m16. None of them is a blocker and each has a straightforward fix, but m16 in particular is worth doing soon: `tokens.rs` accepts `data:` with or without the space, while the content parser at `src/llm.rs:502` still requires the exact `data: ` prefix, so a server emitting the other form silently loses its stream. m1–m4 are now closed — the error-body read is bounded and cancel-aware, worker diagnostics reach the transcript instead of the alternate screen, an explicit CLI endpoint survives a saved `models.yaml`, and loop-cycle warnings name the calls they detected. With the major issues closed, the remaining roadmap items can be added without compromising the core loop.
