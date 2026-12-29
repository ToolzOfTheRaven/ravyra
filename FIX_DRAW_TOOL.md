# Draw Tool — Fix List

Audit of `crates/infrastructure/src/tools/draw/` driven by hands-on use, not
reading alone. Every item below was either **observed in a rendered PNG** or
**confirmed at a specific line**. Items I could not confirm are listed under
*Open questions* and are explicitly not claimed as diagnosed.

Method: built test canvases isolating one variable at a time, rendered at 2x,
and inspected the PNG. Reference sheet: `draw_tool_audit.png`.

---

## Confirmed defects

### D1 — `erase` reports success while restoring the wrong pixels
**Severity: high. Silent data corruption.**

Observed: `erase` over a `rect` or `round_rect` punches a clean hole to the
backdrop. The identical op over a `circle`, `ellipse`, or `polygon` produces a
**visible no-op** — the shape stays fully intact — while the receipt reports
`ok: true` and a non-zero pixel count.

Repro (256x256, black backdrop, one batch):

```json
{"action": "circle",    "cx": 70,  "cy": 70,  "radius": 50, "color": "#ffffff", "filled": true}
{"action": "erase",     "x": 55,   "y": 55,   "w": 30, "h": 30}
{"action": "round_rect","x": 20,   "y": 150,  "w": 80, "h": 80, "radius": 20, "color": "#ffffff", "filled": true}
{"action": "erase",     "x": 45,   "y": 175,  "w": 30, "h": 30}
```

Result: round_rect gets a hole, circle is untouched. Reproduced three times
across independent canvases.

**The key diagnostic:** the receipt said `erased (55,55) 30x30 ... 900px`.
`restore_from` (raster/mod.rs:606) only returns a non-zero count if it actually
copied 900 pixels. So the copy executed. **The defect is in the contents of
`backdrop`, not in the erase path.** Erase faithfully restored pixels that
should not have been there.

Relevant code:

- `store/mod.rs:167` — `backdrop: Option<Vec<u8>>`, the pristine copy erase restores from
- `store/mod.rs:670` — `refresh_backdrop`, only fires when `establishes_backdrop` is true
- `store/mod.rs:681` — `establishes_backdrop`, documented as *"opaque, non-combining, full-canvas paint"*
- `store/mod.rs:457` — `refresh_backdrop(op)` is called for **every op inside a batch**
- `store/actions_basic.rs:168` — `act_erase` picks `restore_from` vs. flat-fill off `backdrop`

**Ruled out by reading the code** (both were my suspicions; both are wrong):

- ~~Stale `backdrop` surviving across canvases.~~ **False.** `act_new`
  (`actions_basic.rs:52`) reseeds it: `self.backdrop = self.canvas.as_ref().map(|c| c.data.clone())`.
  Every fresh canvas gets a correct backdrop; `clear` does the same at
  `actions_tools.rs:997`.
- ~~Persistence drops the backdrop, so reloads break erase.~~ **Not a bug.**
  `actions_tools.rs:1108` writes the backdrop only when it differs from a flat
  fill. On reload the field is absent, `backdrop` is `None`, and `act_erase`
  takes its flat-fill fallback — the *correct* result for a flat backdrop.
  Deliberate and commented, not an oversight.

~~**Remaining suspect:** `refresh_backdrop(op)` firing inside a batch.~~
**Also ruled out.** The decisive test was run: circle-then-erase issued as two
**separate single-op calls** on a fresh 256x256 black canvas — no batch at all.
The circle stayed **solid white**, no hole, with the receipt reporting
`source: "backdrop"`, `painted: 1296`. The batch path at `store/mod.rs:457` is
therefore not the trigger, and `establishes_backdrop`'s coverage gate is not
being passed for a 160x160 shape on a 256x256 canvas.

**Every hypothesis tested so far is dead.** The root cause is not identified.
What *is* established: the restore executes and copies real pixels, the backdrop
is correctly seeded, and the failure is specific to non-rectilinear geometry.
Narrowing that further needs a debugger with a breakpoint on `restore_from` to
inspect the source buffer — not more black-box probing from here.

**The unexplained part, and the most interesting thing here:** shape-dependence.
A staleness bug would corrupt *all* erases equally. Only rectilinear geometry
(`rect`, `round_rect`) erases correctly; `circle`, `ellipse`, and `polygon` do
not. Whatever the cause it is specific to how non-axis-aligned geometry
interacts with the backdrop, and nothing I have read accounts for it.

**Fix direction:** two parts, and the second does not depend on solving the
first.

1. *Diagnose.* Breakpoint on `restore_from` (`raster/mod.rs:606`) and inspect
   the source buffer during a failing circle erase. Black-box probing is spent.
