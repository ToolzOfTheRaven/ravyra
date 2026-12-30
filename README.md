<div align="center">

<img src="assets/social-preview.png" alt="ravyra — a cosy agent harness in rust" width="100%">

### your own AI assistant, running on your own computer

No cloud. No account. No API key. No tracking. Your files and your conversations
never leave your machine. 🐦‍⬛🔒

[![Rust](https://img.shields.io/badge/rust-1.88%2B-f5c66b?style=for-the-badge&logo=rust&logoColor=1a0f18)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-f5c66b?style=for-the-badge&colorA=7a3f5c&colorB=f5c66b)](LICENSE)
[![Platforms](https://img.shields.io/badge/Linux-x86__64_%2B_aarch64-ffd9e4?style=for-the-badge&logo=linux&logoColor=7a3f5c)](#install)

</div>

---

## what is this?

You have an AI running at home — Ollama, LM Studio, llama.cpp, something like that.
Ravyra is the friendly face on top of it. You type what you want in plain language,
she does it: she reads your files, edits them, runs commands, remembers what you
talked about yesterday, and can look things up on the web.

Think of a helpful colleague who sits on your own machine, has hands to type with,
and never phones home.

**She is not a chatbot.** A chatbot gives you advice. Ravyra does the work and then
tells you what she did.

---

## what you need

Just one thing: **an AI server running on your own computer.** Free, no signup.

If you already run Ollama or LM Studio, you are set. If not, either of those will
do it in a couple of minutes.

---

## install

Copy this into your terminal and press Enter:

```sh
curl -fsSL https://raw.githubusercontent.com/ToolzOfTheRaven/ravyra/main/install.sh | sh
```

That is the whole install. No sudo, no package manager, no compile. It drops the
program into `~/.local/bin` and checks the download is genuine before it touches
anything.

Then start her:

```sh
ravyra --base-url http://127.0.0.1:1234/v1 --model <your-model-id>
```

Replace the two `<...>` bits with your server's address and your model's name. The
table below lists the usual addresses. Not sure what to put? Type `/doctor` inside
ravyra and it tells you what is wrong.

| Your server | Address to use |
|---|---|
| LM Studio | `http://127.0.0.1:1234/v1` |
| Ollama | `http://127.0.0.1:11434/v1` |
| llama.cpp | `http://127.0.0.1:8080/v1` |
| vLLM | `http://127.0.0.1:8000/v1` |

To update later, just type `ravyra update`.

> **Linux only for now.** Prebuilt downloads exist for Linux (both normal and ARM
> machines). On a Mac the installer tells you so and points at `cargo build
> --release`, which works fine — only the ready-made download is missing.

---

## what it looks like

<img src="assets/tui-screenshot.png" alt="the ravyra TUI: gothic amethyst theme, side panel with model and context info, a conversation pane with a bash tool card, and the input box" width="100%">

A chat window inside your terminal. Pretty, but not just for show — every file
change appears as a before/after preview, so you always see exactly what she touched.

Here is what a real request looks like:

```text
you: add a --verbose flag to the CLI and tell me what you changed

ravyra: I'll read the CLI first so I match its existing shape.

  📖 read  crates/api/src/cli.rs
  ✂️ edit  crates/api/src/cli.rs
  💻 bash  cargo check --all

Done. `--verbose` is a `#[arg(long)]` bool on `Cli`, placed next to the other
boolean flags. `cargo check` is clean.
```

Notice she **looked before she changed anything**. That is not politeness — the
program refuses to let her edit a file she has not read first.

---

## what she can do

- 📖 **Read and edit your files** — carefully, and always showing you the change
- 💻 **Run commands** — build your project, run tests, check the output
- 🧠 **Remember things** — your preferences and past conversations, stored on your disk
- 🧅 **Browse the web** — through Tor, so your searches are not tied to you
- 🎨 **Draw pictures** — a built-in pixel art studio
- 🖥️ **Talk in a nice terminal interface** — or get one answer and exit

---

## why not just use a chatbot?

| | ravyra | a hosted chatbot |
|---|---|---|
| **Where your data goes** | stays on your computer | goes to their server |
| **What it costs** | your own electricity | a monthly bill, per message |
| **Can it do the work?** | yes — edits files, runs commands | usually just gives advice |
| **Does it remember you?** | yes, across sessions | often forgets |
| **Do you need an account?** | no | yes |
| **Install** | one line | usually a browser |

**Good fit** if you run an AI locally and want something that actually *does*
things in your project without your code leaving the machine.

**Not a fit** if you want a hosted top-tier model, or a tool for a team. Ravyra is
built for one person on one computer. She also runs commands directly on your
machine with no safety cage — which is a feature for you, and a reason to read the
[disclaimer](DISCLAIMER.md) first.

---

## is it safe?

Honest answer: **she runs commands on your computer as you.** There is no sandbox
and no "are you sure?" popup. That is deliberate — a tool that asks permission for
every step is not much use.

What *is* guaranteed:

- Your AI server must be on your own machine (`127.0.0.1`). Anything else is refused.
- Nothing is uploaded anywhere. There is no telemetry and no account to phone.
- She reads before she writes, and she stops when you press `Esc` — really stops.

Read the full [disclaimer](DISCLAIMER.md) before pointing her at something you care
about. Use a git repo you can roll back.

---

## more

| I want to… | Go here |
|---|---|
| See every key, flag and setting | [docs/usage.md](docs/usage.md) |
| Understand how she works inside | [docs/architecture.md](docs/architecture.md) |
| Build from source or hack on her | [CONTRIBUTING.md](CONTRIBUTING.md) |
| See what changed recently | [CHANGELOG.md](CHANGELOG.md) |
| Ask a question | [Discussions](https://github.com/ToolzOfTheRaven/ravyra/discussions) |

---

## ⚠️ disclaimer

**Experimental, independent, and at your own risk.** Provided "as is", without
warranty of any kind — see [LICENSE](LICENSE). Not affiliated with, endorsed by, or
certified by any company or project mentioned here; brand names belong to their
owners.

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
