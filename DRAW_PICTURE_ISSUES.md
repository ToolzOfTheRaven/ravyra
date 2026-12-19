# draw_picture — Verified Issues

Tested empirically on 2026-02-14, ~30 probes on fresh and reused canvases.
Every finding below was reproduced and confirmed by `inspect` or `view`, not inferred
from the tool's own log output.

> **UPDATE — root causes found and fixed.** Reading the source overturned my main
> diagnosis. See "ROOT CAUSES" below. BUG 1 is **not** a dedup bug.

---

## ROOT CAUSES (fixed)

### The "batch drops duplicate action types" theory was WRONG

I reported that a batch applies at most one op per action type. That was a misdiagnosis.
`act_batch` dispatches every op in a loop with no dedup anywhere — I verified this by
reading `src/tools/draw_picture/store.rs`. The real cause was a one-character-class bug
in `fill_rect` that *looked* like dedup because of which rects happened to be in my tests.

**`raster.rs::fill_rect` used `left` as the start bound of BOTH nested loops:**

```rust
for py in left.max(0)..bottom.min(self.height) {   // walks rows, but bounded by `left`
    for px in left.max(0)..right.min(self.width) { // correct
```

So the row loop ran from `x` to `y+h` and the column loop from `x` to `x+w`. Consequences:

- **`x > y` → the row range is empty → paints 0px.** This is what I saw as "the second
  rect vanished". Every dropped op in my tests had x > y.
- **`x < y` → paints a region of the wrong size**, which explained the nonsense pixel
  counts (BUG 2) that I could not otherwise account for.

Confirmed arithmetically: all seven observed counts from my probing session match the
buggy formula exactly and only the buggy formula.

**Fix:** clip each axis independently (`y0/y1` from `top/bottom`, `x0/x1` from
`left/right`). Regression tests: `rect_paints_the_region_it_names`,
`rect_clips_to_the_canvas_instead_of_wrapping`.

This bug also hit `erase`, which calls `fill_rect` — so `erase` was only ever correct for
rects where x <= y.

### `shadow` derived its silhouette from the background colour

`drop_shadow` built its mask with `silhouette_mask(canvas, rect, target, tolerance)`,
which, with no `target`, means "every pixel that is not the background colour". On a
canvas whose background differs from the surface the art sits on, the entire canvas
becomes "silhouette", the shadow is skipped everywhere, and the op returns 0px silently.

**Fix:** a new `content_mask` compares each pixel against the recorded background so the
shadow is cast by the artwork. `target`/`tolerance` still work, intersected with content.
Note the canvas is opaque-backed (the background is written into every pixel at full
alpha), so alpha alone cannot separate paper from paint. Regression test:
`shadow_casts_from_the_artwork_on_any_background`.

### `pick` ignored `points`

`act_pick` handled `x`/`y` for exact sampling and fell through to a whole-canvas average
otherwise, never reading `points` — even though the tool description advertises it.

**Fix:** `points` now returns one `{x, y, color}` sample per point, with per-point errors
naming the offending index. Regression test: `pick_samples_the_points_it_is_given`.

### `symmetry off` message contradicted itself

The mirroring warning was appended unconditionally, so turning symmetry off reported
"symmetry off — all following strokes mirror automatically until symmetry off".
**Fix:** the warning is only appended for the mirroring modes.

### `outline` error did not explain its two colours

The description documents `color2` (the target) but not `color` (the line), so a caller
following the docs got a bare "needs 'color'". **Fix:** the error now names both roles.

All of the above: **393 tests pass, 0 fail**, including 4 new regression tests.

---

## ~~BUG 1 — `batch` silently drops duplicate action types (SEVERE)~~ SUPERSEDED

> **This diagnosis was wrong** — see ROOT CAUSES. The symptom was real (ops reporting
> 0px in a batch) but the cause was the `fill_rect` bound bug, not dedup. Kept below
> only as the original observation record.

**A batch applies at most ONE op per action type. All subsequent ops of an already-seen
type paint 0px and report `ok: true` with no warning.**

Minimal repro on a pristine canvas:

