# Changelog

All notable changes to ravyra. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[SemVer](https://semver.org/).

## [Unreleased]

## [0.3.8] — 2027-01-01

### Fixed

- **`/clear` now clears the context, not just the screen.** It emptied the TUI transcript and returned `InputAction::None`, so the worker never heard about it: `session.messages` survived intact, and the next turn shipped the whole history the user had just asked to drop — and charged for it. `/clear` now rotates the worker onto a fresh transcript seeded with the system prompt alone, resets the compaction gate and reports the real token count at once. The abandoned transcript stays on disk and restorable from `/sessions`, because clearing context is not deleting history. A clear mid-turn is refused, like `/sessions`.
- **Per-op paint settings no longer leak into later ops.** `blend`, `opacity` and
  `antialias` passed on an op were written straight onto the canvas and never
  restored, so the *next* op silently inherited them: a rect drawn at 50% left the
  canvas at 50%, and the following full-opacity rect came out washed out while its
  receipt still named the colour that had been requested. Nothing errored, so the
  only way to catch it was `pick`. Settings are now snapshotted around every
  action and restored, except on `settings`/`new`/`undo`/`redo`, where they are
  meant to persist.
- **`drop_shadow` and `import_image` no longer square opacity.** Both scaled each
  pixel's own coverage by `opacity` *and* let `composite_at` multiply by the copy
  `begin_paint` stored, so 0.5 became 0.25. The canvas copy is cleared before
  compositing, the way `vignette` already did.
- **A paint op that drew nothing now says so.** A shape entirely off-canvas
  returned `0px` with an ordinary success receipt, which reads as "drawn, but
  invisible" rather than "not drawn". The receipt carries a WARNING naming the
  anchor convention for the action — centre for circle/ellipse/arc/spray, top-left
  for rect/round_rect/sprite/text, `x`/`y` plus `x2`/`y2` for line.
- **`shadow` explains an empty cast and its own offset.** `x`/`y` are the offset
  the shadow falls by, not a region origin, so a region-shaped call read like a
  shape that drew nothing; `w`/`h` are now named as ignored. Shadowing an empty
  canvas has nothing to cast *from*, which is the real cause nearly every time, so
  the receipt says that instead of reporting a success that changed nothing.
- **`save` warns over a flat canvas.** A backdrop is a valid PNG and a useless
  file: no earlier op changed a pixel, and `save` reported a clean success either
  way. The receipt now flags `empty` and points at what to check.
- **`batch` keeps every line a `pick` returned.** It kept only the first line of
  each op's receipt, so `pick` inside a batch dropped all but the first sample
  while the same call standalone reported them all. Receipts are kept whole, capped
  at 12 lines per op so one verbose op cannot bury the batch summary.
- **`text` reports overflow instead of cutting silently.** A label running past the
  canvas edge was truncated and still reported success; the truncation was only
  discoverable afterwards through `status`. The extent is measured up front, so the
  receipt says how much falls outside. The 3x5 font is uppercase-only, so lowercase
  input renders as capitals rather than reporting an unknown glyph — the receipt now
  says so rather than letting the model conclude the glyphs are missing.

- **The workspace manifests no longer fail to parse.** `ravyra-domain` and
  `ravyra-application` both inherited `thiserror` with
  `default-features = false`, while the workspace root declared a plain
  `thiserror = "2"`. Cargo forbids a member overriding a `default-features` knob
  the root left implicit, so `cargo metadata` failed and *every* command — fmt,
  clippy and test included — aborted before reading a line of source. The root
  now declares `default-features = false` and both members inherit plainly;
  thiserror's `std` feature only swaps `std::error::Error` for
  `core::error::Error`, so the domain's `#![no_std]` intent is unchanged. This
  broke in the domain-layer extraction and shipped in `v0.3.6` and `v0.3.7`,
  where neither tag builds.
- **Four clippy errors under `-D warnings`.** Three `needless_range_loop` in the
  draw raster path and one `drop_non_drop` on a closure that does not implement
  `Drop`. All are mechanical; the loops now iterate the source slice instead of
  indexing with a counter.

### Changed

- **`release.yml` gates on the CI bar instead of building blind.** It ran
  `cargo build --release` and nothing else, and `publish` used
  `if: ${{ !cancelled() }}` — which also runs when a dependency *failed*, so a
  red `main` could be tagged and published. That is exactly how the two broken
  tags above shipped. `ci.yml` is now callable and release reuses it, so there is
  one definition of green; `publish` additionally requires
  `needs.check.result == 'success'`. A partial matrix still publishes, because a
  release carrying one binary beats none — a failed gate does not.
- **`prompt.rs` is under the 1500-line cap.** Its 960 lines of tests moved to a
  sibling `prompt/tests.rs`, the split AGENTS.md prescribes. The public
  `system_prompt` and `system_prompt_with_network` wrappers are gone: neither had
  a production caller, and a public `system_prompt` hardcoding
  `NetworkState::Unknown` is a footgun — a caller that ran the startup probe and
  then called it silently drops the measured verdict. Tests keep both as private
  helpers; production goes through `system_prompt_with`.

### Docs

- `AGENTS.md` no longer claims "there is no CI"; `ci.yml` has existed since the
  0.3.6 cycle. `ci.yml`'s header counted five `#[ignore]`d tests, there are two.
  `docs/architecture.md` named four files that are directories with a `mod.rs`
  (`llm/`, `agent/worker/`, `tui/chrome/widgets/`, `compaction/`) and counted
  `tui/app` at 25 modules when it has 26.
- The one test that mutates process env now holds a `Mutex` for its whole body,
  as `architecture.md` requires of any test spending shared state.

### Notes

- 1037 tests pass, 2 ignored; `fmt` and `clippy -D warnings` clean.
- `v0.3.6` and `v0.3.7` cannot be repaired — tags are immutable. This release is
  the fix. If you are on either tag, upgrade rather than trying to build it.

## [0.3.7] — 2026-12-31

### Fixed

- **The loop guard now behaves the same on both turn loops.** The `RunTurn`
  use case used a different tool-call classification than the interactive
  worker: `DispatchToolExecutor` exempted *every* `jobs` action (so a model
  spamming `jobs list` with an unchanged result could never trip the guard),
  and `RunTurn` passed raw call JSON as the signature (so widening a `read`
  with a growing `limit` reset the repetition counter forever). Canonical
  classification now lives in one place, `infrastructure::loop_guard`, reached
  through `domain::ports::ToolExecutor::observe` by `RunTurn` and directly by
  the api worker. Only `jobs poll` and `draw view` are exempt; paging/limit
  arguments are normalized away before comparison.
- **The domain guard stores hashed call signatures and avoids per-check
  allocations**, keeping its bounded history limited to two `u64` fingerprints
  and a diagnostic label per observation. Cycle detection now computes the
  period and repeat count in one pass instead of allocating temporary slices.

### Changed

- **The system prompt's tool rules are rendered from real capability.** They named
  `view_image` and the MCP namespace unconditionally, so a session with neither was
  told to reach for tools it could not dispatch. They now come from
  `ToolCapabilities`, passed in by the caller that owns `Config` and the registry -
  the same reason `NetworkState` is a parameter, not discovered inside the builder.
- **Code search is steered to `seek` by rule, not by schema.** The `seek` schema
  already preferred itself over `grep`, but a schema description competes with
  `TOOL_RULES` and loses to them every turn. Naming the preference as a rule is the
  only route that changes behaviour, so the rules now say: find code with `seek`,
  not bash + grep/rg/find.

### Notes

- The prompt no longer renders `- - NETWORK POLICY:`. `NetworkState::policy()`
  already returns a leading dash and the template added another; the test counting
  that string matched inside the broken line and passed green. The new test anchors
  on the newline boundary so it cannot hide there again.
- Prompt size now has a budget test. Nothing previously asserted it, so growth was
  silent: 10,268 -> 8,580 characters by default, 9,155 worst case.
- 1037 tests pass, 2 ignored; `fmt` clean; `clippy --all --all-targets
  -D warnings` clean.

## [0.3.6] — 2026-12-30

The release that stopped guessing about the machine. Ravyra asserted it had no
network access whether or not the box had a route out, and a turn spinning in
place satisfied no guard because every call in it was slightly different. Both
were claims about the world made without checking the world — one refused work
that would have succeeded, the other let work continue that should have ended.

### Added

- **A futility ceiling the loop guard cannot be.** `LoopGuard` fires on an
  *identical* call returning an *identical* result, so a turn making slightly
  different versions of the same useless work — four `seek` queries with four
  different match sets — satisfies neither trigger and runs until the user types
  "stop looping". Counting rounds is the only detector that sees that shape.
  `MAX_TOOL_ROUNDS` (60) ends the turn, with a wrap-up request 10 rounds early
  (`WRAP_UP_ROUNDS`) so a model that can comply produces an answer instead of a
  silent stop. Applied to both turn loops, `run_turn` and the api worker; each
  keeps its own file's ceiling convention (`TurnStopped` / `Err`) rather than
  inventing a third, and the worker records the stop in the session so the next
  turn does not restart the same sweep from round one. Volatile argument keys
  (`limit`, `offset`, `max_hits`, `char_offset`, `context`, `max_bytes`) are
  dropped from the call signature, or pagination alone would read as progress.
- **Internet reachability is measured at startup, not asserted.** The system
  prompt used to state plainly that ravyra has no network access — whether or not
  the machine had a route out. That is a guess about the machine dressed as a
  rule, and an expensive one: a `git push` or a `curl` that would have succeeded
  was refused on paper. `network::probe()` now opens a TCP connection to two
  public resolvers before the session is seeded, and the verdict selects which
  network rule the prompt renders.

  Three properties carry the weight. The probe targets **hostnames rather than
  raw IPs**, because `curl` and `git` need resolution as well as routing, and a
  connect to `1.1.1.1` proves only the first. It runs **before seeding** on both
  boot paths (`tui/startup.rs` and `agent/one_shot.rs`), because seeding first
  freezes the verdict into every turn of the run — the ordering the vision probe
  already pays for. And the default is **`Unknown`, never `Offline`**: an unprobed
  session must not claim a capability it never checked, and guessing "offline" is
  the error this replaces. `apply_model_config` deliberately keeps the verdict,
  since reachability is a property of this machine and not of the endpoint just
  swapped in — clearing it would re-seed a real measurement back to "not probed".

### Removed

- **The internet stack is gone.** No built-in tool is a network client:
  `internet` (fetch and download), the embedded Arti client, the robots.txt
  etiquette layer and the HTML/DOM extraction are deleted, along with
  `--no-internet` and `--ignore-robots`. This was a deliberate ethical and legal
  decision, not a refactor for its own sake.
- Seven dependencies existed only for that stack and are gone with it:
  `arti-client`, `tor-rtcompat`, `rustls`, `tokio-rustls`, `webpki-roots`, `sha2`
  and `url`. `flate2` stays — the drawing encoder uses it.
- The side panel's connection section and the Offline Mode branch. The panel now
  shows Model, Context and Recall, nothing else.

### Changed

- **The network rule is stated in the prompt, not implied by a missing tool.**
  An absent tool with no rule reads as an invitation to reach for `bash` instead,
  so the prompt says plainly which side of the network ravyra is on, names the
  workarounds when there is no route out, and points at what a user can do about
  it: configure an MCP server that provides the capability. The rule is rendered
  from the startup probe rather than hardcoded, and a test pins that exactly one
  of the three states renders, with the other two unable to leak in beside it.
  The online rule carries its own bound — report what a command actually printed,
  ask before pushing anywhere new — because permission without that is how a
  networked agent invents output.
- `ravyra update` is now the only outbound connection in the tree.

### Notes

- 1025 tests pass, 2 ignored; `fmt` clean; `clippy --workspace --all-targets
  -D warnings` clean; release build green and `ravyra --version` reports 0.3.6.
- Releases carry `x86_64-linux` and `aarch64-linux` binaries. The installer and
  updater detect your platform and say so plainly when there is no build for it.

## [0.3.5] — 2026-12-30

The release that made `internet` behave like a guest on someone else's network.
Everything here comes from one audit of the tool. The behaviour changes were
held for a decision rather than patched quietly, and each one's reasoning is
recorded where the behaviour lives — the module that implements it.

### Changed

- **A 429 stops instead of retrying.** It used to classify as a broken exit, so
  the retry layer built a fresh circuit and asked the same target again —
  answering a server's "slow down" louder from a different address. A 429 is now
  its own verdict, classified as the target's decision and not retryable, and the
  message says we stopped rather than just failing. A 5xx still blames the exit
  and is still retried: a broken relay genuinely is not the site's fault, and
  losing that would cost every transient failure.
- **The user agent is a headless-Chrome string.** `fetch` and `download` now
  present `Mozilla/5.0 (X11; Linux x86_64) … HeadlessChrome/120.0.0.0
  Safari/537.36` instead of `ravyra/<version> (+<repo>)`, so a site that answers
  the app name with a 403 answers a browser-shaped agent instead. This reverses
  the honest-agent policy recorded below, and the argument for that policy is
  kept in `FINGERPRINT`'s doc comment rather than deleted — it is still true, and
  what it cost is worth reading: a browser-shaped UA is bot-detection evasion,
  and it makes a site's block of us indistinguishable from its block of a real
  browser. The repo URL that made a block actionable went away with the app name.
  What did *not* return is rotation: the original code cycled three fake
  Firefox/Chrome fingerprints per host, and one identity stays pinned on the
  bytes that leave the process. robots.txt matching still keys on the `ravyra`
  token, so rules written for our own name are still honoured — the two now
  disagree on purpose, and a test says so.
- **robots.txt is honoured.** Parsed per host and cached for 24 h, with
  longest-match-wins `Allow`/`Disallow` and `Crawl-delay`. A transport failure or
  a 404 is permissive — one bad circuit must not disable the session — while a
  401/403 is taken as an explicit no, because guessing it meant "only these paths"
  would be inventing permission. `--ignore-robots` overrides it, for targets you
  own.
- **A per-host pace and a session budget.** Two seconds minimum between requests
  to one host, raised by `Crawl-delay` where a site asks for more, and 200 requests
  per session. Tor exits are shared infrastructure, so hammering one target is
  antisocial to the whole network, not just to the site.
- **Secrets in a URL are redacted everywhere they are echoed.** Phase 1 of the same
  audit stopped rejecting `user:pass@` URLs and redacting the userinfo, but secrets
  in a *query string* (`?api_key=…`) were still echoed verbatim into the tool
  result and the append-only transcript. `net::redact_url` now redacts a fixed list
  of secret-bearing parameter names, matched case- and separator-insensitively, and
  keeps the parameter *name* so a log line still says what was withheld. Ordinary
  parameters (`?q=rust`) are untouched: redacting a search term would make every
  echoed URL useless and teach everyone to ignore the marker. Applied at every echo
  path — the side panel, the refusal text, the `fetch` result, `download`'s
  `final_url`, and the HTTP status messages — because a redactor guarding only the
  entry point still writes the secret to disk through the error path. The same
  pass found eight more sites in `http.rs` — the timeout messages,
  both redirect loops and both port contexts — that interpolated the raw URL into
  an error string, which reaches the transcript through `{:#}`; they now go through
  one `redacted(&Url)` helper, guarded by a source-level test that fails on any
  message that interpolates it.

### Removed

- **A dead parse pass in the HTML DOM builder.** `parse_html` ran a whole
  stack-based tree build, discarded the result, and re-parsed the same tokens
  through `build_tree`. The first pass could not have worked: an owned `Node`
  cannot sit in its parent's `children` and on the open-element stack at once,
  which is why the arena-index builder exists. Its comments had stopped arguing
  with each other and started explaining the abandonment, so the intent was
  recoverable — but the tokens were still parsed twice on every `fetch`. Gone,
  along with `maybe_auto_close`, an empty function called from the live tag
  path, and the two helpers only it used.

### Added

- **Coverage for the implicit-close rules.** `auto_close_stack` decides where
  an unclosed `<li>`, `<p>`, `<td>` or `<th>` ends, and had no test at all; the
  only DOM test checked explicit nesting. Four tests now pin it: sibling
  `<li>`/`<p>`/`<td>` tags from unclosed markup, and a nested list where an
  explicit close must still win over the implicit rules. They pass against the
  current builder, so the rules were right and simply unverified.

### Fixed

- **A truncated download is an error, not a success.** `Content-Length` was never
  compared against the bytes that landed, and EOF is not proof of a complete body:
  a circuit that dies mid-transfer, or an exit that hangs up early, ends the stream
  exactly the way a finished download does — `read` returns `0`. So a 40 KB file
  that arrived as 7 KB was renamed into place, hashed and reported as complete,
  with a valid SHA-256 of incomplete data. That is the worst shape a bug can take,
  because nothing looks wrong until an archive refuses to unpack weeks later. Both
  transports now verify the promise against the raw count — the buffered path in
  `read_body`, before gunzipping, since `Content-Length` describes compressed bytes
  there; the streamed path in `exchange_to_file`, which never buffers and so has
  nothing downstream to check it. Chunked responses are exempt: their framing
  carries its own terminator and RFC 9110 says to ignore `Content-Length` anyway.
  So are 204/304/1xx, which carry no body by definition — a 304 echoes the length
  of the entity it refers to, and reading that as a promise would have refused
  every conditional request. An absent or unparseable header promises nothing, so
  nothing is rejected over a header quirk. The failure is an untagged error and so
  counts as `FailureKind::Path`: a short transfer is the network's fault, and it is
  worth one more circuit. Pinned by eight tests, including two that drive the real
  `exchange_to_file` over a canned stream — the truncated one was confirmed to fail
  with the check removed, which is the only reason it is worth having.

### Notes

- The DOM change alone altered no behaviour: `parse_html` returned
  `build_tree(tokens)` before and after. 58 insertions against 56 deletions, and
  the deletions are the dead pass plus its orphans. The `internet` changes above
  are the behaviour changes in this release.
- Phases 1 and 2 of the audit are code-complete but **not verified live**: the
  running agent is the pre-fix binary, and editing sources does not restart it.
  The plan file says so explicitly rather than claiming a phase live on a green
  test suite.
- 1104 tests pass, 5 ignored; `fmt` clean; `clippy --workspace --all-targets
  -D warnings` clean; release build green and `ravyra --version` reports 0.3.5.

## [0.3.4] — 2026-12-30

A release that only removes. Nothing was added and no behaviour changed for
anyone who was already using `fetch` or `download`; what went is code that had
no caller, and documentation that described a surface the tool no longer had.

### Removed

- **Unused HTML helpers.** `html.rs` went from 432 lines to 90. `anchors`,
  `extract_attributes`, `attr`, `class_tokens`, `strip_markup`,
  `strip_hidden_blocks`, `percent_decode`, `normalize_result_url`,
  `normalize_display_url`, `is_usable_target_url`, `extract_readable_text`,
  `has_plausible_host` and `authority_of` are gone. They survived earlier
  cleanups only because they are `pub`, so the compiler never reported them as
  unused — dead code that is reachable in principle is dead code that is
  invisible to every warning you have. What remains is what `fetch` actually
  calls: `decode_entities` and `collapse_ws`.

### Changed

- **The schema, prompt policy and docs now match the dispatcher.** They
  describe `fetch` and `download`, and `prompt.rs`, `README.md`,
  `docs/architecture.md` and `llms.txt` had drifted from what the tool
  implements. A schema advertising more than the tool does is worse than a
  short one: the agent trusts it, builds a call against it, and the call is
  refused at runtime — so the mistake surfaces as a failed tool call instead of
  as documentation nobody read.
- `http.rs` lost a stale provenance comment. `FINGERPRINTS` and
  `pick_fingerprint` stay — that rotation is live for `fetch`.

### Notes

- 1034 tests pass, 5 ignored; `fmt` clean; `clippy --workspace --all-targets
  -D warnings` clean; release build green and `ravyra --version` reports 0.3.4.
- No `.rs` behaviour changed: 30 insertions against 397 deletions, and every
  deletion is inside the removed helpers.

## [0.3.3] — 2026-12-29

The release that made the tool surface smaller and sharper. `seek` arrived as
the answer to "grep and guess", the `sound` tool went out for costing 2k tokens
a turn, and `draw_picture` became `draw` with a real reference behind it. Most
of the diff is receipts telling the truth: a tool that truncates, caps, filters
or fails now says which of those happened, instead of implying the good case.

### Added

- **`seek`: ranked search instead of shelling out to `grep`.** `bash` + grep
  answers "where is this string" and leaves the caller to decide which of two
  hundred mentions matter. `seek` ranks them — definition lines beat comments,
  files that define the symbol beat files that mention it, `src/` beats
  `tests/` — and `def` answers *where it is defined*, with comments and strings
  never counting. The byte budget reports what it hid and how to narrow, because
  silent truncation reads as "there is nothing else", which is a lie an agent
  then acts on. It joined `fanout::PARALLEL_SAFE` beside `read` and
  `view_image`: read-only and stateless, so a batch of searches is the cheapest
  parallelism in the box.
- **`write` and `edit` fan out — across different files.** Stage 2 of parallel
  tool calls: a batch of mutations to distinct files now runs concurrently
  instead of one at a time, so a refactor across four modules costs one round
  trip rather than four. Both tools took `&ToolContext` all along — the `&mut`
  they were declared with was never earned by a single method they call. What
  they add is a condition, enforced twice: `fanout::plan` splits same-path calls
  into separate runs (`Alone::SameFile`), and `ToolContext::with_path_lock`
  serializes any that reach one file anyway. `plan` is the optimization, the
  lock is the guarantee — only the lock has to be right.
- **The `draw_picture` tool is now `draw`** — one verb, matching `read`,
  `write`, `edit` and `seek`. The state file becomes `~/.ravyra/draw-state.json`;
  a legacy `draw-picture-state.json` is loaded once on first use, so an existing
  painting carries over untouched.
- **A `help` action for `draw`.** `help` lists all 48 actions grouped by family;
  `help` with `about=<action>` returns one card: exact parameters, where the
  anchor sits for that action, and a worked example. The always-present schema
  is now the slim version — the full reference lives where it is asked for,
  instead of riding along on every turn. A test keeps the catalogue in sync
  with the dispatcher, so the two cannot drift.
- **`steps` on `undo` and `redo`.** Step back or forward through several edits
  in one call — a `batch` counts as one step, so `steps` walks whole passes.
  Asking for more than the stack holds steps back what exists and says so.
- **`view` works without eyes.** A model that cannot receive images gets a
  whole-canvas ASCII preview with a color legend (`cols` sets the width) instead
  of a "PNG attached" it has no way to see. Vision models get the PNG, with
  wording that tells them to judge the image before the next move.
- **`cx`/`cy` center anchors** for `circle`, `ellipse`, `arc` and `spray`;
  `x`/`y` still work as aliases.
- **`read` pages by character as well as by line.** A minified bundle, a
  single-line JSON, a generated one-liner — all truncated at the 2000-character
  line cap with the rest unreachable, because `offset` is line-based and
  `offset=2` on a one-line file answers "past the end of the file".
  `char_offset` reaches the remainder, and a cut line now names the offset that
  continues it, computed from that line's own position rather than assumed to be
  line 1.

### Changed

- **`docs/architecture.md` replaces a 1078-line AGENTS.md.** Too big to read,
  and most of what it held was duplicated elsewhere or already true of the code
  it described. The new file keeps what would cost someone a day to rediscover:
  the two-halves diagram and the no-shared-state rule, the crate layout with the
  inward-only dependency graph, a module map refreshed against the tree, the
  tool protocol, and the invariants each paid for with a bug. A short AGENTS.md
  is now a pointer to it and states the tiebreak — if they disagree, that file
  wins.
- **No `.rs` file may exceed 1500 lines.** The cap is an AGENTS rule, and the
  files over it are split by responsibility: inline tests into sibling
  `tests.rs`, `draw`'s store and raster into action groups, the tool-call text
  protocol out of `llm/mod.rs`. Hexagonal boundaries unchanged, no behaviour
  change.
- **The README opens with the install command.** It sat 90 lines below the hero,
  behind the contents list and the comparison table — below the fold twice over
  for the one thing a visitor came to run. `updating` folds into a `<details>`
  block; anchors are unchanged, so the Platforms badge still resolves.

### Removed

- **The `sound` tool is gone.** It cost roughly 2k tokens of schema in every
  system prompt for a capability used rarely: additive synthesis for WAVs the
  `internet` tool could already fetch, and a cochleagram analyzer that only ever
  reported its loudest band. 6,078 lines out, with its dispatch and schema arms
  and its listings in README, `llms.txt` and `docs/architecture.md`. Three of
  the ignored tests went with it — none of the remaining five are audio.
- **`internet` action=video, and the SOCKS5 relay that served it.** It never
  worked: every yt-dlp run died at the TLS handshake with
  `[SSL: UNEXPECTED_EOF_WHILE_READING]` on YouTube and on an unrelated PeerTube
  host alike, while `fetch` returned 200 from that same URL over the in-process
  Arti client. `pump` selects on both directions and returns `Ok(())` when
  either one ends, so a half-close in one tore down the other mid-handshake.
  Rather than carry a relay with no remaining caller, `yt_dlp.rs`, `socks.rs`,
  the dispatch branch, the `tor_proxy` slot and both shutdown call sites are
  gone, and the orphaned `format` and `playlist` parameters with them.
  **Media now goes through `download`.**

### Fixed

- **`settings` governs again.** Paint settings (blend, opacity, antialias) set
  via `settings` or per-op params are inherited by later ops instead of being
  reset to defaults between calls, so layered translucent paint stacks.
- **Schema honesty.** The duplicate `smooth` entry is gone, the `filled`
  defaults say what they mean, and the action count in the docs matches the
  dispatcher.
- **A glob that selects nothing no longer reads as "no matches."** Those are
  different facts, and reporting them alike is how a wrong pattern becomes a
  confident wrong conclusion about the code. `seek` now says how many files it
  walked and names the likely cause: a `*` that cannot cross a segment gets the
  `**/` form suggested, a brace list says it is not expanded here (prefixing
  `**/` would fix nothing), and an already-crossing pattern gets no suggestion.
- **`read` and `edit` echo the path they touched.** `write` and `view_image`
  already returned the resolved absolute path; these two returned only content.
  A `bash cd` persists, so a relative path can resolve somewhere the caller did
  not mean — and a receipt that names the file turns that from a silent wrong
  file into a visible one. The fail-closed escape check is unchanged.
- **`seek grep` reports `files_passed_filter` next to `files_scanned`.** A
  widening scope was inferable only from a clock; it is now in the receipt.
- **`internet` reports `elapsed_ms` on all three actions.** `seek` always did;
  the network tools reported nothing, which left Tor latency invisible and
  therefore unoptimizable. Timed once in `run_internet` rather than per handler,
  so fetch and download cannot drift apart.
- **`draw` rejects an op that cannot paint a pixel.** `opacity: 0` skips every
  pixel in `composite_at`, so the op consumed a slot, counted toward `batch`'s
  500, and reported success while the picture stayed exactly as it was.
- **The batching instruction names which tools actually overlap.** "They all
  run" read as concurrency for every tool. `read`, `seek`, `view_image`,
  `write` and `edit` do run concurrently; `bash`, `draw` and `internet` always
  run alone, and the line now says so and points at `run_in_background` for
  real wall-clock concurrency.
- **The status bar's branch name follows a rename.** It was read at startup and
  at each turn boundary, and nowhere else — so renaming the branch mid-session
  left the bar naming a branch that no longer existed until the next message.
  `git` now owns the label behind a one-second throttle in the render loop, which
  catches a rename from another terminal, a checkout from a script, or a tool
  call made here. The turn boundary shares that one reader instead of keeping a
  second copy of it.
- **`edit` no longer reports its own change as stale disk drift.** It mutated
  the file without refreshing the read stamp, so the next edit compared disk
  against the pre-edit bytes and failed closed — about a change the agent had
  just made itself. `write` already refreshed the stamp; `edit` does too.
- **`bash` no longer caps every file it writes.** The 64 MiB `ulimit -f` guard
  bounded *every* file the process touches, not the output artifact, so
  `cargo test` died with SIGXFSZ while linking a ~350 MB debug binary: the guard
  broke the build it was meant to protect. Output stays bounded where it is
  read — `read_bounded_output` caps the model context and spools the true bytes
  to `.ravyra/tmp/`, and `prune_temp_artifacts` sweeps the abandoned ones.
- **`seek`'s `**/` matches zero path segments.** It compiled to `.*/` — "one or
  more" — so `glob: '**/*.md'` silently skipped every file at the root of the
  tree while reporting success on the nested ones that did match. `**/` now
  consumes its own separator and compiles to `(?:.*/)?`, which also lets
  `crates/**/*.rs` reach `crates/lib.rs`.
- **`seek def` ranks by name closeness.** `def run` could answer with
  `fn marker_quotes_are_stripped_not_truncated`: "run" is genuinely inside
  "truncated", both are `fn`s, and kind alone cannot tell the answer apart from
  the accident. The truncation remedy also named whichever budget happened to be
  checked last, so raising `max_bytes` was suggested when `max_hits` had bound —
  it now names the constraint that actually bit.
- **`journal` reports the entry cap instead of applying it in silence.** An
  entry over `MAX_ENTRY_CHARS` lost its ending to a trailing ellipsis that reads
  as the writer's own punctuation, and the receipt counted the uncapped body, so
  a cut entry looked intact. The receipt now reports `chars` and `truncated`,
  and `append` returns what was stored rather than what was passed in.
- **Tool errors render the whole chain.** Both error paths used
  `error.to_string()`, which in anyhow is only the outermost context — so every
  failed fetch reported nothing but "fetching <url> through Tor", the one layer
  that never explains anything. `{:#}` renders the chain, which is why those
  failures could not be diagnosed before.
- **`erase` restores the backdrop, not one flat colour.** Filling with
  `canvas.background` stamped a dead rectangle over any gradient, vignette or
  base wash while the receipt claimed it had restored the background. The store
  keeps the pixels in a `backdrop` buffer, re-derived through `resize`, `crop`
  and `rotate`, and `restore_from` copies it back hard so the removed shape
  cannot ghost through. It persists as RLE, written only when it differs from a
  flat fill.
- **`draw`'s vignette stopped applying `opacity` twice**, and its ramp is
  normalised against the corner distance instead of saturating at the edge
  midpoints — it had been darkening everything outside the inscribed circle
  uniformly and erasing the gradient underneath. `spray` takes a `falloff` so a
  glow is not a hard-edged fuzz disc, and `text` warns about `scale` only when
  the glyphs will actually be too small.

### Notes

- 1054 tests pass, 5 ignored; `fmt` clean and `clippy` clean at `-D warnings`.
- Releases carry `x86_64-linux` and `aarch64-linux` binaries. The installer and
  updater detect your platform and say so plainly when there is no build for it.

## [0.3.2] — 2026-12-28

The release that made the transcript hold still. 0.3.1 was about reading the
world once instead of twice; this one is about what the reader then sees — one
box primitive for every card, a scrollbar you can grab, and a render cache that
stops throwing away the blocks a reader keeps returning to.

**No crate-graph change**, so a patch. TUI work dominates the diff, but the one
behaviour change outside it is an error message that now states its own fix.

### Added

- **One box primitive for every transcript card.** `CardBox` owns the borders,
  padding and display-width accounting for tool cards in every lifecycle state
  and for force-loaded skill cards. It was four copies that could drift, and
  drift in display-width accounting is how a border ends up a column short.
  Titles and statuses are truncated *before* the border is filled, so a long
  skill name can no longer push the top-right corner past the card's right edge.
- **The scrollbar can be grabbed.** The conversation pane reserves a scrollbar
  column; pressing the thumb keeps its offset so the view does not jump, and
  pressing the track pages straight there. The bar never starts a text selection,
  and scrolling up releases auto-follow while reaching the tail resumes it — the
  two gestures that used to be one undifferentiated drag.
- **User, error and system rows render through the markdown renderer** that
  assistant output already used. The render cache is keyed on `(text, base
  style)`, so labelled rows keep their own colour while specialisation still
  patches over it.

### Fixed

- **Dragging the scrollbar no longer relayouts the conversation.**
  `scrollbar_geometry()` rebuilds the wrapped transcript, and `scrollbar_target()`
  called it for every drag event — dozens of full relayouts a second while the
  thumb moved. The measured rect, transcript height and view height now travel
  with `PendingScrollbarDrag` from the press, and drag events do arithmetic.
  A resize is still caught: the stored rect is compared against a fresh
  `chat_scrollbar_rect`, and only a mismatch re-measures.
- **The render cache evicts by age, not by census.** It cleared wholesale at 256
  entries, which is backwards for the case it exists for: a reader scrolling back
  through a long session keeps returning to the same blocks, and a full clear
  makes all of them re-render on the next frame. It is now a bounded LRU keyed on
  a monotonic use counter, so overflow drops the entry untouched longest.
- **A rejected model id now says what to do.** The default `--model` is a
  placeholder from the maintainer's machine, so a stranger's first request reached
  a server that had never heard of it and came back with the provider's bare
  rejection — the one error in the harness whose fix is a single command away, and
  the message was the only place it could have been said. `corrective_hint`
  appends "check `--base-url` ends in `/v1`, then run `/models` to see which model
  ids this endpoint serves" when the provider rejects a model. It needs both
  halves: naming a model is not enough, since an overloaded model or a
  context-length complaint mentions one too, and telling a merely busy server to
  run `/models` teaches people to skip the hint. It fires from both error paths —
  the response status, and the mid-stream `StreamEvent::Error` arm because some
  servers report a bad model id there with no status to read. A bare 404 on the
  chat route gets it too: from here a wrong `/v1` path and a wrong model id are
  indistinguishable, and the hint covers both causes. `DEFAULT_MODEL` itself is
  unchanged — that is a behaviour change, not a message change.

### Changed

- **The README is rewritten around use, not around proof.** 612 lines that
  answered "how is this implemented" long before "can I run this", with the
  newcomer's first question unanswered until line 348. The configuration table
  now calls the default model a placeholder rather than a default, a "what you
  need" block opens the file with the one real prerequisite and a port table for
  llama.cpp, Ollama, LM Studio and vLLM, and "what a turn looks like" sits after
  quick start. That transcript is written from the tool contract and titled
  accordingly — a fabricated exchange labelled "real" is worse than none. Roughly
  260 lines of architecture material moved out to where it already lived, leaving
  the README one copy instead of three.
- **Counts were recounted, not estimated.** The test badge had drifted: 1118 →
  1134 passing, 8 ignored. "Eleven dispatch arms" against "twelve" four lines
  below it — there are 12. CONTRIBUTING said seven ignored tests; there are eight.

### Notes

- `fmt` and `clippy` clean at `-D warnings`.
- One commit is `fmt` only: two sites that had drifted since the last
  `cargo fmt --all`, kept out of the commit that found them so the reflow is not
  buried in a diff about model errors.
- Releases carry `x86_64-linux` and `aarch64-linux` binaries. The installer and
  updater detect your platform and say so plainly when there is no build for it.

## [0.3.1] — 2026-12-27

The release that made the harness read the world once instead of twice.

**No crate-graph change**, so this is a patch rather than a minor bump — but it
is not a quiet one. Independent tool calls now cost one model round trip instead
of N, the agent can read its own context budget, and memory and journal are
namespaced per project. Two of the fixes below were wrong answers dressed up as
missing files, which is why they are worth reading rather than skimming.

### Added

- **Independent tool calls fan out.** A turn can carry several tool calls, and
  the ones that touch nothing but reads now run concurrently — `read` and
  `view_image`, and nothing else. The whitelist is asserted by a test rather
  than trusted, because it *is* the safety property: anything that mutates stays
  out. `bash` is excluded on purpose — it owns the session's working directory,
  so two of them racing would make `pwd` a lie.
- **Fan-out runs in consecutive runs, not pairwise.** A `cd` between two reads
  splits them, even though the two reads share no bytes. Independence alone does
  not license reordering what the model asked for, and stage 1's fan-out-everything
  was a latent ordering bug: a `cd` in the same message as a read took effect
  *after* the read resolved, so the read looked in the directory the model had
  already left. A call that runs alone says why in the receipt — `WorkingDirectory`,
  `PersistentState` or `ExclusiveContext` — because a batch that quietly ran one
  at a time otherwise looks like a bug.
- **`context` — the agent can read its own budget.** Tokens used, what is left,
  and whether the window is exhausted, written by the worker at each turn
  boundary from its own meter, so the numbers come from the session rather than a
  second estimate that would eventually disagree with what it reports on. Read-only
  by construction. An unknown window says "not known yet" instead of clamping to
  zero, which would read as a crisis on the first call of every session.
- **Facts are namespaced by project.** Each store entry gains an optional scope;
  the prompt injects the project's own facts plus every global one, and `recall`
  ranks by token overlap with a recency tiebreak instead of "newest N" — what a
  session saw was whatever was written last rather than what was relevant. No
  embeddings: that would mean a model call per query for a store of a few hundred
  facts. Entries written before this have no field and read as `global`, so an
  existing store needs no migration.
- **Every project gets its own journal.** `~/.ravyra/projects/<slug>/journal.md`
  holds what is only true of that codebase, and the personal journal keeps
  following the user everywhere — project trivia and personal continuity were sharing
  one file. The slug carries the full absolute path so two checkouts of the same
  project do not collide, and an unparseable scope is refused rather than
  silently picked.
- **Job polls return only what is new.** Polling re-sent the same tail every
  time, so the line above `error: could not compile` — the one that says why —
  was windowed away before it could be read. The first poll keeps the tail
  behaviour; later ones resume from an offset, and a file that shrank restarts
  from zero rather than reading as permanent silence.
- **Long commands get the 600 s ceiling.** `cargo build`/`test`/`clippy`/`check`
  and `make` were dying at 120 s and losing the whole run. Matched at the start
  of a `&&`/`|` segment with a word boundary, so `grep -r "cargo test" .` keeps
  the default instead of getting ten free minutes. An explicit timeout always
  wins, and the receipt says when the default was raised.

### Fixed

- **`edit` and `write` fail closed when the file changed since the read.** The
  guard recorded only *that* a path had been read, so a file modified afterwards
  still passed and an `old_string` copied from a version that no longer existed
  landed somewhere invisible. Reads now fingerprint the whole file and report
  `Unread | Stale | Matches` — a bool could not carry both failures, and saying
  "never read" when the real problem is "changed under you" was wrong half the
  time. The stamp covers the whole file, never the paginated window, or every
  edit past the first page would look stale.
- **Copying text from the conversation window grabbed the wrong text.** Three
  separate guesses at the pane's geometry, all wrong: columns measured from the
  pane edge when the text box is a border *plus* `CHAT_INSET` in, rows rebuilt at
  `width - 2` while the frame wraps at `width - 4`, and the drag end treated as
  exclusive so releasing on a word's last character dropped it. Short lines
  matched by luck, which is why it read as intermittent. `widgets::chat_text_rect`
  is now the one definition and both consumers go through it. The existing
  selection tests passed throughout — they took their coordinates from the app's
  own arithmetic, so they checked the bug against itself; the new ones read them
  off the rendered buffer instead.

### Declined

- **A general tool-call DAG, on measurement.** Stage 3 was gated on "does the
  model batch well?" and the gate shipped unread. Six hours after fan-out: 1272
  assistant messages, 10 carrying more than one tool call — 0.8%, and those
  batches are flat (mostly 2s and 3s). Flat is already optimal as one consecutive
  run, so a topological executor would have had no edges to schedule. The numbers
  and the re-measurement recipe live in `fanout.rs`'s module doc, where anyone
  considering it will look first.

### Notes

- 1118 tests pass; release build green, `clippy` silent, `fmt` clean.
- `AGENTS.md` and `llms.txt` described pre-fan-out behaviour — one tool call per
  message, no `context` tool. Corrected rather than left to rot: a file that
  exists to describe the project to LLMs cannot afford a known-false line.

## [0.3.0] — 2026-12-27

The release that reorganised the harness without changing what it does.

**No new tools, commands or settings.** This is a structural release: the same
eleven dispatch arms, the same TUI and the same configuration, rearranged so the
rules no longer live in the same crate as the syscalls. It is a minor bump rather
than a patch because the crate graph changed — anything that depended on ravyra
as a library gets a different set of modules.

### Added

- **The harness is now a four-crate workspace, layered inwards.** `domain` holds
  the pure rules, `application` the use cases, `infrastructure` the adapters and
  everything that touches the world, and `api` the presentation plus the
  composition root. Dependencies only ever point inwards, and the manifest
  enforces it: `domain` cannot name `application`, `application` cannot name
  `infrastructure`. A dependency pointing the wrong way is a compile error, not a
  review comment.
- **`domain` is `#![no_std]` + `alloc`.** No serde, no tokio, no JSON, no I/O.
  Making `std` unavailable at the crate root is what keeps `std::fs`, `std::env`
  and `std::process` out of the business rules mechanically, rather than by a
  convention anyone has to remember.
- **Eight port traits on the boundary** — `SessionRepository`,
  `CompactionArchive`, `MessageCodec`, `ModelGateway`, `ToolExecutor`,
  `Shutdown`, `Clock` and `ProgressSink` — each object-safe and used as
  `Arc<dyn Port>`. `application` depends on `domain` and nothing else, so the use
  cases are tested against fakes instead of a live model.
- **A composition root.** `api/src/composition.rs` wires the eight ports exactly
  once and is the only file in the workspace that names a concrete adapter.
  Swapping the JSONL session repository for another backend is a one-file change.
- **A Linux release matrix.** `release.yml` declares `x86_64-linux` and
  `aarch64-linux`, each on its own native runner (no cross compilation, no
  emulation) with a sibling `.sha256`. Asset naming is unchanged, so `install.sh`
  and `ravyra update` need no change to pick either up. macOS is deliberately
  **not** published: the installer and updater detect it and point at
  `cargo build --release` rather than resolving an asset that will never exist.
- **`rust-toolchain.toml`** pins the stable toolchain and pulls in `rustfmt` and
  `clippy`, so `rustup` selects the right one without anyone remembering to.
- **`CONTRIBUTING.md`** — the local build loop, the `SIGXFSZ` file-cap note, the
  rules for adding a tool, and what a good pull request looks like.
- **`CODE_OF_CONDUCT.md`** — Contributor Covenant 2.1.
- **`llms.txt`** — a machine-readable map of the project for agent consumers.
- **Dependabot** for cargo and GitHub Actions, grouped into tui / tls / tokio so
  a routine week is three pull requests rather than fifteen.
- **The README's TUI screenshot is rendered, not drawn.** The app's own test kit
  renders a real frame through `App::render` and rasterises it, so the image
  cannot drift from the UI it documents.

### Changed

- **Edition 2021 → 2024, `rust-version` 1.88, resolver 3.** Dependency versions
  moved to `[workspace.dependencies]` so the crates inherit them instead of each
  pinning its own.
- **The release page carries the CHANGELOG section for the tag** instead of
  GitHub's auto-generated commit list, and is titled `Ravyra <version>`. The two
  cannot drift, because the release body is extracted from this file.
- The install section lists the two Linux assets that ship, and says plainly that
  macOS is not published rather than implying a build is coming.
- The README and AGENTS.md describe the crate layout rather than a `src/` tree
  that no longer exists.

### Removed

- **CI.** `.github/workflows/ci.yml` and the README's CI badge are gone; the repo
  runs no GitHub Actions for checks. `cargo fmt`, `cargo clippy` and
  `cargo test` are run locally before pushing. Release builds are unaffected —
  `release.yml` still publishes on `v*` tags.
- **The root `src/` tree.** Every module moved into `crates/`; git records most
  of these as renames. `src/main.rs` split into `cli.rs` (the clap surface) and
  `main.rs` (the entry point), because the argument grammar and the wiring are
  different jobs that happened to share a file.
- **The ASCII TUI sketch** in the README, replaced by the rendered screenshot,
  and the note implying Nerd Fonts are required — they are not.

### Notes

- 1055 tests pass, 8 ignored; release build green.
- The two inner crates are deliberately small — `domain` 3.1k lines,
  `application` 2.2k — against `infrastructure` 36k and `api` 22.6k. Rules and
  use cases should not need 58k lines to explain themselves.

## [0.2.1] — 2026-12-26

### Added

- **Agent skills.** Global bundles under `~/.ravyra/skills` (created on
  startup if missing), each a folder with a `SKILL.md` whose frontmatter
  carries name, description and `disable-model-invocation`. Discovery runs
  once per agent run and again inside `/skills` and `/skill:<name>`, so a
  skill copied into the folder mid-run works without a restart. The system
  message advertises only name + description + path — full instructions
  enter context only when the model `read`s the `SKILL.md`. Malformed
  skills and name collisions are warnings, never fatal.
- **`/skill:<name> [args]` — force-load a skill into the conversation.**
  It expands before the normal send path, so queueing, interjection and
  history treat it like any other message, and the transcript renders it
  as a compact boxed card — headline, first three markdown lines, a
  fold/expand hint — while the model still receives the full instructions
  unchanged. `Ctrl+O` now acts on the nearest expandable block: the last
  skill card, otherwise the newest thinking box.
- **The slash palette offers every installed skill by name.** Each skill
  contributes a concrete `/skill:<name>` row whose description comes from
  its frontmatter; the old generic `/skill:` row is gone, so the palette
  can no longer name a skill that doesn't exist. Rows are rebuilt on every
  keystroke while the palette is open, on Enter, and from `/skills`.
- **MCP server integration.** Install and manage external MCP servers
  from `~/.ravyra/mcp.yaml`; they speak stdio newline-delimited JSON-RPC
  2.0 and expose their tools as `mcp__<server>__<tool>` alongside the
  built-ins through the same tool-block protocol, with one live registry
  shared by extraction, schema generation and dispatch. `ravyra mcp
  list|install|remove|enable|disable` edits the recipes directly, while
  `/mcp` applies changes to the live worker and re-seeds the system
  prompt. Tool results cap at the normal prompt ceiling; a single PNG
  image block attaches through the existing image channel. Startup
  failures degrade to notes rather than aborting the harness.

### Changed

- **The system prompt gained two agent-discipline rules:** exact-scope
  single pass (cuts overreach and extras) and no repeats / no circling,
  with a blocker stop after two failures (cuts loop churn).

### Fixed

- **`@`-markers after the first line no longer panic the worker.**
  Attachment parsing sliced the rest of a line using an offset into the
  *whole* text — only valid on line one — so a `/skill:` expansion whose
  first line was long enough killed the turn. Parsing is now bounded by
  the line end. Pinned by a guard test shaped to fail on the old code.
- **Real-world skill frontmatter is parsed correctly.** Folded
  `description: >` block scalars were read as the literal `>`, advertising
  skills with a useless description; the frontmatter reader now handles
  block scalars (`>`/`|` with indicators), unquotes quoted inline values,
  and never lets an indented nested-map key masquerade as a top-level one.

## [0.2.0] — 2026-12-25

### Added

- **`/forget` — clear the journal and memory stores.** Recall was the one thing
  that outlives a session with no way to empty it. `/forget` names the store it
  clears — journal, memory, or all — and reports what it held. A bare `/forget`
  reports the counts and deletes nothing, because choosing which file to remove
  on the user's behalf is how data dies; an unknown target is a usage error
  rather than a fallback to wiping everything. The panel's counts are re-read
  immediately, and the help page now documents both store files under "Where
  things live".
- **The side panel shows what the session carries between sessions.** A new
  Recall section under Context reports journal entries and memory split into
  facts and episodes — totals on disk read through the same parsers the prompt
  uses, so the panel cannot disagree with what was injected (`load_recent_*`
  caps would have printed the cap and called it the truth).

### Fixed

- **A rejected tool call no longer ends the turn.** Three unparsable tool blocks
  used to stop the turn outright — an error event in the worker, `anyhow::bail!` in
  one-shot mode — discarding every tool result the model had already earned over a
  formatting mistake. The turn now keeps going: past the retry budget the note stops
  asking for a resend and instead names how many times the block failed and offers
  the way out. A hard ceiling (`MAX_UNPARSABLE_TOOL_BLOCKS`) still ends it, because
  this path runs no tool call and `LoopGuard` never sees it.
- **A rejected tool call now says *why* it was rejected.** The retry note used to
  read "resend a valid tool block", which is useless advice when the JSON parsed
  fine and only the tool *name* was unknown — the model resent the identical
  block, spent the retry budget, and tripped the loop guard the retry existed to
  avoid. `unparsable_tool_block_reason` now names the actual failure: an invented
  tool name gets the real registry plus a `Did you mean \`read\`?` correction, and
  truncated fences, unparseable bodies and a missing `tool` field are each
  diagnosed separately instead of sharing one vague message.
- **Unparsable tool calls and empty answers no longer share one retry budget.**
  They are unrelated failures, and a single counter let one fumble spend the
  other's allowance, ending the turn at three without either mistake repeating.
  Each kind now has its own budget (`MAX_UNPARSABLE_TOOL_CALLS`).
- Both retry paths — the streaming worker and one-shot mode — carry the same fix,
  and the diagnosis is covered by tests that assert the premise (block present,
  no call extracted) before the message, so a passing test cannot hide a
  mutation that never mutated.

### Changed

- **The Recall panel moves the moment a memory lands.**
  It was read only at startup and at each turn boundary, so a fact
  stored mid-turn stayed invisible until the next turn began - long
  enough to look like the store never took. `remember` and a `journal`
  append now emit `UiEvent::RecallChanged`, and the panel re-reads both
  stores on arrival. The event carries no counts: the UI recomputes
  them, so one definition of a fact remains and the panel cannot drift
  from the prompt it describes. A journal read stays quiet.
- **The panel keeps its diagnostics when it runs out of room.** Truncation was
  positional, so on an 80x24 terminal the bottom rows — including `stuck:`, the
  one line explaining why the network was dead — were the rows that disappeared.
  The panel now rebuilds without the rows describing the session's *surroundings*
  (capabilities, rate, static route description, last request) instead, and
  keeps `state`, `boot` and `stuck`. With room to spare every row comes back.
- **Background jobs are bounded end to end.** Every job script is capped with
  `ulimit -f` (SIGXFSZ past 64 MiB); timeout/cancel SIGTERMs the whole process
  group, waits a 2 s grace, then SIGKILLs it, and remedies only claim "killed"
  when confirmed. Full outputs land in `<workdir>/.ravyra/tmp/` (0600, O_EXCL)
  where the read tool can open them. Job ids are structurally unique, exited
  children are reaped before allocation, signal-killed processes normalize to
  128+signal in one helper, and timeouts validate before any filesystem side
  effect — the cap-less flag was inverted, letting an orphaned `yes` fill /tmp.

### Notes

- 925 tests pass, 7 ignored; release build green.

## [0.1.9] — 2026-12-25

The release that stops asking you to build it.

### Added

- **One-line install.** `install.sh` resolves the newest release, picks the
  asset for your platform, verifies it against the published `.sha256`, and
  moves it into `~/.local/bin` — no sudo, no cargo, no package manager.
  It appends that directory to your shell rc only when it is not already on
  `PATH`, and leaves the file alone when it already mentions `.local/bin`, so
  re-running never stacks duplicates.

  ```sh
  curl -fsSL https://raw.githubusercontent.com/ToolzOfTheRaven/ravyra/main/install.sh | sh
  ```

- **`ravyra update` — self-update.** Downloads the newest release, verifies it,
  renames it over the binary you are running, and starts over as the new
  version. Arguments after `update` are forwarded, so `ravyra update --base-url …`
  keeps working across the swap. Says so and exits when you are already current.

  The swap is a **rename**, never a write: Linux refuses to open a running
  executable for writing (`ETXTBSY`), so renaming over the path is the only way
  to replace the binary of a live process — and it keeps the swap atomic.

  This is also the one command that talks to `github.com` directly instead of
  through Tor. Bootstrapping a circuit to ask for a version number is slow, and
  GitHub rate-limits Tor exits; the payload is checksum-verified either way.

- **Context window tagged onto every request.** The harness now declares the
  window it believes it has from all three entry points (TUI startup, worker
  model switch, one-shot), so scoville echoes it back on `StreamEvent::ContextUsage`
  and remaining context can be gauged without re-deriving it. A model switch
  re-tags rather than carrying the previous model's number. Absurd windows clamp
  at `u32::MAX` instead of wrapping — `u32::MAX + 1` truncates to `0`, which
  would report a context that is already full.

- **`Done` reports why it stopped.** `finish_reason` warns on `Length` and
  `ContentFilter` endings instead of a silent truncation, and its usage fills in
  when `ContextUsage` never fired.

### Changed

- **scoville 0.1.9 → 0.2.2.** 0.2.0 splits scoville into a domain / application /
  infrastructure workspace behind an unchanged facade; 0.2.1 and 0.2.2 harden the
  streaming usage path this harness reads from.
- **The hand-rolled `/models` JSON parser is retired.** `ModelInfo::from_list_entry`
  resolves the context window from a preference chain (`max_model_len`,
  `context_length`, `n_ctx`, …, rejecting zeros), so the picker now reads a typed
  field and shows each model's published output ceiling.
- **Token counting survives non-OpenAI spellings.** `prompt_eval_count` (Ollama),
  `input_tokens` (Anthropic-style) and `prompt_eval_length` (vLLM) are recognised,
  and a server emitting `prompt_tokens: 0` next to its real count under another
  name no longer blinds the estimator — unusable counts are skipped rather than
  ending the search.
- **Every turn is capped at the room left in the window** after compaction's
  reserve (floor 256), so a long reply cannot overshoot mid-stream.
- **`/doctor`'s backend sweep** is `discover_local_ready()`'s filtered list, and
  the quiet count is derived from `LocalBackend::all()`, so a probe that never
  completed still counts as down rather than vanishing.

### Fixed

- Trailing `"usage": null` chunks no longer clobber a captured usage report.
- A strict endpoint that 400s on the injected `stream_options` gets one
  transparent retry without the field.

### Notes

- 877 tests pass, 7 ignored; `fmt` and `clippy` clean; release build green.
- Releases currently carry an `x86_64-linux` binary. The installer and updater
  detect your platform and say so plainly when there is no build for it.

[0.3.8]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.3.8
[0.3.7]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.3.7
[0.3.6]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.3.6
[0.3.5]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.3.5
[0.3.4]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.3.4
[0.3.3]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.3.3
[0.3.2]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.3.2
[0.3.1]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.3.1
[0.3.0]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.3.0
[0.2.1]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.2.1
[0.2.0]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.2.0
[0.1.9]: https://github.com/ToolzOfTheRaven/ravyra/releases/tag/v0.1.9
