# architecture

The shape of ravyra, and the reasons it has that shape. This is the file to read
before a non-trivial change — not because rules were handed down, but because
half the invariants here were paid for with a bug.

Numbers in this file drift. Recount instead of trusting them (see the bottom).

## What this is

One binary, no runtime dependencies outside crates.io. It talks to a local
OpenAI-compatible server (`/chat/completions` with SSE streaming), runs an agent
loop with file/bash/memory/media tools, and offers two modes: **one-shot**
(`ravyra "msg"`, buffered, no TUI) and the **interactive TUI** (ratatui,
streaming markdown, collapsible tool cards, inline Kitty graphics, mouse).

## The two halves

Two halves that never share state. The **agent worker** is a tokio task owning
the model connection and every side effect. The **main task** owns the screen.
They talk exclusively over two `mpsc` channels — `WorkerCommand` in, `UiEvent`
out.

```
                            ┌──────────────────────────────────────┐
   terminal input           │            main task                 │
  keyboard/mouse ─────────► │  tui/terminal.rs   raw mode, panic    │
                            │  tui/event_loop.rs drain→draw→poll   │
                            │  tui/app/*         state + view      │
                            │  tui/render/*      markdown, kitty    │
                            │  tui/dialogs/*     modals            │
                            │  tui/chrome/*      theme, glyphs      │
                            └───────┴──────────────────▲───────────┘
                                    │                  │
              WorkerCommand         │                  │  UiEvent + diagnostics
          (Message, SetModel,       │                  │   (delta, tool card,
           SetPlanMode, Restore,    ▼                  │    diff, done, error)
            ListModels, Doctor,     │                  │
             Mcp, Cancel,           │                  │
             Shutdown)              │                  │
                            ┌───────┴──────────────────┬───────────┐
                            │           agent worker               │
                            │  agent/worker.rs   command loop      │
                            │  agent/turn.rs     one turn          │
                            │  agent/loop_guard  no-progress       │
                            │  agent/prompt.rs   system message    │
                            └───────┴──────────────────┴───────────┘
                                    │                  │
                     chat/completions            tools::dispatch
                     (SSE, llm.rs)               │
                                    │                  │
                            ┌───────▼───────┐   ┌──────▼───────────────┐
                            │ local LLM     │   │ tools/*              │
                            │ (loopback URL │   │ read write edit seek │
                            │  policy only) │   │ bash jobs remember   │
                            │               │   │ journal context      │
                            └───────────────┘   │ draw          │
                                                │ view_image mcp__*    │
                                                └──────┬───────────────┘
                                                       │
                              ┌────────────────────────┬───────────────┐
                              ▼                        ▼
                        ~/.ravyra/*.yaml          ~/.ravyra/sessions/
                        persona, settings,      *.jsonl
                        models, mcp              + compaction

                     compaction.rs ⇄ tokens.rs   (context window policy)
```

Read it as **input → app state → worker → model or tool → event → view**. Nothing
else crosses the boundary. If a change wants a `Mutex` between the two halves, it
is solving the wrong problem: send an event instead, and say so in the PR.

## Crate layout

Four crates; dependencies only ever point **inwards**. The graph enforces the
architecture — `domain` cannot name `application`, `application` cannot name
`infrastructure`. A dependency pointing the wrong way is a compile error, not a
review comment.