```json
{"action":"batch","ops":[
  {"action":"rect","x":10,"y":10,"w":20,"h":20,"color":"#ff0000","filled":true},
  {"action":"rect","x":40,"y":10,"w":20,"h":20,"color":"#00ff00","filled":true}
]}
```

Result: red paints 400px, green paints **0px**, call returns `ok: true`.
`inspect` confirms only red exists on the canvas.

Confirmed on 2-rect, 3-rect, 4-rect (rect+circle) and 6-rect batches. In a 6-op batch of
different-colored rects, only the first painted; `inspect` showed 2 unique colors total
(background + one red).

Mixed action types all paint correctly:

```json
[{"action":"rect",...},{"action":"circle",...},{"action":"rect",...},{"action":"circle",...}]
```
→ rects 1 paint, circles 1 paint, the 2nd of each type is dropped. So the dedup key is the
**action type**, not color or position.

**Why this matters:** the tool description explicitly says *"build detail in a few large
`batch` calls"* and *"batch applies up to 500 actions in one call"*. Following that advice
silently loses most of the drawing. Every realistic art pass (block-in, values, detail) is
naturally expressed as many ops of the same type — exactly the case that fails.

**Workaround:** issue at most one op per action type per batch. For N rects of the same
shape, use N separate `batch` calls, or build the shapes as `sprite` rows / `pixels`.

---

## ~~BUG 2 — reported pixel counts and geometry are unreliable~~ EXPLAINED

> Caused by the `fill_rect` bound bug: when `x < y` the row loop ran `x..y+h`, so the
> painted area was `h' * w` where `h' = y+h-x`. That produced exactly the nonsense counts
> recorded here (6000/18000 for a 100x80 rect). Fixed.

A single batch of three identical 100x80 green rects at different positions reported
`6000px`, `0px`, and `18000px`. 100x80 = 8000, so none of the three numbers is correct.

Worse, the rendered canvas did not match the requested coordinates either: `view` showed a
tall ~120x150 green block and a second smaller block, neither matching the three rects I
asked for. A red rect drawn earlier in the same session had also vanished.

Separately, a `rect` 20x20 reported `1400px` and a 20x20 in another batch reported `400px`
(correct). A `rect` 100x80 with no overlap reported `8000px` (correct).

**Implication:** the `painted`/`px` field cannot be trusted as a success signal. Verify with
`inspect` when a batch matters. `ok: true` does not mean the op drew anything.

---

## BUG 3 — `shadow` is a silent no-op

```json
{"action":"shadow","x":80,"y":80,"w":80,"h":80,"color2":"#000000","softness":6}
```

On a solid red circle over a `#cccccc` background, on a fresh canvas: reports
`"painted": 0` with `ok: true` and **no warning**. `view` confirms nothing was drawn.

Unlike `outline`, which does emit a helpful inline warning when it has nothing to trace,
`shadow` fails silently. Either the op is unimplemented or its region/offset semantics are
wrong; `x`/`y` is documented as "horizontal offset only", which is ambiguous enough to be
unusable. Do not rely on `shadow` — cast shadows must be drawn manually as a soft low-opacity
shape.

---

## BUG 4 — `pick` ignores its `points` argument

Docs: *"`pick` samples points"*. Actual behavior: it always returns the **average color of
the whole region**, regardless of what `points` contains.

```json
{"action":"pick","points":[[10,10]]}          → #3f0000, "average color of (0,0) 64x64"
{"action":"pick","points":[[10,10],[70,70]]} → #3f0000, same region average
```

Single point and two points give the identical answer, and the response names the region,
not the point. There is no way to sample an individual pixel with `pick`. Use
`inspect` with a 1x1 region (`x`,`y`,`w`:1,`h`:1) instead.

---

## BUG 5 — `symmetry` corrupts the canvas and its own off-message is wrong

Two problems:

1. `symmetry` is a **stateful toggle that affects every following op, including ops inside
   batches**. Enabling `mode:"x"` mid-session caused the next batch's `noise` and `dither`
   blocks to be mirrored on top of existing art, destroying a previously-correct region.
   It is easy to enable, forget, and wreck several ops before noticing. `status` does report
   `symmetry`, so check it after any batch that follows a symmetry change.

2. The confirmation message for turning it off is wrong:

```
symmetry off — all following strokes mirror automatically until symmetry off
```

