# Changelog

All notable changes to ravyra. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[SemVer](https://semver.org/).

## [0.3.0] — 2026-12-27

The release that reorganised the harness without changing what it does.

**No new tools, commands or settings.** This is a structural release: the same
eleven dispatch arms, the same TUI and the same configuration, rearranged so the
rules no longer live in the same crate as the syscalls. It is a minor bump rather
than a patch because the crate graph changed — anything that depended on ravyra
as a library gets a different set of modules.

### Added

- **The harness is now a four-crate workspace, layered inwards.** `domain` holds
  the pure rules, `application` the use cases, `infrastructure` the adapters and
  everything that touches the world, and `api` the presentation plus the
  composition root. Dependencies only ever point inwards, and the manifest
  enforces it: `domain` cannot name `application`, `application` cannot name
  `infrastructure`. A dependency pointing the wrong way is a compile error, not a
  review comment.
- **`domain` is `#![no_std]` + `alloc`.** No serde, no tokio, no JSON, no I/O.
  Making `std` unavailable at the crate root is what keeps `std::fs`, `std::env`
  and `std::process` out of the business rules mechanically, rather than by a
  convention anyone has to remember.
- **Eight port traits on the boundary** — `SessionRepository`,
  `CompactionArchive`, `MessageCodec`, `ModelGateway`, `ToolExecutor`,
  `Shutdown`, `Clock` and `ProgressSink` — each object-safe and used as
  `Arc<dyn Port>`. `application` depends on `domain` and nothing else, so the use
  cases are tested against fakes instead of a live model.
- **A composition root.** `api/src/composition.rs` wires the eight ports exactly
  once and is the only file in the workspace that names a concrete adapter.
  Swapping the JSONL session repository for another backend is a one-file change.
- **A Linux release matrix.** `release.yml` declares `x86_64-linux` and
  `aarch64-linux`, each on its own native runner (no cross compilation, no
  emulation) with a sibling `.sha256`. Asset naming is unchanged, so `install.sh`
  and `ravyra update` need no change to pick either up. macOS is deliberately
  **not** published: the installer and updater detect it and point at
  `cargo build --release` rather than resolving an asset that will never exist.
- **`rust-toolchain.toml`** pins the stable toolchain and pulls in `rustfmt` and
  `clippy`, so `rustup` selects the right one without anyone remembering to.
- **`CONTRIBUTING.md`** — the local build loop, the `SIGXFSZ` file-cap note, the
  rules for adding a tool, and what a good pull request looks like.
- **`CODE_OF_CONDUCT.md`** — Contributor Covenant 2.1.
- **`llms.txt`** — a machine-readable map of the project for agent consumers.
- **Dependabot** for cargo and GitHub Actions, grouped into tui / tls / tokio so
  a routine week is three pull requests rather than fifteen.
- **The README's TUI screenshot is rendered, not drawn.** The app's own test kit
  renders a real frame through `App::render` and rasterises it, so the image
  cannot drift from the UI it documents.

### Changed

- **Edition 2021 → 2024, `rust-version` 1.88, resolver 3.** Dependency versions
  moved to `[workspace.dependencies]` so the crates inherit them instead of each
  pinning its own.
- **The release page carries the CHANGELOG section for the tag** instead of
  GitHub's auto-generated commit list, and is titled `Ravyra <version>`. The two
  cannot drift, because the release body is extracted from this file.
- The install section lists the two Linux assets that ship, and says plainly that
  macOS is not published rather than implying a build is coming.
- The README and AGENTS.md describe the crate layout rather than a `src/` tree
  that no longer exists.

### Removed

- **CI.** `.github/workflows/ci.yml` and the README's CI badge are gone; the repo
  runs no GitHub Actions for checks. `cargo fmt`, `cargo clippy` and
  `cargo test` are run locally before pushing. Release builds are unaffected —
  `release.yml` still publishes on `v*` tags.
- **The root `src/` tree.** Every module moved into `crates/`; git records most
  of these as renames. `src/main.rs` split into `cli.rs` (the clap surface) and
  `main.rs` (the entry point), because the argument grammar and the wiring are
  different jobs that happened to share a file.
- **The ASCII TUI sketch** in the README, replaced by the rendered screenshot,
  and the note implying Nerd Fonts are required — they are not.

### Notes

- 1055 tests pass, 8 ignored; release build green.
- The two inner crates are deliberately small — `domain` 3.1k lines,
  `application` 2.2k — against `infrastructure` 36k and `api` 22.6k. Rules and
  use cases should not need 58k lines to explain themselves.

## [0.2.1] — 2026-12-26

### Added

- **Agent skills.** Global bundles under `~/.ravyra/skills` (created on
  startup if missing), each a folder with a `SKILL.md` whose frontmatter
  carries name, description and `disable-model-invocation`. Discovery runs
  once per agent run and again inside `/skills` and `/skill:<name>`, so a
  skill copied into the folder mid-run works without a restart. The system
  message advertises only name + description + path — full instructions
  enter context only when the model `read`s the `SKILL.md`. Malformed
  skills and name collisions are warnings, never fatal.
- **`/skill:<name> [args]` — force-load a skill into the conversation.**
  It expands before the normal send path, so queueing, interjection and
  history treat it like any other message, and the transcript renders it
  as a compact boxed card — headline, first three markdown lines, a
  fold/expand hint — while the model still receives the full instructions
  unchanged. `Ctrl+O` now acts on the nearest expandable block: the last
  skill card, otherwise the newest thinking box.
- **The slash palette offers every installed skill by name.** Each skill
  contributes a concrete `/skill:<name>` row whose description comes from
  its frontmatter; the old generic `/skill:` row is gone, so the palette
  can no longer name a skill that doesn't exist. Rows are rebuilt on every
  keystroke while the palette is open, on Enter, and from `/skills`.
- **MCP server integration.** Install and manage external MCP servers
  from `~/.ravyra/mcp.yaml`; they speak stdio newline-delimited JSON-RPC
  2.0 and expose their tools as `mcp__<server>__<tool>` alongside the
  built-ins through the same tool-block protocol, with one live registry
  shared by extraction, schema generation and dispatch. `ravyra mcp
  list|install|remove|enable|disable` edits the recipes directly, while
  `/mcp` applies changes to the live worker and re-seeds the system
  prompt. Tool results cap at the normal prompt ceiling; a single PNG
  image block attaches through the existing image channel. Startup
  failures degrade to notes rather than aborting the harness.

### Changed

- **The system prompt gained two agent-discipline rules:** exact-scope
  single pass (cuts overreach and extras) and no repeats / no circling,
  with a blocker stop after two failures (cuts loop churn).

### Fixed

- **`@`-markers after the first line no longer panic the worker.**
  Attachment parsing sliced the rest of a line using an offset into the
  *whole* text — only valid on line one — so a `/skill:` expansion whose
  first line was long enough killed the turn. Parsing is now bounded by
  the line end. Pinned by a guard test shaped to fail on the old code.
- **Real-world skill frontmatter is parsed correctly.** Folded
  `description: >` block scalars were read as the literal `>`, advertising
  skills with a useless description; the frontmatter reader now handles
  block scalars (`>`/`|` with indicators), unquotes quoted inline values,
  and never lets an indented nested-map key masquerade as a top-level one.

## [0.2.0] — 2026-12-25

### Added

- **`/forget` — clear the journal and memory stores.** Recall was the one thing
  that outlives a session with no way to empty it. `/forget` names the store it
  clears — journal, memory, or all — and reports what it held. A bare `/forget`
  reports the counts and deletes nothing, because choosing which file to remove
  on the user's behalf is how data dies; an unknown target is a usage error
  rather than a fallback to wiping everything. The panel's counts are re-read
  immediately, and the help page now documents both store files under "Where
  things live".
- **The side panel shows what the session carries between sessions.** A new
  Recall section under Context reports journal entries and memory split into
  facts and episodes — totals on disk read through the same parsers the prompt
  uses, so the panel cannot disagree with what was injected (`load_recent_*`
  caps would have printed the cap and called it the truth).

### Fixed

- **A rejected tool call no longer ends the turn.** Three unparsable tool blocks
  used to stop the turn outright — an error event in the worker, `anyhow::bail!` in
  one-shot mode — discarding every tool result the model had already earned over a
  formatting mistake. The turn now keeps going: past the retry budget the note stops
  asking for a resend and instead names how many times the block failed and offers
  the way out. A hard ceiling (`MAX_UNPARSABLE_TOOL_BLOCKS`) still ends it, because
  this path runs no tool call and `LoopGuard` never sees it.
- **A rejected tool call now says *why* it was rejected.** The retry note used to
  read "resend a valid tool block", which is useless advice when the JSON parsed
  fine and only the tool *name* was unknown — the model resent the identical
  block, spent the retry budget, and tripped the loop guard the retry existed to
  avoid. `unparsable_tool_block_reason` now names the actual failure: an invented
  tool name gets the real registry plus a `Did you mean \`read\`?` correction, and
  truncated fences, unparseable bodies and a missing `tool` field are each
  diagnosed separately instead of sharing one vague message.
- **Unparsable tool calls and empty answers no longer share one retry budget.**
  They are unrelated failures, and a single counter let one fumble spend the
  other's allowance, ending the turn at three without either mistake repeating.
  Each kind now has its own budget (`MAX_UNPARSABLE_TOOL_CALLS`).
- Both retry paths — the streaming worker and one-shot mode — carry the same fix,
  and the diagnosis is covered by tests that assert the premise (block present,
  no call extracted) before the message, so a passing test cannot hide a
  mutation that never mutated.

### Changed

- **The Recall panel moves the moment a memory lands.**
  It was read only at startup and at each turn boundary, so a fact
  stored mid-turn stayed invisible until the next turn began - long
  enough to look like the store never took. `remember` and a `journal`
  append now emit `UiEvent::RecallChanged`, and the panel re-reads both
  stores on arrival. The event carries no counts: the UI recomputes
  them, so one definition of a fact remains and the panel cannot drift
  from the prompt it describes. A journal read stays quiet.
- **The panel keeps its diagnostics when it runs out of room.** Truncation was
  positional, so on an 80x24 terminal the bottom rows — including `stuck:`, the
  one line explaining why the network was dead — were the rows that disappeared.
  The panel now rebuilds without the rows describing the session's *surroundings*
  (capabilities, rate, static route description, last request) instead, and
  keeps `state`, `boot` and `stuck`. With room to spare every row comes back.
- **Background jobs are bounded end to end.** Every job script is capped with
  `ulimit -f` (SIGXFSZ past 64 MiB); timeout/cancel SIGTERMs the whole process
  group, waits a 2 s grace, then SIGKILLs it, and remedies only claim "killed"
  when confirmed. Full outputs land in `<workdir>/.ravyra/tmp/` (0600, O_EXCL)
  where the read tool can open them. Job ids are structurally unique, exited
  children are reaped before allocation, signal-killed processes normalize to
  128+signal in one helper, and timeouts validate before any filesystem side
  effect — the cap-less flag was inverted, letting an orphaned `yes` fill /tmp.

### Notes

- 925 tests pass, 7 ignored; release build green.

## [0.1.9] — 2026-12-25

The release that stops asking you to build it.

### Added

- **One-line install.** `install.sh` resolves the newest release, picks the
  asset for your platform, verifies it against the published `.sha256`, and
  moves it into `~/.local/bin` — no sudo, no cargo, no package manager.
  It appends that directory to your shell rc only when it is not already on
  `PATH`, and leaves the file alone when it already mentions `.local/bin`, so
  re-running never stacks duplicates.

  ```sh
  curl -fsSL https://raw.githubusercontent.com/ToolzOfTheRaven/ravyra/main/install.sh | sh
  ```

- **`ravyra update` — self-update.** Downloads the newest release, verifies it,
  renames it over the binary you are running, and starts over as the new
  version. Arguments after `update` are forwarded, so `ravyra update --base-url …`
  keeps working across the swap. Says so and exits when you are already current.

  The swap is a **rename**, never a write: Linux refuses to open a running
  executable for writing (`ETXTBSY`), so renaming over the path is the only way
  to replace the binary of a live process — and it keeps the swap atomic.

  This is also the one command that talks to `github.com` directly instead of
  through Tor. Bootstrapping a circuit to ask for a version number is slow, and
  GitHub rate-limits Tor exits; the payload is checksum-verified either way.

- **Context window tagged onto every request.** The harness now declares the
  window it believes it has from all three entry points (TUI startup, worker
  model switch, one-shot), so scoville echoes it back on `StreamEvent::ContextUsage`
  and remaining context can be gauged without re-deriving it. A model switch
  re-tags rather than carrying the previous model's number. Absurd windows clamp
  at `u32::MAX` instead of wrapping — `u32::MAX + 1` truncates to `0`, which
  would report a context that is already full.

- **`Done` reports why it stopped.** `finish_reason` warns on `Length` and
  `ContentFilter` endings instead of a silent truncation, and its usage fills in
  when `ContextUsage` never fired.

### Changed

- **scoville 0.1.9 → 0.2.2.** 0.2.0 splits scoville into a domain / application /
  infrastructure workspace behind an unchanged facade; 0.2.1 and 0.2.2 harden the
  streaming usage path this harness reads from.
- **The hand-rolled `/models` JSON parser is retired.** `ModelInfo::from_list_entry`
  resolves the context window from a preference chain (`max_model_len`,
  `context_length`, `n_ctx`, …, rejecting zeros), so the picker now reads a typed
  field and shows each model's published output ceiling.
- **Token counting survives non-OpenAI spellings.** `prompt_eval_count` (Ollama),
  `input_tokens` (Anthropic-style) and `prompt_eval_length` (vLLM) are recognised,
  and a server emitting `prompt_tokens: 0` next to its real count under another
  name no longer blinds the estimator — unusable counts are skipped rather than
  ending the search.
- **Every turn is capped at the room left in the window** after compaction's
  reserve (floor 256), so a long reply cannot overshoot mid-stream.
- **`/doctor`'s backend sweep** is `discover_local_ready()`'s filtered list, and
  the quiet count is derived from `LocalBackend::all()`, so a probe that never
  completed still counts as down rather than vanishing.

### Fixed

- Trailing `"usage": null` chunks no longer clobber a captured usage report.
- A strict endpoint that 400s on the injected `stream_options` gets one
  transparent retry without the field.

### Notes

- 877 tests pass, 7 ignored; `fmt` and `clippy` clean; release build green.
- Releases currently carry an `x86_64-linux` binary. The installer and updater
  detect your platform and say so plainly when there is no build for it.

[0.2.0]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.2.0
[0.1.9]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.1.9
