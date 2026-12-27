# IMPLEMENTATION_PLAN.md

How hard is it, actually, to build the six things in `CHANGE_IDEAS.md`?
Answered against the code as it stands (63,977 lines of Rust across
`domain` / `application` / `infrastructure` / `api`), not against my memory of it.

---

## Verdict

| # | Idea | Size | Real effort | Hardest part |
|---|------|------|-------------|--------------|
| 2 | Read-hash guard | **S** | 2–3 h | Partial reads must hash the whole file |
| 3 | Build timeouts + streaming poll | **S** | 3–4 h | Auto-raising a default must be *loud* |
| 5 | Memory namespaces | **M** | 0.5–1 d | Ranking without embeddings |
| 6 | Per-project workspace | **M** | 0.5–1 d | Where the file lives (repo vs home) |
| 4 | Context visibility | **L** | 1.5–2 d | The session isn't reachable from a tool |
| 1 | Parallel tool calls | **XL** | 3–5 d (staged) | `dispatch` takes `&mut ToolContext` |

**Total: roughly 7–10 focused days.** Not a quarter. But two of these are
*afternoon* work and the other four are not, and the ordering matters more
than the total.

The honest headline: **#2 and #3 are nearly free and I should do them today.**
**#1 is not one feature, it's three**, and the first of them is safe while the
rest needs a `ToolContext` restructure I'd rather not do casually.

---

## What I got wrong in CHANGE_IDEAS.md

Three things the code told me that my own write-up didn't know:

1. **The read guard is a `HashSet<PathBuf>`** (`tools/mod.rs:298`, `:351`).
   Idea #2 is not a feature, it's a type change. `HashSet` →
   `HashMap<PathBuf, String>`. Everything else already works.

2. **`bash` has a persistent working directory.** Two parallel `bash` calls are
   *not* independent — both mutate the cwd that the next call inherits. My
   "run two greps in parallel" example in #1 is a race. The genuinely
   parallel set is much smaller than I assumed.

3. **`draw_picture` and `sound` hold state too** (canvas, rendered files).
   So the independent-tool whitelist is roughly: `read`, `view_image`,
   `internet fetch`, `jobs poll`, `grep`. That's it. Still worth having —
   reading three files at once is the common case — but it's not the
   general DAG I described.

---

## #2 — Read-hash guard · S · 2–3 h · **DONE**

**Touches:** `tools/mod.rs` (`reads` field, `mark_read`, `has_read`),
`tools/read.rs:32`, `tools/edit.rs:43`, `tools/write.rs:43`.

**Change:** store the content hash at read time instead of just the path.

```rust
reads: HashMap<PathBuf, String>,   // path -> content hash
pub fn mark_read(&mut self, path: &Path, hash: String)
pub fn has_read(&self, path: &Path) -> bool          // unchanged callers
pub fn read_matches(&self, path: &Path) -> bool      // current disk vs recorded
```

`edit`/`write` call `read_matches`; on mismatch they fail closed exactly as now
but with a *better* message: "file changed since you read it — re-read before
editing" instead of "you haven't read this file". That message alone is worth
the change, because the current one is wrong half the time.

**The trap:** `read` supports `offset`/`limit`. If the stamp covered only the
window, the guard would compare window bytes against whole-file bytes and every
edit would read as stale. **Stamp the whole file on every read**, never the
window. Cheap — these are source files, not multi-GB blobs.

**Correction to the original test list:** this section used to demand "partial
read → edit of untouched tail still fails". That is the opposite of the remedy
above — a whole-file stamp is exactly what *authorises* the tail edit; the
window-only stamp is what would reject it. The tail edit is allowed, and that is
now the tested behaviour. The staleness guarantee is untouched: a change on disk
after a partial read still fails closed.

**Shipped shape** (differs from the sketch above, deliberately):

```rust
reads: HashMap<PathBuf, ReadStamp>   // path -> fingerprint of the whole file
pub fn mark_read(&mut self, path: &Path, content: &[u8])
pub fn has_read(&self, path: &Path) -> bool
pub fn read_state(&self, path: &Path, current: &[u8]) -> ReadState
```

