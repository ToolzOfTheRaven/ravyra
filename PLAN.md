# Project Plan

**Progress:** [██████████] 100% (8/8)

**Objective:** Fix truncated assistant text and empty/broken tool calls in the pixy TUI (screenshot docs/screenshots/5.png).

**Clean Code Commitment:** I will write all code adhering strictly to Clean Code principles (SOLID, DRY, readable, maintainable).

## User Request
Two visible bugs in the TUI transcript (evidence: docs/screenshots/5.png):
1. **Text is cut off** — long lines (thinking blocks, prose, markdown paragraphs, code) are truncated at the right edge instead of wrapping. Root cause: `widgets::draw_chat` renders a `Paragraph` without `.wrap(...)`, so ratatui uses `LineTruncator`; meanwhile `visual_rows()` assumes wrapping (`div_ceil`) — the scroll math and the renderer disagree.
2. **Empty/broken tool calls** — the local model emits tool calls in an XML-ish wrapper style (`<tool_call>` / `<function=tool>` / `<parameter=…>` / raw-JSON body, mismatched closers) that `llm.rs` doesn't recognize: no tool call is extracted, the markup leaks into visible text (markdown renders `<tool_call>` literally since `tool_call` isn't a valid CommonMark tag name), and unparseable cards show as junk.

Expected outcome: long lines wrap consistently (renderer + scroll math agree), the model's wrapper-style tool calls parse correctly (no leaked markup, no empty cards), all tests pass, scratch code removed.

**Follow-up (Mike):** Delete the `docs/` folder (screenshots served their purpose), then commit and push all changes.

## Steps
- [x] Step 1: Remove scratch test appended to src/ui/markdown.rs; confirm clean tree.
- [x] Step 2: llm.rs — recognize `<tool_call>…</tool_call>` wrapper blocks (strip + split), parse raw-JSON bodies in both final extraction and live salvage (Qwen style `<function=tool>{json}` and `<function=name>{json}`), fail closed when nothing parseable remains.
- [x] Step 3: llm.rs — unit tests for wrapper extraction/stripping, JSON-body extraction, partial-JSON live salvage, nested function-inside-wrapper bodies.
- [x] Step 4: ui — fix truncation: wrap chat lines to the pane width in the app (span-aware word wrap applied after card/owner assembly) so Paragraph no longer truncates and visual-row math stays consistent; fix thinking-line rendering.
- [x] Step 5: cargo build + cargo test + clippy + fmt clean.
- [x] Step 6: verify against real session content (session-1797429474.jsonl payload) via a focused test or manual check. *(manual: inspected real payloads; the wrapper+function-tag+JSON+stray-closer shape traces through extract_tag_tool_call's raw-JSON fallback; components covered by Step 3 regression tests)*
- [x] Step 7: final review of diff, update PLAN.md progress. *(no debug leftovers or corrupted markers; diffs as intended)*
- [x] Step 8: delete docs/ folder, commit all changes, push.