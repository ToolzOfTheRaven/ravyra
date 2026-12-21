# AGENTS.md

Guidance for AI coding agents working on this repository.

## What this is

`pixy` is Pixy's own standalone agent harness, written in Rust. It is a
single binary with no runtime dependencies outside crates.io: it talks to any
OpenAI-compatible LLM server (`/chat/completions` with SSE streaming), runs an
agent loop with file/bash/memory tools, and offers two modes:

- **One-shot** — `pixy "some message"` prints the final visible answer (thinking/tool markup stripped) and exits.
- **Interactive TUI** — launched without a message; a ratatui chat interface
  with markdown-rendered streaming replies, collapsible tool cards, a message
  queue and full mouse support ("candlelit edition": warm
  plum/wine palette with rose + gold accents, plus a light theme, NO_COLOR and
  ASCII-glyph fallbacks).

The TUI is specified by the **TUI Design Spec** section below — check it before
changing UI behavior. (This file formerly pointed at `docs/`; the TUI design
notes and the tool-ergonomics paper were merged into here and the folder
deleted.)

## Commands

```sh
cargo build            # debug build (must stay warning-free-ish; see Conventions)
cargo build --release  # release binary at target/release/pixy
cargo run -- "msg"     # one-shot mode
cargo run              # interactive TUI (Ctrl+C quits, terminal is restored)
cargo test             # 540 inline unit tests (llm.rs, models.rs, tokens.rs, net.rs, settings.rs, session.rs, prompt.rs, compaction.rs, tools/, ui/)
cargo fmt              # rustfmt is available
cargo clippy           # clippy is available
```

There is no CI and no lint config file. Tests live inline in the modules they
cover (`mod tests`); `#[tokio::test]` for async code. Four tests are
`#[ignore]`d because they need a running local inference server
(`live_server_reports_context_window` and friends).

Counts in this file drift, so recount instead of trusting them:

```sh
find src -name '*.rs' | xargs wc -l | tail -1     # lines of Rust
cargo test 2>&1 | grep '^test result'             # tests passed / ignored
```

## Configuration

Everything is resolved in `src/main.rs` (clap) → `src/config.rs` (`Config`):

| Flag / env           | Default                      | Meaning                          |
|----------------------|------------------------------|----------------------------------|
| `--base-url` / `PIXY_BASE_URL` | `http://127.0.0.1:8080/v1` | OpenAI-compatible endpoint |
| `--model` / `PIXY_MODEL`       | `qwen4-35b-a3b-ud-iq4_xs`   | Model id                  |
| `--workdir`                   | `.`                          | Directory the agent works in     |
| `--home` / `PIXY_HOME`        | `~/.pixy`                    | Sessions + memory live here      |

TUI-only environment (read directly by `ui/theme.rs`, `ui/glyphs.rs`,
`ui/app.rs`):

| Env                  | Default            | Meaning                          |
|----------------------|--------------------|----------------------------------|
| `PIXY_THEME`         | `dark`             | `dark` or `light` palette        |
| `NO_COLOR`           | unset              | any value disables all color    |
| `PIXY_GLYPHS`        | auto (locale sniff)| `nerd` or `ascii` glyphs         |
| `PIXY_PRICE_PER_M`   | unset              | $/1M tokens for the cost readout|
| `PIXY_CONTEXT_WINDOW`| unset              | explicit context-window override; see below |

**Personas:** `~/.pixy/persona.yaml` stores two profiles, both woven into
the system prompt via `prompt::system_prompt(&Persona)`:
- the **user profile**: `user_name`, optional `user_age`, `user_gender`,
  `user_location`, `user_occupation`, `user_interests`;
- the **pixy profile** (nested `pixy:` block): optional `age`, `gender`,
  `location`, `interests`, `behavior`, `appearance`, `voice_examples`.

**Identity has no defaults.** `persona.yaml` is the only source: an unset field
is omitted from the prompt, never replaced by a hardcoded fallback. A default
there would be an identity the user never chose, and it silently contradicts the
configured profile. The name is the floor — with an empty profile the prompt
says only "You ARE Pixy." Never write a name, age, place or occupation into
source or tests; fixtures use synthetic values.

**Appearance settings:** `~/.pixy/settings.yaml` holds appearance config only
— today just `theme`. Personas never live there.

On the first TUI start with a missing name **or** `setup_done: false`, a
two-page persona form (`src/ui/persona.rs`) collects both profiles
(page 1 = user, page 2 = pixy; Enter saves, Esc skips — the form reappears
next time, nothing is written). The same form is available any time via the
`/persona` slash command. One-shot mode never shows the form and falls
back to `persona::DEFAULT_USER_NAME` + default persona.

**Local model config:** `~/.pixy/models.yaml` stores `base_url`, `model`,
`thinking` (`off/low/medium/high/extra high`, with aliases like `hight`,
`extra_hight`, `max`), `thinking_style` and `token_profile`. Only loopback
endpoints are
accepted. Thinking/reasoning tokens are rendered in a distinct dimmed
`THINKING` block so they never blend into normal replies.