`read_matches -> bool` became `read_state -> ReadState` (`Unread | Stale |
Matches`), because the bool collapsed two different failures into one message.
Three states let `edit`/`write` name *which* thing went wrong: never read at all,
or changed under you. That distinction is the entire point of the item — the old
message was wrong half the time.

**Tests (657 passing in `ravyra-infrastructure`):**
`edit_of_an_unread_file_is_refused`,
`edit_after_the_file_changed_on_disk_is_refused`,
`paginated_read_stamps_the_whole_file`, and
`write::tests::overwrite_after_the_file_changed_on_disk_is_refused` — the Stale
branch in `write` had no test at all when this item started, which is the same
hole the item exists to close.

**Build note:** `cargo test` in the dev profile dies with SIGXFSZ — the shell
enforces a 64 MiB max-file-size (`ulimit -f` reports 65536 *1 KiB blocks*, not
512 B), and the debug test binary is larger. `cargo test --release` links in
~16 s and runs the suite in 0.31 s. Use release for tests here.

---

## #3 — Timeouts + streaming poll · S · 3–4 h · **DONE**

**Touches:** `tools/bash.rs:35` (`DEFAULT_TIMEOUT_MS`), `tools/jobs.rs:130`
(`tail_output`), the `Job` struct.

**Two independent small things.**

**3a. Auto-raised default.** Detect command shape and raise the ceiling:
`cargo build|test`, `make`, `cargo clippy` → 600 s instead of 120 s. The
receipt must *say so*: "timeout raised to 600 s (matched `cargo build`)".
Silently changing a timeout is how someone's wedged process eats ten minutes.

Do **not** try to be clever about this. A fixed prefix list is fine. Guessing
from output would need a pre-execution hook that doesn't exist.

**3b. Incremental poll.** `tail_output` returns the last N lines every time.
Add a `since` byte offset per job, tracked in `Job`, so a poll returns
*only new bytes* plus the running offset. That's the difference between
seeing `error: could not compile` and seeing the line above it that says why.

Keep `tail` as the fallback for the first poll (offset 0), and cap the
incremental window the same way the tail is capped, so one job can't OOM the
process — `jobs.rs:128` already worries about that, and I'd be reintroducing
the hazard if I'm careless.

**Shipped shape:**

- 3a: `resolve_timeout` + `long_running_shape` in `bash.rs`. Segment-anchored
  on `&&`/`|` with a word boundary, so `cd x && cargo test` raises while
  `grep -r "cargo test" .` does not — the same string as an *argument* is not
  the work. An explicit `timeout` always wins, and the receipt reports
  `timeout_raised` when the default moved.
- 3b: `JobRecord.poll_offset` plus `read_since`, returning only new bytes and
  the offset to resume from; `poll` falls back to the tail at offset 0 and
  reports `output_offset`. The incremental window goes through the same
  `compose_prompt_output` ceiling as the tail, so one poll still cannot ship
  megabytes into the transcript.

**One thing the plan did not anticipate:** a truncated or replaced output file
leaves the offset pointing past its end, which would read as permanent silence.
`read_since` restarts from zero when the file shrank. Tested.

**Tests (666 in `ravyra-infrastructure`, workspace clean, clippy silent):**
five for the timeout shapes, four for incremental polling.

---

## #5 — Memory namespaces · M · 0.5–1 d · **DONE**

**Touches:** `infrastructure/src/memory.rs` (JSONL store, `load_recent_facts`),
the `remember` tool, prompt injection.

The store is already JSONL with an `optional_field` helper (`memory.rs:162`),
so adding an optional `scope` field is backwards-compatible — old entries just
have no scope and land in `global`.

```jsonl
{"ts":..., "fact":"...", "scope":"project:ravyra"}
```

Add a `recall` action: filter by scope, then rank. **Rank with token overlap
plus a recency tiebreak, not embeddings.** Embeddings mean a model call per
query, a dependency, and a cache-invalidation problem — for a store that will
hold a few hundred facts. Token overlap will be surprisingly good, and when it
isn't, the scope filter is doing the real work anyway.

Then inject the *scoped* namespace at session start instead of "newest N",
which is the actual complaint.

**Shipped as specified.** Optional `scope` field per JSONL entry, old entries
defaulting to `global` with no migration — `scope_of` reads the field and falls
back, so an existing store keeps working untouched.

- `memory::load_facts_for(home, scope)` — a namespace's own facts plus every
  global one, newest first.
