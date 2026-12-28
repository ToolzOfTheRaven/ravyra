# AGENTS.md

Guidance for AI coding agents working on this repository.

## What this is

`ravyra` is Ravyra's own standalone agent harness, written in Rust. One binary, no
runtime dependencies outside crates.io: it talks to a local OpenAI-compatible LLM
server (`/chat/completions` with SSE streaming), runs an agent loop with
file/bash/memory/media tools, and offers two modes:

- **One-shot** — `ravyra "some message"` prints the final visible answer
  (thinking/tool markup stripped) and exits. Buffered, no TUI.
- **Interactive TUI** — launched without a message; a ratatui chat interface
  with markdown-rendered streaming replies, collapsible tool cards, a side
  panel, a message queue, inline Kitty graphics and full mouse support.

The TUI is specified by the **TUI Design Spec** section below — check it before
changing UI behavior. That section is the single source of truth; the old
`docs/` folder was merged into here and deleted (TUI design notes, the
tool-ergonomics paper, the context-compaction design). Don't recreate it.

## Commands

```sh
cargo build            # debug build
cargo build --release  # release binary at target/release/ravyra
cargo run -- "msg"     # one-shot mode
cargo run              # interactive TUI (Ctrl+C quits, terminal restored)
cargo check --all --all-targets  # type-check without linking
cargo test                      # inline unit tests
cargo test --release            # the suite, when a file-size cap blocks the debug link
cargo fmt              # rustfmt
cargo clippy           # clippy
```

There is no CI on this repo — `.github/workflows/ci.yml` has been removed — so
`cargo fmt --all --check`, `cargo clippy --all --all-targets -- -D warnings` and
`cargo test --all` are run by hand before pushing. A lint-clean, formatted tree
is still a requirement rather than a preference; nothing enforces it for you.
`rust-toolchain.toml` pins the toolchain and pulls in `rustfmt` and `clippy`.
There is still no lint *config* file — clippy runs on defaults with `-D warnings`.
Tests live inline in the modules they cover
(`mod tests`); `#[tokio::test]` for async code. 1166
tests pass, and eight are `#[ignore]`d because they need things a plain
`cargo test` must not assume: a running local inference server (`llm.rs`), a real
Tor bootstrap (three in `tools/internet/`), three that render audio for manual
reading — two write into `target/demo-sounds`, one prints a cochleagram — and
`tui::app::testkit::the_readme_screenshot`, which rasterises the README's TUI
picture.
Note the ignored ones carry a *reason* (`#[ignore = "..."]`), so grepping for a
literal `#[ignore]` undercounts them; `cargo test` is the authority.

**A file-size cap breaks the debug link, not the code.** Where the environment
sets a hard `ulimit -f`, the *debug* test binary (~350 MB here) exceeds it and
the linker is killed by the kernel with `SIGXFSZ` (signal 25). It reads like a
compiler crash: `cargo test` prints nothing useful and the process just dies.
Turning debug info off does **not** help — the linked binary is what exceeds the
cap — and raising the limit is usually denied. Use `cargo test --release`:
the release binary is ~29 MB and links fine, so the whole suite runs in place.
`cargo check --all --all-targets` remains the cheaper gate when you only need
types.

Numbers in this file drift. Recount instead of trusting them:

```sh
find crates -name '*.rs' | xargs wc -l | tail -1  # lines of Rust
cargo test 2>&1 | grep '^test result'             # passed / ignored
```

## Architecture

### Diagram

Two halves that never share state. The **agent worker** is a tokio task that
owns the model connection and every side effect; the **TUI** is the main task
that owns the screen. They talk exclusively over two `mpsc` channels.

```
                            ┌──────────────────────────────────────┐
   terminal input           │            main task                 │
  keyboard/mouse ─────────► │  tui/terminal.rs   raw mode, panic   │
                            │  tui/event_loop.rs drain→draw→poll   │
                            │  tui/app/*         state + view      │
                            │  tui/render/*      markdown, kitty   │
                            │  tui/dialogs/*     modals            │
                            │  tui/chrome/*      theme, glyphs     │
                            └───────┬──────────────────▲───────────┘
                                    │                  │
              WorkerCommand         │                  │  UiEvent + diagnostics
          (Message, SetModel,       │                  │   (delta, tool card,
           SetPlanMode, Restore,    ▼                  │    diff, done, error)
            ListModels, Doctor,     │                  │
             Mcp, Cancel, Shutdown) │                  │
                            ┌───────┴──────────────────┴───────────┐
                            │           agent worker               │
                            │  agent/worker.rs   command loop      │
                            │  agent/turn.rs     one turn          │
                            │  agent/loop_guard  no-progress       │
                            │  agent/prompt.rs   system message    │
                            └───────┬──────────────────┬───────────┘
                                    │                  │
                     chat/completions            tools::dispatch
                     (SSE, llm.rs)                     │
                                    │                  │
                            ┌───────▼───────┐   ┌──────▼───────────────┐
                            │ local LLM     │   │ tools/*              │
                            │ (loopback URL │   │ read write edit seek │
                            │  policy only) │   │ bash jobs remember   │
                            │               │   │ journal internet     │
                            └───────────────┘   │ draw_picture sound   │
                                                │ view_image mcp__*    │
                                                └──────┬───────────────┘
                                                       │
                              ┌────────────────────────┼───────────────┐
                              ▼                        ▼               ▼
                        ~/.ravyra/*.yaml          ~/.ravyra/sessions/   Tor ( Arti )
                        persona, settings,      *.jsonl             in-process,
                        models, mcp              + compaction        internet only

                     compaction.rs ⇄ tokens.rs   (context window policy)
```

Read it as: **input → app state → worker → model or tool → event → view.**
Nothing else crosses the boundary. If you find yourself adding a shared
`Mutex` between the two halves, you are solving the wrong problem — send an
event instead.

### Crate layout

Four crates; dependencies only ever point **inwards**. The graph enforces the
architecture — `domain` cannot name `application`, `application` cannot name
`infrastructure`. A dependency that points the wrong way is a compile error, not
a review comment.

```
crates/
  domain/          #![no_std] pure rules. No serde, no tokio, no JSON.
    message.rs     Message / Role / Content / ContentPart / ImageRef / ToolCall /
                   ToolResult, TOOL_RESULT_PREFIX
    ports.rs       the eight port traits — SessionRepository, CompactionArchive,
                   ModelGateway, ToolExecutor, Shutdown, MessageCodec, Clock,
                   ProgressSink — plus DomainEvent and CancelToken. Object-safe
                   on purpose: every one is used as `Arc<dyn Port>`
    compaction.rs  CompactionPolicy (hysteresis trigger/release), budget math
    tokens.rs      TokenProfile and the estimation rules
    session.rs     SessionId, transcript invariants
    turn.rs        turn rules: tool-call pairing, loop-guard vocabulary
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
    tools/         tool implementations and `dispatch`
    mcp/           MCP servers: config, client, manager, registry
    llm.rs net.rs tokens.rs compaction.rs models.rs config.rs persona.rs
    settings.rs skills.rs prompt.rs plan.rs memory.rs notify.rs journal.rs
    session.rs

  api/             Presentation + the composition root. The only crate that
                   knows every concrete adapter.
    composition.rs `UseCases::compose` — wires the eight ports exactly once
    main.rs        clap CLI, theme/glyph configuration
    cli.rs mcp_cli.rs
    agent/         the streaming worker (see below)
    tui/           ratatui front end (see below)
```

**Why `api` is a lib *and* a bin:** `composition.rs` is `pub` in `src/lib.rs`.
In a bin-only crate an uncalled `pub` module is dead code by construction, and
`cargo check` says so in as many words. The library target makes the root a real
surface that tests and future callers can reach.