2. *Make the receipt honest — ship this regardless.* `act_erase` should compare
   a sample of restored pixels against the pre-op canvas and warn when the
   restore changed nothing visible. A tool that reports `ok: true` for work it
   did not visibly do is worse than one that errors.

---

### D2 — Silent canvas-edge clamping
**Severity: medium. Silent geometry loss.**

Observed: `gradient` at `x=160, w=120` on a 256-wide canvas reported
`96x120`. The region was truncated to the canvas edge with **no warning and no
receipt note**. The caller asked for 120 columns and got 96.

Confirmed in code — `clamp_rect` is applied silently in:

- `raster/ops.rs:20` — `paint_gradient`
- `raster/ops.rs:93` — `paint_dither`
- `raster/ops.rs:130` — `paint_noise`
- `raster/mod.rs:607` — `restore_from`

**Fix direction:** `clamp_rect` should report whether it truncated. When the
requested and clamped rects differ, the receipt should say so —
`clamped to 96x120 (canvas edge)`. Truncation changes the output; the caller
deserves to know.

---

### D3 — No z-order
**Severity: structural, not a bug. Document it or fix it.**

Confirmed twice: a shape drawn after another lands **on top**, unconditionally.
There is no layer stack, no reordering, no "move to front/back". Composition
must be authored back-to-front by hand, forever.

**Fix direction:** this is a real architectural gap, not a defect. Either add
an ordered layer list, or state plainly in `help` that paint order is the only
z-order. Right now the constraint is implied rather than documented, which is
how I wasted time discovering it.

---

### D4 — No clipping
**Severity: structural.**

There is no `clip` op. Form shading requires hand-shaped polygons that happen
to fit inside the form. Shading a sphere means manually authoring the shadow
as geometry rather than painting it and clipping.

**Fix direction:** a `clip` op taking a shape mask would unlock most of the
painterly work the tool currently cannot do. High value, large change.

---

### D5 — `spray` at low falloff reads as grain, not airbrush
**Severity: low. Usability.**

Observed side by side at identical density and seed: `falloff=0.15` produces
hard speckle that reads as dirt on the lens; `falloff=0.9` produces a soft rim.
Only the high end is usable for soft effects.

**Fix direction:** either rescale the falloff curve so the low end is genuinely
soft, or document that `falloff` below ~0.5 is a grain texture, not a soft edge.

---

## Refuted — do not act on these

These were my own initial claims. Both were **false**, and I stated them with
confidence before looking at the renders. Recorded so nobody "fixes" working
code on my authority.

- ~~"Radial gradients anchor top-left, not center."~~ **False.** Verified
centered twice. `raster/ops.rs:57` computes `max_radius` from the inscribed
circle and `:71` measures from `cx, cy` — the implementation is correct.
- ~~"`blur` has no feather, so softened regions leave a hard rectangular seam."~~
**False.** A 60x60 white rect blurred with an 80x80 region fades out smoothly
with no seam. The feather is natural.

---

## Working well — do not regress

- **Gradients** — linear flawless; radial correctly center-anchored; alpha-to-transparent blooms are clean
- **`batch`** — up to 500 ops, one call, one undo step. The best affordance in the tool
- **`blur`** — natural feather when the region exceeds the shape
- **`erase` over rectilinear geometry** — clean, correct, backdrop-accurate
- **Curves, text, palette presets, symmetry** — behave exactly as documented

---

## Open questions

Not claimed as diagnosed. Each needs a targeted test before anyone writes a fix.

1. **D1 root cause — still unknown, and black-box probing is exhausted.**
   Three hypotheses tested and eliminated: stale backdrop across canvases, the
   batch path, and the `establishes_backdrop` coverage gate. Next step is a
   breakpoint on `restore_from` (`raster/mod.rs:606`) to inspect what the source
   buffer actually contains at the moment of the failing copy.
2. **Why shape-dependence?** `rect` and `round_rect` erase correctly;
   `circle`, `ellipse`, `polygon` do not. Unexplained by anything read so far.
   Compare those draw paths against `fill_rect` — the difference must touch the
   backdrop or the erase gate.
3. **Is `painted` trustworthy?** `restore_from` (`raster/mod.rs:606`) returns a
   real count and the circle receipts said `900px`, so the copy ran. Confirming
   the count is accurate in the working rect case too is what lets "it worked"
   and "it reported working" be told apart.

---

## Suggested order

1. **D1** — silent wrong output is the worst failure mode in a drawing tool.
   Confirm the root cause, then fix, then make the receipt honest regardless.
2. **D2** — small, self-contained, and `clamp_rect` already exists at four call
   sites. Cheap win.
3. **D5** — one curve rescale or a doc line.
4. **D3 / D4** — architectural. Decide *document* vs. *implement* before writing
   code. Documenting the constraint honestly is a legitimate and much cheaper
   answer than building a layer system.