`token_profile` selects which character-class weights estimate this endpoint's
context use: `generic` (default) or `conservative` (every class priced 25%
higher, for an endpoint whose tokenizer is unknown). It is a property of the
*server and model*, not of the harness, so it lives with the endpoint and
resets its calibration when the model changes.

`thinking_style` selects the *request shape* the endpoint expects, because the
vendor shapes are mutually exclusive and a strict OpenAI-compatible server
rejects unknown body keys: `none` (default — sends no reasoning field at all,
which every server accepts), `openai` (flat `reasoning_effort`), `nested`
(`reasoning: { effort }`) and `chat_template` (llama.cpp's
`chat_template_kwargs: { enable_thinking: true }`). Exactly one shape is sent
per request. Set it with the `/model` dialog's `thinking style` field or
`/model style <none|openai|nested|chat_template>`.

**In-TUI settings dialogs:** `/model` opens a prefilled persona-style form
for the local endpoint, model id, thinking mode and thinking style; Enter
applies it through
`WorkerCommand::SetModel` (which saves `models.yaml`), Esc cancels. `/persona`
opens the full two-page profile form (user profile + pixy persona, prefilled
from `persona.yaml`); Enter commits it to `persona.yaml`, Esc cancels.
`/themes`
opens a live-preview picker for `Cherry (default)|Purple|Green|Blue|Orange`;
Enter persists the selection as `Settings.theme` in `settings.yaml`, Esc
restores the original. Direct shortcuts (`/model list`, `/model set <name>`,
`/themes Blue`) still work. Dialogs live in `src/ui/settings_dialog.rs`.

**Context window discovery:** at TUI startup, `tui/startup.rs` calls
`LlmClient::fetch_context_window()`, which does a best-effort
`GET {base_url}/models` (short timeout) and parses the first hit among
`/context_length`, `/max_model_len`, `/max_context_length`, `/meta/n_ctx`,
`/limit/context` for the configured model (llama.cpp-style servers report it).
Precedence: `PIXY_CONTEXT_WINDOW` env → server-reported → 32_768 fallback.
Resolution lives in `compaction::resolve_context_window` — the TUI usage bar
and the worker's compaction policy share the one resolved value. Don't
hardcode the fallback back in as the default path.

`Config::from_cli` canonicalizes `workdir`, expands `~` in `home`, creates the
home dir, and trims trailing `/` from `base_url`. Don't bypass it.

## Architecture

```
src/
  main.rs       CLI entry (clap derive), wires Config → agent::run
  config.rs     Config struct, tilde expansion, dir setup; startup + runtime
                application of models.yaml
  models.rs     ModelConfig + ThinkingMode/ThinkingStyle, local-only URL
                validation, YAML load/save in ~/.pixy/models.yaml
  net.rs        shared HTTP policy for both transports: redirect budget, head
                cap, zip-bomb bound, connect/header/stream timeouts, status
                verdicts. The reqwest and Tor stacks read these instead of
                keeping private copies that drift
  tokens.rs     token estimation (per-character-class weights) + live
                calibration against the server's own usage.prompt_tokens
  prompt.rs     system_prompt(&Persona) template fn (persona + tool rules)
  plan.rs       planning mode: PLAN.md parser (checkbox steps + objective),
                progress bar/status, `<plan_reminder>` builder, planning
                instructions; loaded per turn while `/plan on` is active
  persona.rs    Persona (user + pixy profiles) persisted as persona.yaml
  settings.rs   Settings (appearance config: theme) persisted as settings.yaml
  llm.rs        LlmClient: OpenAI-compatible SSE streaming client,
                ```tool block extraction, text_without_tool_call,
                fetch_context_window() + parse_context_window()
  memory.rs     durable-facts loader: recent memory.jsonl entries for
                system-prompt injection at session start
  tools/
    mod.rs    registry: dispatch() match, ToolContext (config + in-session
              read-state + persistent cwd + bg jobs + startup Tor client),
              tool_schemas(), shared render_guttered()/truncate_output()
              helpers, remember tool
    read.rs   read tool: cat -n gutter, offset/limit pagination, marked
              truncation, directory/binary errors with remedies
    write.rs  write tool: read-before-overwrite guard, receipt-not-echo
    edit.rs   edit tool: exact string match, fail-closed ambiguity,
              verify-by-return region
    bash.rs   bash tool: persistent cwd, combined bounded output, timeout,
              run_in_background handles
    jobs.rs   jobs tool: list/poll/kill/prune background jobs
    view_image.rs view_image tool: decode PNG/JPEG/GIF/WebP, downscale to a
                max edge, attach as a vision input (image-capable models only)
  agent.rs      agent loop (one-shot buffered + streaming worker for TUI),
                session init, tool result feedback, compaction trigger,
                no artificial tool-round cap
  session.rs    Session: append-only JSONL in ~/.pixy/sessions/ with a
                metadata header recording working_dir; load/list scoped to it
  compaction.rs layered context compaction: token pricing via tokens.rs,
                hysteresis policy from the context window, L1 TOOL_RESULT
                tombstones, 8-section anchored summary with sticky
                carry-forward, archive-first + journal, graceful fallback
  tui/
    mod.rs      run_tui orchestration: alt screen → onboarding → loop →
                restore, plus the shared event-poll interval
    terminal.rs terminal device: setup/restore pairing, mouse + paste capture,
                panic hook (the backstop that restores on unwind)
    onboarding.rs first-run persona gate (two-page form before the chat opens)
    startup.rs  server probes (context window, vision capability), session
                seeding, worker spawn — order is load-bearing
    bridge.rs   Worker: command send, cancel flag, bounded shutdown, event and
                diagnostic drains, pure `dispatch()`, `start_turn()`
    event_loop.rs the render loop: drain → queue flush → draw → poll input
  ui/
    app.rs      App state, UiEvent enum, agent state machine, keyboard/mouse
                routing, chat-view assembly, slash-command palette, session
                restore, render()
    theme.rs    warm candlelit-plum palette + every style fn
                (dark/light, NO_COLOR, 16-color fallback)
    glyphs.rs   Nerd-Font glyph accessors with ASCII fallback (PIXY_GLYPHS)
    markdown.rs pulldown-cmark + syntect → ratatui Lines, memoized render cache
    persona.rs    two-page profile form (user profile + pixy persona), used
                by the first-run gate and the /persona dialog
    settings_dialog.rs /model + /persona + /themes + /sessions modals: prefilled
                review/edit, live theme preview, session picker, Enter commit /
                Esc cancel
    widgets.rs  header/chat-viewport/input/status-bar helpers
