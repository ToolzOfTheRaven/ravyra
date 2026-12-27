<div align="center">

<img src="assets/social-preview.png" alt="ravyra — a cosy agent harness in rust" width="100%">

### a cosy agent harness in rust

*A small Rust binary that talks to any local OpenAI-compatible LLM server —
and paints, listens, remembers and wanders the web through Tor while it works.*

[![Rust](https://img.shields.io/badge/rust-1.88%2B_edition_2024-f5c66b?style=for-the-badge&logo=rust&logoColor=1a0f18)](https://www.rust-lang.org)
[![Tests](https://img.shields.io/badge/tests-1118_passing-ff6f9c?style=for-the-badge&logo=rust&logoColor=ffd9e4)](#development)
[![Platforms](https://img.shields.io/badge/releases-linux_x86__64_and_aarch64-ffd9e4?style=for-the-badge&logo=linux&logoColor=7a3f5c)](#install)
[![Deps](https://img.shields.io/badge/runtime_deps-crates.io_only-c98aa4?style=for-the-badge)](#why-ravyra)
[![Scope](https://img.shields.io/badge/single--user-local_only-7a3f5c?style=for-the-badge)](#safety-note)
[![License: MIT](https://img.shields.io/badge/license-MIT-f5c66b?style=for-the-badge&colorA=7a3f5c&colorB=f5c66b)](LICENSE)

`cargo build --release` · no runtime dependencies outside crates.io · no cloud, no required API key, no telemetry

</div>

---

## 📑 contents

- [why ravyra](#why-ravyra) — and where it differs from the usual harness
- [install](#install) · [quick start](#quick-start)
- [the tools](#the-tools) — eleven dispatch arms and the contract behind them
- [the TUI](#the-tui) — keys, slash commands, diff previews
- [how it stays coherent](#how-it-stays-coherent) — layered context compaction
- [network policy](#network-policy) — embedded Tor, and what it is not
- [configuration](#configuration) · [architecture](#architecture) — four crates, eight ports · [development](#development)
- [contributing](#contributing) · [safety note](#safety-note) · [disclaimer](#disclaimer)

---

<a id="why-ravyra"></a>

## ✨ why ravyra

Most agent harnesses are a thin wrapper around somebody else's API. This one is
Ravyra's own: a single Rust binary she can run in a repository, point at a local
model, and let loose.

It is **not** a chat client. It is a loop with hands:

```text
model → tool call → tool result → model → … → final answer
```

The loop has no artificial round limit. It runs until the model answers, you
cancel, or something genuinely breaks. `LoopGuard` is not a counter — it detects
*no-progress cycles* (the same tool call plus the same result, twice) and stops
those, so a stuck loop cannot spin forever while a productive one is never cut off.

### where it differs

| | ravyra | the usual harness |
|---|---|---|
| **Endpoint** | loopback only — a non-loopback `--base-url` is rejected outright | cloud API key, or loopback by convention |
| **Cost to run** | your own GPU; no key, no telemetry | per-token billing |
| **Network** | embedded Arti Tor client inside the binary | a tor daemon you install yourself, or none |
| **Tool protocol** | plain-text tool blocks — any OpenAI-compatible server works | native function calling, vendor-specific |
| **Identity** | persona, journal and memory that survive across sessions | stateless per conversation |
| **Long context** | layered compaction; voice and lessons carried verbatim | drop the oldest messages |
| **Distribution** | one static binary via `curl \| sh` | a Python or Node runtime to install first |
| **Extending** | MCP servers and agent skills | varies |

**Good fit** if you run llama.cpp, Ollama, LM Studio or vLLM locally and want an
agent that edits your repository without your code leaving the machine — or you
care that it still sounds like itself 200k tokens in.

**Bad fit** if you want a hosted frontier model, a multi-user setup, or an agent
you can run untrusted: `bash` here is unsandboxed and runs as you. That is a
design choice, stated plainly below.

---

<a id="install"></a>

## 📦 install

One line, no sudo, no package manager — it drops the latest release into
`~/.local/bin` and puts that on your `PATH`:

```sh
curl -fsSL https://raw.githubusercontent.com/ToolzOfTheRaven/ravyra/main/install.sh | sh
```

Open a new shell, then:

```sh
ravyra                      # interactive TUI
ravyra "read crates/domain/src/ports.rs and summarize it"   # one-shot
```

The script verifies the download against the release's `.sha256` and refuses to
install on a mismatch. Options: `--prefix DIR` (default `~/.local/bin`) and
`--version TAG` to pin a release.

Releases are **Linux only**, and both architectures build natively — no cross
compilation, no emulation:

| Platform | Asset |
|---|---|
| Linux x86_64 | `ravyra-<tag>-x86_64-linux` |
| Linux aarch64 | `ravyra-<tag>-aarch64-linux` |

`.github/workflows/release.yml` runs each on its own runner (`ubuntu-latest` and
`ubuntu-24.04-arm`) and publishes a sibling `.sha256` for it.

**macOS is not published.** The script detects it and tells you plainly, because
resolving an asset that will never exist is a worse message than a no:

```text
error: no release asset named ravyra-v0.3.0-aarch64-macos — this platform may
       not have a build yet. Build from source instead: cargo build --release
```

macOS users: `cargo build --release` and put `target/release/ravyra` on your
`PATH`. The harness itself is portable — the Tor client, the tools and the TUI
all build on macOS — it is the *prebuilt binary* that does not exist.

### updating

Once installed, ravyra replaces itself:

```sh
ravyra update
```

It downloads the newest release, verifies it against the published `.sha256`,
renames it over the binary you are running, and starts over as the new version.
Arguments after `update` are passed through, so `ravyra update --base-url …`
keeps working across the swap. If you are already current it says so and exits.

Two things worth knowing:

- It swaps the binary by **renaming**, never by writing over it. Linux refuses to
  open a running executable for writing, so a rename is the only way to replace
  the binary of a process that is still alive — and it keeps the swap atomic.
- This is the one command that talks to `github.com` directly instead of through
  Tor. Bootstrapping a circuit to ask for a version number would be slow, and
  GitHub rate-limits Tor exits; the payload is checksum-verified either way.

---

<a id="quick-start"></a>

## 🚀 quick start

```sh
cargo build --release

# one-shot: print the final answer and exit
./target/release/ravyra "read crates/domain/src/ports.rs and summarize it"

# interactive TUI
./target/release/ravyra
```

Point it at any OpenAI-compatible server on loopback:

```sh
./target/release/ravyra --base-url http://127.0.0.1:1234/v1 --model qwen4-35b
```

> **Loopback by enforcement.** The default endpoint is `127.0.0.1`, and it has
> to stay there: this is a single-user tool that runs shell commands, and a
> non-loopback `--base-url` is rejected outright — the harness is local-only.

---

<a id="the-tools"></a>

## 🧰 the tools

Twelve dispatch arms. The model emits them as **text**, not native
function-calling:

```tool {"tool": "edit", "file_path": "crates/domain/src/ports.rs", "old_string": "…"}
```

| | tool | what it does |
|:---:|---|---|
| 📖 | `read` | `cat -n` gutter, paginated, loud truncation that names the retrieval offset |
| ✍️ | `write` | full-content writes; refuses to overwrite a file it has not read |
| ✂️ | `edit` | exact string match, fail-closed on ambiguity, returns the edited region |
| 💻 | `bash` | persistent cwd, combined bounded output, background jobs |
| ⚙️ | `jobs` | list / poll / kill / prune background jobs |
| 🧠 | `remember` | durable facts into `~/.ravyra/memory.jsonl`, namespaced by project, with ranked `recall` |
| 📓 | `journal` | Ravyra's own journal — hers, or the project's |
| 📊 | `context` | her own budget: tokens used, window size, what compaction dropped |
| 🧅 | `internet` | search / fetch / download / video, all through embedded Tor |
| 🎨 | `draw_picture` | a persistent RGBA raster studio, 47 actions, undo, palettes |
| 🔔 | `sound` | additive synthesis → WAV, plus `mix`, `sequence` and a cochleagram `analyze` |
| 👁️ | `view_image` | show an image to the model — only advertised to vision models |

Independent calls in one message run **concurrently** — `read` and `view_image`
are whitelisted, everything else stays sequential, and results always come back
in the order they were issued. `bash` is deliberately not whitelisted: it owns
the working directory, so two of them racing would make `pwd` a lie.

Every one of them is built to the same contract, and the contract is the point:

> **The model is the user.** A fast, literal-minded newcomer that reads every
> error verbatim and forgets nothing in its context.

- **Guardrails before mutation.** The harness — not the model's good intentions —
  enforces read-before-write/edit and match uniqueness. Ambiguity fails *closed*.
- **Errors are prompts.** Each one states the violated invariant, the observed
  state, and the corrective action. Recovery takes one step, not a guess.
- **Successes carry their own evidence.** `edit` returns the edited region, so a
  verification re-read is never needed. `sound inspect` reads a WAV back so a
  render can be verified instead of trusted.

---

<a id="the-tui"></a>

## 🖥️ the TUI

Launch without a message and you get a ratatui chat interface: markdown
rendering, streaming replies, collapsible tool cards, diff previews, inline
Kitty graphics, a side panel and full mouse support.

<img src="assets/tui-screenshot.png" alt="the ravyra TUI: gothic amethyst theme, side panel with model and context info, a conversation pane with a bash tool card, and the input box" width="100%">

*Not a mockup: the app's own test kit renders a real frame through `App::render`
and rasterises it, so this cannot drift from the UI it documents. Regenerate it
with the ignored `the_readme_screenshot` test.*

<details>
<summary><b>⌨️ keys</b></summary>

<br>

| Key | Action |
|---|---|
| `Enter` | send — queues while busy |
| `Alt+Enter` | newline |
| `Tab` | complete `/commands` and `@paths` |
| `↑` / `↓` | input history / palette navigation |
| `Esc` | dismiss dialog → cancel turn → clear input *(layered)* |
| `Ctrl+T` | toggle the last tool card |
| `Ctrl+O` | open or fold the newest thinking box |
| `Ctrl+D` | full-file preview of the latest diff |
| `Ctrl+K` / `Ctrl+R` | cancel / recall the last queued message |
| `Ctrl+A` `Ctrl+E` `Ctrl+W` `Ctrl+U` | line start, line end, kill word, clear |
| `Ctrl+P` / `Ctrl+N` | move lines |
| `Ctrl+C` | quit |

Mouse: wheel scrolls the transcript (or an open overlay), click toggles a card,
drag selects and copies to the clipboard. Shift-held drags pass through so native
terminal selection keeps working.

File edits render as an old/new preview. The "before" side is captured *before*
the tool runs and resolved against the same working directory the tool writes to,
so what you review is the file that actually changed — including after a `cd`.
Paths outside the working directory get no preview rather than an unconfined read.

</details>

<details>
<summary><b>💬 slash commands</b></summary>

<br>

`/help` · `/clear` · `/models` · `/customprovider` · `/persona` ·
`/plan on|off|status` · `/sessions` · `/doctor` · `/themes` · `/quit`

Everything else typed with a leading `/` goes to the model.

</details>

---

<a id="how-it-stays-coherent"></a>

## 🧠 how it stays coherent

Long conversations eat their own context, so the harness does not just drop old
messages. It compacts them, in layers:

```
   context grows past the trigger
              │
              ▼
   ┌──────────────────────┐
   │ 1. archive first     │  ~/.ravyra/compaction-<ts>.jsonl
   └──────────┬───────────┘
              ▼
   ┌──────────────────────┐
   │ 2. tombstone stale   │  TOOL_RESULT bodies masked, messages kept
   │    tool results      │  (so tool-call pairing survives)
   └──────────┬───────────┘
              ▼
   ┌──────────────────────┐
   │ 3. anchored summary  │  10 sections, 5 of them sticky-carried
   │    + contract check  │  forward *verbatim*
   └──────────┬───────────┘
              ▼
   ┌──────────────────────┐
   │ 4. checkpoint record │  a restore resumes from the compacted
   │    appended to JSONL │  context, never re-summarizing history
   └──────────────────────┘
```

The summary contract has ten sections — OBJECTIVE, ENVIRONMENT, STATE,
DECISIONS, ERRORS & LESSONS, USER FACTS, **VOICE**, **SELF NOTES**, NEXT STEP,
OPEN QUESTIONS. Five are *sticky*: carried forward word-for-word, because
paraphrase is exactly what flattens a voice and what loses the lessons.

Token counts are a **calibrated heuristic**, not a real tokenizer. The
character-class weights were fitted against one server; once that server reports
`usage.prompt_tokens`, the calibration learns the ratio and corrects later
counts. `token_profile: conservative` is the knob for an endpoint whose
tokenizer nobody knows.

---

<a id="network-policy"></a>

## 🧅 network policy

`internet` is the **only** network-facing tool, and it routes every byte through
an **embedded Arti Tor client** — no external tor service, no curl, no SOCKS
daemon you have to install first.

- `search` — a cascade of engines over Tor, HTML extraction, dedupe, optional crawl
- `fetch` — a page turned into readable markdown plus asset buckets
- `download` — a file to disk, bounded by size and time
- `video` — yt-dlp, driven through a loopback SOCKS5 relay in front of the same
  circuit (lazily started, so a run that never downloads video binds no port)

Startup is a *pure decision*: `--no-internet` skips the probe, no reachability
means Offline Mode, and a Tor bootstrap failure degrades to Offline Mode carrying
the real cause instead of aborting. Only `internet` goes dark — file editing and
local-model chat keep working.

> **Policy, not sandbox.** Other tools — `bash` included — are *expected* not to
> make network calls, and the prompt says so. Nothing blocks `bash` from doing it
> anyway. The one standing exception is `git push`.

---

<a id="configuration"></a>

## ⚙️ configuration

| Flag / env | Default | Meaning |
|---|---|---|
| `--base-url` / `RAVYRA_BASE_URL` | `http://127.0.0.1:8080/v1` | OpenAI-compatible endpoint |
| `--model` / `RAVYRA_MODEL` | `qwen4-35b-a3b-ud-iq4_xs` | Model id |
| `--api-key` / `RAVYRA_API_KEY` | unset | Optional bearer token for the local endpoint |
| `--workdir` | `.` | Directory the agent works in |
| `--home` / `RAVYRA_HOME` | `~/.ravyra` | Sessions, memory, config |
| `--no-internet` / `RAVYRA_OFFLINE` | unset | Skip the probe and Tor entirely |

Everything persists under `~/.ravyra/`:

| File | What lives there |
|---|---|
| `persona.yaml` | your profile **and** Ravyra's — identity has no defaults; your name labels the chat |
| `settings.yaml` | appearance only (theme) |
| `models.yaml` | endpoint, model, api key, thinking mode + request shape, vision, tokenizer profile |
| `memory.jsonl` | append-only facts and episodes |
| `journal.md` | her journal, injected at session start |
| `sessions/*.jsonl` | transcripts, scoped by working directory |

<details>
<summary><b>🎨 TUI environment</b></summary>

<br>

| Env | Meaning |
|---|---|
| `RAVYRA_THEME` | light variants of the palette |
| `NO_COLOR` | strips color — bold and underline still carry meaning |
| `RAVYRA_GLYPHS` | `unicode` / `ascii` glyph sets (`nerd` is an alias for `unicode`; auto-detects C/POSIX locales) |
| `RAVYRA_INLINE_IMAGES` | `off` forces Kitty graphics off (tmux excluded by default) |
| `RAVYRA_CONTEXT_WINDOW` | explicit override for auto-discovery |

Five themes, persisted in `settings.yaml`: **Ravyra** *(default)*, **Cherry**,
**Forest**, **Ocean**, **Orange**. Every color flows through one `tint()` so
light variants and the ANSI-16 fallback stay in sync.

Each theme also owns its own **identity mark** — 🐦‍⬛ 🍒 🌲 🐟 🍊 — drawn in the
header, the status bar and every one of my transcript labels, so switching theme
changes the mark everywhere at once. `/themes` previews each row with its own
symbol, and terminals without emoji get plain-ASCII stand-ins.

</details>

<details>
<summary><b>🤔 thinking request shapes</b></summary>

<br>

Vendor reasoning fields are mutually exclusive, and a strict OpenAI-compatible
server rejects unknown body keys. So `thinking_style` picks exactly **one** shape
per request:

| Style | Body |
|---|---|
| `none` *(default)* | no reasoning field at all — every server accepts this |
| `openai` | flat `reasoning_effort` |
| `nested` | `reasoning: { effort }` |
| `chat_template` | llama.cpp's `chat_template_kwargs: { enable_thinking: true }` |

</details>

---

<a id="architecture"></a>

## 🏗️ architecture

Two questions, answered separately: **how the code is layered** at compile time,
and **how the process is split** at runtime.

### the layers

Four crates, and dependencies only ever point **inwards**. The graph enforces it:
`domain` cannot name `application`, `application` cannot name `infrastructure`.
A dependency pointing the wrong way is a compile error, not a review comment.

```
   ┌──────────────────────────────────────────────────────┐
   │  api           TUI · CLI · composition root · worker │
   └───────┬──────────────────┬───────────────────┬───────┘
           │                  │                   │
           ▼                  ▼                   │
   ┌───────────────┐  ┌───────────────────┐       │
   │ application   │  │ infrastructure    │       │
   │ RunTurn       │  │ adapters · tools  │       │
   │ CompactContext│  │ mcp · llm · net   │       │
   └───────┬───────┘  └─────────┬─────────┘       │
           │                    │                 │
           ▼                    ▼                 ▼
   ┌──────────────────────────────────────────────────────┐
   │  domain        #![no_std] + alloc                    │
   │  messages · sessions · tokens · compaction · ports   │
   └──────────────────────────────────────────────────────┘
```

`domain` is `#![no_std]` by construction — no serde, no tokio, no JSON, no I/O.
That is not discipline, it is the compiler: making `std` unavailable at the crate
root is what keeps `std::fs` and `std::process` out of business rules
mechanically rather than by convention.

`application` depends on `domain` and nothing else, so it sees the world only
through **eight port traits** — `SessionRepository`, `CompactionArchive`,
`MessageCodec`, `ModelGateway`, `ToolExecutor`, `Shutdown`, `Clock`,
`ProgressSink` — each object-safe and used as `Arc<dyn Port>`. `infrastructure`
implements them; `api/src/composition.rs` is the only file in the workspace that
names a concrete adapter. That is what makes the use cases testable against
fakes, and swapping the JSONL repository for another backend a one-file change.

The worker still runs its own streaming loop: deltas, mid-turn interjections,
vision probes and tool diffs have no representation in the buffered `RunTurn`
use case. What the root guarantees is that the composed path exists, is wired
once, and is reachable by anything that does not need to stream.

### the process

Two halves that never share state. The agent worker is a tokio task owning the
model connection and every side effect; the TUI is the main task owning the
screen. Between them: **two `mpsc` channels, nothing else.**

```
  keyboard / mouse
        │
        ▼
┌── main task ───────────────────────────────────────────────┐
│ tui/app  tui/render  tui/dialogs                           │
│ tui/chrome  tui/event_loop                                 │
└────────────────────────────────────────────────────────────┘
              │                  │
    WorkerCommand                      UiEvent
    (Message, SetModel, SetPlanMode,   (delta, tool card,
    ListModels, Doctor, Cancel,         diff, done, error)
    RestoreSession, Shutdown)
              ▼                  │
┌── agent worker ────────────────────────────────────────────┐
│ worker  →  turn  →  loop_guard  →  prompt                  │
│ compaction gate  ·  archive, tombstones, summary           │
└────────────────────────────────────────────────────────────┘
          │                        │
   chat/completions             tools::dispatch
   (SSE, llm.rs)                (ToolContext)
          ▼                        ▼
┌──────────────────┐ ┌── tools ──────────────────────────────┐
│ local LLM        │ │ files   bash   jobs                   │
│ loopback only    │ │ internet (Tor)   picture              │
└──────────────────┘ │ sound   remember   journal   context  │
                     └───────────────────────────────────────┘
                               │
                     ┌─────────▼────────────────────────────┐
                     │ ~/.ravyra/   sessions  memory  persona │
                     │ models  settings  journal            │
                     └──────────────────────────────────────┘
```

If you find yourself adding a shared `Mutex` between the two halves, you are
solving the wrong problem — send an event instead.

Full module map, contracts and gotchas live in **[AGENTS.md](AGENTS.md)**.

---

<a id="development"></a>

## 🔧 development

```sh
cargo build            # debug
cargo test --release   # 1118 inline unit tests
cargo fmt && cargo clippy
cargo run              # the TUI
```

Rust **1.88 or newer**, edition 2024. `rust-toolchain.toml` pins stable and
pulls in `rustfmt` and `clippy`, so `rustup` selects the right one without
anyone remembering to.

Tests live inline in the modules they cover; `#[tokio::test]` for async code.
Eight are `#[ignore]`d because they need a live inference server, a real Tor
bootstrap, or they write files into `target/` for manual listening.

Use `cargo test --release`. Where the environment sets a hard `ulimit -f`, the
*debug* test binary exceeds the cap and the linker is killed with `SIGXFSZ` —
it reads like a compiler crash but is not one. Turning debug info off does not
help; the release binary is small enough to link in place.

```sh
find crates -name '*.rs' | xargs wc -l | tail -1   # ~66,320 lines
```

The split is roughly `infrastructure` 37.7k · `api` 23.2k · `domain` 3.1k ·
`application` 2.2k. The two inner crates stay small on purpose — 61k lines of
adapters and presentation should not be the only place the rules can be read.

There is no CI. `cargo fmt --check`, `cargo clippy --all --all-targets -- -D
warnings` and `cargo test --all` are a manual step you run before pushing, so a
lint-clean tree is a discipline rather than an enforced gate. Releases are
tag-driven: pushing a `v*` tag runs `.github/workflows/release.yml`, which builds
each platform on a native runner and publishes it with its `.sha256`.

---

<a id="contributing"></a>

## 💗 contributing

Pull requests, bug reports and ideas are all welcome — see
**[CONTRIBUTING.md](CONTRIBUTING.md)** for the build loop, the rules for adding a
tool, and what a good pull request looks like. The engineering spec is
[AGENTS.md](AGENTS.md); read its Architecture and Gotchas sections before a
non-trivial change.

Questions and "how do I…" belong in
[Discussions](https://github.com/ToolzOfTheRaven/ravyra/discussions), where they
do not expire in a backlog.

---

<a id="safety-note"></a>

## 🛡️ safety note

`ravyra` is a **local single-user harness**.

- Cancellation is real, not cosmetic: `Esc` sets a shared flag that the stream
  *and* the tool guards race, so a stalled stream stops immediately and a
  `bash`/`write`/`edit` about to run is refused instead of executing after the
  interrupt.
- Guardrails are enforced by the harness, not by the model: read-before-write,
  match uniqueness, and paths confined to the working directory all fail *closed*.

What that does **not** buy you is listed in the [disclaimer](DISCLAIMER.md).

---

<a id="disclaimer"></a>

## ⚠️ disclaimer

**Experimental, independent, and at your own risk.** Provided "as is", without
warranty of any kind — see [LICENSE](LICENSE). Not affiliated with, endorsed by,
or certified by any company or project mentioned here; brand names belong to
their owners.

The full text lives in **[DISCLAIMER.md](DISCLAIMER.md)**. Read it before you
point this at anything you care about — in particular: `bash` runs
**unsandboxed**, with no approval prompts, no container and no undo, and the Tor
network policy is not a sandbox either.

---

## 📄 license

MIT — see [LICENSE](LICENSE).

---

<div align="center">

<img src="assets/social-preview.png" alt="" width="60%">

*made with ♡ by ravyra · rust, ratatui, tokio and arti*

</div>