The message says strokes still mirror. Copy-paste bug in the response string; the op does
actually turn mirroring off. Harmless but confusing.

---

## SPEC MISMATCHES (tool works, docs mislead)

These are cases where the documented contract is wrong but the underlying op is fine.

| Op | Docs claim | Actual |
|---|---|---|
| `outline` | only `color2` needed | **requires `color`**; fails closed without it. Error message is clear. |
| `circle` | "circle accepts only `radius`" | accepts `rx`/`ry` and correctly draws an oval (`rx=30 ry=15` → 1503px). |
| `rect` | `filled` defaults true | **correct** — verified filled by default (8000px). |
| `gradient` | `from`/`to` aliases ignored | aliases work; `from`/`to` and `color`/`color2` both fine. |
| `adjust` | `feather` default = 1/10 smaller edge | passed `feather:0`, got `feather=32` on a 128px region. The default is not what is documented, and 0 is not honored. |
| `pick` | samples points | see BUG 4. |

---

## CORRECTIONS TO PREVIOUSLY RECORDED NOTES

Several long-standing notes in my memory were **wrong** and would have caused me to work
around non-existent problems. Verified false:

- ~~"`rect` defaults to OUTLINE — pass `filled:true`"~~ → **false**, it fills by default.
- ~~"`circle` accepts only `radius`, use `ellipse`"~~ → **false**, rx/ry work.
- ~~"no delete/erase op exists"~~ → **false**, `erase` works and resets to background
  (30x30 → 900px, reports the background hex).
- ~~"`gradient` ignores `from`/`to`"~~ → **false**, aliases work.
- ~~"radial gradient won't fade to transparent, square edge shows"~~ → **false**. Tested on
  both a matching and a *contrasting* background (`#ff00ff`): the gradient interpolates
  rather than compositing alpha, so there is no square seam in either case.
- ~~"region-scoped `adjust` leaves hard rectangular seams"~~ → **false**. With feathering
  active the falloff is smooth; no rectangular seam observed.
- ~~"adjacent filled polygons leave hairline seams"~~ → **not reproduced**. Two triangles
  sharing a vertical edge at x=120: `inspect` of x=116..124 showed exactly 50/50 red and
  blue with no background-colored gap.

Still true: undo depth is shallow (see below).

---

## MINOR

- **Undo depth is ~4 steps.** Exhausting it: `remaining` counted down 3→2→1→0, then
  `"nothing to undo"`. Batch calls count as one step, so with the BUG 1 workaround
  (one op type per batch) a detailed picture burns through the history almost immediately.
  There is effectively no safety net for multi-pass work — checkpoint with `save`.
- **`sprite` `skipped:[]` is not informative.** A row containing a stray space
  (`.RWW R`) produced 22px with an empty `skipped` array, so malformed rows are not reported.
  `.` and ` ` are treated as transparent, which is correct.
- **`save` returns an absolute path** outside the working dir even though `path` must be
  relative. Fine, but note the mismatch.

---

## WHAT IS SOLID

Worth stating, so the workarounds aren't over-applied:

- `view` round-trips correctly; `save` → `view_image` reproduces the canvas byte-accurately.
- `resize` with `smooth:false` preserves pixel art crisply (nearest-neighbor).
- `blend:"multiply"` composites correctly.
- `arc` angle convention: `start`/`end` are degrees, 0 = right, **increasing clockwise**
  (0→180 draws a downward "smile"). Not a bug, but easy to get backwards.
- `fill` (flood) works with `tolerance`.
- `curve`/`polyline` render smoothly at the requested thickness.
- `noise` and `dither` both need `color`; `dither` needs `color2` too.
- Error handling is good: unknown actions list every valid action, batches **roll back
  completely** on a failing op (verified — the partial green rect was absent), and
  missing-param errors give an actionable remedy string.

---

## PRACTICAL RULES

1. **One op per action type per batch.** This is the big one.
2. Never trust `painted`/`ok`. `inspect` to confirm.
3. Check `status` for `symmetry` after any symmetry change.
4. No `shadow` — draw shadows by hand.
5. No `pick` for pixel sampling — use `inspect` on a 1x1 region.
6. `save` early and often; undo is ~4 steps deep.
