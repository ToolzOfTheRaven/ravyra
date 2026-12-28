<div align="center">

<img src="assets/social-preview.png" alt="ravyra — a cosy agent harness in rust" width="100%">

### a cosy agent harness in rust

*A small Rust binary that talks to any local OpenAI-compatible LLM server —
and paints, listens, remembers and wanders the web through Tor while it works.*

[![Rust](https://img.shields.io/badge/rust-1.88%2B_edition_2024-f5c66b?style=for-the-badge&logo=rust&logoColor=1a0f18)](https://www.rust-lang.org)
[![Tests](https://img.shields.io/badge/tests-1166_passing-ff6f9c?style=for-the-badge&logo=rust&logoColor=ffd9e4)](#development)
[![Platforms](https://img.shields.io/badge/releases-linux_x86__64_and_aarch64-ffd9e4?style=for-the-badge&logo=linux&logoColor=7a3f5c)](#install)
[![License: MIT](https://img.shields.io/badge/license-MIT-f5c66b?style=for-the-badge&colorA=7a3f5c&colorB=f5c66b)](LICENSE)

single binary · single user · loopback only · no cloud, no required API key, no telemetry

</div>

---

<a id="install"></a>

## 📦 install

One line, no sudo, no package manager — it drops the latest release into
`~/.local/bin` and puts that on your `PATH`:

```sh
curl -fsSL https://raw.githubusercontent.com/ToolzOfTheRaven/ravyra/main/install.sh | sh
```

The script verifies the download against the release's `.sha256` and refuses to
install on a mismatch. Options: `--prefix DIR` (default `~/.local/bin`) and
`--version TAG` to pin a release.

Releases are **Linux only** — x86_64 and aarch64, each built natively on its own
runner with a sibling `.sha256`. **macOS is not published:** the installer says so
plainly and points you at `cargo build --release`, which works — the harness
itself is portable, only the prebuilt binary does not exist.

<details>
<summary><b>🔄 updating</b></summary>

<br>

```sh
ravyra update
```

It downloads the newest release, verifies it against the published `.sha256`,
renames it over the binary you are running, and starts over as the new version.
Arguments after `update` are passed through. It swaps by **renaming**, never by
writing over a running executable, so the swap is atomic. This is the one command
that talks to `github.com` directly instead of through Tor — bootstrapping a
circuit to ask for a version number would be slow, and the payload is
checksum-verified either way.

</details>

---

<a id="what-you-need"></a>

## what you need

One thing: **a local OpenAI-compatible server.** No account, no API key, no cloud.

```sh
ravyra --base-url http://127.0.0.1:1234/v1 --model <your-model-id>
```

The `--model` default is a placeholder from the maintainer's own machine, so pass
yours. `/models` lists what your server actually serves; `/doctor` tells you what
is misconfigured.

---

## 📑 contents

- [install](#install) · [what you need](#what-you-need) · [why ravyra](#why-ravyra)
- [quick start](#quick-start) · [what a turn looks like](#a-turn-looks-like)
- [the tools](#the-tools) · [the TUI](#the-tui)
- [configuration](#configuration) · [network policy](#network-policy)
- [development](#development) · [contributing](#contributing)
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

<a id="quick-start"></a>

## 🚀 quick start

```sh
cargo build --release

# one-shot: print the final answer and exit
./target/release/ravyra "read crates/domain/src/ports.rs and summarize it"

# interactive TUI
./target/release/ravyra --base-url http://127.0.0.1:1234/v1 --model <your-model-id>
```

On the first TUI launch you get a short **two-page persona form** — your name, and
Ravyra's profile. It is saved to `~/.ravyra/persona.yaml` and never asked again.
`Esc` skips it, and the form returns next start.

Any OpenAI-compatible server works; the endpoint has to stay on loopback:

| Server | Typical `/v1` base url |
|---|---|
| llama.cpp (`llama-server`) | `http://127.0.0.1:8080/v1` |
| Ollama | `http://127.0.0.1:11434/v1` |
| LM Studio | `http://127.0.0.1:1234/v1` |
| vLLM | `http://127.0.0.1:8000/v1` |

> **Loopback by enforcement.** The default endpoint is `127.0.0.1`, and it has to
> stay there: this is a single-user tool that runs shell commands, and a
> non-loopback `--base-url` is rejected outright.

---

<a id="a-turn-looks-like"></a>

## 💬 what a turn looks like

One request, and what comes back. The tool names, the read-before-write order and
the evidence each result carries are the actual contract:

```text
you: add a --verbose flag to the CLI and tell me what you changed

ravyra: I'll read the CLI first so I match its existing shape.

  📖 read  crates/api/src/cli.rs
  ← 163 lines

  ✂️ edit  crates/api/src/cli.rs
  ← matched uniquely, +3 −0

  💻 bash  cargo check --all
  ← Finished `dev` profile in 4.12s

Done. `--verbose` is a `#[arg(long)]` bool on `Cli`, placed next to the other
boolean flags so it inherits their help-text ordering. `cargo check` is clean.
```

Three things worth noticing. The model **reads before it writes** — the harness
refuses an `edit` on a file it has not read, so that is not politeness, it is
enforced. The `edit` result **carries its own evidence**, so no verification
re-read is needed. And the whole turn is **one model-call chain**, not a scripted
flow.

---

<a id="the-tools"></a>

## 🧰 the tools

Thirteen dispatch arms. The model emits them as **text**, not native
function-calling:

```tool {"tool": "edit", "file_path": "crates/domain/src/ports.rs", "old_string": "…"}
```

| | tool | what it does |
|:---:|---|---|
| 📖 | `read` | `cat -n` gutter, paginated, loud truncation that names the retrieval offset |
| ✍️ | `write` | full-content writes; refuses to overwrite a file it has not read |
| ✂️ | `edit` | exact string match, fail-closed on ambiguity, returns the edited region |
| 🔍 | `seek` | ranked search over the tree — `def` finds definitions, not mentions; budget reports what it hid |
| 💻 | `bash` | persistent cwd, combined bounded output, background jobs |
| ⚙️ | `jobs` | list / poll / kill / prune background jobs |
| 🧠 | `remember` | durable facts into `~/.ravyra/memory.jsonl`, namespaced by project, with ranked `recall` |
| 📓 | `journal` | Ravyra's own journal — hers, or the project's |
| 📊 | `context` | her own budget: tokens used, window size, what compaction dropped |
| 🧅 | `internet` | search / fetch / download / video, all through embedded Tor |
| 🎨 | `draw_picture` | a persistent RGBA raster studio, 47 actions, undo, palettes |
| 🔔 | `sound` | additive synthesis → WAV, plus `mix`, `sequence` and a cochleagram `analyze` |
| 👁️ | `view_image` | show an image to the model — only advertised to vision models |

Independent calls in one message run **concurrently** — `read`, `seek` and
`view_image` are whitelisted, everything else stays sequential, and results
always come back in the order they were issued. `bash` is deliberately not
whitelisted: it owns the working directory, so two of them racing would make
`pwd` a lie.

Every one of them is built to the same contract, and the contract is the point:

> **The model is the user.** A fast, literal-minded newcomer that reads every
> error verbatim and forgets nothing in its context.

- **Guardrails before mutation.** The harness — not the model's good intentions —
  enforces read-before-write/edit and match uniqueness. Ambiguity fails *closed*.
- **Errors are prompts.** Each one states the violated invariant, the observed
  state, and the corrective action. Recovery takes one step, not a guess.
- **Successes carry their own evidence.** `edit` returns the edited region, so a
  verification re-read is never needed.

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

File edits render as an old/new preview. The "before" side is captured *before*
the tool runs and resolved against the same working directory the tool writes to,
so what you review is the file that actually changed — including after a `cd`.
Paths outside the working directory get no preview rather than an unconfined read.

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

</details>

<details>
<summary><b>💬 slash commands</b></summary>

<br>

`/help` · `/clear` · `/models` · `/customprovider` · `/persona` ·
`/plan on|off|status` · `/sessions` · `/doctor` · `/themes` · `/quit`

Everything else typed with a leading `/` goes to the model.

</details>

---

<a id="configuration"></a>

## ⚙️ configuration

| Flag / env | Default | Meaning |
|---|---|---|
| `--base-url` / `RAVYRA_BASE_URL` | `http://127.0.0.1:8080/v1` | OpenAI-compatible endpoint, loopback only |
| `--model` / `RAVYRA_MODEL` | placeholder | Your model id — **set this to your own** |
| `--api-key` / `RAVYRA_API_KEY` | unset | Optional bearer token for the local endpoint |
| `--workdir` | `.` | Directory the agent works in |
| `--home` / `RAVYRA_HOME` | `~/.ravyra` | Sessions, memory, config |
| `--no-internet` / `RAVYRA_OFFLINE` | unset | Skip the probe and Tor entirely |

Everything persists under `~/.ravyra/`:

| File | What lives there |
|---|---|
| `persona.yaml` | your profile **and** Ravyra's — written by the first-run form |
| `settings.yaml` | appearance only (theme) |
| `models.yaml` | endpoint, model, api key, thinking mode, vision, tokenizer profile |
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
| `RAVYRA_GLYPHS` | `unicode` / `ascii` glyph sets (auto-detects C/POSIX locales) |
| `RAVYRA_INLINE_IMAGES` | `off` forces Kitty graphics off (tmux excluded by default) |
| `RAVYRA_CONTEXT_WINDOW` | explicit override for auto-discovery |

Five themes, persisted in `settings.yaml`: **Ravyra** *(default)*, **Cherry**,
**Forest**, **Ocean**, **Orange**. Each theme owns an identity mark drawn in the
header and status bar, so switching theme changes the mark everywhere at once.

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

<a id="network-policy"></a>

## 🧅 network policy

`internet` is the **only** network-facing tool, and it routes every byte through
an **embedded Arti Tor client** — no external tor service, no curl, no SOCKS
daemon you have to install first.

- `search` — a cascade of engines over Tor, HTML extraction, dedupe, optional crawl
- `fetch` — a page turned into readable markdown plus asset buckets
- `download` — a file to disk, bounded by size and time
- `video` — yt-dlp through a loopback SOCKS5 relay in front of the same circuit

Startup is a *pure decision*: `--no-internet` skips the probe, no reachability
means Offline Mode, and a Tor bootstrap failure degrades to Offline Mode carrying
the real cause instead of aborting. Only `internet` goes dark — file editing and
local-model chat keep working.

> **Policy, not sandbox.** Other tools — `bash` included — are *expected* not to
> make network calls, and the prompt says so. Nothing blocks `bash` from doing it
> anyway. The one standing exception is `git push`.

---

<a id="development"></a>

## 🔧 development

```sh
cargo build            # debug
cargo test --release   # 1166 inline unit tests
cargo fmt && cargo clippy
cargo run              # the TUI
```

Rust **1.88 or newer**, edition 2024. `rust-toolchain.toml` pins stable and
pulls in `rustfmt` and `clippy`, so `rustup` selects the right one without anyone
remembering to.

Tests live inline in the modules they cover; `#[tokio::test]` for async code.
Eight are `#[ignore]`d because they need a live inference server, a real Tor
bootstrap, or they write files for manual inspection. Use `cargo test --release`
— if the linker dies with `SIGXFSZ` under a hard `ulimit -f`, see
[CONTRIBUTING.md](CONTRIBUTING.md).

There is no CI. `cargo fmt --check`, `cargo clippy --all --all-targets -- -D
warnings` and `cargo test --all` are a manual step before pushing. Releases are
tag-driven: pushing a `v*` tag runs `.github/workflows/release.yml`.

The architecture is four crates, eight ports, two processes: the agent worker
owns the model connection and every side effect, the main task owns the screen,
and dependencies only point inwards, enforced by the compiler. The TUI and the
agent worker share no state, only two `mpsc` channels — the full diagram, module
map and tool protocol are in
**[docs/architecture.md](docs/architecture.md)**.

---

<a id="contributing"></a>

## 💗 contributing

Pull requests, bug reports and ideas are all welcome — see
**[CONTRIBUTING.md](CONTRIBUTING.md)** for the build loop, the rules for adding a
tool, and what a good pull request looks like. Agents and quick orientation:
**[AGENTS.md](AGENTS.md)** is the short version; read
**[docs/architecture.md](docs/architecture.md)** before a non-trivial change.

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

---

## 📈 star history

<a href="https://www.star-history.com/?type=date&repos=ToolzOfTheRaven%2Fravyra">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=ToolzOfTheRaven/ravyra&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=ToolzOfTheRaven/ravyra&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=ToolzOfTheRaven/ravyra&type=date&legend=top-left" />
 </picture>
</a>
