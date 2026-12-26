<div align="center">

<img src="assets/social-preview.png" alt="ravyra — a cosy agent harness in rust" width="100%">

### a cosy agent harness in rust

*A small Rust binary that talks to any local OpenAI-compatible LLM server —
and paints, listens, remembers and wanders the web through Tor while it works.*

[![Rust](https://img.shields.io/badge/rust-2021_edition-f5c66b?style=for-the-badge&logo=rust&logoColor=1a0f18)](https://www.rust-lang.org)
[![Tests](https://img.shields.io/badge/tests-973_passing-ff6f9c?style=for-the-badge&logo=rust&logoColor=ffd9e4)](#development)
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
- [configuration](#configuration) · [architecture](#architecture) · [development](#development)
- [safety note](#safety-note) · [disclaimer](#disclaimer)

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
ravyra "read src/main.rs and summarize it"   # one-shot
```

The script verifies the download against the release's `.sha256` and refuses to
install on a mismatch. Options: `--prefix DIR` (default `~/.local/bin`) and
`--version TAG` to pin a release. Today the releases carry an `x86_64-linux`
binary; the script detects your platform and tells you clearly when there is no
build for it — build from source below in that case.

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
./target/release/ravyra "read src/main.rs and summarize it"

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

Eleven dispatch arms. The model emits them as **text**, not native
function-calling:

```tool {"tool": "edit", "file_path": "src/main.rs", "old_string": "…"}
```

| | tool | what it does |
|:---:|---|---|
| 📖 | `read` | `cat -n` gutter, paginated, loud truncation that names the retrieval offset |
| ✍️ | `write` | full-content writes; refuses to overwrite a file it has not read |
| ✂️ | `edit` | exact string match, fail-closed on ambiguity, returns the edited region |
| 💻 | `bash` | persistent cwd, combined bounded output, background jobs |
| ⚙️ | `jobs` | list / poll / kill / prune background jobs |
| 🧠 | `remember` | durable facts into `~/.ravyra/memory.jsonl` |
| 📓 | `journal` | Ravyra's own journal — the one durable thing that is *hers* |
| 🧅 | `internet` | search / fetch / download / video, all through embedded Tor |
| 🎨 | `draw_picture` | a persistent RGBA raster studio, 47 actions, undo, palettes |
| 🔔 | `sound` | additive synthesis → WAV, plus `mix`, `sequence` and a cochleagram `analyze` |
| 👁️ | `view_image` | show an image to the model — only advertised to vision models |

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

**Fonts: Nerd Fonts are not required.** The interface draws ordinary Unicode —
box-drawing rules, `✓`, `✗`, `»` and a braille spinner — so any monospace font
with normal Unicode coverage renders it. The theme's identity marks are emoji, so
a color emoji font makes them appear; without one they fall back to the ASCII
`symbol_ascii()` variant. `RAVYRA_GLYPHS=ascii` forces the plain set.

```
╭────────────────────────────────────────────────────────────────────────────╮
│ 🍒 RAVYRA v0.2.1                                       CONTEXT: 31.1% / 131k │
╰────────────────────────────────────────────────────────────────────────────╯
╭──────────────────────────╮ ╭───────────────────────────────────────────────╮
│ ⚙ info                   │ │  [Alex] ★ > check the weather?                │
│  Model   qwen4-35b       │ │  [Ravyra] 🍒 > of course~                       │
│  Context 31.1% / 131k    │ │  ┌─ [TOOL: weather_api] ─────────────────────┐│
│  Tor     route: de-entry │ │  │ ▸ get_forecast(city=…)                    ││
│  session 42 msgs         │ │  │ ✔ 22°C, sunny                             ││
│                          │ │  └───────────────────────────────────────────┘│
│                          │ │  [Ravyra] 🍒 > all done~ ♡                      │
╰──────────────────────────╯ ╰───────────────────────────────────────────────╯
                             ╭───────────────────────────────────────────────╮
                             │ ★ > _                                         │
                             ╰───────────────────────────────────────────────╯
──────────────────────────────────────────────────────────────────────────────
  ready · qwen4-35b · 31.1% ctx
```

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
└──────────────────┘ │ sound   remember   journal            │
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
cargo test             # 973 inline unit tests
cargo fmt && cargo clippy
cargo run              # the TUI
```

Tests live inline in the modules they cover; `#[tokio::test]` for async code.
Seven are `#[ignore]`d because they need a live inference server, a real Tor
bootstrap, or they render audio for manual listening.

```sh
find src -name '*.rs' | xargs wc -l | tail -1   # ~57,600 lines
```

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

What that does **not** buy you is listed in the disclaimer below.

---

<a id="disclaimer"></a>

## ⚠️ disclaimer

**Experimental, independent, and at your own risk.** Ravyra is not an official
product of, and is not affiliated with, endorsed by, or certified by any company
or project mentioned here — including OpenAI, Meta, Mistral, and the projects
behind llama.cpp, Ollama, LM Studio, and vLLM. Brand names belong to their
owners and appear for identification only.

It is provided **"as is", without warranty of any kind** — see the
[LICENSE](LICENSE) for the full MIT terms. No guarantee that anything works,
works correctly, or keeps working — the API may break between any two versions,
including patches. I am not liable for any damages, losses, or claims arising
from its use, of any kind, in contract, tort, or otherwise; you assume the whole
of any resulting cost, damage, or loss.

Ravyra is an agent harness: it runs a model that runs tools, and it reports
back whatever those tools returned.

- **Model output is not accurate, safe, or appropriate by default** — models
  hallucinate and produce confidently wrong answers; verify anything important
  against a primary source. It is not medical, legal, financial, or any other
  professional advice.
- **`bash` runs unsandboxed** — no approval prompts, no container, no undo.
  Whatever the model decides to run, runs as you. Read the diff before you
  trust the summary, and keep the repository in version control.
- **The network policy is not a sandbox** — `internet` is the only tool routed
  through Tor, but nothing stops `bash` from reaching the network anyway.
  Tor hides *where you are*, not *what you send*: it is not anonymity from a
  malicious exit relay, and it does not make a request private.
- **You own your compliance** — the terms of service, rate limits, and
  data-handling rules of every server you point it at, and the laws where you
  run this. API keys you configure are yours to protect: do not commit, log, or
  forward them.
- **Local backends are unverified** — the endpoint is loopback by enforcement,
  but a server you run yourself is still your responsibility. Reachability is
  not trustworthiness, and requests you send may be billed.
- **She writes to your disk** — sessions, memory, and the journal persist under
  `~/.ravyra/`, and `remember` / `write` / `edit` mutate files permanently.
  Review what she stores; a fact remembered once is injected into every future
  session.

Do not use Ravyra in high-risk contexts — medical diagnosis, legal
determinations, financial or employment decisions, critical infrastructure —
without independent human review and appropriate safeguards.

---

## 📄 license

MIT — see [LICENSE](LICENSE).

---

<div align="center">

<img src="assets/social-preview.png" alt="" width="60%">

*made with ♡ by ravyra · rust, ratatui, tokio and arti*

</div>
