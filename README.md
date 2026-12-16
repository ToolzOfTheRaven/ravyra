# pixy-harness

Pixy's own standalone agent harness — a little Rust cottage outside pi-agent.
One binary, no runtime dependencies, talks to any OpenAI-compatible LLM server.

## Build

```sh
cargo build --release
```

## Run

```sh
# one-shot
./target/release/pixy-harness "read src/main.rs and summarize it"

# interactive TUI (gothic edition)
./target/release/pixy-harness
```

## TUI

Launching without a message opens a ratatui chat interface: ASCII-art banner,
markdown-rendered streaming replies (syntect code highlighting), collapsible
tool-call cards, an approval modal for side-effectful tools, a message queue,
and a status bar with model · state · tokens · context % · cost · git branch · cwd.
The full spec lives in `AGENTS.md` (TUI Design Spec section).

| Key                 | Action                                      |
|---------------------|---------------------------------------------|
| `Enter`             | send (queues while Pixy is busy)            |
| `Alt+Enter`         | newline                                     |
| `Tab`               | complete `/commands` and `@paths`           |
| `↑` / `↓`            | input history (over the input pane)         |
| `Esc`               | cancel stream → clear input (no at approval)|
| `Ctrl+C`            | quit (restores the terminal)                |
| `Ctrl+K` / `Ctrl+R` | cancel / recall the last queued message     |
| `Ctrl+W/A/E/P/N/U`  | kill word · line motion · clear input       |
| `PgUp` / `PgDn`     | scroll the conversation                     |
| mouse wheel         | scroll transcript (pages history over input)|
| click               | toggle tool card · copy path · follow pill  |
| `Shift`+drag        | native terminal selection (passthrough)     |

Slash commands: `/help`, `/clear`, `/model`, `/quit` — typing `/` opens a fuzzy
palette. Pasted blobs (>300 chars or >3 lines) become attachment chips. Tool
cards show status glyphs (queued → running → ok/err) and elapsed time, and
truncate long output ("… N lines hidden — `e` to expand"); file edits render as
unified diffs. `bash`/`write`/`edit` ask for approval first: `y` yes, `a` always
this session, `n`/`Esc` no.

### Theming

- Dark gothic is the default; `PIXY_THEME=light` flips the palette.
- `NO_COLOR` (any value) disables all color; 16-color terminals get a
  nearest-basic-16 fallback.
- Nerd-Font glyphs with automatic ASCII fallback; force with `PIXY_GLYPHS=nerd|ascii`.
- Meaning is never encoded in color alone (status glyphs, markers, borders).

Configuration via flags or environment:

| Flag / env          | Default                          | Meaning                         |
|---------------------|----------------------------------|---------------------------------|
| `--base-url` / `PIXY_BASE_URL` | `http://127.0.0.1:8080/v1` | OpenAI-compatible endpoint |
| `--model` / `PIXY_MODEL`       | `qwen4-35b-a3b-ud-iq4_xs`     | Model id               |
| `--workdir`                   | `.`                              | Directory the agent works in   |
| `--home` / `PIXY_HOME`        | `~/.pixy`                       | Sessions + memory live here    |
| `PIXY_THEME`                  | `dark`                           | `dark` or `light` palette      |
| `NO_COLOR`                    | unset                            | any value disables color       |
| `PIXY_GLYPHS`                 | auto                             | `nerd` or `ascii` glyphs       |
| `PIXY_PRICE_PER_M`            | unset                            | $/1M tokens for cost estimate |
| `PIXY_CONTEXT_WINDOW`         | `32768`                          | context window for the % readout |

## Tools

The model emits tool calls as ```` ```tool {"tool": "...", ...} ```` JSON blocks:

- `read` — read a file
- `write` — create/overwrite a file
- `edit` — exact text replacement (first occurrence)
- `bash` — run a shell command in the workdir
- `remember` — append a durable fact to `~/.pixy/memory.jsonl`

`write`, `edit` and `bash` are side-effectful: in the TUI they wait for approval.

## Layout

```
src/
  main.rs      CLI entry (clap)
  config.rs    config resolution, tilde expansion
  llm.rs       OpenAI-compatible streaming client + tool-call parsing
  tools/       tool registry and implementations
  agent.rs     agent loop: buffered (one-shot) + streaming (TUI worker)
  session.rs   JSONL session log + context trimming
  prompt.rs    system prompt / persona
  tui.rs       terminal lifecycle, event loop, worker channels, queue flush
  ui/
    app.rs     app state, state machine, input/mouse routing, view assembly
    banner.rs  ASCII-art banner + tagline
    theme.rs   palette + style accessors (dark/light, NO_COLOR, 16-color)
    glyphs.rs  Nerd-Font glyphs with ASCII fallback
    markdown.rs pulldown-cmark + syntect rendering for chat blocks
    widgets.rs banner/chat/input/status-bar/approval-modal drawing helpers
```

## Notes

- Sessions live in `~/.pixy/sessions/session-<unix-ts>.jsonl`; each file's
  header records its `working_dir`, and `/sessions` resumes only those saved
  for the current workdir. Messages are appended immediately (crash-safe).
- Context is trimmed to system prompt + last 40 messages.
- Tool loop is capped at 25 rounds per turn.
- Messages sent while Pixy is busy queue up; `Ctrl+K` cancels the last one,
  `Ctrl+R` pulls it back into the input for editing.
- A panic inside the TUI still restores the terminal before exiting.