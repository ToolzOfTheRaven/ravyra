# web tools — ethics & legality plan

Status of the 2026-12-30 audit of `internet` (`fetch` / `download`). This file is
a **live document**: the status column is updated as work lands, and a phase is
only `done` when `cargo fmt --check`, `clippy -D warnings` and `cargo test --all`
are green.

Audit method: live Tor fetches plus a full read of `tools/internet/*` and
`net.rs`. Every claim below is grep- or run-confirmed, not inferred.

## what is already good

Worth naming so it does not get regressed: bounds are checked by subtraction
(`saturating_sub`) everywhere, a hostile `ffffffffffffffff` chunk size is a clean
error rather than an allocator abort, the response head is capped *while
buffering* (`take(MAX_HEAD_BYTES+1)`), gzip is bounded by a shared multiplier,
markdown truncation respects char boundaries, downloads stream to a temp file and
rename atomically, and filename traversal is refused before the fetch spends
bandwidth. Policy is centralised in `net.rs` so the two transports cannot drift.

## phases

| # | phase | concern | status |
|---|-------|---------|--------|
| 1 | credential leak | `user:pass@` in a URL leaks to the transcript, side panel and error text, and never authenticates | **code done, not yet live** |
| 2 | untrusted-content fence | fetched page text enters context looking authoritative; a page can issue instructions | **code done, not yet live** |
| 3 | dead branch | unreachable `status >= 400` check in `download` | **done** |
| 4 | 429 handling | retrying a rate limit on a fresh circuit defeats the server's stated request | **done** |
| 5 | fingerprint rotation | fake Firefox/Chrome UAs rotated per host to avoid "reputation" | **done** |
| 6 | robots.txt | no support at all | **done** |
| 7 | rate limiting | no per-host throttle, no session budget | **done** |
| 8 | download provenance | no sha256 / origin record for files written to disk | **done** |

## phase 1 — credential leak

**Observed.** `fetch https://demo:secret123@example.com/` returned the password
verbatim in three places: the `content` markdown, the `url` field, and
`TorStatus.last_target`. The tool result is appended to the append-only JSONL
session transcript, so it persists with no way to retract it. `grep` for
`redact|sanitize_url` across all 166 files: zero hits.

**Second bug in the same line.** `write_request` puts only the `Host` header and
the target path on the wire. Userinfo is never sent, so credentials in a URL do
not authenticate — the URL only ever leaked.

**Fix.** Fail closed. Reject userinfo at both URL entry points (`parse_url` in
`internet/mod.rs`, `validate_url` in `internet/http.rs` — the latter also covers
a `Location` header that introduces credentials mid-redirect), redact before
echoing in error text, and redact in `note_request` so the side panel never holds
a secret even on the failure path.

**Known limitation, since closed.** Secrets in a *query string* (`?api_key=…`)
were echoed verbatim. That needed a policy decision about which parameter names
to redact, so it was left out of phase 1 rather than guessed at. The decision is
now made and implemented: `net::redact_url` redacts a fixed list of secret-bearing
names (`key`, `token`, `secret`, `password`, `auth`, `apikey`, `access_token`,
`api_key`, …) matched case- and separator-insensitively, keeps the *name* so a log
line still says what was withheld, and leaves ordinary parameters (`?q=rust`)
untouched — redacting a search term would make every echoed URL useless and teach
everyone to ignore the marker.

**Where the redactor is applied.** One entry point, every echo path: `note_request`
(side panel), `parse_url`'s refusal text, the `fetch` result's `content` and `url`,
`download`'s `final_url`, and `verdict_or_error`'s HTTP status messages. A
redactor that guarded only the entry point would still write the same secret to
disk through the error path, which is the one that gets echoed back into the
transcript.

**Eight more sites, found by auditing the module rather than the plan.** The
pass that closed phase 1 covered the *result* paths. Reading `http.rs` line by
line afterwards turned up eight messages that interpolated `{url}` straight into
an error string: both timeout messages, both redirect loops' `fetching {url}` and
`resolving redirect target … from {url}`, and both `URL {url} has no usable
port` contexts. Those are `.context()` chains, so they reach the transcript
through `{:#}` — the same leak, on a path the audit had not looked at. All eight
now go through one `redacted(&Url)` helper.

**And a guard that can actually fail.** None of those eight were reachable from a
unit test: they live inside a fetch that needs a live Tor client. So the rule is
asserted at source level instead — `no_message_in_this_module_interpolates_a_raw_url`
reads its own file with `include_str!` and fails on any `format!`/`bail!`/`anyhow!`
that interpolates `{url}`. Verified by reverting two of the fixes and watching it
name both offenders, then restoring it: a guard test that has not been seen red is
decoration.

**A trap worth writing down.** `parse_url`'s userinfo *test* must compare against
`redact_userinfo`, not `redact_url`: a URL whose query carries `?api_key=` is a
legitimate target, and redacting the query would make it differ from the input and
get refused as a credential. Two redactors, two jobs.

