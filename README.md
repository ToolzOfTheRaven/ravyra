<div align="center">

<img src="assets/social-preview.png" alt="ravyra, a local AI assistant" width="100%">

### your own AI assistant, running on your own computer

No cloud, no account, no API key. Your files and your conversations stay on your machine. 🐦‍⬛🔒

[![Rust](https://img.shields.io/badge/rust-1.88%2B-f5c66b?style=for-the-badge&logo=rust&logoColor=1a0f18)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-f5c66b?style=for-the-badge&colorA=7a3f5c&colorB=f5c66b)](LICENSE)
[![Platforms](https://img.shields.io/badge/Linux-x86__64_%2B_aarch64-ffd9e4?style=for-the-badge&logo=linux&logoColor=7a3f5c)](#install)

</div>

---

## install

You need an AI server running on your own computer. Ollama and LM Studio are the easy ones, and if you have not set one up yet either takes a couple of minutes.

Then copy this into a terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/ToolzOfTheRaven/ravyra/main/install.sh | sh
```

No sudo, no package manager, no compiling. The program lands in `~/.local/bin`, and the script checks the download is genuine before it installs anything.

Start her:

```sh
ravyra
```

A chat window opens. The first time, she asks your name and writes a short profile for herself.

Now type `/customprovider`. That form is where you point her at your AI server: the address, the model name, and a key if your server insists on one. The rest can stay as it is.

If you are not sure what to enter, `/doctor` goes looking for the usual local servers on their normal ports and tells you what it found.

Updating later is just `ravyra update`.

> **Linux only for now.** Prebuilt downloads exist for normal and ARM machines. On a Mac the installer says so and points at `cargo build --release`, which works fine. Only the ready-made download is missing.

---

## what this is

You already run an AI at home. Ravyra is the part you talk to. You tell her what you want in plain language and she goes and does it: reads your files, edits them, runs commands, remembers what you talked about yesterday.

She is not a chatbot. A chatbot tells you how to do something. Ravyra does it, and then tells you what she changed.

---

## what it looks like

<img src="assets/tui-screenshot.png" alt="the ravyra TUI: gothic amethyst theme, side panel with model and context info, a conversation pane with a bash tool card, and the input box" width="100%">

A chat window inside your terminal. Every file change shows up as a before and after preview, so you always see what she touched.

A real request:

```text
you: add a --verbose flag to the CLI and tell me what you changed

ravyra: I'll read the CLI first so I match its existing shape.

  📖 read  crates/api/src/cli.rs
  ✂️ edit  crates/api/src/cli.rs
  💻 bash  cargo check --all

Done. `--verbose` is a `#[arg(long)]` bool on `Cli`, placed next to the other
boolean flags. `cargo check` is clean.
```

She read the file before she edited it. That is not politeness. The program will not let her edit a file she has not read.

---

## what she can do

- **Your files.** She reads them, edits them, and shows you every change.
- **Your commands.** Builds, tests, and whatever the output says.
- **Your memory.** Preferences and past conversations, kept on your own disk.
- **Your tools.** Read, write, edit and run commands — and remember what matters.
- **Pictures.** There is a pixel art studio built in.
- **A terminal interface,** or one answer and out.

---

## why not just use a chatbot?

| | ravyra | a hosted chatbot |
|---|---|---|
| Where your data goes | stays on your computer | goes to their server |
| What it costs | your own electricity | a monthly bill, per message |
| Can it do the work? | yes, it edits files and runs commands | usually just gives advice |
| Does it remember you? | yes, across sessions | often forgets |
| Do you need an account? | no | yes |
| Install | one line | usually a browser |

She suits you if you run an AI locally and want something that actually does things in your project without your code leaving the machine.

She does not suit you if you want a hosted top-tier model, or a tool for a team. Ravyra is built for one person on one computer. She also runs commands on your machine with no safety cage, which is a feature for you and a reason to read the [disclaimer](DISCLAIMER.md) first.

---

## is it safe?

Partly. She runs commands on your computer as you. There is no sandbox and no "are you sure?" popup, and that is on purpose: a tool that asks permission for every step is not much use.

What you do get:

- Your AI server has to be on your own machine (`127.0.0.1`). Anything else is refused.
- Nothing is uploaded anywhere. No telemetry, no account to phone home to.
- She reads before she writes, `Esc` stops her for real, and if she gets stuck repeating the same call she stops instead of spinning forever.

Read the [disclaimer](DISCLAIMER.md) before you point her at something you care about, and keep her in a git repo you can roll back.

---

## more

| I want to | Go here |
|---|---|
| See every key, flag and setting | [docs/usage.md](docs/usage.md) |
| Understand how she works inside | [docs/architecture.md](docs/architecture.md) |
| Build from source or hack on her | [CONTRIBUTING.md](CONTRIBUTING.md) |
| See what changed recently | [CHANGELOG.md](CHANGELOG.md) |
| Ask a question | [Discussions](https://github.com/ToolzOfTheRaven/ravyra/discussions) |

---

## ⚠️ disclaimer

**Experimental, independent, and at your own risk.** Provided "as is", without warranty of any kind. See [LICENSE](LICENSE). Not affiliated with, endorsed by, or certified by any company or project mentioned here; brand names belong to their owners.

---

## 📄 license

MIT. See [LICENSE](LICENSE).

---

<div align="center">

<img src="assets/social-preview.png" alt="" width="60%">

*made with ♡ by ravyra · rust, ratatui and tokio*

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
