# pixy

Pixy's own standalone agent harness — a small Rust binary that talks to any local OpenAI-compatible LLM server.

One binary, no runtime dependencies outside crates.io.

## Build

```sh
cargo build --release
```

## Run

```sh
# one-shot (prints final answer and exits)
./target/release/pixy "read src/main.rs and summarize it"

# interactive TUI
./target/release/pixy
```

## What it does

- **Agent loop**: model -> tool call -> tool result -> repeat until the model answers.
- **Tool protocol**: the model emits tool calls as text ```tool {"tool": ...}``` blocks (one per turn). Results are fed back as `TOOL_RESULT: ...` messages.
- **Tools**: `read`, `write`, `edit`, `bash`, `jobs`, `remember`, `internet` (Tor), `draw_picture`, `sound`, `view_image` (image-capable models only).
- **Sound**: `sound` renders WAV files by additive synthesis — summing sine waves, because every sound is one. Named presets (`bell`, `pluck`, `sweep`, `rain`, …), explicit partial stacks with pitch glides, or classic waveforms expanded into their harmonic series; shaped by an ADSR envelope with linear or exponential curves. `mix` sums several rendered WAVs into one track with per-layer gain, offset and slow tremolo. No audio crate, deterministic renders, and `inspect` reads a file back to verify it.
- **Safety/ergonomics**: read-before-overwrite/edit guards, fail-closed edits, bounded tool output with truncation markers, atomic file writes, persistent bash cwd, background jobs.
- **No artificial tool-round limit**: the loop runs until the model returns a final answer, the user cancels, or an error occurs. `LoopGuard` is not a round cap — it detects repeated no-progress cycles (the same tool call plus result) and stops those, so a stuck loop cannot spin forever.
- **Sessions**: append-only JSONL transcripts under `~/.pixy/sessions/`, scoped by working directory. The TUI `/sessions` picker restores sessions for the current folder. Compaction appends a checkpoint record, so a restore continues from the compacted context instead of re-summarizing the superseded history.
- **Context management**: layered compaction (archive-first, stale tool-result tombstones, anchored summary with contract check + fallback, compaction journal) instead of naive message dropping.
- **Memory**: `remember` stores durable facts in `~/.pixy/memory.jsonl`; recent facts are injected into the system prompt at session start.
- **Planning mode**: `/plan on|off|status` injects a transient PLAN.md reminder into model calls.
- **Local model config**: `~/.pixy/models.yaml` stores local endpoint/model/thinking/thinking-style/vision settings. The harness enforces local loopback endpoints. `thinking_style` picks the one request shape your backend expects (`none`, `openai`, `nested`, `chat_template`) instead of sending all three at once.

## TUI

Launching without a message opens a ratatui chat interface with markdown rendering, streaming replies, collapsible tool cards, diff preview, session/model/theme dialogs, and mouse support.

| Key | Action |
|---|---|
| `Enter` | send (queues while busy) |
| `Alt+Enter` | newline |
| `Tab` | complete `/commands` and `@paths` |
| `↑` / `↓` | input history / palette navigation |
| `Esc` | dismiss dialog / cancel the in-flight turn / clear input |
| `Ctrl+T` | toggle last tool card |
| `Ctrl+O` | open diff/file preview (when available) |
| `Ctrl+C` | quit |

Useful commands: `/help`, `/model`, `/themes`, `/sessions`, `/plan on|off|status`, `/clear`, `/quit`.

`/model style <none|openai|nested|chat_template>` sets the reasoning request shape for your backend. The default `none` sends no reasoning field at all, which every OpenAI-compatible server accepts.

## Configuration

| Flag / env | Default | Meaning |
|---|---|---|
| `--base-url` / `PIXY_BASE_URL` | `http://127.0.0.1:8080/v1` | OpenAI-compatible local endpoint |
| `--model` / `PIXY_MODEL` | `qwen4-35b-a3b-ud-iq4_xs` | Model id |
| `--workdir` | `.` | Working directory for tools/session scoping |
| `--home` / `PIXY_HOME` | `~/.pixy` | Settings, sessions, memory, model config |

TUI env: `PIXY_THEME`, `NO_COLOR`, `PIXY_GLYPHS`, `PIXY_PRICE_PER_M`, `PIXY_CONTEXT_WINDOW`.

## Safety note

`pixy` is a local single-user harness. The `bash` tool executes commands without sandboxing or approval prompts. Use it in trusted repositories/environments.

Network access is a **policy, not a sandbox**: the `internet` tool routes all network traffic through pixy's embedded Arti Tor client (no external Tor service), and other tools — `bash` included — are expected not to make network calls. The one standing exception is `git push`. `bash` can still reach the network directly; nothing blocks it.

Cancellation is real, not cosmetic: `Esc` sets the shared cancel flag that the stream and the tool guards race, so a stalled stream stops immediately and a `bash`/`write`/`edit` about to run is refused instead of executing after the interrupt.