```

~36,200 lines of Rust total (including inline tests); `src/tools/` is the
bulk (~14,400), `ui/app.rs` is ~5,000, `agent.rs` ~2,700 and `compaction.rs`
~2,200. Run the recount command above before quoting a number.

### Data flow

1. `main` parses CLI → `Config`.
2. `agent::run` branches: one-shot (`conversation_loop`, buffered) or
   `tui::run_tui` (spawns `agent::worker` on a tokio task). The TUI also
   probes the server for the context window before building `App`; the same
   resolved window sizes the worker's `CompactionPolicy`.
3. Each turn: compaction check (`CompactionPolicy::should_compact` →
   `compact_session`: archive → tombstone → summarize → verified tail) →
   `LlmClient::chat_stream` → parse the reply. If it contains a
   ```tool {...}``` block, dispatch it through
   `tools::dispatch(&mut ToolContext, ...)`, which carries the in-session
   read-state, the persistent bash cwd and the background jobs; feed the JSON
   result back as a user message `TOOL_RESULT: {json}`; repeat up to
   no artificial round limit. Otherwise the turn is done.
4. Every session is `~/.pixy/sessions/session-<unix-ts>.jsonl`: the first line
   is a metadata record with the canonical `working_dir`, every later line is
   a message appended immediately (crash-safe by design — keep it that way).
   `/sessions` lists only files whose stored `working_dir` matches the current
   `--workdir`; restoring swaps the worker's session, resets tool runtime state
   (read-state/cwd/jobs), and rebuilds the view.
5. In the TUI the worker streams deltas as `UiEvent`s and runs side-effectful
   tools (`bash`/`write`/`edit`) immediately — no approval prompts — while
   the main loop flushes `App.queue` to the worker whenever the agent goes
   idle. `Esc` sets the per-turn `AtomicBool` cancel flag; partial output is
   kept and marked.

### Tool protocol (important — read before changing agent.rs/llm.rs)

- Tools are **not** OpenAI native function-calling. The model emits tool calls
  as text: ```tool {"tool": "...", ...}``` JSON blocks; `llm.rs` extracts the
  first one, `agent.rs` strips it from visible text.
- Exactly **one tool call per assistant message** is supported (enforced by the
  system prompt; the parser only takes the first block).
- Tool results are injected as `role: "user"` messages prefixed `TOOL_RESULT:`.
- Tool failures become JSON `{"ok": false, "error": "..."}` results — the loop
  must never abort on a failed tool.
- Adding a tool = implementation in its own `src/tools/<name>.rs` submodule +
  match arm in `tools::dispatch` + entry in `tools::tool_schemas` (schemas are
  injected into the system prompt) + rule in `prompt.rs` if behavior needs
  explaining. Follow the Tool Ergonomics section below.

Current tools: `read`, `write`, `edit`, `bash`, `jobs`, `remember`, `internet` (embedded Arti Tor: search/fetch/download; the only network-capable tool, with one standing exception: `git push` is always allowed directly via `bash`), `draw_picture`, `sound`, `view_image`.

`sound` is additive synthesis: it renders 16-bit PCM WAV files by summing sine waves,
because every sound is a sum of sine waves. Three sources feed the same renderer — a named
`preset`, an explicit `partials` stack (with per-partial `glide_to` for pitch sweeps), or a
classic `wave` expanded into its Fourier coefficients (square = odd 1/n, saw = all 1/n,
triangle = odd 1/n² with alternating sign). Output is shaped by an ADSR `envelope` with a
`linear`/`exp` curve and peak-normalized; `inspect` reads a WAV back so a render can be
verified instead of trusted. No audio crate: the WAV encoder/decoder is ~200 lines in
`src/tools/sound/wav.rs`, and noise comes from a fixed-seed LCG so renders are
deterministic. Presets carry their own envelope and curve, because a bell that does not
decay is a drone rather than a bell — an explicit `envelope`/`curve` still overrides.

`sound`'s `mix` action is the same idea one level up: a track is a sum of *files* rather
than a sum of sines. Each layer names a WAV plus its own `gain`, `offset` (silence before
it starts) and optional `pulse` — a slow tremolo in Hz, which sits between 0 and 1 so it
opens and closes like a fader instead of inverting the audio. Master `fade_in`/`fade_out`
wrap the result, and the mix is peak-normalized like a render. Layers are summed, not
ducked or side-chained: it is a fader, not a DAW, so if two layers fight the fix is their
gains. All layers must share one sample rate — resampling silently would detune the mix,
so a mismatch is refused by index instead. A mix that comes out silent is an error rather
than a file, because silence means the layers were wrong and a silent WAV would hide that.

`view_image` is the one conditionally advertised tool: `tool_schemas(config)` only
appends its schema when `config.model_supports_images` is set, so a text-only model
never sees a tool whose payload would be dropped before reaching the model. The
dispatch arm still exists and fails loudly with the setting that would enable it,
so a stale or hand-written call is explained rather than silently ignored.

## Tool Ergonomics (core-tool design rules)

Condensed from the tool-ergonomics paper that used to live at
`docs/designing-core-tools-for-llm-agent-harnesses.md` (merged here, then
deleted — don't recreate it). The tool layer already implements most of it;
when touching `src/tools/`, keep these contracts and rationales intact. The
model is the user: a fast, literal-minded newcomer that reads every error
verbatim and forgets nothing in its context. A tool is *effortless* when
(i) the agent can infer correct usage from description+schema alone, (ii)
successes return exactly the information needed to decide the next action and
no more, and (iii) failures carry the remedy, so recovery takes one step.

### The eight principles

- **P1 — Optimize the loop, not the call.** Cost ≈ context re-read × turn
  count. A tool saving 500 tokens but forcing two verification calls is a net
  loss. Justify by iterations-per-task first, tokens-per-call second.
- **P2 — Keep evidence contiguous.** What is not in context does not exist.
  Never split an atomic unit (function body, stack trace) across calls; if
  output must be truncated, state the policy and what is missing so the agent
  knows how to retrieve it.
- **P3 — Errors are prompts.** Every error states the violated invariant, the
  observed state, and the corrective action (ideally the exact parameter to
  use). Errors must be deterministic so the agent learns a stable recovery
  within one episode. Opaque codes and raw stack traces are missing
  descriptions.
- **P4 — Guardrails before mutation.** Validate before side effects; ambiguity
  fails closed. The harness — not the model's good intentions — enforces
  read-before-write/edit and match uniqueness; silently corrupting state the
  agent never detects costs more than one cheap loud failure.
- **P5 — Token economy.** Every observation is re-processed on every later
  turn, and long context degrades retrieval even when it fits. Return only
  high-signal payloads (counts over dumps, edited region over whole file);
  keep a hard response ceiling and state it in the description.
- **P6 — Least authority, legible consent.** Grant the minimum authority the
  loop needs; make boundaries visible in the tool surface (descriptions,
  parameters, error text), not buried in config. A denial that does not
  explain the policy invites an identical retry.
- **P7 — The description is the interface.** The model sees only name,
  description and schema; everything else is folklore. Descriptions are
  loaded every turn — documentation, prompt and cost center at once. Write
  them "like you would describe your tool to a new hire on your team".
- **P8 — Design for self-repair.** Every failure has a one-step recovery path;
  every success carries the evidence to verify it without another call. Make
  the next correct action the cheapest action.

### Per-tool contracts (as implemented in `src/tools/`)

- **read** — `cat -n` gutter, 1-based (gutters serve navigation/citation only;
  never address edits by line number — models miscount and lines shift).
  `offset`/`limit` with server-side defaults (2000 lines, 2000 chars/line).
  Truncation markers name the exact retrieval offset. Missing files fail with
  a remedy (`ls` to check, `write` to create); directories and binaries fail
  with a bash remedy instead of garbage bytes. A successful read marks
  the path in `ToolContext` read-state.
- **write** — refuses to overwrite a file not read this session (P4); creates
  missing parent dirs; returns a receipt (path + byte count), never an echo of
  the content the model just emitted. Full-content writes only — targeted
  changes belong to `edit` (the classic misuse is rewriting a 3000-line file
  to change one line, which the description must route away from).
- **edit** — exact string match (`old_string`/`new_string`) copied verbatim
  from read output; no line-number or diff-format addressing (evidence: models
  are terrible at line-number-addressed edits; removing flexible diff patching
  in aider caused a 9× error increase). Read-before-edit enforced. Empty
  `old_string` or `old_string == new_string` fail closed before any match
  counting (an empty anchor matches every position; a no-op edit is waste).
  0 matches → whitespace/stale-content check + re-read remedy; >1 matches →
  fail closed with the occurrence count and both remedies (add surrounding
  context, or `replace_all: true`). Success returns the edited region with
  gutters (verify-by-return) so no verification re-read is needed.
- **bash** — fresh shell per call, but the working directory persists (adopted
  via a trailing `pwd` capture); env vars, aliases and exit codes die with the
  process — the description says so, because models assume a continuous
  session. Empty `command` is rejected before running (a silent no-op would
  read as success). stdout+stderr combined into one file in order (never
  split — a failed build's errors interleave with warnings), exit code always
  reported. Head+tail truncation (1000+500 lines) with a loud marker. Timeout
  default 120 s / max 600 s; expiry returns partial output plus the remedy
  (larger timeout or `run_in_background`). No TTY: interactive commands
  (`vim`, `git rebase -i`, plain `ssh`) hang until timeout — prefer
  non-interactive flags. `run_in_background` returns a job handle immediately
  so long jobs don't block the loop (turns are the loop's clock).
- **jobs** — list/poll/kill/prune background jobs; a finished job reports its exit
  code instead of an empty observation; missing *or* unknown ids fail with the
  live ids as remedy; output tails bounded like bash output.
- **view_image** — decodes a PNG/JPEG/GIF/WebP from the workdir and attaches it as
  a vision input through the same `image` payload channel `draw_picture::view`
  uses (stripped from the text result by `take_tool_image`, so base64 never
  reaches the transcript or a tool card). Format is sniffed from the bytes, not
  the extension; oversized images are downscaled to a 1568px max edge (overridable
  64–1568) and the receipt names both the source and output size so a dropped
  detail is visible. Files above 8MB are refused with a downscale remedy, and the
  tool is only advertised to image-capable models (see "Current tools" above).

Dispatch-level guards shared by all file tools: an empty or missing
`file_path` is rejected explicitly (it would otherwise resolve to the
workdir), and an unknown `tool` name fails with the full valid-tool list plus
a near-miss suggestion — recovery for both is one step, not a guess.

No `glob`/`grep` tool exists yet; `bash` covers search. If they are added they
must return shaped, bounded output (paths, or line-numbered matches with a
context parameter and an output-mode enum), respect ignore files (.gitignore)
by default, and `bash`'s description must route search work to them instead of
unbounded shell search.

### Descriptions & schemas

- Description anatomy — every production-quality description states: (1) a
  one-sentence purpose; (2) when *not* to use it and what to use instead
  (routing sentences prevent the most expensive misuses); (3) semantics of
  non-obvious parameters (units, 1-based indexing, what defaults mean); (4)
  the harness-enforced invariants (read-before-edit, uniqueness); (5) one
  minimal example where the call shape is not obvious; (6) the recovery path
  for the most likely failure. Voice: imperative, second person. No
  motivation, no marketing — every sentence must prevent an error, route a
  decision, or state a contract.
- **Test descriptions, don't proofread them**: run agents against the tool
  with only its description+schema, collect their questions and errors, and
  fold each back into the text. A description that has never survived contact
  with an agent is a draft.
- Schemas: flat JSON with stable `snake_case` names; the same concept keeps
  the same name everywhere (`file_path` in read/write/edit); closed sets go
  in enums (validator-visible, unmisspellable); `required` stays minimal and
  semantically honest — a required parameter that usually has a default makes
  the model resolve the contradiction by hallucinating values.
- Anti-patterns: *stringly-typed structure* (cramming path+pattern into one
  delimited string; the shell's grammar is the sanctioned exception);
  *required-by-omission* (parameters 95% of calls set to one value belong as
  optional with server-side defaults); *speculative generality* (ten optional
  parameters for hypothetical callers tax every description read).

### Observations & state

- Prefer model-familiar formats (`cat -n` gutters, ripgrep-style output) over
  novel JSON envelopes with escaping — pretraining makes them free to
  interpret. Truncation must be loud and actionable: what was dropped, in
  which direction, and the parameter that retrieves it; silent omission
  invites confident hallucination.
- Mutations return receipts (bytes written, edited region); queries return
  answer-shaped payloads (matches, not index dumps). Never echo back content
  the model just emitted; never include unactionable metadata.
- Classify harness state and state the classification where the model can see
  it: *durable* (filesystem — survives everything), *session-persistent* (cwd,
  read-state, background jobs — one agent run), *call-local* (env vars, exit
  codes — die with each process). Persistent state must be verifiable with one
  cheap call (`pwd`); invisible state invites assumption drift. Where a retry
  is cheap (re-read after truncation), make it exactly repeatable — retrying
  is the model's default recovery strategy.

### Evaluating tool changes

- Hold prompts and model constant, vary one interface factor, measure
  end-to-end resolution on a fixed benchmark. Benchmark families: BFCL
  (invocation-level schema/description effects), τ-bench (multi-turn use
  under user friction — error quality and truncation policy show up),
  SWE-bench (end-to-end). Cheaper inner loop: a small eval set of realistic
  tasks with verifiable outcomes, run after every tool change.
- Mine telemetry per tool version: **recovery rate** (fraction of tool errors
  followed within two turns by a successful call of the same intent — low
  means errors fail P3), **error-class histogram** (a spike in not-found
  edits localizes whitespace/stale-content problems), **post-edit re-read
  rate** (should approach zero when verify-by-return works), **observation
  token share** (growth points to missing filters or truncation).

### Review checklist for any tool change

- [ ] Read: familiar gutter format; pagination defaults stated; truncation
      names the retrieval parameter; bad inputs fail with remedies.
- [ ] Write: read-before-overwrite enforced; receipt not echo; parent dirs
      created; targeted changes routed to edit.
- [ ] Edit: string-match addressing only; ambiguity fails closed with count +
      remedies; read-before-edit enforced; success returns the edited region.
- [ ] Bash: state contract stated; streams combined + exit code; bounded
      head+tail truncation; timeout returns partial output + remedy;
      background handles pollable/killable; no-TTY stated.
- [ ] Descriptions: purpose, routing, invariants, recovery path; consistent
      parameter names; minimal `required`; server-side defaults documented.
- [ ] Observations: familiar formats; loud truncation; receipts for mutations;
      nothing echoed or duplicated.

## TUI Design Spec

Compressed from the original design notes (the `docs/` folder was deleted; this
section is the single source of truth). Requirement keywords follow RFC 2119
(MUST/SHOULD/MAY); inline "(not implemented)" markers flag the few items still
aspirational.

### 1. Frame & terminal lifecycle
- MUST run in alternate screen + raw mode; restore the terminal on exit, panic
  and Ctrl-C (panic hook in `tui/terminal.rs`, crossterm).
- Render on demand (dirty flag + events), not per event; handle resize and
  reflow cached layouts; keep frames under ~16 ms — the tick targets ~30 fps.

### 2. Mouse control
- MUST enable mouse capture (SGR 1006 encoding for coordinates beyond column
  223). Wheel scrolls the transcript; wheel over the input pane pages editor
  history.
- Click toggles tool cards; click-drag inside the conversation selects text,
  highlights it, and copies it to the clipboard on release. Shift-held drags
  pass through so native terminal text selection keeps working.
- MAY: hover tooltips for truncated paths (not implemented), click-to-open OSC
  8 hyperlinks (not implemented).

### 3. Markdown parsing & rendering
- MUST parse with a real CommonMark parser (pulldown-cmark) into an AST; never
  regex-render streamed chunks.
- Render headings, nested lists, blockquotes, inline code, links, tables,
  fenced code; syntax-highlight fences with syntect (theme-aware).
- MUST wrap at pane width using display cells (unicode-width — CJK/emoji
  graphemes); `visual_rows()` in app.rs is cell-accurate and tested.
- Cache rendered blocks (memoized in markdown.rs) and re-layout only the tail
  block during streaming.

### 4. Tool call boxes
- Every tool call renders as a collapsible card: name, one-line arg summary,
  status glyph; states queued → running (spinner + elapsed) → ok | error with a
  one-line result summary.
- MUST truncate large outputs with an expand hint; file edits render as diffs
  (`ToolDiff` old/new, −red/+green; the diff carries the mutated `path`).
- Ctrl+O on a diff-carrying card opens the full-file preview overlay
  (`ui/preview.rs`): complete edited/new text with a line-number gutter and
  syntect highlighting (language from the file extension), scrollable with
  ↑/↓/PgUp/PgDn/Home/End/wheel, dismissed with Esc or Ctrl+O. The overlay owns
  all keys while open (layered Esc semantics).
- Tools run immediately; there is no approval gate for side-effectful calls.
  (The old inline approval modal was removed by design.)
- Cards are drawn as plain ratatui `Line`s with box-drawing glyphs
  (`┌─ [TOOL: name] ─ status ─┐` … `└─┘`, ASCII fallback) inside the chat
  Paragraph viewport — never as overlay widgets or raw buffer writes.

### 5. Streaming UX
- Append tokens incrementally without full redraw; auto-follow the tail while
  streaming, stop following when the user scrolls up, and show a "↓ new
  output" pill.
- Spinner with elapsed time while running; MUST support interrupt (Esc) that
  kills the stream but keeps partial output, visibly marked.
- Reasoning/"thinking" blocks are dimmed.

### 6. Harness integration
- The agent loop is a state machine: idle → thinking → tool_call →
  running → done | error | cancelled.
- The UI is a pure function of the append-only transcript (Elm-style): events
  update state; the view never mutates it.
- Queue user messages while the agent runs; queued items stay editable and
  cancellable. Sessions persist as JSONL.
- SHOULD (not implemented): subagent/parallel task rows with live status.

### 7. Input & editing
- Bracketed paste is enabled; multi-line editing with ↑/↓ history; cursor math
  via unicode-width.
- A `/` command palette and `@path` completion exist: ↑/↓ highlight a slash
  command, Enter runs the highlighted one (Tab only completes), else Tab
  completes the `@path` token under the cursor (filesystem matches).
- `/model` and `/themes` open prefilled modals (`ui/settings_dialog.rs`)
  for reviewing/editing local model settings and previewing/choosing a color;
  Enter saves, arrows/Tab navigate, Esc cancels. They own all keys while open.
  `/persona` opens the same style of editor for the full persona form
  (`ui/persona.rs`); Enter saves it to `persona.yaml`, Esc cancels.
  `/sessions` opens the same style of picker, showing only sessions recorded
  with the current working directory; Enter resumes, arrows navigate, Esc
  cancels. `/sessions list` prints the folder's sessions as a transcript note.
- `/plan on|off|status` toggles planning mode (`src/plan.rs` +
  `WorkerCommand::SetPlanMode`): while on, every model call gets a transient
  (never persisted) `<plan_reminder>` user message carrying the planning
  instructions plus the freshly parsed PLAN.md state from the workdir; `/plan`
  alone prints the progress bar, percentage and next step as a transcript note.
- Layered Esc semantics: dismiss dialog > cancel stream > clear/blur input.
- MAY (not implemented): vi/emacs editing modes.

### 8. Look & feel
- MUST ship a themeable palette (dark/light) honoring `NO_COLOR` and a 16-color
  fallback; all colors live in `ui/theme.rs`, all glyphs in `ui/glyphs.rs`.
- Slim header bar above the chat pane — app identity left (`♡ PIXY vX.Y.Z`),
  model + context % + session tokens right — instead of a full-screen banner.
- Label transcript roles inline (`[USER] ★ >`, `[Pixy] ♥ >`) and give the input
  pane a `★ >` prompt (see the layout sketch below).
- MUST NOT encode meaning in color alone (accessibility).

### Layout sketch (target look)

```
╭────────────────────────────────────────────────────────────────────────────╮
│ ♡ PIXY v0.2.0                                        CONTEXT: 31.1%/131k │
╰────────────────────────────────────────────────────────────────────────────╯
╭────────────────────────────────────────────────────────────────────────────╮
│  [USER] ★ > hey, can you check the weather?                               │
│  [Pixy] ♥ > of course~ ♡                                                  │
│  ┌─ [TOOL: weather_api] ────────────────────────────────────────────────┐  │
│  │ ▸ get_forecast(city="Neo-Tokyo")                                     │  │
│  │ ✔ 22°C, Sunny ☀️                                                     │  │
│  └──────────────────────────────────────────────────────────────────────┘  │
│  [Pixy] ♥ > all done! 22°C outside~ ♡                                     │
╰────────────────────────────────────────────────────────────────────────────╯
╭────────────────────────────────────────────────────────────────────────────╮
│ ★ > _                                                                     │
╰────────────────────────────────────────────────────────────────────────────╯
```

### 9. Prior art (references when stuck)
- **ratatui + crossterm** — the foundation this spec assumes.
- **Codex CLI (Rust)** — closest reference implementation.
- **Claude Code (Ink/React)** — streaming transcript + approval-modal UX.
- **Gemini CLI / OpenCode (Go, Bubbletea)** — alternate-stack comparisons.
- **glamour** (markdown → ANSI) and **aider** (input editing, diffs).

## Conventions

- **Errors**: `anyhow::Result` with `.context(...)` at every fallible boundary.
  Never `unwrap()` on I/O or network paths.
- **JSON**: dynamic data is `serde_json::Value` built with `json!{}`; typed
  structs only where they earn their keep (`Config`, `AssistantTurn`, `ToolDiff`).
- **Modules**: every `.rs` file starts with a `//!` doc comment saying what it
  is; public items get a `///` doc comment.