```
crates/
  domain/          #![no_std] pure rules. No serde, no tokio, no JSON.
    message.rs     Message / Role / Content / ContentPart / ImageRef / ToolCall /
                   ToolResult, TOOL_RESULT_PREFIX
    ports.rs       the eight port traits — Clock, SessionRepository,
                   CompactionArchive, MessageCodec, ModelGateway, ToolExecutor,
                   Shutdown, ProgressSink — plus DomainEvent and CancelToken.
                   Object-safe on purpose: every one is used as `Arc<dyn Port>`
    compaction.rs  CompactionPolicy (hysteresis trigger/release), budget math,
                   SUMMARY_SECTIONS and the sticky list
    tokens.rs      TokenProfile and the estimation rules
    session.rs     SessionId, transcript invariants
    turn.rs        turn rules: LoopGuard state machine, LoopObservation,
                   LoopVerdict, escalation policy, MAX_TOOL_ROUNDS
    model.rs       model capability rules, incl. the loopback URL policy
    error.rs       DomainError — typed; `anyhow` never enters here

  application/     Use cases. Depends on `domain` only; sees `Arc<dyn Port>`.
    run_turn.rs    RunTurn: one buffered turn — model → tools → model → answer
    compact_context.rs  CompactContext: compaction as a use case of its own
    testutil.rs    the fakes the use-case tests are written against

  infrastructure/  Adapters, plus everything that touches the world.
    adapters/      one file per port: session_repository, compaction_archive,
                   model_gateway, tool_executor, message_codec, clock, progress.
                   `Shutdown` has no file of its own — it is the second impl on
                   `DispatchToolExecutor`, so eight ports live in seven files
    tools/         tool implementations, `dispatch`, and `fanout`
    mcp/           MCP servers: config, client, manager, registry
    loop_guard.rs  canonical tool-call observation for loop detection:
                   volatile-arg normalization, exemptions, diagnostic labels
    llm.rs net.rs network.rs tokens.rs compaction.rs models.rs config.rs persona.rs
    settings.rs skills.rs prompt.rs plan.rs memory.rs notify.rs journal.rs
    session.rs context.rs update.rs

  api/             Presentation + the composition root. The only crate that
                   knows every concrete adapter.
    composition.rs `UseCases` — the ports wired exactly once
    main.rs        clap CLI, theme/glyph configuration
    cli.rs mcp_cli.rs
    agent/         the streaming worker
    tui/           ratatui front end
```

**Why `api` is a lib *and* a bin:** `composition.rs` is `pub` in `src/lib.rs`. In
a bin-only crate an uncalled `pub` module is dead code by construction, and
`cargo check` says so in as many words. The library target makes the root a real
surface that tests and future callers can reach.

## Module map

Condensed to what owns what. `infrastructure` unless marked.

```
── configuration ─────────────────────────────────────────────────────────────
config.rs    CLI+env merge, tilde expansion, dir setup, models.yaml. `ArgSources`
             records which endpoint values the user actually typed vs clap defaults
models.rs    ModelConfig + ThinkingMode / ThinkingStyle / VisionMode /
             TokenProfile; unconditional loopback URL validation
persona.rs   Persona (user profile + ravyra profile) as persona.yaml
settings.rs  Settings (appearance only: theme) as settings.yaml
skills.rs    Recursive ~/.ravyra/skills discovery, SKILL.md frontmatter parsing,
             name-collision rules, advertised() catalog

── model transport ───────────────────────────────────────────────────────────
llm.rs       LlmClient: registers the local provider, folds its stream events,
             ```tool block extraction, visible_reply(), fetch_context_window(),
             cancel watcher. The wire protocol is scoville's, not ours
net.rs       Shared HTTP policy: the timeout ladder, the redirect budget, status
             verdicts and `redact_url`. Written when two stacks shared it; the
             `internet` stack is gone and `llm` is the only consumer left
network.rs   Startup reachability probe: NetworkState::{Online, Offline,
             Unknown} and the network rule each one renders into the prompt
 tokens.rs   Character-class token estimation + live calibration against the
             server's own usage.prompt_tokens
compaction.rs Layered compaction: hysteresis trigger, L1 tombstones, 10-section
             anchored summary with sticky carry-forward, archive first, journal
update.rs    `ravyra update` — the only outbound connection left in the tree
context.rs   The window onto the session's own context, published by the worker

── prompt & persistence ──────────────────────────────────────────────────────
prompt.rs    system_prompt(&Persona) / system_prompt_with_network(&Persona,
             NetworkState): identity reinforcement + tool rules
plan.rs      Planning mode: PLAN.md parser, progress math, <plan_reminder>
memory.rs    Durable facts + episodes from memory.jsonl for prompt injection
notify.rs    stderr router: while the TUI owns the screen, warnings are diverted
             into the diagnostic channel instead of stdout
journal.rs   ~/.ravyra/journal.md — the one durable artifact that is Ravyra's
session.rs   Append-only JSONL transcripts scoped by working directory

