# Changelog

All notable changes to ravyra. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[SemVer](https://semver.org/).

## [Unreleased]

### Added

- **Multi-platform releases, configured.** `.github/workflows/release.yml` now
  declares `x86_64-linux`, `aarch64-linux`, `aarch64-macos` and `x86_64-macos`,
  each on a native runner (no cross compilation, no emulation) and published with
  a sibling `.sha256`. Asset naming is unchanged, so `install.sh` and
  `ravyra update` pick the new platforms up without a code change. **No tag has
  run this workflow yet** — every release to date carries `x86_64-linux` only,
  and the first `v*` tag cut after this commit is the first to produce the other
  three.
- **`rust-toolchain.toml`** pins the stable toolchain and pulls in `rustfmt` and
  `clippy`, so `rustup` selects the right one without anyone remembering to.
- **`CONTRIBUTING.md`** — the local build loop, the `SIGXFSZ` file-cap note, the
  rules for adding a tool, and what a good pull request looks like.
- **`CODE_OF_CONDUCT.md`** — Contributor Covenant 2.1.
- **Dependabot** for cargo and GitHub Actions, grouped into tui / tls / tokio so
  a routine week is three pull requests rather than fifteen.

### Changed

- The install section lists the one platform that actually ships
  (`x86_64-linux`) and names the configured-but-not-yet-built ones as pending,
  instead of listing all four as available.

### Removed

- **CI.** `.github/workflows/ci.yml` and the README's CI badge are gone; the repo
  runs no GitHub Actions for checks. `cargo fmt`, `cargo clippy` and
  `cargo test` are run locally before pushing. Release builds are unaffected —
  `release.yml` still publishes on `v*` tags.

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
