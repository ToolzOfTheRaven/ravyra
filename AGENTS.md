# AGENTS.md

Ravyra: one Rust binary, an agent loop with file/bash/memory/media tools, two
modes — one-shot (`ravyra "msg"`) and a ratatui TUI. Talks to a local
OpenAI-compatible server over SSE. No runtime dependencies outside crates.io.

**Read [docs/architecture.md](docs/architecture.md) before a non-trivial change.**
It has the two-halves diagram, the crate layout, the module map, the tool protocol
and the invariants worth not rediscovering. This file is the short version: what
to run, what not to break, where to look. It does not repeat that file, and if
they ever disagree, that file wins and this one gets fixed.

## the loop

```sh
cargo fmt --all --check
cargo clippy --all --all-targets -- -D warnings   # there is no CI; match this bar by hand
cargo test --all
cargo run                                         # interactive TUI
cargo run -- "read src/main.rs and summarize it"  # one-shot
```

`rust-toolchain.toml` pins the toolchain. Tests are inline in the module they
cover, `#[tokio::test]` for async. Five tests are `#[ignore]`d with a reason —
one writes the README screenshot by hand, the rest need a live inference
server or a real Tor bootstrap. Do not unignore them to make a run look greener.

> `SIGXFSZ` while linking is a shell `ulimit -f` cap, not a compiler bug. Use
> `cargo test --release` or `cargo check --all --all-targets`.

## where things go

Dependencies point **inwards** only. A dependency pointing the wrong way is a
compile error, not a review comment.

```
crates/domain/          #![no_std] pure rules. no serde, no tokio, no JSON
crates/application/     use cases; sees `Arc<dyn Port>`
crates/infrastructure/  adapters, tools, MCP, llm.rs, config, compaction
crates/api/             composition root, clap CLI, agent worker, tui
```

## the two rules that actually bite

**The halves never share state.** The agent worker owns the model connection and
every side effect; the main task owns the screen. They talk over two `mpsc`
channels — `WorkerCommand` in, `UiEvent` out. If your change wants a `Mutex`
between them, you are solving the wrong problem: send an event instead, and say
so in the PR.

**Tools are text, not native function calling.** The model emits tool calls as
plain text — a fenced JSON block tagged `tool`. `llm.rs` extracts every one,
`agent/` strips them from visible text, results come back as `role: "user"` prefixed
`TOOL_RESULT:`. Independent calls run concurrently through `tools::fanout`
(whitelist: `read`, `seek`, `view_image`, `write`, `edit` — the last two only
across *different* paths), but results are always pushed back **in issue order**
— an out-of-order set makes the model lose the thread. A failed tool becomes
`{"ok": false, "error": "..."}`; the loop never aborts on one.

Adding a tool: implementation in `crates/infrastructure/src/tools/<name>.rs` +
a `dispatch` arm + an entry in `tool_schemas` + a `prompt.rs` rule if the behavior
needs explaining. The five contract rules (the model is the user, errors are
prompts, guardrails before mutation, successes carry evidence, bound your output)
are in [CONTRIBUTING.md](CONTRIBUTING.md#adding-a-tool).

## conventions

- `anyhow::Result` with `.context(...)` at every fallible boundary; never
  `unwrap()` on I/O or network paths. `domain` uses typed `DomainError`.
- Every `.rs` file starts with a `//!` doc comment carrying the *rationale*.
  Public items get `///`.
- Colors live in `tui/chrome/theme.rs`, glyphs in `tui/chrome/glyphs.rs`.
  App code hardcodes neither.
- Measure display width with `unicode_width`, never `chars().count()`.
- Path resolution has one owner: `ToolContext::resolve_file_path`. Never
  re-implement it.
- Keep functions small and single-purpose. The recent history is all *splits*;
  a new 2000-line file is a regression, not a feature.
- No `.rs` source file should exceed **1500 lines**. When a file grows past
  that, split it by responsibility (extract tests into a sibling `tests.rs`, or
  move a cohesive sub-area into a focused module) while preserving module
  boundaries and the hexagonal dependency direction.
- **The user's name never appears in this repository** — source, tests, fixtures,
  comments, commit messages. Fixtures use synthetic placeholders.

## docs

[README.md](README.md) is the pitch — plain language, no engineering detail.
[docs/usage.md](docs/usage.md) is the manual: every flag, key, slash command and
setting. [CONTRIBUTING.md](CONTRIBUTING.md) is the PR bar. [CHANGELOG.md](CHANGELOG.md)
tracks behavior. [llms.txt](llms.txt) is the machine-readable map.

User-facing detail belongs in usage.md, not the README. If you find yourself adding
a flag table or a keybinding list to the README, move it.

If you change behavior, update the README, the CHANGELOG and — if the shape of
the program moved — [docs/architecture.md](docs/architecture.md) in the same PR.
Docs count as work.