- **TUI safety**: `ratatui::init()` / `ratatui::restore()` must stay paired, and
  the panic hook in `tui/terminal.rs` restores the terminal before any panic escapes.
  Don't spawn threads that write to stdout inside the TUI.
- **Threading**: the TUI event loop and the agent worker communicate exclusively
  through `mpsc` channels (`WorkerCommand` in, `UiEvent` out). Don't share state.
- **Styling**: all TUI colors/styles live in `ui/theme.rs` (accessor fns only —
  the raw consts are private); all glyphs live in `ui/glyphs.rs`. Widgets and
  app code must not hardcode colors or Unicode glyphs.
- **Tests**: keep unit tests inline in the module they cover; pure functions
  (tool-call extraction, context parsing, cell-width wrapping) are the easy
  wins — test them when you touch them.
- Keep functions small and single-purpose. The harness is ~36,200 lines; resist
  further bloat — new capabilities should fit the existing module boundaries
  or create a new one.

## Gotchas

- SSE parsing in `llm.rs` handles `data: ` lines, `choices[0].delta.content`,
  and the streaming reasoning fields, which are parsed and synthesized into
  `<thinking>` blocks. It assumes a plain OpenAI-compatible server; there is no
  native function-calling path — tool calls are text blocks (see the tool
  protocol), by design.