**Status: code done, tests green, NOT yet verified live.** `cargo fmt --check`,
`clippy -D warnings` and `cargo test --all` all pass (666 passed, 0 failed). But a
live `fetch https://demo:secret123@example.com/` **still echoed the password**,
because the running agent process is the pre-fix binary — editing sources and
running `cargo check` does not restart it. The unit tests exercise `parse_url`,
which is the tool's entry point, so the guard is covered; the end-to-end proof
needs a rebuild and a restart of the harness. Do not mark this phase live until
that fetch comes back clean.

**A test bug worth remembering.** The first version of the wire-level test
asserted `!err.contains("secret")` and failed — against the *error message's own
prose*, which explains that echoing credentials "would write the secret into the
session transcript". A leak check must test for the secret itself, never for a
common word. The test now uses a token that cannot occur in English.

## phase 2 — untrusted-content fence

**Observed.** Zero hits for `untrusted` in the tree. Page markdown is returned as
a plain tool result, indistinguishable from harness output. Combined with the
DISCLAIMER's "`bash` runs unsandboxed", a page can attempt to drive the shell.

**Fix.** Prepend a fence to every `fetch` result marking the payload as external
data, not instructions. The fence travels *with* the content rather than living in
the system prompt, so it survives compaction and quoting. It is applied after the
size cap so the cap cannot truncate it away.

## phases 4–7 — what shipped

Each of these changes behaviour **on purpose**, which is why they were held for a
decision rather than patched quietly. All four are now implemented; the decisions
are recorded here so the reasoning survives without the diff.

- **4 — 429.** Was `classify_status(429)` → `Endpoint` → `FailureKind::Exit` →
  retryable → `tor::isolated()` builds a new circuit and asks again. Now a 429 is
  its own `StatusVerdict::RateLimited`, classified `FailureKind::Target` and
  **not** retryable: the target was healthy enough to answer and asked us to slow
  down, so answering louder from a different address is circumvention. A 5xx stays
  `Exit` and retryable — a broken relay is genuinely not the site's fault, and
  losing that would cost every transient failure. The error text says we stopped
  and why, instead of just failing.
- **5 — fingerprints.** `FINGERPRINTS` cycling three browser UAs per host is gone,
  replaced by one `FINGERPRINT`: `ravyra/<version> (+<repo>)`. The old comment —
  "so one fingerprint doesn't accumulate reputation" — described bot-detection
  evasion, and it contradicted `download.rs`, which claimed to avoid impersonation
  theatre. A site that blocks an honest agent has made a decision about us; the
  remedy is to say so, and the repo URL makes a block actionable rather than
  mysterious. Pinned on the bytes that actually leave the process, not just on the
  constant: a duplex-pipe test asserts the request line, the `Host` header, exactly
  one `User-Agent` line, and the absence of Mozilla/Chrome/Firefox/Safari.
- **6 — robots.txt.** `robots.rs` parses `User-agent` groups, `Disallow`,
  `Allow` (longest match wins, and an `Allow` of equal length beats a `Disallow` —
  the tie-break that makes `Allow: /public/ok` inside `Disallow: /public/` work)
  and `Crawl-delay`; `etiquette.rs` fetches and caches per host with a 24 h TTL.
  Three verdicts, not two: `Parsed`, `Unrestricted` (no file, or nothing in it for
  us) and `Refused`. A **transport** failure is permissive, because one bad circuit
  must not disable the session and a 404 is not a restriction; a **401/403** is
  honoured as an explicit no, because guessing that it meant "only these paths"
  would be inventing permission. The override flag (`--ignore-robots` /
  `RAVYRA_IGNORE_ROBOTS`) is read by the gate and pinned by a test, so it is not a
  lie in the help text. The gate runs once per tool call, not per circuit attempt,
  so a retry does not pay the pace twice.
- **7 — rate limiting.** A per-host minimum interval (`MIN_HOST_INTERVAL`, 2 s)
  plus a session request budget (`SESSION_BUDGET`, 200). Tor exits are shared
  infrastructure, so hammering one target is antisocial to the whole network, not
  just to the site. `Crawl-delay` from robots.txt raises the per-host interval
  where the site asks for more.

**A test-isolation bug these introduced.** The budget, the pace table and the
robots cache are all process-wide, and `cargo test` runs tests in parallel threads
— so two etiquette tests calling `reset()` concurrently could zero the counter
mid-loop and fail an assertion about arithmetic that was actually correct. It
showed up as a failure in the full suite that passed in isolation. Fixed with the
same remedy the codebase already used for the Tor status singleton
(`STATUS_TEST_LOCK`): one mutex held for the whole test. Worth remembering as the
shape of "flaky test that only fails in CI".

## verification

Every phase ends with the loop from `CONTRIBUTING.md`, plus a live fetch to
confirm the change is real and not just compiled. Behaviour changes also update
`CHANGELOG.md` and, if the shape moved, `docs/architecture.md`.