### Module map

Grouped by responsibility; the owning crate is named in each header.

```

  ── configuration [infrastructure] ─────────────────────────────────────────────────────────
  config.rs        Config: CLI+env merge, tilde expansion, dir setup, models.yaml
                   application at startup and at runtime. ArgSources records which
                   endpoint values the user actually typed (vs clap defaults)
  models.rs        ModelConfig + ThinkingMode / ThinkingStyle / VisionMode /
                   TokenProfile; unconditional loopback URL validation;
                   models.yaml I/O
  persona.rs       Persona (user profile + ravyra profile) as persona.yaml
  settings.rs      Settings (appearance only: theme) as settings.yaml
  skills.rs        Agent-style skills: recursive discovery of ~/.ravyra/skills
                   (created if missing), SKILL.md frontmatter parsing and
                   validation, name-collision rules, advertised() catalog

  ── model transport [infrastructure] ──────────────────────────────────────────────────────
  llm.rs           LlmClient: registers the single local OpenAI-compatible
                   scoville provider, folds its stream events, ```tool block
                   extraction, visible_reply(), fetch_context_window(), cancel
                   watcher. The wire protocol itself is scoville's, not ours
  net.rs           Shared HTTP policy for BOTH transports: redirect budget, head
                   cap, zip-bomb bound, timeouts, status verdicts. scoville's
                   provider and the Tor stack read these instead of keeping
                   private copies
  tokens.rs        Character-class token estimation + live calibration against
                   the server's own usage.prompt_tokens
  compaction.rs    Layered context compaction: hysteresis trigger, L1 tombstones,
                   10-section anchored summary with sticky carry-forward, archive
                   first, journal, graceful fallback

  ── prompt & persistence [infrastructure] ─────────────────────────────────────────────────
  prompt.rs        system_prompt(&Persona): identity reinforcement + tool rules
  plan.rs          Planning mode: PLAN.md parser, progress math, <plan_reminder>
  memory.rs        Durable facts + episodes from memory.jsonl for prompt injection
  notify.rs        stderr router: while the TUI owns the screen, warnings are
                   diverted into the diagnostic channel instead of stdout
  journal.rs       ~/.ravyra/journal.md — the one durable artifact that is Ravyra's
  session.rs       Append-only JSONL transcripts scoped by working directory

  ── agent loop [api] ───────────────────────────────────────────────────────────
  agent/
    mod.rs         WorkerCommand enum, run(): internet setup → one-shot | TUI
    worker.rs      The interactive worker: command handling, worker state
    turn.rs        One turn: stream → parse → dispatch or finish, compaction gate
    loop_guard.rs  No-progress repetition detection (NOT a round cap)
    prompt.rs      init_session(): system message assembly
    one_shot.rs    Buffered single-message conversation
    internet.rs    Tor bootstrap + the online/offline decision
    diff.rs        Old/new edit previews (neutral `EditPreview`; resolves
                   paths through `ToolContext::resolve_file_path`)
    doctor.rs      Endpoint + local-backend probes (/doctor)
    attach.rs      @path parsing and image attachment resolution
    vision.rs      Image payloads, MIME sniffing, multimodal messages
    summarize.rs   Short human-readable tool result descriptions
    testutil.rs    Test helpers shared by the agent submodules

  ── MCP servers [infrastructure, cli in api] ──────────────────────────────────────────────────────────
  mcp/
    mod.rs         mcp::McpConfig / McpManager / McpAction re-exports
    config.rs      mcp.yaml launch recipes: name, command, args, env, enabled
    client.rs      stdio newline-delimited JSON-RPC 2.0, stderr tail, process
                   group shutdown; initialize → tools/list → tools/call
    manager.rs     live server lifecycle, tool discovery, tool call conversion,
                   apply() for /mcp + CLI management
    registry.rs    process-wide live MCP tool names/schemas shared by llm.rs
                   and tools::tool_schemas
    cli.rs         `ravyra mcp list|install|remove|enable|disable`

  ── tools [infrastructure] ────────────────────────────────────────────────────────────────
  tools/
    mod.rs         dispatch() match, ToolContext, tool_schemas(), gutter and
                   truncation helpers, the remember tool
    read.rs        cat -n gutter, offset/limit, marked truncation
    write.rs       read-before-overwrite guard, receipt-not-echo
    edit.rs        exact string match, fail-closed ambiguity, verify-by-return
    bash.rs        persistent cwd, combined bounded output, timeout, bg jobs
    jobs.rs        list/poll/kill/prune background jobs
    seek.rs        ranked search, symbol index, path finder, byte budget
    view_image.rs  decode + downscale + attach as a vision input
    internet/      the only network-facing tool (see below)
    draw_picture/  persistent RGBA raster studio + undo + palette + font
    sound/         additive synthesis → WAV, mix, sequence

  ── TUI [api] ──────────────────────────────────────────────────────────────────
  tui/
    mod.rs         run_tui(): panic hook → setup → onboarding → loop → restore
    terminal.rs    alternate screen, raw mode, capture, panic hook
    onboarding.rs  first-run persona gate
    startup.rs     server probes, context-window resolution, session seeding,
                   worker spawn — the order is load-bearing
    bridge.rs      Worker bridge: dispatch() (pure), start_turn(), drains
    event_loop.rs  drain → queue flush → draw → poll input
    app/           24 modules: state, input, layout, render, transcript, cards,
                   mouse, selection, scroll, palette, commands, events, turn,
                   sessions, images, clipboard, git, status, overlay, editing,
                   model, text, throughput, testkit
    chrome/        theme.rs (5 themes + their symbols), glyphs.rs (ASCII
                   fallback), widgets.rs
    dialogs/       settings.rs (/models /customprovider /persona /themes
                   /sessions), preview.rs
                   (Ctrl+D full-file), persona.rs (two-page form)
    render/        markdown.rs, kitty.rs (inline images), wrap.rs, textfield.rs
