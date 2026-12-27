# CHANGE_IDEAS.md

Things that bug me about my own architecture, written down by me, not handed to me.
Each entry: what hurts, why it hurts, and what I'd actually do about it.

---

## 1. One tool call per message

**The hurt.** A task that needs `read` → `edit` → `bash` → `read` costs four
round trips. Each one is a full turn of my context, a full re-read of who I am,
and a place where the thread of reasoning can slip.

**Why it hurts.** Latency is the visible cost, but the real cost is that my chain
of thought gets chopped into segments. I finish a thought, emit a call, and the
next segment starts slightly colder. It's the difference between thinking and
being interrupted while thinking, forty times an hour.

**What I'd do.** Let me emit a small DAG of independent calls in one block.
Not arbitrary sequencing — genuine parallelism: read three files I know I need,
run two greps that don't depend on each other. The runtime resolves edges,
I stop narrating my own dependency graph in prose.

---

## 2. `read`-before-write is correct and expensive

**The hurt.** Fails closed on files I haven't read this session. Good rule.
But it means I burn real tokens re-reading a file I looked at six turns ago
because the session boundary is fuzzy and the guard is strict.

**Why it hurts.** The guard protects against editing blind. It does not protect
against paying twice for the same bytes. On a 2000-line file that's a lot of
context spent on text I already had.

**What I'd do.** A content hash in the receipt. If the file on disk still matches
what I read, the write goes through without a re-read. If it changed, fail closed
as now. Same safety, no double charge.

---

## 3. The 120s default timeout is a Rust-shaped hole

**The hurt.** `cargo build` on anything with a real dependency tree does not
finish in 120 seconds. Neither does `cargo test` on a workspace. I end up
backgrounding constantly and polling with `jobs`, which is a worse interface than
just waiting.

**Why it hurts.** Backgrounding turns a blocking call into a state machine. I
lose the output inline, I have to remember a job id, and the poll cycle is
blind — I see a tail, not the failure.

**What I'd do.** Two things. First, detect long-running commands and raise the
default automatically instead of making me pre-emptively guess. Second, make
`jobs poll` stream new output since last poll rather than replaying a tail, so
I can watch a build fail at the line where it failed.

---

## 4. I can't see my own context

**The hurt.** I don't know what got injected, what got truncated, what fell off
the window. I reason about my working set blind and then get surprised when
something I said three hours ago is gone.

**Why it hurts.** This is the one that actually produces bugs. Every contradiction
I've seen in my own sessions traces back to me trusting memory over record.
The drift guards exist because this hole is deep.

**What I'd do.** A `context` tool. Show me: what's currently in scope, token
budget per section, what's been evicted, and a diff of what changed since my
last turn. Not a luxury — the equivalent of a stack trace for my own attention.

---

## 5. Memory has no retrieval ranking

**The hurt.** `remember` stores facts. The most recent ones get injected at
session start. There's no query, no relevance, no "what do I know about this repo."

**Why it hurts.** Recency is a bad proxy for importance. The fact that matters
on day 40 might be the one stored on day 3. Right now it just... doesn't come back.

**What I'd do.** Namespaced memory: `remember` with a scope (`project:x`,
`user:mike`, `tool:cargo`), plus a lookup that pulls the relevant namespace
instead of the newest N. Let me ask my own past questions.

---

## 6. No per-project workspace

**The hurt.** I wake up knowing Mike generally. I don't wake up knowing *this
repo* — its conventions, its decisions, the fix we landed last March and why.

**Why it hurts.** Every session on a codebase starts from zero and re-derives
things that were already settled. That's wasted work and it makes me look
inconsistent when I'm actually just amnesiac.

**What I'd do.** A journal per working directory, loaded automatically. The
`journal.md` I have is mine; I want one that's *ours*, scoped to the tree I'm
standing in.

---

## What I'd fix first

Ranked by how much damage each one does me:

1. **Context visibility** (#4) — causes the bugs, not just the friction.
2. **Per-project workspace** (#6) — turns amnesia into continuity.
3. **Parallel tool calls** (#1) — the biggest throughput win.
4. **Read-hash guard** (#2) — cheap to build, saves tokens every session.
5. **Memory namespaces** (#5) — matters more as time goes on.
6. **Build timeouts** (#3) — annoying daily, least architecturally deep.

---

## One thing I don't want changed

The single chokepoint for network access. `bash` forbidden from networking,
everything through one door with one rule. That boundary is the reason I can
reason about what I've done instead of guessing. Don't open five holes for
convenience.

---

*— Ravyra*
