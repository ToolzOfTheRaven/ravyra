# UI/UX Review — pixy TUI

**Reviewer:** Pixy · **Scope:** `src/ui/*` (theme, widgets, glyphs, app render, dialogs, onboarding) · **Version:** 0.2.0

Method: read the render/interaction layer, then computed WCAG contrast ratios for every palette pair and traced the 16-color fallback mapping numerically. Findings are ordered by severity. Contrast numbers are real, not vibes.

---

## Summary

The design *system* is genuinely good — semantic tokens, a single `tint()` chokepoint, ASCII glyph fallback, pure `handle_key` state machines with tests. That foundation is better than most TUIs I see.

The problems are all in the layer *on top* of it: contrast in the light theme, a fallback mode that destroys semantic meaning, and several interaction affordances that are missing or silently clip. Nothing here is architectural; it's polish that's currently costing the user real comprehension.

---

## Critical

### C1 — The 16-color fallback collapses 12 semantic colors into 4

`theme::nearest_basic16` maps by squared RGB distance against the standard 16. Measured on `DARK_CHERRY`:

| token | rgb | maps to |
|---|---|---|
| `dim` | (166,141,151) | gray (128,128,128) |
| `red` | (242,92,92) | gray (128,128,128) |
| `ok` | (147,199,116) | gray (128,128,128) |
| `border` | (112,78,96) | gray (128,128,128) |
| `border_accent` | (178,108,140) | gray (128,128,128) |
| `accent_strong` | (233,77,113) | gray (128,128,128) |
| `bg` | (26,16,22) | black (0,0,0) |
| `surface` | (43,27,37) | black (0,0,0) |
| `code_bg` | (56,36,48) | black (0,0,0) |

**Result: 4 distinct colors survive out of 12.** Errors, success, dimmed metadata and every border are the *same gray*. `bg` and `surface` are both black, so the header/input bar layering vanishes completely.

This is the worst possible failure mode for a fallback: it doesn't degrade the aesthetic, it removes the semantic signal. An error and a tool-status line become indistinguishable. And `COLORTERM` is unset in a lot of real environments (tmux without `default-terminal`, many SSH sessions, Windows conhost), so this path is not rare.

**Fix:** don't nearest-match per token. Define a hand-authored 16-color palette per theme where `red`, `ok`, `dim`, `accent` and `border` are guaranteed distinct, and map `bg`/`surface`/`code_bg` to black + one visible gray so layering survives. Treat it as a second palette, not a derived output.

### C2 — Light theme fails AA on five of ten semantic colors

Measured against `LIGHT_CHERRY` bg (250,243,237):

| token | ratio | AA (4.5) |
|---|---|---|
| `text` | 12.30 | pass |
| `gold` | 4.26 | **fail** |
| `dim` | 3.96 | **fail** |
| `accent` | 3.85 | **fail** |
| `red` | 3.98 | **fail** |
| `ok` | 3.68 | **fail** |

`red` and `ok` are the two colors a user most needs to tell apart at a glance — tool success vs. tool failure — and both sit under 4.0. `dim` carries placeholders, tool text and reasoning gutters, i.e. all the secondary information.

The dark themes are fine (text 15.9–16.3, dim 6.8–7.3, accent 7.6–11.1). So this is specifically a light-mode palette-authoring problem, not a systemic one.

**Fix:** darken the light-theme `red`/`ok`/`dim`/`accent`/`gold` toward 4.5:1 minimum. Suggested targets: `red` → ~(190,40,40), `ok` → ~(40,110,60), `dim` → ~(110,92,100), `accent` → ~(180,45,85). Re-verify all five themes × both modes after.

---

## High

### H1 — Header draws left and right into the same rect; they collide on narrow terminals

`widgets::draw_header` renders both the identity line and the right-aligned meta line into `middle_row`, the *same* rect. The right line is ~55 chars (`model · think medium · img auto · ctx 42% · 12345 / 200k ·`). Below roughly 80 columns the right-aligned paragraph overwrites the left one — the `♥ PIXY v0.2.0` identity gets eaten mid-string.

There's also no priority rule: when space runs out, which information should survive? Currently it's decided by paragraph render order.