```

~69,000 lines of Rust including inline tests. The bulk is `tools/` (~25,500 —
`internet` alone is ~5,545), then `tui/app/` (~10,200), then `agent/` (~4,800).
Run the recount command above before quoting a number.

### Data flow

1. `main` parses CLI into `ArgMatches` first (the endpoint arguments need their
   clap *value source*, which `Cli::parse()` throws away), then builds `Config`.
2. `agent::run` sets up the shared Tor client (degrading to Offline Mode, never
   aborting), then branches: `one_shot::run` or `tui::run_tui`, which spawns
   `agent::worker` on a tokio task. The TUI probes the server for the context
   window before building `App`; the same resolved window sizes the worker's
   `CompactionPolicy`.
3. Each turn (`agent/turn.rs`): compaction check → `LlmClient::chat_stream` →
   parse the reply. A ```tool {...}``` block goes through
   `tools::dispatch(&mut ToolContext, …)`; the JSON result is fed back as a
   `role: "user"` message prefixed `TOOL_RESULT:`; repeat. No artificial round
   limit. Otherwise the turn is done.
4. Every session is `~/.ravyra/sessions/session-<unix-ts>.jsonl`: line one is a
   metadata record with the canonical `working_dir`, every later line is a
   message appended immediately (crash-safe by design — keep it that way).
   `/sessions` lists only files whose stored `working_dir` matches `--workdir`;
   restoring swaps the worker's session, resets tool runtime state
   (read-state/cwd/jobs) and rebuilds the view.
5. In the TUI the worker streams deltas as `UiEvent`s and runs side-effectful
   tools immediately — no approval prompts. The main loop flushes `App.queue`
   whenever the agent goes idle. `Esc` sets the shared `AtomicBool` cancel flag
   that the stream *and* the tool guards race.

### Tool protocol (read before changing `agent/` or `llm.rs`)

- Tools are **not** OpenAI native function-calling. The model emits tool calls
  as text: ```tool {"tool": "...", ...}``` JSON blocks; `llm.rs` extracts
  **every** block in the message and `agent/` strips them from visible text.
- A message may carry **several** tool calls. Independent ones run concurrently
  through `tools::fanout`; results are always pushed back **in issue order**,
  because an out-of-order result set makes the model lose the thread, which costs
  more than the parallelism saves.
- `fanout::PARALLEL_SAFE` is the whitelist (`read`, `seek`, `view_image`) — tools
  that take `&ToolContext` and touch no persistent session state. `bash` is
  excluded on purpose: it owns the session's working directory, so two of them
  racing would make `pwd` a lie. `fanout::is_parallel_safe` is the single definition;
  anything not whitelisted runs sequentially, and a mixed batch is *split*, not
  guessed at.
- `fanout::MAX_BATCH = 8` caps one turn. Overflow is dropped with a note rather
  than executed, so a model emitting fifty blocks costs one turn, not fifty.
- **There is no dependency DAG, and that is a measurement, not an oversight.**
  Stage 3 was built and declined: over 1272 assistant messages only 10 (0.8%)
  carried more than one tool call, and those batches are flat — 2s and 3s, one 6.
  Flat is already optimal as one consecutive run, so a topological executor would
  have no edges to schedule. The rationale lives in the `fanout.rs` module doc.
  Revisit only if the batching rate rises *and* the batches grow edges.
- Tool results are injected as `role: "user"` messages prefixed `TOOL_RESULT:`.
- Tool failures become JSON `{"ok": false, "error": "..."}` — the loop must never
  abort on a failed tool.
- Adding a tool = implementation in its own `crates/infrastructure/src/tools/<name>.rs` + match arm in
  `tools::dispatch` + entry in `tools::tool_schemas` (injected into the system
  prompt) + a rule in `prompt.rs` if the behavior needs explaining. Follow the
  Tool Ergonomics section below.

Current tools (13 named dispatch arms): `read`, `write`, `edit`, `bash`, `jobs`,
`seek`, `remember`, `journal`, `context`, `internet`, `draw_picture`, `sound`,
`view_image`, plus one dynamic `mcp__` arm — `view_image` is only advertised to
image-capable models, so the arm count and the advertised count differ on
purpose.

`context` lets the agent read its own budget: `context::ContextHandle` publishes
a snapshot the worker refreshes each turn, and the tool reports tokens used,
window size and what compaction has dropped. It is the only tool that takes no
arguments at all.

`mcp__` is the one dynamic tool family: `McpManager` starts enabled servers
from `~/.ravyra/mcp.yaml` at boot, publishes their tools as
`mcp__<server>__<tool>` in `mcp::registry`, and `tool_schemas(config)` appends
those schemas to the system prompt. `llm.rs::is_tool_call` and `tools::dispatch`
consult the same registry, so a tool installed or toggled with `/mcp` becomes
callable immediately (the worker re-seeds `session.messages[0]`). Flat call
parameters are preferred; `{"arguments": {...}}` works but mixing both shapes
fails closed. A single PNG image block is passed through the same `image`
channel as `view_image`; other non-text blocks become compact receipts.

`view_image` is the one conditionally advertised built-in tool: `tool_schemas(config)`
only appends its schema when `config.model_supports_images` is set, so a
text-only model never sees a tool whose payload would be dropped. The dispatch
arm still exists and fails loudly with the setting that would enable it, so a
stale or hand-written call is explained rather than silently ignored.

`internet` is the only network-capable tool. It exposes `search` / `fetch` /
`download` / `video` over hand-rolled HTTP/1.1 on Arti `DataStream`s (no
external tor service, no curl), plus a loopback SOCKS5 relay that lets yt-dlp
share the same circuit. Its submodules: `tor.rs` (the shared client),
`http.rs` (the wire protocol), `connectivity.rs` (the startup probe),
`search.rs` / `page.rs` / `dom.rs` / `html.rs` (extraction), `download.rs`,
`socks.rs`, `yt_dlp.rs`.

## Configuration

Everything resolves in `crates/api/src/main.rs` (clap) → `crates/infrastructure/src/config.rs` (`Config`).

| Flag / env | Default | Meaning |
|---|---|---|
| `--base-url` / `RAVYRA_BASE_URL` | `http://127.0.0.1:8080/v1` | Inference endpoint (loopback-only); omit it to take the default |
| `--model` / `RAVYRA_MODEL` | `qwen4-35b-a3b-ud-iq4_xs` | Model id |
| `--api-key` / `RAVYRA_API_KEY` | unset | Optional bearer token for the local endpoint; prefer the env var — this flag lands in shell history |
| `--workdir` | `.` | Directory the agent works in |
| `--home` / `RAVYRA_HOME` | `~/.ravyra` | Settings, sessions, memory, model config |
| `--no-internet` / `RAVYRA_OFFLINE` | unset | Skip the reachability probe and Tor entirely |

TUI-only environment (read by `tui/chrome/`, `tui/app/`, `tui/render/`):

| Env | Default | Meaning |
|---|---|---|
| `RAVYRA_THEME` | `dark` | light variants of the palette |
| `NO_COLOR` | unset | any value strips color (bold/underline still carry meaning) |
| `RAVYRA_GLYPHS` | auto (locale sniff) | `unicode` / `ascii` glyph sets; `nerd` is an alias for `unicode` |
| `RAVYRA_INLINE_IMAGES` | auto (`TERM_PROGRAM`) | `off`/`0`/`no` forces Kitty graphics off |
| `RAVYRA_CONTEXT_WINDOW` | unset | explicit context-window override |

`--no-internet` is a clap flag with `require_equals = true` and
`num_args = 0..=1`. That is not decoration: without `require_equals`,
`--no-internet "hi"` swallows the message as the flag's value. Keep it.

`Config::from_cli` canonicalizes `workdir`, expands `~` in `home`, creates the
home dir and trims trailing `/` from `base_url`. Don't bypass it.

### Files under `~/.ravyra/`

| File | Owner | Notes |
|---|---|---|
| `persona.yaml` | `persona.rs` | user profile + ravyra profile; identity, no defaults |
| `settings.yaml` | `settings.rs` | appearance only — today just `theme` |
| `models.yaml` | `models.rs` | endpoint, model, thinking, vision, token profile |
| `mcp.yaml` | `mcp/config.rs` | installed MCP server launch recipes (command, args, env, enabled) |
| `skills/<name>/SKILL.md` | `skills.rs` | one folder per skill; the folder is created on startup if missing |
| `memory.jsonl` | `memory.rs` | append-only facts *and* episodes, each namespaced by `scope` |
| `journal.md` | `journal.rs` | the personal journal (`scope: mine`), injected at session start |
| `projects/<slug>/journal.md` | `journal.rs` | the project journal (`scope: ours`), dies with the tree |
| `sessions/*.jsonl` | `session.rs` | transcripts + `compaction_checkpoint` records |
| `compaction-<ts>.jsonl` | `compaction.rs` | pre-compaction archive, one per compaction |
| `compactions.jsonl` | `compaction.rs` | compaction journal |
| `draw-picture-state.json` | `tools/draw_picture/` | the persistent canvas |
| `tor-*` | `tools/internet/` | Tor state and cache |