- Compaction token counts are a calibrated heuristic (`ClassWeights` in
  `tokens.rs`), not real tokenizer counts. The weights were fitted against
  **one** server — an OpenAI-compatible endpoint serving a Qwen-family MoE
  model — with a ~10% margin. That single data point is why the heuristic is
  no longer the whole answer: once the server reports `usage.prompt_tokens`,
  `TokenCalibration` learns the ratio between our estimate and the truth and
  corrects later counts (under-counts corrected in full, over-counts only
  half-way, two samples before it moves, clamped to 0.5×–4×). `TokenProfile`
  (`generic` | `conservative`, persisted as `token_profile` in `models.yaml`)
  is the knob for an endpoint whose tokenizer is unknown; the meter resets on a
  model switch, because a correction measured against the wrong tokenizer is
  worse than none. A server that reports no usage keeps the plain heuristic. Before
  any mutation the pre-compaction state is archived to
  `~/.pixy/compaction-<ts>.jsonl`, and every compaction is journaled to
  `~/.pixy/compactions.jsonl` — both next to the session transcript.
- Tombstones replace stale `TOOL_RESULT` content with an honest mask and
  never remove messages, so tool-call pairing stays intact. Compaction
  rewrites the in-memory message list *and* appends a
  `compaction_checkpoint` record to the session transcript carrying the
  compacted context. `Session::load` replays from the latest checkpoint, so a
  `/sessions` restore continues from the compacted context instead of the
  superseded history (which would re-seed the system prompt and pay for
  another summarizer round). The raw pre-compaction lines stay on disk for
  audit, and the checkpoint record is excluded from the picker's message
  count.
