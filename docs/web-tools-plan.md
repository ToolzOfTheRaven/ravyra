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
| 3 | dead branch | unreachable `status >= 400` check in `download` | **planned** |
| 4 | 429 handling | retrying a rate limit on a fresh circuit defeats the server's stated request | **needs decision** |
| 5 | fingerprint rotation | fake Firefox/Chrome UAs rotated per host to avoid "reputation" | **needs decision** |
| 6 | robots.txt | no support at all | **needs decision** |
| 7 | rate limiting | no per-host throttle, no session budget | **needs decision** |
| 8 | download provenance | no sha256 / origin record for files written to disk | **planned** |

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

**Known limitation, not fixed here.** Secrets in a *query string*
(`?api_key=…`) are still echoed. That needs a policy decision about which
parameter names to redact, so it is left out of this phase rather than guessed at.

**Status: code done, tests green, NOT yet verified live.** `cargo fmt --check`,
`clippy -D warnings` and `cargo test --all` all pass (631 passed, 0 failed). But a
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

## phases 4–7 — decisions needed

These change behaviour **on purpose**, so they are not implemented unilaterally.
Each needs a yes/no:

- **4 — 429.** Today `classify_status(429)` → `Endpoint` → `FailureKind::Exit` →
  retryable → `tor::isolated()` builds a new circuit and asks again. A test pins
  this (`only_broken_or_rate_limiting_exits_blame_the_exit`). Proposal: treat 429
  as `Target` and stop, so a server's "slow down" is respected.
- **5 — fingerprints.** `FINGERPRINTS` cycles three browser UAs per host, with the
  comment "so one fingerprint doesn't accumulate reputation". That is
  bot-detection evasion, and it contradicts `download.rs`, which claims to avoid
  "impersonation theater". Proposal: one honest UA
  (`ravyra/<version> +<repo>`) and accept being blocked.
- **6 — robots.txt.** Proposal: fetch and cache per host, honour `Disallow`, with
  an explicit override flag that only the user controls.
- **7 — rate limiting.** Proposal: a per-host minimum interval plus a session
  request budget. Tor exits are shared infrastructure, so hammering one target is
  antisocial to the whole network, not just to the site.

## verification

Every phase ends with the loop from `CONTRIBUTING.md`, plus a live fetch to
confirm the change is real and not just compiled. Behaviour changes also update
`CHANGELOG.md` and, if the shape moved, `docs/architecture.md`.