**Personas.** `prompt::system_prompt(&Persona)` weaves both profiles into the
system prompt. **Identity has no defaults**: an unset field is omitted, never
replaced by a hardcoded fallback — a default there would be an identity the
user never chose, and it silently contradicts the configured profile. The name
is the floor; with an empty profile the prompt says only "You ARE Ravyra."

**The user's name never appears in this repository — never, in any file.** No
name, age, place, occupation, email, handle or any other identifying detail of
the user, in source, tests, fixtures, comments, doc examples, sketches,
commit messages or docs. This is absolute, not a guideline: the name is
private data, and a repo is public by default. Test fixtures use synthetic
placeholders (`Alex`, `test-user`, `alice`) that carry no information about
anyone who ever ran the harness. A real name in a fixture is a leak even when
it looks harmless, because it is the one string that identifies a person and it
travels with every clone and fork. If a doc sketch needs a name, write a
placeholder. If you find yourself typing a real one, stop and substitute — and
if you find one already committed, remove it and treat it as a leak to report,
not a typo to fix quietly.

On the first TUI start with a missing name or `setup_done: false`,
`tui/onboarding.rs` pops the two-page form in `tui/dialogs/persona.rs`
(page 1 = user, page 2 = ravyra; Enter saves, Esc skips and writes nothing). The
same form is reachable any time via `/persona`. One-shot mode never shows it.

**`models.yaml` fields.** `base_url`, `model`, `api_key`, `thinking`
(`off/low/medium/high/extra high`, with alias tolerance like `hight`,
`extra_hight`, `max`), `vision` (`auto`/`on`/`off`), `thinking_style`,
`token_profile`.

**URL policy.** Local-only, unconditionally: `is_local_base_url` (in
`models.rs`) parses the URL and matches the *host* against an exact loopback
allow-list, rejecting userinfo, non-HTTP(S) schemes and anything unparseable.
There is no hosted endpoint to validate against — the harness serves local
models only. `api_key` is optional: an unset key is not an error.