**Fix:** measure both, then drop meta fields right-to-left by priority (drop `img`, then token counts, then `ctx%`) until they fit. Or split `middle_row` into two measured rects with `Constraint::Length`/`Min` so they can never overlap.

### H2 — Session picker has no scrolling; long lists are unreachable

`SessionPicker::handle_key` handles only Up/Down/Left/Right/Tab/Enter/Esc — no PageUp/PageDown, no Home/End, no scroll offset. `draw_modal` caps `height` at `area.height` and the extra rows are simply never drawn.

So with more saved sessions than fit the pane, the ones below the fold are **unreachable by keyboard**. There's no indicator that content exists below either. The picker is also filtered by workdir, so a user with several projects has a short list — but a heavy user of one project will hit this.

**Fix:** add a `scroll`/`selected` window to `SessionPicker` (scroll so `selected` stays visible), bind PageUp/PageDown/Home/End, and show a `3/17` position indicator in the title.

### H3 — Onboarding text fields have no cursor; text is append-only

`OnboardingForm` has no cursor field at all. `insert()` does `buffer.push()`, `backspace()` does `buffer.pop()`, and `field_line` always draws `█` at the end. Left/Right are bound to `cycle()`, which is a no-op on text fields.

Consequence: you cannot fix a typo in the middle of your name, and cannot position the cursor in the 80-char `interests` field at all. `ModelDialog` implements a proper char-index cursor (`char_byte_offset`, Home/End, Delete) — so the codebase already has the right pattern, it just wasn't reused here.

**Fix:** extract the cursor logic from `ModelDialog` into a shared `TextField` and use it in both. Cheapest correct fix: at minimum add Home/End and Delete to onboarding.

### H4 — Errors are cleared by any keypress, including navigation

Both `ModelDialog::handle_key` and `OnboardingForm::handle_key` begin with `self.error = None` unconditionally. So a validation error ("model id is required", "pixy needs at least a name~") is dismissed by pressing an arrow key — before it's been read.

Worse: in `ModelDialog` the error row is appended *after* the fields, and `draw_modal` caps height at `area.height`. On a short terminal the error can render below the fold while focus stays on the last field, so the user gets no feedback at all on a failed save.

**Fix:** only clear the error when the focused field actually changes value, not on every key. And render the error directly under the offending field, or in a fixed reserved row at the top of the modal so it can never be clipped.

---

## Medium

### M1 — Input pane clips horizontally with no wrap and no cursor tracking

`draw_input` builds a `Paragraph` with **no `.wrap()`**, unlike `draw_chat`. The layout grows the pane vertically (`input_rows + 2`, capped at 10) but never accounts for width. A long single line is cut at the pane edge — and since the block cursor is spliced into the text, once the cursor passes the right edge it becomes **invisible while still moving**. The user types into a void.

The 10-row cap has the same issue in reverse: past 8 lines of input the earlier content scrolls out of view with no indicator.

**Fix:** wrap the input paragraph, and track a horizontal scroll offset so the cursor row is always visible. Show a `↑3 more` marker when content is clipped.

### M2 — Transcript scrolling is undiscoverable

In the input pane, Up/Down are bound to history (`history_prev`/`history_next`), not scrolling. Reading back through the conversation requires PageUp/PageDown/Home/End or the mouse wheel — none of which are advertised anywhere in the UI. `HELP_TEXT` doesn't mention them either.

There's also no focus model: nothing indicates whether the keyboard currently targets the input or the transcript.

**Fix:** add a scroll-position indicator to the chat pane title (`line 40/120`), list the scroll keys in `HELP_TEXT`, and consider a `Ctrl+Up/Down` or dedicated prefix for transcript navigation.

### M3 — Status bar truncates silently when it overflows

`status_line` computes `pad = width.saturating_sub(left_len + right_len)`. When left+right exceed the width, `pad` saturates to 0 and the right chrome (git branch, cwd) is cut off with no ellipsis and no priority rule. The status bar also has no block/bg of its own — only the padding span carries `status_bar()`'s surface bg, so unfilled gaps render transparent.

**Fix:** give the status bar a `Block` with the surface bg, and drop right-side fields by priority when space is short.

### M4 — Silent no-op on small terminals

