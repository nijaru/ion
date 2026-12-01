---
name: ion-reference-implementation
description: Use when designing, changing, or reviewing an Ion coding workflow or runtime, Session, tool, terminal, or client protocol contract.
---

# Ion behavior changes

## Before editing

- Read the active slice and the relevant accepted design, when available. Name
  the user-visible failure or invariant, the owning boundary, and what the
  slice will replace. If the change departs from the accepted design, settle
  the new contract and its trade-off before editing. Do not turn a design
  review into an unrequested eval or parity sweep.
- For a behavior comparison, inspect the relevant reference implementation and
  tests at an exact commit or release source revision. Start with stock Pi for
  coding interaction, Pi Durable for hosted recovery, and fx for transcript
  presentation. Use Codex or another reference for a named question. Do not
  infer behavior from a README, an old agent summary, or a different edition.
- Record the reference revision and relevant path or test in the work record.
  State what Ion should match or why it should differ. If no reference applies,
  say what Ion contract decides the change. If source is unavailable, mark the
  comparison unverified; do not claim parity.

## During implementation

- Pick fixes from actual coding friction or correctness problems, not missing
  upstream features.
- Trace the affected clients to the owner of the fact or effect. A queued
  input is not a durable acceptance, provisional output is not history, and a
  stop request is not joined completion. Preserve these distinctions through
  errors, cancellation, and reopen.
- Validate and bound external input at the owning boundary. Carry accepted
  state in concrete Rust types. Don't use a panic or success-like default for
  malformed input, storage failure, or an uncertain effect.
- When changing an async boundary, check what drop or cancellation means before
  dispatch, during work, and after commit before acknowledgment. Retain task
  custody through join; don't hold a synchronous guard or transaction across
  external I/O. Keep native files, runtime-specific timers, and protocols out
  of shared decisions.
- Verify the real entry point against the relevant independent result:
  transmitted request, filesystem effect, committed Session fact, or terminal
  behavior. Prefer observable synchronization over timing sleeps. For native
  interaction, exercise the built client in a terminal.
- Before handoff, update the active slice with the decision and any unfinished
  verification. Keep source inspection, offline tests, live provider checks,
  and sustained use distinct. Do not claim a milestone or parity based on a
  narrower check.
- For a new or widened runtime dependency, explain why it's needed and review
  the resolved feature and lockfile diff on the affected hosts. Keep native,
  hosted, and test dependencies in their respective paths. Never pull in a
  second agent engine to add a client or host.
