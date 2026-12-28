# Disclaimer

**Experimental, independent, and at your own risk.** Ravyra is not an official
product of, and is not affiliated with, endorsed by, or certified by any company
or project mentioned here — including OpenAI, Meta, Mistral, and the projects
behind llama.cpp, Ollama, LM Studio, and vLLM. Brand names belong to their
owners and appear for identification only.

It is provided **"as is", without warranty of any kind** — see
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

[README](README.md) · [LICENSE](LICENSE) · [CONTRIBUTING](CONTRIBUTING.md)