── agent loop [api] ──────────────────────────────────────────────────────────
agent/mod.rs      WorkerCommand enum, run(): one-shot | TUI
agent/worker.rs   The interactive worker: command handling, worker state
agent/turn.rs     One turn: stream → parse → dispatch or finish, compaction gate
agent/loop_guard  Thin bridge from the streaming worker to
                  `infrastructure::loop_guard` + `domain::turn::LoopGuard`;
                  the round ceiling is `domain::turn::MAX_TOOL_ROUNDS`
agent/prompt.rs   init_session(): system message assembly
agent/one_shot.rs Buffered single-message conversation
agent/diff.rs     Old/new edit previews (neutral `EditPreview`)
agent/doctor.rs   Endpoint + local-backend probes (/doctor)
agent/attach.rs   @path parsing and image attachment resolution
agent/vision.rs   Image payloads, MIME sniffing, multimodal messages
agent/summarize.rs Short human-readable tool result descriptions

── MCP ───────────────────────────────────────────────────────────────────────
mcp/config.rs    mcp.yaml launch recipes: name, command, args, env, enabled
mcp/client.rs    stdio newline-delimited JSON-RPC 2.0, stderr tail, process-group
                 shutdown; initialize → tools/list → tools/call
mcp/manager.rs   live server lifecycle, tool discovery, apply() for /mcp + CLI
mcp/registry.rs  process-wide live MCP tool names/schemas shared by llm.rs and
                 tools::tool_schemas

── tools ─────────────────────────────────────────────────────────────────────
tools/mod.rs  dispatch() match, ToolContext, tool_schemas(), gutter and
              truncation helpers, the remember tool
              read seek write edit bash jobs remember journal context
              draw/  view_image  mcp__*
tools/fanout.rs  PARALLEL_SAFE, MAX_BATCH, is_parallel_safe, plan — the
                 single definition of what may run concurrently, and of what
                 splits a batch (working directory, persistent state, same file)

── TUI [api] ─────────────────────────────────────────────────────────────────
tui/mod.rs        run_tui(): panic hook → setup → onboarding → loop → restore
tui/terminal.rs   alternate screen, raw mode, capture, panic hook
tui/onboarding.rs first-run persona gate
tui/startup.rs    server probes, context-window resolution, session seeding,
                  worker spawn — the order is load-bearing
tui/bridge.rs     Worker bridge: dispatch() (pure), start_turn(), drains
tui/event_loop.rs drain → queue flush → draw → poll input
tui/app/          25 modules: state, input, layout, render, transcript, cards,
                  mouse, selection, scroll, palette, commands, events, turn,
                  sessions, images, clipboard, git, status, overlay, editing,
                  model, text, throughput, recall, testkit
tui/chrome/       theme.rs (themes + their symbols), glyphs.rs (ASCII fallback),
                  widgets.rs
