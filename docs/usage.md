# usage

The reference for running ravyra: every flag, key and command, in one place.
[README.md](../README.md) is the pitch; this file is the manual. For the code,
see [architecture.md](architecture.md).

## install

```sh
curl -fsSL https://raw.githubusercontent.com/ToolzOfTheRaven/ravyra/main/install.sh | sh
```

Drops the latest release into `~/.local/bin` and puts that on your `PATH`. No sudo,
no package manager. The script verifies the download against the release's
`.sha256` and refuses to install on a mismatch.

- `--prefix DIR` — install location, default `~/.local/bin`
- `--version TAG` — pin a specific release

Releases are **Linux only** — x86_64 and aarch64, each built natively on its own
runner with a sibling `.sha256`. **macOS is not published:** the installer says so
plainly and points you at `cargo build --release`, which works — the harness itself
is portable, only the prebuilt binary does not exist.

### updating

```sh
ravyra update
```

Downloads the newest release, verifies it against the published `.sha256`, renames it
over the binary you are running, and starts over as the new version. Arguments after
`update` are passed through. It swaps by **renaming**, never by writing over a running
executable, so the swap is atomic. This is the one command that talks to `github.com`
at all — the payload is checksum-verified against the published `.sha256` either way.

## what you need

One thing: **a local OpenAI-compatible server.** No account, no API key, no cloud.

```sh
ravyra --base-url http://127.0.0.1:1234/v1 --model <your-model-id>
```

The `--model` default is a placeholder from the maintainer's own machine, so pass
yours. `/models` lists what your server actually serves; `/doctor` tells you what is
misconfigured.

| Server | Typical `/v1` base url |
|---|---|
| llama.cpp (`llama-server`) | `http://127.0.0.1:8080/v1` |
| Ollama | `http://127.0.0.1:11434/v1` |
| LM Studio | `http://127.0.0.1:1234/v1` |
| vLLM | `http://127.0.0.1:8000/v1` |

> **Loopback by enforcement.** The default endpoint is `127.0.0.1`, and it has to stay
> there: this is a single-user tool that runs shell commands, and a non-loopback
> `--base-url` is rejected outright.

## building from source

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

## keys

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

Mouse: wheel scrolls the transcript (or an open overlay), click toggles a card, drag
selects and copies to the clipboard. Shift-held drags pass through so native terminal
selection keeps working.

## slash commands

`/help` · `/clear` · `/forget` · `/models` · `/customprovider` · `/persona` ·
`/plan on|off|status` · `/sessions` · `/skills` · `/mcp` · `/doctor` ·
`/themes` · `/quit`

Every installed skill also contributes a `/skill:<name>` command, so the palette
lists the skills that actually exist rather than a prefix that may match none.

Everything else typed with a leading `/` goes to the model.

## configuration

| Flag / env | Default | Meaning |
|---|---|---|
| `--base-url` / `RAVYRA_BASE_URL` | `http://127.0.0.1:8080/v1` | OpenAI-compatible endpoint, loopback only |
| `--model` / `RAVYRA_MODEL` | placeholder | Your model id — **set this to your own** |
| `--api-key` / `RAVYRA_API_KEY` | unset | Optional bearer token for the local endpoint |
| `--workdir` | `.` | Directory the agent works in |
| `--home` / `RAVYRA_HOME` | `~/.ravyra` | Sessions, memory, config |

Everything persists under `~/.ravyra/`:

| File | What lives there |
|---|---|
| `persona.yaml` | your profile **and** Ravyra's — written by the first-run form |
| `settings.yaml` | appearance only (theme) |
| `models.yaml` | endpoint, model, api key, thinking mode, vision, tokenizer profile |
| `memory.jsonl` | append-only facts and episodes |
| `journal.md` | her journal, injected at session start |
| `sessions/*.jsonl` | transcripts, scoped by working directory |

### TUI environment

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

### thinking request shapes

Vendor reasoning fields are mutually exclusive, and a strict OpenAI-compatible server
rejects unknown body keys. So `thinking_style` picks exactly **one** shape per request:

| Style | Body |
|---|---|
| `none` *(default)* | no reasoning field at all — every server accepts this |
| `openai` | flat `reasoning_effort` |
| `nested` | `reasoning: { effort }` |
| `chat_template` | llama.cpp's `chat_template_kwargs: { enable_thinking: true }` |

## the tools

Twelve dispatch arms — eleven built-ins plus any MCP server you configure. The model
emits them as **text**, not native function-calling:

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
| 🎨 | `draw` | a persistent RGBA raster studio, 48 actions, undo, palettes |
| 👁️ | `view_image` | show an image to the model — only advertised to vision models |

Independent calls in one message run **concurrently**. The whitelist is `read`,
`seek`, `view_image`, `write` and `edit` — the last two only across *different*
paths, because a second edit's `old_string` is judged against bytes the first one
changed. Everything else stays sequential, and results always come back in the
order they were issued. `bash` is deliberately not whitelisted: it owns the
working directory, so two of them racing would make `pwd` a lie.

The contract behind all of them — *the model is the user*, guardrails before mutation,
errors as prompts, successes carrying their own evidence — is in
[CONTRIBUTING.md](../CONTRIBUTING.md#adding-a-tool) and
[architecture.md](architecture.md#tool-protocol).

## network policy

**Reachability is measured, not assumed.** At startup `network::probe()` opens a TCP
connection to two public resolvers and records the verdict on `Config::network`,
and the prompt renders the matching rule from it. This used to be a hardcoded
claim of "no network access" — a guess about the machine rather than a fact about
it, and a costly one: it refused a `git push` that would have succeeded.

- **Online** — fetching, installing and `git clone/fetch/pull/push` are allowed.
  The rule carries its own bound: report what a command actually printed, and ask
  before pushing anywhere new.
- **Offline** — the old wording survives, named workarounds included, because an
  absent capability with no rule reads as an invitation to reach for `bash`.
- **Unknown** — nothing probed, so the verdict is a test harness or a probe that
  never ran. It claims neither direction and asks for caution.

There is still no `internet` tool and no embedded client; `ravyra update` remains
the one outbound connection in the tree. When the verdict is offline and a task
needs the web, the answer is an MCP server you configure — not a workaround.

> **Policy, not sandbox.** The verdict changes what the prompt *says*; nothing
> enforces it. `bash` and `git push` can reach the network in every state. The
> rule is a statement of what the model believes about this machine, and the
> probe is what makes that belief true.

## the TUI

Launch without a message and you get a ratatui chat interface: markdown rendering,
streaming replies, collapsible tool cards, diff previews, inline Kitty graphics, a side
panel and full mouse support.

File edits render as an old/new preview. The "before" side is captured *before* the tool
runs and resolved against the same working directory the tool writes to, so what you
review is the file that actually changed — including after a `cd`. Paths outside the
working directory get no preview rather than an unconfined read.

## safety note

`ravyra` is a **local single-user harness**.

- Cancellation is real, not cosmetic: `Esc` sets a shared flag that the stream *and* the
  tool guards race, so a stalled stream stops immediately and a `bash`/`write`/`edit`
  about to run is refused instead of executing after the interrupt.
- Guardrails are enforced by the harness, not by the model: read-before-write, match
  uniqueness, and paths confined to the working directory all fail *closed*.
- Repetition is checked on every completed tool call in both modes: identical calls
  with unchanged results (or short repeating cycles of them) earn a warning, then
  stop the turn when they persist. Job polling and repeated canvas views are exempt;
  widening a read's `limit` or `offset` does not reset the count.

What that does **not** buy you is listed in the
[disclaimer](../DISCLAIMER.md).
