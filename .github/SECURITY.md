# Security policy

## Scope

Ravyra is a **local single-user harness**. It runs shell commands unsandboxed and
writes to your disk under `~/.ravyra/` and your working directory. That is the
designed behaviour, not a vulnerability — see
[DISCLAIMER.md](https://github.com/ToolzOfTheRaven/ravyra/blob/main/DISCLAIMER.md).

<!-- Absolute URL on purpose. The /security/policy renderer resolves relative
     links without a branch ref, so ../DISCLAIMER.md renders as
     /blob/DISCLAIMER.md and 404s. Do not shorten this back to a relative path. -->

Please **do** report:

- A guardrail that fails open: `write`/`edit` overwriting an unread file, an
  ambiguous `edit` match resolving instead of failing closed, or a path escaping
  the working directory.
- Cancellation that does not cancel: a tool that still runs after `Esc` sets the
  flag.
- A secret leaking into a session transcript, log, or remembered fact.
- Dependency or build-pipeline compromise.

Please **do not** report:

- "The model ran a destructive command I approved." The harness reports what the
  model asked for; approval is the user's.
- "`bash` can reach the network." The network policy is documented as policy, not
  a sandbox.

## Response

This is a side project maintained in evenings. Expect an acknowledgement within a
week and no fixed SLA. For anything urgent, open a public issue marked
`security` once we have agreed on disclosure timing.