tui/dialogs/      settings.rs, preview.rs (Ctrl+D full-file), persona.rs
tui/render/       markdown.rs, kitty.rs (inline images), wrap.rs, textfield.rs
```

## Data flow

1. `main` parses CLI into `ArgMatches` **first** (the endpoint arguments need
   their clap *value source*, which `Cli::parse()` throws away), then builds
   `Config`.
2. `agent::run` branches: `one_shot::run` or `tui::run_tui`, which spawns
   `agent::worker` on a tokio task. The TUI probes the server for the context
   window before building `App`; the same resolved window sizes the worker's
   `CompactionPolicy`.
3. Each turn (`agent/turn.rs`): compaction check → `LlmClient::chat_stream` →
   parse the reply. A ```tool {...}``` block goes through
   `tools::dispatch(&mut ToolContext, …)`; the JSON result is fed back as a
   `role: "user"` message prefixed `TOOL_RESULT:`; repeat. Otherwise the turn is
   done. Termination is the model's own, plus the ceilings in `domain::turn`:
   `MAX_TOOL_ROUNDS`, the loop guard and the unparsable-tool counters.
4. Every session is `~/.ravyra/sessions/session-<unix-ts>.jsonl`: line one is a
   metadata record with the canonical `working_dir`, every later line is a
   message appended immediately (crash-safe by design — keep it that way).
   `/sessions` lists only files whose stored `working_dir` matches `--workdir`;
   restoring swaps the worker's session, resets tool runtime state (read-state,
   cwd, jobs) and rebuilds the view.
5. The worker streams deltas as `UiEvent`s and runs side-effectful tools
   immediately — no approval prompts. The main loop flushes `App.queue` whenever
   the agent goes idle. `Esc` sets the shared `AtomicBool` cancel flag that the
   stream *and* the tool guards race.

## Tool protocol

Read this before changing `agent/` or `llm.rs`.

- Tools are **not** OpenAI native function-calling. The model emits tool calls as
  text: ```tool {"tool": "...", ...}``` JSON blocks; `llm.rs` extracts **every**
  block in the message and `agent/` strips them from visible text.
- A message may carry **several** tool calls. Independent ones run concurrently
  through `tools::fanout`; results are always pushed back **in issue order**,
  because an out-of-order result set makes the model lose the thread, which costs
  more than the parallelism saves.
- `fanout::PARALLEL_SAFE` is the whitelist (`read`, `seek`, `view_image`,
  `write`, `edit`) — tools that take `&ToolContext` and touch no persistent
  session state. `bash` is excluded on purpose: it owns the session's working
  directory, so two of them racing would make `pwd` a lie. A mixed batch is
  *split*, not guessed at.
- **`write` and `edit` fan out only across *different* paths.** Two calls naming
  one file are split into separate runs (`Alone::SameFile`), because the second
  one's `old_string` is judged against bytes the first one changed. `plan` splits
  on a shallow path normalization; `ToolContext::with_path_lock` then serializes
  any that reach the same canonical file anyway. The lock is the guarantee and
  the split is the optimization — spellings the split misses cost latency, not
  correctness.
- `fanout::MAX_BATCH = 8` caps one turn. Overflow is dropped with a note rather
  than executed, so a model emitting fifty blocks costs one turn, not fifty.
- **`domain::turn::MAX_TOOL_ROUNDS` (60) is the futility ceiling `LoopGuard`
  cannot be.** The guard fires on an *identical* call returning an *identical*
  result; a turn making four slightly different `seek` queries satisfies neither
  trigger and runs until the user types "stop looping". Counting rounds is the
  only detector that sees that shape. A wrap-up request goes out 10 rounds early
  (`WRAP_UP_ROUNDS`) so a model that can comply answers instead of stopping
  silently, and the api worker records the stop in the session so the next turn
  does not restart the same sweep from round one. Volatile argument keys (`limit`,
  `offset`, `max_hits`, `char_offset`, `context`, `max_bytes`) are dropped from
  the call signature, or pagination alone would read as progress.
- **There is no dependency DAG, and that is a measurement, not an oversight.** A
  topological executor was built and declined: under 1% of assistant messages
  carried more than one tool call, and those batches are flat — a scheduler would
  have no edges to schedule. The rationale lives in the `fanout.rs` module doc.
  Revisit only if the batching rate rises *and* the batches grow edges.
- Tool failures become JSON `{"ok": false, "error": "..."}` — the loop must never
  abort on a failed tool.
- Adding a tool = implementation in `crates/infrastructure/src/tools/<name>.rs`
  + match arm in `tools::dispatch` + entry in `tools::tool_schemas` (injected
  into the system prompt) + a rule in `prompt.rs` if the behavior needs
  explaining.

Three tools are conditional or dynamic, which is why the arm count and the
advertised count differ on purpose:

- **`mcp__*`** — `McpManager` starts enabled servers from `~/.ravyra/mcp.yaml` at
  boot, publishes their tools in `mcp::registry`, and `tool_schemas(config)`
  appends those schemas. `llm.rs::is_tool_call` and `tools::dispatch` consult the
  same registry, so a tool toggled with `/mcp` becomes callable immediately (the
  worker re-seeds `session.messages[0]`). Flat call parameters are preferred;
  `{"arguments": {...}}` works but mixing both shapes fails closed.
- **`view_image`** — only advertised when `config.model_supports_images` is set,
  so a text-only model never sees a tool whose payload would be dropped. The
  dispatch arm still exists and fails loudly with the setting that would enable
  it.
- **`context`** — the only tool that takes no arguments at all. It reads a
  snapshot the worker publishes each turn: tokens used, window size, what
  compaction has dropped.

**Reachability is measured at startup, not asserted.** `network::probe()` opens a
TCP connection to two public resolvers and the verdict lands on `Config::network`,
which selects the network rule the prompt renders. It used to be a hardcoded
claim of "no network access" — a guess about the machine rather than a fact about
it, and one that refused a `git push` which would have worked.

Three properties are load-bearing:

- **The probe runs before the session is seeded**, on both boot paths
  (`tui/startup.rs` and `agent/one_shot.rs`). Seeding first freezes the verdict
  into every turn of the run — the same ordering the vision probe already pays
  for, and for the same reason.
- **The verdict targets hostnames, not raw IPs.** Connecting to `1.1.1.1` proves
  routing and nothing else; `curl` and `git` also need resolution. Two targets,
  because one provider's outage must not read as this machine having no route.
- **The default is `Unknown`, never `Offline`.** An unprobed session must not
  claim a capability it never checked, and guessing "offline" is the exact error
  this replaced. `apply_model_config` deliberately does *not* reset it:
  reachability is a property of this machine, not of the endpoint just swapped
  in, and clearing it would re-seed a real verdict back to "not probed".

There is still no `internet` tool and no embedded client; `ravyra update` remains
the one outbound connection in the tree. The verdict is **policy, not sandbox** —
it changes what the prompt says, and nothing blocks `bash` or `git push` in any
state. If the verdict is offline and a task needs the web, the answer is an MCP
server the user configures — not a workaround.

## Invariants worth not rediscovering

- **Path resolution has ONE owner**: `ToolContext::resolve_file_path` — joined
  onto the *persistent bash cwd*, then confined to the workdir. Never
  re-implement it. `agent/diff.rs` used to join against `config.workdir` with no
  confinement, so the preview read a different file than the tool wrote whenever
  the model had `cd`'d.
- **Layering**: `agent/` may import `tui::app` only at the event boundary. Data
  for the UI leaves `agent/` as a neutral type (`EditPreview`) that the worker
  maps (`ToolDiff`). A core module naming a widget type is pointed the wrong way.
- **Measure display width, never `chars().count()`** (`unicode_width`). Identity
  marks are emoji and occupy two cells; under-measuring lets whatever sits beside
  a line slide underneath it.
- **A wide symbol owns two buffer cells and the second is a phantom.**
  `Buffer::set_stringn` resets the cell after a wide symbol and ratatui's diff
  skips it, so reading the raw grid counts it as unpainted background and as a
  phantom space, and its index in a row string no longer equals its column.
  Grid assertions go through `testkit::rendered_symbols` / `render_cells_at`.
- **Compaction token counts are a calibrated heuristic**, not tokenizer counts.
  `TokenCalibration` adopts the server's `usage.prompt_tokens` ratio and de-flates
  each observation by the correction actually applied, so the fixed point is the
  true ratio — not its square root, which left the meter permanently low. Under-
  counts correct in full, over-counts half-way, clamped 0.5×–4×. The meter resets
  on a model switch: a correction measured against the wrong tokenizer is worse
  than none.
- **The summary contract has 10 sections** (`compaction::SUMMARY_SECTIONS`):
  OBJECTIVE, ENVIRONMENT, STATE, DECISIONS, ERRORS & LESSONS, USER FACTS, VOICE,
  SELF NOTES, NEXT STEP, OPEN QUESTIONS. DECISIONS through SELF NOTES are *sticky*
  — carried forward verbatim, because paraphrase is what flattens a voice and
  loses the lessons. Section numbers are looked up by name, never hardcoded.
- **Tombstones replace stale `TOOL_RESULT` content and never remove messages**, so
  tool-call pairing stays intact. Compaction appends a `compaction_checkpoint`
  record; `Session::load` replays from the latest checkpoint, so a restore
  continues from the compacted context instead of paying for another summarizer
  round.
- **`CompactionGate` closes permanently** once a compaction leaves usage at or
  above the trigger line — otherwise it fires every round, compacts again and
  frees nothing. The user is warned exactly once.
- **SSE parsing is scoville's, not ours.** `llm.rs` folds `StreamEvent`s into
  `<thinking>` blocks and owns the cancel/timeout race; it never touches
  `data: ` lines itself. The local provider id is *recorded, not assumed*
  (`LOCAL_PROVIDER_ID`), because a request aimed at an unregistered id fails with
  "provider not found" — and a failed re-registration clears it, so a stale id
  cannot keep answering from an endpoint the user just left.
- **Read-state for the write/edit guards lives in `ToolContext`, in memory only**:
  it resets every run and on session restore, and keys on canonicalized paths. A
  file changed by another process between read and edit is not detected.
- **`bash` runs the host shell unsandboxed** — `bash -c` on Unix, PowerShell on
  Windows through the `tools::shell` compatibility layer (which also translates
  common Unix commands on Windows). Intended for a local single-user harness.
  Working directory persists; env vars and exit codes do not. `Esc` kills a
  running command instead of waiting out its timeout.
- **Process-wide state gets one lock in tests, not a retry.** `cargo test` runs
  tests in parallel threads, so two tests spending the same process-wide counter
  can zero it mid-loop and fail an assertion about arithmetic that was actually
  correct — a green run in isolation, a red run in the full suite. Any new test
  that spends shared state takes a `OnceLock<Mutex<()>>` for the whole test.
- **Secrets are redacted at every echo site, not at the entry point.** A URL echoed
  through an error path bypasses any guard placed only on the way in, and error
  text is the part that lands back in the transcript. `net::redact_url` is the one
  definition of a safe URL. Nothing calls it today, because nothing echoes a URL
  any more — it stays so the next site that prints one does not invent a second,
  looser redactor. Keep that true if you add an echo site.
- **`main.rs` parses `ArgMatches` before `Cli`.** `Cli::parse()` discards the
  value source, and `ArgSources` needs it to tell "the user typed this endpoint"
  from "this is the clap default" — which decides whether `models.yaml` wins at
  startup. Don't "simplify" that back.
- **The user's name never appears in this repository.** Source, tests, fixtures,
  comments, doc examples, commit messages — none of them. Fixtures use synthetic
  placeholders.

## Conventions

- **Errors**: `anyhow::Result` with `.context(...)` at every fallible boundary.
  Never `unwrap()` on I/O or network paths. `domain` uses typed `DomainError`.
- **JSON**: dynamic data is `serde_json::Value` built with `json!{}`; typed
  structs only where they earn their keep.
- **Modules**: every `.rs` file starts with a `//!` doc comment; public items get
  `///`. The module docstrings here carry the *rationale*, not just the
  description — keep that habit, it is most of what this file is for.
- **TUI safety**: `terminal::setup()` / `restore()` stay paired and the panic
  hook restores before any panic escapes. No threads writing to stdout inside the
  TUI; route warnings through `notify::` into the diagnostic channel.
- **Styling**: all colors in `tui/chrome/theme.rs` (accessor fns only), all glyphs
  in `tui/chrome/glyphs.rs`. App code must not hardcode colors or Unicode.
- **Dialogs**: split a modal into a pure `handle_key` state machine and a `draw`
  fn, so the event loop stays thin.
- **Tests**: inline in the module they cover, `#[tokio::test]` for async. A guard
  test must fail on the bug it guards — revert the fix and watch it go red, or it
  is decoration.
- **Size**: keep functions small and single-purpose. The harness is ~60k lines and
  the recent history is all *splits*; a new 2000-line file is a regression, not a
  feature.

## Recount

```sh
find crates -name '*.rs' | xargs wc -l | tail -1  # lines of Rust
cargo test 2>&1 | grep '^test result'             # passed / ignored
```

Two tests are `#[ignore]`d with a *reason* string, so grepping for a literal
`#[ignore]` undercounts them; `cargo test` is the authority. One writes the
README screenshot and is run by hand; the other needs a live inference server.