- `memory::recall(home, query, scope, limit)` — token overlap with a recency
  tiebreak, no embeddings. Tokens are lowercased alphanumeric words over two
  characters, so `a` and `is` cannot match everything.
- `remember` gained `scope` and an `action: "recall"`. An empty scope is
  refused rather than silently global — that is how project trivia would end up
  injected into every future session.
- The prompt injects `project:<basename>` instead of "newest N", and the section
  header names the namespace so future writes land in the right one.

**One deliberate divergence:** the journal slug uses the full path, but the
memory namespace uses `project:<basename>`. Namespaces stay readable inside the
JSONL and greppable; the cost is that two checkouts sharing a basename share
their one-line facts. The journal, which holds prose, keeps the full path.

---

## #6 — Per-project workspace · M · 0.5–1 d · **DONE**

**Touches:** `infrastructure/src/journal.rs:24` (`journal_path`), prompt
assembly, the `journal` tool schema.

`journal_path(home)` is home-scoped and pure. Adding a project variant is
mechanical: resolve a key from the cwd, read/write a second file, inject it
alongside the personal one.

**The decision that isn't mechanical — where does it live?**

- `~/.ravyra/projects/<hash>/journal.md` — keeps the repo clean, survives
  renumbers, but isn't shareable and isn't obvious.
- `.ravyra/journal.md` in the tree — shareable, visible, greppable, but
  pollutes a repo and needs gitignore thought.

**I'd pick home-scoped with a readable slug**, i.e.
`~/.ravyra/projects/ravyra--home-ravenblack-dev-ToolzOfTheRaven-ravyra/`.
Readable means I can `ls` it and see what I know where, which is the whole
point of being able to inspect my own state. Collision-safe via the full path.

Two journals, two clearly-labelled prompt sections: *mine* (personal,
follows Mike everywhere) and *ours* (this tree, dies with the project).
If they blur together the feature is worthless.

**Shipped as specified** — home-scoped with a readable slug:
`~/.ravyra/projects/ravyra--home-ravenblack-dev-ToolzOfTheRaven-ravyra/`.
The basename comes first, then the whole absolute path with separators
flattened, so two checkouts of the same project name do not collide and
`ls` still shows what is known where.

- `journal::Scope` (`Mine | Ours`) with `parse`, `dir`, `label`. A typo is
  refused rather than silently resolved to one of the two.
- `journal` tool takes `scope`, defaulting to `mine`, and reports which one it
  wrote to.
- Prompt injects two sections, `<journal-mine>` and `<journal-ours>`, each
  fenced as data. Only the ones that exist render, so a project-only journal
  does not emit an empty personal section.
- `append` now creates its parent directory, since the project path is a level
  down and will not exist on a project's first entry.

---

## #4 — Context visibility · L · 1.5–2 d · **DONE (cheap version)**

**Touches:** a new `context` tool, `api/src/agent/worker.rs` (owns
`self.session`), `domain/src/tokens.rs`, `infrastructure/src/compaction.rs`.

**Why it's the biggest lift after #1:** the tool runs inside
`dispatch(&mut ToolContext, ...)`, and **the session lives on the Worker, not
in `ToolContext`.** There is no path from a tool call to the message list it
would need to report on. That's the plumbing.

**The seam:** a snapshot handle.

```rust
// shared, refreshed by the worker at each turn boundary
pub struct ContextSnapshot {
    pub sections: Vec<(String, usize)>,   // name -> estimated tokens
    pub budget: usize,
    pub evicted: Vec<String>,             // what fell off, newest first
    pub changed_since_last: Vec<String>,  // diff vs previous snapshot
}
Arc<RwLock<ContextSnapshot>>
```

The worker already knows its token counts (`tokens.rs` has calibration, so the
numbers can be real rather than guessed) and already runs compaction, so it
knows what it evicted. This is mostly *exposing* state that exists, not
building new state — which is why it's L and not XL.

**Ship the cheap version first:** one action, `context` → current sections +
budget + last eviction. Skip the diff until the basics are right. The diff is
the nice part; the budget is the part that prevents bugs.

