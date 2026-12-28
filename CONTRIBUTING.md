# contributing

thanks for wanting to poke at ravyra. she is a single-binary agent harness in
rust, and the bar for a change is "does this make the loop better", not "does
this add a feature".

## before you open a PR

the two halves of this program (agent worker, main/TUI task) never share state;
they talk over two `mpsc` channels and nothing else. if your change wants a
`Mutex` between them, you are solving the wrong problem — send an event instead,
and say so in the PR. find which half owns the behavior before you edit:
[docs/architecture.md](docs/architecture.md) has the diagram and the module map.

## the loop, locally

```sh
cargo fmt --all --check
cargo clippy --all --all-targets -- -D warnings   # there is no CI; match this bar by hand
cargo test --all                                  # inline unit tests
cargo run                                         # interactive TUI
cargo run -- "read src/main.rs and summarize it"  # one-shot
```

`rust-toolchain.toml` pins the toolchain, so `rustup` picks the right one by
itself. tests live inline in the module they cover; `#[tokio::test]` for async.
eight tests are `#[ignore]`d because they need a live inference server, a real
Tor bootstrap, or they render audio for a human to listen to — do not unignore
them to make a run look greener.

> **local sandbox note:** if `cargo test` dies with `SIGXFSZ` while linking, your
> shell has a hard `ulimit -f` file cap and the ~350MB debug binary cannot be
> written. it looks like a compiler crash but is not. use `cargo test --release`
> (links at ~29MB) or `cargo check --all --all-targets`, and run the suite on a
> host without the cap.

## adding a tool

this is the most common change and the one with the most rules. a tool is a
dispatch arm plus a contract, and the contract is the point:

1. **the model is the user.** write the description for a fast, literal-minded
   newcomer that reads every error verbatim and forgets nothing already in
   context.
2. **errors are prompts.** every failure states the violated invariant, the
   observed state, and the corrective action. recovery must take one step.
3. **guardrails before mutation.** the harness enforces read-before-write and
   match uniqueness — not the model's good intentions. ambiguity fails closed.
4. **successes carry their own evidence.** return the edited region, read the
   file back, so a verification re-read is never needed.
5. **bound your output.** every tool that can emit unbounded text truncates and
   names the offset to continue from.

those five are the load-bearing ones. every tool contract in the tree follows
the same shape; copy the nearest one rather than inventing a new error style.
the fan-out rules and the conditional tool families are in
[docs/architecture.md](docs/architecture.md#tool-protocol).

## pull requests

- one concern per PR. a refactor plus a feature is two PRs.
- no new runtime dependencies outside crates.io without a discussion first —
  "one static binary, no cloud" is the whole pitch.
- keep the voice. user-facing strings, tool descriptions and docs are written in
  ravyra's register; a PR that flattens them into corporate prose will get
  reverted, and that is not personal.
- docs count as work. if you change behavior, update the README, the CHANGELOG
  and — if the shape of the program moved — [docs/architecture.md](docs/architecture.md)
  in the same PR.

## reporting bugs

use the issue templates. for anything that is "how do I…" rather than "this is
wrong", Discussions is the better home — it does not expire in a backlog.

## license

by contributing you agree that your contribution is licensed under the MIT
license that covers this repository.