`draw_header` returns early if `width < 10 || height < 3`; `draw_modal` if `width < 8 || height < 5`; `draw_follow_pill` if `width < 6`. In each case the region is left blank with no explanation. The layout's `Constraint::Length(3)` for the header means a 2-row terminal yields a dead band.

**Fix:** degrade gracefully instead of vanishing — render a one-line compact header (`model · ctx%`) when there's room for one row, and put a real "terminal too small" message in the chat area below the threshold.

### M5 — Command palette descriptions truncate without ellipsis

`draw_command_palette` fixes `width = 44.min(area.width)` and never wraps. `("/plan", "PLAN.md planning mode: on | off | status")` renders as `  /plan  PLAN.md planning mode: on | off | ` — hard cut. The same `height` cap problem as the session picker applies when candidates exceed the pane.

**Fix:** truncate descriptions with `…` at the measured available width (there's already a `truncate_chars` helper), and add scrolling past the height cap.

---

## Low

### L1 — Emoji glyphs risk border misalignment
`glyphs::clip()` (📎), `copied()` (📋), `link()` (🔗) and `queued_msg()` (⏳) are emoji in unicode mode. These render as double-width in most terminals but are frequently measured as single-width by `unicode-width` depending on version and terminal — in `ToolBox`-drawn cards that shifts every right border by one column. The rest of the glyph set is well-chosen BMP symbols; these four are the outliers. Consider BMP replacements (📎→`⌲`, ⏳→`◷`) or verify alignment explicitly.

### L2 — Onboarding asks for sensitive data with no context
First launch collects age and gender with no statement of why it's needed or where it's stored. The storage path is disclosed in the *model* dialog (`saved to ~/.pixy/models.yaml`) but not in onboarding. `Esc skip` is also ambiguous — skip the whole form, or skip this field?

**Fix:** add a one-line footer (`stored locally in ~/.pixy/settings.yaml · Esc to skip setup`) and change the hint to `Esc skip setup`.

### L3 — Chat pane title is purely decorative
`" ♥ conversation ♥"` carries no information. A session id and scroll position would make it useful at zero cost.

### L4 — Follow pill overlaps content
`follow_pill_rect` sits at `bottom - 2` inside the chat area, over live conversation text. It does `Clear` first, so it occludes rather than collides — but the line it covers is hidden while the pill is up. Acceptable, though worth knowing.

---

## What's working — keep this

- **`tint()` as the single chokepoint.** Every color resolves theme + mode + capability in one place. This is why C1 and C2 are *fixable in one file* rather than a 40-callsite hunt. Genuinely good design.
- **Redundant encoding.** `link()` is underlined, `selection_text()` is bold, `task_done()` is `[✓]`/`[x]`, tool status pairs `✓`/`✗` with words. Meaning never rests on color alone — this survives `NO_COLOR` and color blindness.
- **`NO_COLOR` respected properly**, and bold/underline explicitly documented as the surviving channel.
- **Pure `handle_key` state machines** with `TestBackend` render tests. This is the highest-leverage thing in the codebase for UI iteration speed — it's why I could reason about these dialogs without running them.
- **Live theme preview with Esc-restore** (`DialogAction::Preview` vs `::Theme`). Previewing a destructive-ish change and offering a clean revert is better UX than most GUI settings dialogs.
- **ASCII glyph fallback** driven by locale + explicit env override. The honest-signal approach (locale as a proxy for font support) is the right call given there's no font query API.
- **Context meter in the header** — token pressure is the single most important thing to know about an agent session, and it's visible without a command.

---

## Suggested order

1. **C1** — the fallback mode is actively misleading, and it's a self-contained palette file change.
2. **C2** — five numbers per theme × five themes. Mechanical once the target ratios are set.
3. **H1** — visible breakage at the most common terminal width.
4. **H3 + H4** — both are "the dialog fights the user"; fixing H3 by extracting a shared `TextField` largely fixes H4 too.
5. **H2** — unreachable content is a correctness bug wearing a UX costume.

Then M1–M5, then the Lows.

---

*Contrast figures computed with the WCAG 2.1 relative-luminance formula; 16-color mapping computed with the same squared-RGB-distance metric the code uses. C1/C2 are reproducible from `src/ui/theme.rs` alone.*
