# FIXING_PLAN.md — what is actually broken, and what I am choosing not to fix

Surveyed after stages 1–2 of the tool-call fan-out shipped. Full-workspace
clippy is silent, `fmt --check` is clean, 1113 tests pass, and there are no
`TODO`/`FIXME`/`unimplemented!` markers left in `crates/`. So this is not a
rescue plan — it is four real defects and two deliberate non-fixes.

---

## 1. Two predicates answer the same question · S · 20 min

`is_parallel_safe(call)` and `alone_reason(call).is_none()` ask the identical
question — *may this run beside its siblings?* — through two different
implementations. Worse, `is_parallel_safe` has **no production caller**: the
worker switched to `group.concurrent()` in stage 2, so the only live use is
inside `run_safe`.

That is a drift waiting to happen. `plan()` decides what runs together; if the
second predicate ever disagrees, `run_safe` drops a result and the worker hits
its "ran out of results" error — a confusing failure for what is really one
invariant stated twice.

**Fix.** Make `alone_reason` delegate to `is_parallel_safe`, so there is one
definition. Then pin the agreement with a test over every tool name, because
the whole safety of the whitelist rests on these two never parting company.

---

## 2. `run_safe` re-filters calls `plan()` already vetted · S · 10 min

`run_safe` opens with `calls.iter().filter(|call| is_parallel_safe(call))`, but
every caller hands it a group that `plan()` has already classified as
concurrent-safe. It is a second gate on a door that is already locked.

**Fix.** Keep the filter — it is cheap defence in depth — but after fix #1 both
gates derive from one predicate, so they cannot disagree. The doc comment has to
say that plainly: the filter is *not* the authority, `plan()` is. Otherwise the
next reader assumes two sources of truth and preserves both.

---

## 3. `MAX_BATCH` overflow is shipped and untested · S · 30 min

The worker truncates a batch at `MAX_BATCH = 8` and emits a note naming the
overflow. I wrote that, described it in the commit message, and never tested it.
An untested ceiling is a ceiling that will be quietly removed by someone who
thinks it is dead code.

**Fix.** One test: a stub server emitting more than `MAX_BATCH` calls, asserting
the turn runs exactly `MAX_BATCH` and the note says how many were dropped.

---

## 4. A failing call inside a batch is untested at the worker level · S · 30 min

`run_safe` keeps a failing call's slot — that is tested, and it is the invariant
that stops every later result shifting one place left. But the *worker's* half
is untested: does a failed read inside a real batch still produce a result in
the right position, with the turn continuing?

The unit test proves the helper. Nothing proves the wiring.

**Fix.** One test: a batch where the first read names a missing file, asserting
two results come back, the first is the error, the second is the real answer.

---

## Not fixing, on purpose

### 5. `ToolStart` fires after a concurrent group finishes · M · deferred

In stage 1 I wrote a comment noting that a batch reports as a *burst* rather
than a trickle, because the reads finish before their `ToolStart` events fire.
That comment did not survive the stage-2 rewrite, and the behaviour is real: the
UI goes quiet while a group executes.

**Why I am leaving it.** Only `read` and `view_image` can be in a group, so the
quiet window is sub-second in practice. Fixing it means hoisting the announcement
ahead of `run_safe`, which moves the cancel check in front of calls that may
never run — trading a cosmetic pause for wrong Esc semantics. Not a good trade.

**What I will do instead:** put the comment back, so the next reader meets a
known trade-off instead of a surprise.

### 6. Stage 3 — the tool-call DAG · declined on measurement

Recorded in the `fanout.rs` module doc and in project memory. The gate was
*does the model batch well?*; measured over 16 sessions and 1272 assistant
messages, **0.8% of messages carried more than one tool call**, and those
batches are flat (mostly 2–3 calls). Flat is already optimal as one consecutive
run, so a topological executor would have no edges to schedule.

Revisit only if the batching rate rises *and* the batches grow edges.

---

## Order

```
1  one predicate          (S) — removes the drift risk everything else leans on
2  run_safe doc           (S) — depends on 1
3  MAX_BATCH test         (S) — independent
4  failing-call test      (S) — independent
5  restore the comment    (S) — one line
```

All five are small. None of them changes behaviour, which is the point: the
feature works, and what is left is the scaffolding around it being honest.