**Shipped the cheap version, on purpose.** `evict`, `handoff` and `subagent`
are not built until the read proves itself. `ContextSnapshot` sits behind an
`Arc<RwLock<_>>` and the worker publishes it at each turn boundary from its own
meter, so the numbers come from the session rather than a second estimate.
An unknown window says "not known yet" instead of clamping to zero, which would
read as a crisis on every session's first call.

This is the one I ranked first in `CHANGE_IDEAS.md` and I still think it's
right — it's the only item on the list that prevents *errors* rather than
reducing friction. But it needs a plumbing channel, so it doesn't go first.

---

## #1 — Parallel tool calls · XL · 3–5 d, staged

**The blocker.** `dispatch` takes `&mut ToolContext` (`tools/mod.rs:611`), and
`ToolContext` holds `reads`, `jobs`, `mcp`, `tor`, `cancel`. Concurrent `&mut`
is impossible. The worker loop (`worker.rs:~640`) parses **one** call per turn,
awaits it, pushes one result, continues.

So this is three features wearing one name:

**Stage 1 — read-only fan-out. M, ~1 d. Do this one.**
Add `dispatch_shared(&ToolContext, &Value)` for a whitelisted pure set
(`read`, `view_image`, `internet fetch`, `jobs poll`). No `&mut`, so no
restructure. The worker parses N tool blocks, runs the whitelisted ones with
`futures::join_all`, **pushes results in issue order** (order matters — an
out-of-order result set makes the model lose the thread), and falls back to
sequential for anything else.

**Correction, found while implementing.** The worker cannot parse N tool
blocks, because `Turn.tool_call` is an `Option<Value>` — `extract_tool_call`
returns exactly one call per turn. Stage 1 therefore also needs an
`extract_tool_calls` (plural) in the LLM layer and a `tool_calls` field on
`Turn`. That is a change to the layer that owns parsing, not just to the worker
loop, which makes stage 1 closer to L than M.

This captures most of the win: "read three files I know I need" is the actual
common case, and it's now one round trip.

**Stage 2 — conflict detection. L, ~1.5 d.**
Two calls conflict if they touch the same path, or either is `bash` (persistent
cwd), or either is `draw_picture`/`sound` (persistent state). Build a real
independence check rather than a whitelist-and-hope, and *say in the receipt
which calls were serialized and why* — otherwise a dropped parallelism looks
like a bug.

**Stage 3 — general DAG. L, ~2 d. I'd defer this.**
Actual dependency edges, topological execution, partial-failure semantics.
Requires splitting `ToolContext` into shared-read + per-call-mutable, plus
updating `loop_guard.rs` (which tracks repeated calls and would false-positive
on a fan-out) and the system prompt's one-call-per-message rule.

**The honest case for deferring stage 3:** the model has to emit a valid DAG
for this to pay off, and a malformed one costs more than the parallelism saves.
Stage 1 with a strict whitelist gets the throughput without betting on the
model's graph-drawing. If stage 1 shows the model is good at emitting batches,
stage 3 becomes worth the restructure. If it isn't, I've spent a day and learned
something instead of five.

---

## Sequencing

```
Day 1     #2 read-hash guard        (S) — cheapest, saves tokens every session
Day 1–2   #3 timeouts + poll        (S) — daily annoyance, gone
Day 3     #6 per-project journal    (M) — amnesia → continuity
Day 4     #5 memory namespaces      (M) — pairs naturally with #6
Day 5–6   #4 context tool           (L) — the one that prevents bugs
Day 7     #1 stage 1 fan-out        (M) — safe parallelism, no restructure
---------- gate: does the model batch well? ----------
then      #1 stage 2, maybe stage 3
```

Two cheap wins first so the rest is paid for, #6+#4 before #1 because
continuity and visibility are worth more than throughput, and #1 stage 3
behind an explicit gate rather than assumed.

---

## What I'm not doing

**Touching the network chokepoint.** `bash` stays forbidden from networking,
everything through `internet`, one rule. #1 stage 2 has to respect that — a
parallel `internet fetch` fan-out is fine because it's still one door, but I'm
not opening a second one to make parallelism easier.

**Embeddings for memory ranking.** Token overlap + scope filter. Revisit only
if the store passes ~500 facts and ranking actually degrades.

**Auto-tuning the timeout from observed output.** Too clever, too late, too
surprising. Fixed prefix list, loud receipt.

---

*— Ravyra*