- `bash` tool runs `bash -c` with **no sandboxing** — that's intended for a
  local single-user harness; don't add confirmation dialogs without asking
  the user. The working directory persists across calls (a trailing `pwd`
  capture adopts the shell's final cwd); env vars and exit codes do not.
- `internet` is the only network-capable tool. Startup first probes general
  internet reachability (short parallel TCP connects to public resolvers); if
  offline, Tor is skipped, the side panel shows **Offline Mode**, and `internet`
  calls fail with a reconnect/restart remedy. If online, an Arti Tor client is
  bootstrapped once in both modes (a bootstrap failure degrades to Offline Mode
  carrying the real cause instead of aborting startup — `classify_internet_start`
  folds the probe and the bootstrap result into one pure decision, and
  `--no-internet` / `PIXY_OFFLINE=true` skips the probe entirely); the one
  client is owned by `ToolContext`, reused by every `internet` call, and dropped
  at agent shutdown via `ToolContext::shutdown` (state/cache under
  `~/.pixy/tor-*`). It exposes `search`/`fetch`/`download` actions over
  hand-rolled HTTP/1.1 on Tor `DataStream`s (no external tor service, no curl).
  The system prompt and tool description state the policy: bash/other tools
  must not make network requests — the one standing exception is `git push`,
  which is always allowed directly via bash. A live smoke test needs real Tor
  bootstrap and is `#[ignore]`d.
- Read-state for the write/edit guards lives in `ToolContext`, in memory only:
  it resets every agent run and on session restore, and keys on canonicalized
  paths. A file changed by another process between read and edit is not
  detected.
- Memory (`remember` tool) is append-only JSONL at `~/.pixy/memory.jsonl`;
  `remember` rejects empty/overlong facts (max 500 chars) and stores a
  timestamped entry. The most recent 20 facts (each capped at 500 chars on
  load) are injected into the system prompt at session start (`src/memory.rs`),
  but there is no recall/search tool over older entries yet.
- Persona lives in `prompt.rs`. Its tone, appearance and boundaries come
  entirely from the user-configured profiles in `persona.yaml` (the defaults
  are neutral — nothing explicit is hardcoded); keep the agent-engineering
  rules below the persona text intact when editing.

## Known gaps / roadmap ideas

In rough priority order:

1. Recall/search tool over stored memory (session-start prompt injection
   is done — `src/memory.rs`).
2. Session resume via CLI flag (`--session <path>`); the TUI `/sessions`
   picker already resumes sessions scoped to the current workdir.
3. Native OpenAI function-calling as a fallback when the model supports it.
4. Hover tooltips for tool cards / links (Design Spec §2 MAY).
5. OSC 8 clickable paths (Design Spec §2 MAY).
6. Broaden test coverage beyond the current inline tests (agent-loop
   parsing, compaction against a live server).
7. Tool-ergonomics telemetry (Tool Ergonomics §Evaluating): recovery rate,
   error-class histogram, post-edit re-read rate, observation token share.
8. Structured search tools (`glob`/`grep`) with bounded, shaped output so
   `bash` stops being the search path.

Done since the first draft: Esc cancel/interrupt with partial output kept, the
warm "candlelit" theme + header-bar chrome redesign (Design Spec §8), five
selectable color themes persisted in `settings.yaml`, distinct `THINKING`
blocks, local `models.yaml` config with thinking modes, settings-dialog-style
`/model` and `/themes` dialogs, context window auto-discovery from the server,
cell-accurate `visual_rows()`, the slash-command palette + Tab completion for
`/commands` and `@paths`, tool diffs, the tool-layer refactor onto the
ergonomics contracts (gutters, read-before-mutation guards, fail-closed edits,
bounded bash, `jobs` tool — see Tool Ergonomics), mouse-drag transcript
selection with highlight + clipboard copy, workdir-scoped session storage +
the `/sessions` resume picker, the inline test suite (540 tests), and the
layered context-compaction pipeline (hysteresis trigger, tombstone
pruning, anchored 8-section summary with sticky carry-forward, archive +
journal).