`thinking_style` selects the *request shape* the endpoint expects, because the
vendor shapes are mutually exclusive and a strict OpenAI-compatible server
rejects unknown body keys: `none` (default — sends no reasoning field at all),
`openai` (flat `reasoning_effort`), `nested` (`reasoning: { effort }`),
`chat_template` (llama.cpp's `chat_template_kwargs: { enable_thinking: true }`).
Exactly one shape per request. Set it with `/customprovider`.

**The level and the style are two fields where the request carries one
parameter**, and the form says so instead of letting them drift apart
(`ModelDialog::thinking_advisory`). With a level chosen and style `none`, *no*
reasoning field goes out — the safe default silently discards the level, which
reads as a bug when the form still shows `thinking high`. `chat_template`
collapses every level onto the same boolean, so the level cannot vary there.
Both are legal, so neither is rejected: the dialog prints a warning line under
the fields (error colour for `none`, gutter colour for `chat_template`). Keep
that advisory in sync with `LlmClient::with_thinking` — it is the only place a
user learns which shape actually left.

`token_profile` selects which character-class weights estimate context use:
`generic` (default) or `conservative` (every class priced 25% higher, for an
endpoint whose tokenizer is unknown). It is a property of the *server and
model*, so it lives with the endpoint and resets its calibration on a model
change.

**Context window discovery.** At TUI startup `tui/startup.rs` calls
`LlmClient::fetch_context_window()`, a best-effort `GET {base_url}/models`
(short timeout) whose window is parsed by scoville's `ModelInfo` — the typed
entry carries `context_window`, resolved from the preference chain
`max_model_len`, `context_length`, `max_context_length`, `n_ctx`,
`meta.n_ctx`, `limit.context` (zeros rejected as unknown). Ravyra only picks
the entry for the configured model (single-entry exception) and reads the
typed field; don't re-parse the raw JSON again.
Precedence: `RAVYRA_CONTEXT_WINDOW` env → server-reported → 32_768 fallback.
Resolution lives in `compaction::resolve_context_window` — the TUI usage bar
and the worker's compaction policy share the one resolved value. Don't
hardcode the fallback back in as the default path.

**Slash commands** (`tui/app/commands.rs`): `/help`, `/clear`, `/models`,
`/customprovider`, `/persona`, `/plan on|off|status`, `/sessions`, `/skills`,
`/mcp`, `/themes`, `/doctor`, `/quit`, plus one dynamic `/skill:<name>` entry
per installed skill (the generic `/skill:` command is gone).

**Skills.** `skills::discover` scans `~/.ravyra/skills` recursively for
folders containing a `SKILL.md` (frontmatter: `name`, `description`,
`disable-model-invocation`), creating the folder on startup if absent. It runs
once per agent run in `agent::run` (warnings via `notify::note`, never fatal)
and once more inside `/skills` and `/skill:<name>`, so skills installed mid-run
are usable without a restart. `agent/prompt.rs::skills_note` advertises only
name + description + path — full instructions stay out of context until the
model `read`s a `SKILL.md`. `disable-model-invocation: true` hides a skill
from the prompt but keeps it callable via `/skill:<name>`, which expands in
`tui/app/input.rs::handle_enter` *before* the normal send path so queueing,
interjection and history treat it like any other message. The expanded message
renders in the transcript as a compact boxed **Skill card**
(`TranscriptItem::Skill`, built by `tui/app/turn.rs::user_item` via
`skills::parse_forced_skill`): headline `Skill: <name> loaded`, the first three
markdown lines folded, Ctrl+O opens the whole instructions — display-only, the
model still receives the full text. The slash palette
lists one dynamic `/skill:<name>` command per installed skill (cached in
`App.skill_commands`, rebuilt by `App::refresh_skill_commands` while the
palette is open, on Enter, and from the `/skills` arm) — there is no generic
`/skill:` palette entry, so every offered skill command names a skill that
really exists on disk. A malformed skill is
skipped with a warning; a name collision keeps the first discovered skill.

**MCP management.** Both `ravyra mcp list|install|remove|enable|disable` and
`/mcp [list] | install | remove | enable | disable` edit the same `mcp.yaml`:
CLI edits the file directly (changes take effect on the next launch), while
`/mcp` goes through `WorkerCommand::Mcp` so servers start/stop live and the
system message is re-seeded. `McpClient::spawn` uses stdio newline-delimited
JSON-RPC 2.0 (`2024-11-05`), keeps a bounded stderr tail for launch failures,
and kills the child's whole process group on shutdown. Startup failures are
non-fatal (`notify::note`), and `mcp::registry` is the single live tool list
shared by extraction, schema generation and dispatch.

Aliases: `/models` → `/model`; `/customprovider` → `/provider`; `/sessions` →
`/session` `/resume`; `/themes` → `/theme`; `/doctor` → `/health`
`/diagnose`. Everything else typed with a leading `/` goes to the model.

**`/models` vs `/customprovider`.** `/models` asks the configured endpoint for
its catalog and opens a single-select picker (`settings::ModelPicker`); the
chosen id is saved to `models.yaml` like any other model change. Only the id
moves — endpoint, key, thinking style and vision are cloned from the live
config, so a switch cannot drop the key. There is no
`[provider/]id[:thinking]` pattern grammar any more: the picker is the only way
to choose a model, which is why `model_pattern.rs` is gone. `/model` remains as
an alias, and an argument to either is a usage error rather than a model id.

`/customprovider` is the endpoint form: URL, model id, API key, thinking mode,
thinking style, vision and tokenizer profile — the fields of `models.yaml`.
The API key is a real field, not a carried-through value: it is prefilled from
the live config, drawn as `•` per character so the secret does not outlive the
dialog on screen, and an empty field means *no key* (`api_key: None`, no
Authorization header) rather than a blank one the endpoint would reject.
`ModelConfig::summary` never includes it, so applying the form cannot print the
key into the transcript.

`/doctor` forwards to the worker instead of answering locally, because it
blocks on a network probe. It checks the two things a turn needs at once: the
configured endpoint answering, and the well-known local backends (llama.cpp,
Ollama, LM Studio, vLLM, Strata) on their default ports. A failed turn names
one of those and leaves the other to be guessed at; this checks them together.
The endpoint probe uses a fresh cancel flag — a flag left set by an interrupted
turn would report the endpoint as unreachable without ever asking it, which is
the one command you reach for when something is already broken.

## Tool ergonomics (core-tool design rules)

The tool layer implements these contracts; when touching
`crates/infrastructure/src/tools/`, keep the contracts and their rationales
intact. **The model is the user**: a fast, literal-minded newcomer that reads
every error verbatim and forgets nothing in its context. A tool is *effortless*
when (i) the agent can infer correct usage from description+schema alone,
(ii) successes return exactly the information needed to decide the next action
and no more, and (iii) failures carry the remedy, so recovery takes one step.

### The eight principles

- **P1 — Optimize the loop, not the call.** Cost ≈ context re-read × turn count.
  A tool saving 500 tokens but forcing two verification calls is a net loss.
  Justify by iterations-per-task first, tokens-per-call second.
- **P2 — Keep evidence contiguous.** What is not in context does not exist.
  Never split an atomic unit (function body, stack trace) across calls; if
  output must be truncated, state the policy and what is missing.
- **P3 — Errors are prompts.** Every error states the violated invariant, the
  observed state and the corrective action (ideally the exact parameter to use).
  Deterministic errors so the agent learns a stable recovery within one episode.
- **P4 — Guardrails before mutation.** Validate before side effects; ambiguity
  fails closed. The harness — not the model's good intentions — enforces
  read-before-write/edit and match uniqueness.
- **P5 — Token economy.** Every observation is re-processed on every later turn.
  Return only high-signal payloads (counts over dumps, edited region over whole
  file); keep a hard response ceiling and state it in the description.
- **P6 — Least authority, legible consent.** Grant the minimum authority the
  loop needs; make boundaries visible in the tool surface, not buried in config.
  A denial that does not explain the policy invites an identical retry.
- **P7 — The description is the interface.** The model sees only name,
  description and schema. Descriptions are loaded every turn — documentation,
  prompt and cost center at once.
- **P8 — Design for self-repair.** Every failure has a one-step recovery path;
  every success carries the evidence to verify it without another call.

### Per-tool contracts

- **read** — `cat -n` gutter, 1-based (gutters serve navigation/citation only;
  never address edits by line number). `offset`/`limit` with server-side
  defaults (2000 lines / 50KB). Truncation markers name the exact retrieval
  offset. Missing files fail with a remedy; directories and binaries fail with a
  bash remedy instead of garbage. A successful read marks the path in
  `ToolContext` read-state.
- **write** — refuses to overwrite a file not read this session (P4); creates
  parent dirs; returns a receipt (path + bytes), never an echo. Content
  identical to disk is a no-op reported as `unchanged: true`. Full-content
  writes only — targeted changes belong to `edit`.
- **edit** — exact string match copied verbatim from read output; no line-number
  or diff-format addressing. Read-before-edit enforced. Empty `old_string` or
  `old_string == new_string` fail closed *before* match counting. 0 matches →
  whitespace/stale-content remedy; >1 matches → fail closed with the count and
  both remedies (`replace_all: true` or more context). Success returns the
  edited region with gutters (verify-by-return). Multiple disjoint replacements
  batch into one call via the `edits` array (P1).
- **seek** — ranked search over the tree, and the route for finding code
  *instead of* `bash` + grep/rg. Actions `grep`/`def`/`files`/`outline`; `def`
  finds where a symbol is *defined* — comments and strings never count — which is
  the difference between one real hit and two hundred mentions. Ranking is
  decomposed so a poor result is debuggable rather than mysterious: definitions
  outrank comments, files defining the symbol outrank files mentioning it,
  `src/` outranks `tests/`. Output is capped on a byte budget and the cap names
  what was hidden, in how many files, and how to narrow it — silent truncation
  reads as "there is nothing else", which is a lie the agent then acts on.
  Skips `target/`, `node_modules/`, VCS internals and files over 1 MB; `hidden`
  opts dot-directories back in. Read-only and context-shared, so it joins
  `fanout::PARALLEL_SAFE`. `read` stays correct once you know the file.
- **bash** — fresh shell per call, working directory persists (adopted via a
  trailing `pwd` capture); env vars, aliases and exit codes die with the
  process — the description says so. stdout+stderr combined into one file in
  order (never split), exit code always reported. Head+tail truncation with a
  loud marker. Timeout default 120s / max 600s; expiry returns partial output
  plus the remedy. No TTY. `run_in_background` returns a job handle immediately.
- **jobs** — list/poll/kill/prune; a finished job reports its exit code instead
  of an empty observation; missing *or* unknown ids fail with the live ids.
- **view_image** — decodes PNG/JPEG/GIF/WebP from the workdir, normalizes to
  RGBA, and returns it through the same `image` payload channel
  `draw_picture::view` uses (stripped from the text result by
  `take_tool_image`, so base64 never reaches the transcript or a tool card).
  Format is sniffed from bytes, not extension; oversized images downscale to a
  1568px max edge and the receipt names both sizes. >8MB is refused with a
  downscale remedy.

Dispatch-level guards shared by all file tools: an empty or missing `file_path`
is rejected explicitly (it would otherwise resolve to the workdir), and an
unknown `tool` name fails with the full valid-tool list plus a near-miss
suggestion.

### Descriptions & schemas

Every production-quality description states: (1) a one-sentence purpose; (2)
when *not* to use it and what to use instead (routing sentences prevent the most
expensive misuses); (3) semantics of non-obvious parameters (units, 1-based
indexing, what defaults mean); (4) the harness-enforced invariants; (5) one
minimal example where the call shape is not obvious; (6) the recovery path for
the most likely failure. Voice: imperative, second person. No motivation, no
marketing — every sentence must prevent an error, route a decision or state a
contract.

**Test descriptions, don't proofread them**: run agents against the tool with
only its description+schema, collect their questions and errors, fold each back
into the text. A description that has never survived contact with an agent is a
draft.

Schemas: flat, stable `snake_case` names; the same concept keeps the same name
everywhere (`file_path` in read/write/edit); closed sets go in enums; `required`
stays minimal and semantically honest — a required parameter that usually has a
default makes the model resolve the contradiction by hallucinating values.

Anti-patterns: *stringly-typed structure* (the shell's grammar is the sanctioned
exception); *required-by-omission*; *speculative generality*.

### Observations & state

Prefer model-familiar formats (`cat -n` gutters, ripgrep-style output) over novel
JSON envelopes — pretraining makes them free to interpret. Truncation must be
loud and actionable. Mutations return receipts; queries return answer-shaped
payloads. Never echo content the model just emitted.

Classify harness state and say so where the model can see it: *durable*
(filesystem), *session-persistent* (cwd, read-state, jobs — one agent run),
*call-local* (env vars, exit codes). Persistent state must be verifiable with
one cheap call (`pwd`).

### Review checklist for any tool change

- [ ] Read: gutter format; pagination defaults stated; truncation names the
      retrieval parameter; bad inputs fail with remedies.
- [ ] Write: read-before-overwrite enforced; receipt not echo; parent dirs
      created; targeted changes routed to edit.
- [ ] Edit: string-match addressing only; ambiguity fails closed with count +
      remedies; read-before-edit; success returns the edited region.
- [ ] Seek: budget reports what it hid and how to narrow; `def` distinguished
      from plain matching; search routed away from `bash`.
- [ ] Bash: state contract stated; streams combined + exit code; bounded
      truncation; timeout returns partial output + remedy; background handles
      pollable/killable; no-TTY stated.
- [ ] Descriptions: purpose, routing, invariants, recovery path; consistent
      parameter names; minimal `required`.
- [ ] Observations: familiar formats; loud truncation; receipts; nothing echoed.

`seek` is the search tool: ranked, budget-aware, with a symbol index (`def`) and
a path finder (`files`). It ended the "no `glob`/`grep` tool exists yet" state.
The routing is one-directional for now: `seek`'s own description says to use it
*instead of* `bash` + grep/rg, but **`bash`'s description does not yet mention
it**, so nothing pulls a model off `rg` once it has committed to the shell. Add
that sentence to `bash`'s schema before claiming search is routed; until then,
treat `seek` as discoverable but not self-advertising.

## TUI Design Spec

Requirement keywords follow RFC 2119. Inline "(not implemented)" markers flag
aspirational items.

### 1. Frame & terminal lifecycle
- MUST run in alternate screen + raw mode; restore on exit, panic and Ctrl-C
  (panic hook in `tui/terminal.rs`, crossterm). Every `setup()` is followed by
  exactly one `restore()`.
- Render on demand (dirty flag + events), not per event; handle resize and
  reflow cached layouts; keep frames under ~16 ms (the tick targets ~30 fps;
  `POLL_INTERVAL` is 5 ms).

### 2. Layout & panes
- Five panes (`tui/app/layout.rs`): header (3 rows), conversation, optional
  side panel, input, status bar (1 row).
- The side panel owns a full-height column on the **left**; the conversation and
  the input pane stack inside the **right** column, so the input box lines up
  exactly with the conversation box above it.
- The panel appears at ≥84 columns (32 wide) or ≥68 (28 wide) and is dropped
  below that so the conversation keeps full width. It shows model, context,
  tokens and the Tor route.
- `panel_shown(area)` is the single predicate for whether the panel column
  exists, and `input_width(area)` reports the columns left to the input pane;
  MUST measure the input's wrapped height with `input_width`, never `area.width`
  (the input no longer spans the terminal). `pane_layout` and `input_width`
  consult the same predicate so they cannot disagree.
- Conversation and side panel are disjoint *and* separated by `PANE_GUTTER = 1`;
  flush against each other their rounded borders share a column and read as one
  pane overriding the other. There is a test that no panes overlap at any size,
  and one that pins the panel to the left of the chat.
- The conversation keeps `CHAT_INSET = 1` empty cell on each side, so text never
  touches its border. `widgets::chat_inner_width(area)` is the single source for
  that width: the wrap width, the Kitty image anchors and the `draw_chat`
  padding all read it, and a differing value would misalign images against the
  text beside them. A test sweeps every panel width and fails if any
  conversation row puts a character in the cells inside the borders.
- `widgets::chat_text_rect(area)` is the single source for the text box's
  *origin*, and it is not the pane origin: the box is inset by the border **and**
  `CHAT_INSET`, so it sits at `area.x + 2` / `area.y + 1` and its width is
  `chat_inner_width = area.width - 4`. Mouse hit-testing and drag-select read
  this rect; recomputing it as `width - 2` or `x + 1` copies the wrong text. This
  bit once already — `mouse.rs` and `scroll.rs` both did it.

### 3. Mouse control
- MUST enable mouse capture (SGR 1006 for coordinates beyond column 223). Wheel
  scrolls the transcript; wheel over the input pane pages editor history; wheel
  scrolls an open overlay instead of the transcript.
- Click toggles tool cards; click-drag inside the conversation selects text,
  highlights it and copies to the clipboard on release. Selection ranges are
  measured against `chat_text_rect`, never the pane rect, and are half-open — a
  drag end must be `end.col + 1` to be inclusive. Shift-held drags pass through
  so native terminal selection keeps working.
- MAY: hover tooltips for truncated paths (not implemented), click-to-open OSC 8
  hyperlinks (not implemented).

### 4. Markdown parsing & rendering
- MUST parse with a real CommonMark parser (pulldown-cmark) into an AST; never
  regex-render streamed chunks.
- Render headings, nested lists, blockquotes, inline code, links, tables,
  fenced code; syntax-highlight fences with syntect (theme-aware).
- MUST wrap at pane width using display cells (unicode-width — CJK/emoji count
  as two). `tui/render/wrap.rs` wraps *before* drawing, because the viewport
  renders plain `Line`s through a `Paragraph` without `.wrap()`; span styles
  survive the split.
- Cache rendered blocks and re-layout only the tail block during streaming.

### 5. Tool call cards
- Every tool call renders as a collapsible card: name, one-line arg summary,
  status glyph; states queued → running (spinner + elapsed) → ok | error with a
  one-line result summary.
- MUST truncate large outputs with an expand hint; file edits render as diffs
  (`ToolDiff` old/new, −red/+green; the diff carries the mutated `path`).
- Ctrl+D on a diff-carrying card opens the full-file preview overlay
  (`tui/dialogs/preview.rs`): complete text with a line-number gutter and
  syntect highlighting, scrollable, dismissed with Esc or Ctrl+O. The overlay
  owns all keys while open.
- Tools run immediately; there is no approval gate. (The old inline approval
  modal was removed by design — don't add one without asking.)
- Cards are drawn as plain ratatui `Line`s with box-drawing glyphs inside the
  chat Paragraph viewport — never as overlay widgets or raw buffer writes.

### 6. Inline images
- `tui/render/kitty.rs` implements the Kitty graphics protocol: chunked APC
  transmit, place at cell coordinates, delete off-screen placements, cleanup on
  exit. Terminals without support get a labeled text placeholder.
- Detection is env-driven (`TERM_PROGRAM`, `TMUX`), never via stdin queries —
  protocol responses would contaminate the TUI's input stream.

### 7. Streaming UX
- Append tokens incrementally without full redraw; auto-follow the tail while
  streaming, stop following when the user scrolls up, show a "↓ new output" pill.
- Spinner with elapsed time while running; MUST support interrupt (Esc) that
  kills the stream but keeps partial output, visibly marked.
- Reasoning/"thinking" blocks are dimmed and never blend into normal replies.
  Each turn keeps its own: folded to 12 rows, Ctrl+O opens the newest one
  (`thinking_open` on the assistant item). The live streaming box pads to the
  same height so it never reflows per token.

### 8. Harness integration
- The agent loop is a state machine: idle → thinking → tool_call → running →
  done | error | cancelled.
- The UI is a pure function of the append-only transcript (Elm-style): events
  update state; the view never mutates it.
- Queue user messages while the agent runs; queued items stay editable and
  cancellable (`Ctrl+K` cancels the last one, `Ctrl+R` recalls it into the input).
- SHOULD (not implemented): subagent/parallel task rows with live status.

### 9. Input & editing
- Bracketed paste is enabled; multi-line editing with ↑/↓ history; cursor math
  via unicode-width.
- A `/` command palette and `@path` completion: ↑/↓ highlight a slash command,
  Enter runs the highlighted one (Tab only completes), else Tab completes the
  `@path` token under the cursor.
- Emacs-style line motion: `Ctrl+A`/`Ctrl+E` line start/end, `Ctrl+P`/`Ctrl+N`
  move lines, `Ctrl+W` kill word, `Ctrl+U` clear, `Ctrl+T` toggle last card,
  `Ctrl+O` open the newest thinking box, `Ctrl+D` preview, `Ctrl+C` quit.
- Layered Esc semantics: dismiss dialog > cancel stream > clear/blur input.
- MAY (not implemented): vi/emacs *modes* (the individual bindings exist).

### 10. Look & feel
- MUST ship a themeable palette honoring `NO_COLOR` and a 16-color fallback. All
  colors live in `tui/chrome/theme.rs`, all glyphs in `tui/chrome/glyphs.rs`.
- Five selectable themes persisted in `settings.yaml`: `Ravyra` (default, warm
  gothic amethyst), `Cherry`, `Forest`, `Ocean`, `Orange`. Every color must flow
  through `tint()` so light variants and the ANSI-16 fallback stay in sync.
- Each theme owns an **identity mark** (`ThemeName::symbol()`: 🐦‍⬛ 🍒 🌲 🐟 🍊) and
  every identity chip draws `glyphs::mark()` — header, status bar and transcript
  labels — so switching theme changes the mark everywhere at once. The theme
  picker introduces each row with its own symbol, and `symbol_ascii()` stands in
  for terminals without emoji. Every symbol MUST measure exactly two display
  columns (`every_symbol_is_two_columns_wide`), because the header lays lines
  out with `UnicodeWidthStr` and any other width shifts every column after it.
  The pre-rename names (`Purple`, `Dracula`, `Green`, `Blue`) stay as aliases in
  `from_name`, so a `settings.yaml` written by an older build resolves instead of
  falling back to the default.
- Slim header bar above the chat pane; model/context info lives in the left
  side panel on wide layouts.
- Label transcript roles inline (`[<user name>] ★ >`, `[Ravyra] <theme symbol> >`)
  and give the input pane a `★ <user name>` title. The user's label is the name from
  `persona.yaml` (`Persona::display_name()`), never an anonymous `[USER]` slot;
  `App::user_name` is the single source it renders from.
- MUST NOT encode meaning in color alone (accessibility).

### Layout sketch

```
╭────────────────────────────────────────────────────────────────────────╮
│ 🍒 RAVYRA v0.2.1                                                         │
╰────────────────────────────────────────────────────────────────────────╯
╭──────────────────────────╮ ╭───────────────────────────────────────────────╮
│  ⚙ info                  │ │  [Alex] ★ > check the weather?                │
│  Model   name: qwen4-35b │ │  [Ravyra] 🍒 > of course~ ♡                     │
│  Context 31.1% / 131k    │ │  ┌─ [TOOL: weather_api] ─────────────────────┐│
│  Tor     route: de-entry │ │  │ ▸ get_forecast(city="Neo-Tokyo")          ││
│                          │ │  │ ✔ 22°C, sunny                             ││
│                          │ │  └───────────────────────────────────────────┘│
│                          │ │  [Ravyra] 🍒 > all done~ ♡                      │
╰──────────────────────────╯ ╰───────────────────────────────────────────────╯
                             ╭───────────────────────────────────────────────╮
                             │ ★ > _                                         │
                             ╰───────────────────────────────────────────────╯
──────────────────────────────────────────────────────────────────────────────
 ready · qwen4-35b · 31.1% ctx
```

### 11. Prior art
**ratatui + crossterm** (the foundation), **Codex CLI (Rust)** (closest
reference), **Claude Code (Ink/React)** (streaming transcript UX), **Gemini CLI
/ OpenCode (Bubbletea)** (alternate-stack comparison), **glamour** (markdown →
ANSI), **aider** (input editing, diffs).

## Conventions

- **The user's name never appears in this repository.** Source, tests, fixtures,
  comments, doc examples, layout sketches, commit messages — none of them.
  Fixtures use synthetic placeholders (`Alex`, `test-user`, `alice`). See the
  rule under *Files under `~/.ravyra/`* for why it is absolute.
- **Errors**: `anyhow::Result` with `.context(...)` at every fallible boundary.
  Never `unwrap()` on I/O or network paths.
- **JSON**: dynamic data is `serde_json::Value` built with `json!{}`; typed
  structs only where they earn their keep (`Config`, `ModelConfig`, `ToolDiff`).
- **Modules**: every `.rs` file starts with a `//!` doc comment saying what it
  is; public items get `///`. The module docstrings in this repo carry the
  *rationale*, not just the description — keep that habit.
- **TUI safety**: `terminal::setup()` / `terminal::restore()` stay paired, and
  the panic hook restores before any panic escapes. Don't spawn threads that
  write to stdout inside the TUI.
- **Diagnostics**: while the TUI owns the screen, stderr is not yours. Route
  warnings through `notify::` into the diagnostic channel (`tui/bridge.rs`),
  which surfaces them as transcript notes. `notify::set_sink(None)` hands stderr
  back on the way out.
- **Threading**: the TUI event loop and the agent worker communicate exclusively
  through `mpsc` channels (`WorkerCommand` in, `UiEvent` out). No shared state.
- **Styling**: all colors in `tui/chrome/theme.rs` (accessor fns only — the raw
  consts are private), all glyphs in `tui/chrome/glyphs.rs`. Widgets and app code
  must not hardcode colors or Unicode glyphs.
- **Measure display width, never `chars().count()`** (`unicode_width`). Identity
  marks are emoji and occupy two cells, so a `chars().count()` on a line holding
  one under-measures it and lets whatever sits beside it slide underneath.
  Anything that sizes a string it is about to lay out goes through
  `UnicodeWidthStr`.
- **Path resolution has ONE owner**: `ToolContext::resolve_file_path` (joined
  onto the *persistent bash cwd*, then confined to the workdir). Never re-implement
  it. `agent/diff.rs` used to join against `config.workdir` with no confinement,
  which meant the diff preview read a different file than the tool wrote whenever
  the model had `cd`'d, and read absolute paths outside the workdir. A second
  resolver is a second set of bugs — call the owner.
- **Layering**: `agent/` may import `tui::app` only at the event boundary (the
  worker builds `UiEvent`s). Anything in `agent/` that produces data for the UI
  returns a neutral type and lets the worker map it — `diff.rs` returns
  `EditPreview`, the worker maps it to `ToolDiff`. A core module that names a
  widget type is a core module pointed the wrong way.
- **Tests**: inline in the module they cover. Pure functions (tool-call
  extraction, context parsing, cell-width wrapping, pane geometry, dialog state
  machines) are the easy wins — test them when you touch them. A guard test must
  fail on the bug it guards: revert the fix and watch it go red, or it is
  decoration. (`diff.rs`'s confinement test passed against the buggy code at first
  because the outside file didn't exist — the read failed for an unrelated reason.)
- **Dialogs**: split a modal into a pure `handle_key` state machine and a `draw`
  fn, so the event loop stays thin. `dialogs/settings.rs` and
  `dialogs/preview.rs` mirror `dialogs/persona.rs`.
- Keep functions small and single-purpose. The harness is ~69,000 lines; resist
  bloat — new capabilities fit the existing module boundaries or create a new
  one. The last three commits were all splits (`tui.rs` → modules,
  `app.rs` → 24 modules, `agent.rs` → 10 modules); a new 2000-line file is a
  regression, not a feature.

## Gotchas

- **SSE parsing is scoville's, not ours.** `llm.rs` folds `StreamEvent`s into
  `<thinking>` blocks and owns the cancel/timeout race; it never touches
  `data: ` lines or `choices[0].delta.content` itself. There is no native
  function-calling path — tool calls are text blocks, by design.
- **The provider id is recorded, not assumed.** The local endpoint registers as
  `"ravyra"` (`LOCAL_PROVIDER_ID`); `LlmClient` records the id it actually
  registered and aims every request at that, because a request aimed at an
  unregistered id fails with "provider not found". A failed re-registration
  clears the id: scoville keeps the previous registration as default, so
  leaving a stale id in place would keep answering from an endpoint the user
  just switched away from.
- **Compaction token counts are a calibrated heuristic**, not real tokenizer
  counts. The `ClassWeights` in `tokens.rs` were fitted against **one** server
  with ~10% margin. Once the server reports `usage.prompt_tokens`,
  `TokenCalibration` adopts the server's own ratio (the first report seeds it;
  the 2-sample gate still holds `apply` back) and de-flates every observation by
  the correction actually applied, so the fixed point is the true ratio — not
  its square root, which is what left the meter permanently low and compaction
  starting late. Under-counts are corrected in full, over-counts half-way,
  clamped 0.5×–4×.
  `TokenProfile` is the knob for an unknown tokenizer; the meter resets on a
  model switch, because a correction measured against the wrong tokenizer is
  worse than none. Before any mutation the pre-compaction state is archived to
  `~/.ravyra/compaction-<ts>.jsonl` and every compaction is journaled to
  `~/.ravyra/compactions.jsonl`.
- **The summary contract has 10 sections** (`compaction::SUMMARY_SECTIONS`):
  OBJECTIVE, ENVIRONMENT, STATE, DECISIONS, ERRORS & LESSONS, USER FACTS, VOICE,
  SELF NOTES, NEXT STEP, OPEN QUESTIONS. Indices 3–7 are *sticky* — carried
  forward verbatim, because paraphrase is exactly what flattens a voice and what
  loses the lessons. Section numbers are looked up by name, never hardcoded, so
  reordering the contract cannot silently retarget a section.
- **Tombstones** replace stale `TOOL_RESULT` content with an honest mask and
  never remove messages, so tool-call pairing stays intact. Compaction rewrites
  the in-memory list *and* appends a `compaction_checkpoint` record; `Session::load`
  replays from the latest checkpoint, so a `/sessions` restore continues from the
  compacted context instead of re-seeding the system prompt and paying for
  another summarizer round.
- **`CompactionGate` closes permanently** once a compaction leaves usage at or
  above the trigger line — otherwise the trigger fires every round, compacts
  again and frees nothing. The user is warned exactly once and told to start a
  new session.
- **`bash` runs `bash -c` with no sandboxing** — intended for a local single-user
  harness. Don't add confirmation dialogs without asking. The working directory
  persists; env vars and exit codes do not. `Esc` kills a running command instead
  of waiting out its timeout (there is a test for it).
- **`internet` startup is a pure decision.** `agent/internet.rs::classify_internet_start`
  folds the reachability probe and the Tor bootstrap result into one verdict:
  `--no-internet` skips both, no reachability means Offline Mode, and a Tor
  bootstrap failure degrades to Offline Mode *carrying the real cause* instead of
  aborting startup. Only the `internet` tool is unavailable in those cases — file
  editing and local-model chat keep working. The one client is owned by
  `ToolContext`, reused by every call, dropped via `ToolContext::shutdown`.
- **The SOCKS relay is lazy.** `ToolContext.tor_proxy` is `None` until the
  `video` action first needs it, so a run that never downloads video binds no
  port. Restoring a session reaps jobs *and* stops the relay (there is a test).
- **Read-state for the write/edit guards lives in `ToolContext`, in memory only**:
  it resets every agent run and on session restore, and keys on canonicalized
  paths. A file changed by another process between read and edit is not detected.
- **Memory is append-only JSONL** at `~/.ravyra/memory.jsonl` and holds two kinds
  of record: `{"fact": …}` and `{"kind":"episode", …}`. `remember` rejects
  empty/overlong facts (max 500 chars). The most recent are injected at session
  start, and `remember action=recall` searches the rest — ranked by token
  overlap, not recency, since a scope filter alone reorders nothing useful.
- **Facts are namespaced by `scope`.** A project namespace sees its own facts
  plus every global one; entries written before scoping existed carry no `scope`
  field and land in the global namespace, so no old fact ever disappears.
- **The journal has two scopes.** `mine` is `~/.ravyra/journal.md` and follows
  the user everywhere; `ours` is `~/.ravyra/projects/<slug>/journal.md` and is only
  true of that codebase. An empty scope must not invent a directory — there is a
  test for exactly that.
- **The journal is optional by design.** `journal.rs` injects a token-capped
  excerpt of `~/.ravyra/journal.md` and the prompt says Ravyra may ignore it.
  Continuity should not become a leash — keep it that way.
- **`main.rs` parses `ArgMatches` before `Cli`.** `Cli::parse()` discards the
  value source, and `ArgSources` needs it to tell "the user typed this endpoint"
  from "this is the clap default" — which decides whether `models.yaml` wins at
  startup. Don't "simplify" that back.
- **An unknown theme name is reported, not swallowed.** `set_theme_name` returns
  `None` for a typo and `main.rs` notes it with the valid names. The fallback
  still happens (a wrong name must not stop the program). The `/themes` error
  lists its choices through `theme::all_names()`, derived from the enum — a
  rename that forgets a hand-written list would offer a name that no longer
  exists.
- **A wide symbol owns two buffer cells, and the second is a phantom.**
  `Buffer::set_stringn` resets the cell after a wide symbol and ratatui's diff
  skips it, so the terminal never draws it — the glyph itself covers both cells.
  Reading the raw grid therefore counts that cell as *unpainted background* and
  as a *phantom space* in row text, and its index in a row string no longer
  equals its column. Every test grid view goes through `testkit::rendered_symbols`
  (which skips continuations); column-sensitive assertions use
  `testkit::render_cells_at` and match on a cell's own `x`. This bit twice: the
  background-coverage check and the border-inset check both read the grid
  directly before.

## Known gaps / roadmap ideas

In rough priority order:

1. Session resume via CLI flag (`--session <path>`); the TUI `/sessions` picker
   already resumes sessions scoped to the current workdir.
2. Native OpenAI function-calling as a fallback when the model supports it.
3. Structured search tools (`glob`/`grep`) with bounded, shaped output so `bash`
   stops being the search path.
4. Tool-ergonomics telemetry: recovery rate, error-class histogram, post-edit
   re-read rate, observation token share.
5. Hover tooltips for tool cards / links (Design Spec §3 MAY).
6. OSC 8 clickable paths (Design Spec §3 MAY).
7. Broader agent-loop and compaction coverage against a live server.

Deliberately **not** on this list: a tool-call dependency DAG. Measured at 0.8%
of messages batching, with flat batches — see the `fanout.rs` module doc for the
number and the conditions that would reopen it.

Done since the first draft of this file: Esc cancel with partial output kept,
the gothic theme family + side-panel chrome, five selectable themes persisted in
`settings.yaml` each with its own identity mark, distinct `THINKING` blocks,
local `models.yaml` config, context window auto-discovery, cell-accurate
wrapping, the slash-command palette + `@path` completion, tool diffs, the
Ctrl+D full-file preview overlay, mouse-drag selection with clipboard copy,
workdir-scoped sessions + the `/sessions` resume picker, Kitty inline images,
the `journal` tool, the `sound` tool (synthesis, mix, sequence, cochleagram
analysis), the `internet` video action over a SOCKS relay, the `/doctor`
probes, the inline test suite, MCP server integration (`ravyra mcp` + `/mcp`),
the layered compaction pipeline with the 10-section anchored summary, the
`context` tool, namespaced memory with ranked `recall`, the two journal scopes,
and read-only parallel tool fan-out.
