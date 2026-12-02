---
name: ion-reference-implementation
description: Use when designing, changing, or reviewing an Ion coding workflow or runtime, Session, tool, terminal, or client protocol contract.
---

# Ion behavior changes

## Before editing

- Read the current milestone in the active plan and the relevant design. Name
  the ordinary task that should work when the milestone is done, what blocks
  it now, and which boundary owns the fix. If the design is wrong, update it
  before editing. Don't substitute an isolated check for a milestone.
- Read stock Pi's implementation and tests at a pinned revision for the
  equivalent workflow. Match user and model conventions, including tool names,
  unless a concrete benefit is worth the switching cost. Existing Ion behavior
  is not itself a reason. Fix an unjustified mismatch at its owner instead of
  teaching users a workaround. Keep Ion's implementation idiomatic Rust.
- Use other references for named problems: e.g. fx for transcript presentation,
  Pi Durable or Infinity for external waits, Strands for embedding, and AX for
  runtime enforcement. Record the reference path, revision, and any justified
  departure in the active plan. If source is unavailable, mark the comparison
  unverified.

## During implementation

- Deliver the end-to-end capability in the active milestone, not a feature
  checklist. Fix known mismatches and correctness gaps as part of that
  workflow; don't require a live repro for a difference already clear in
  source. Preserve original evidence and enforce authority during upgrades.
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
- Before handoff, update the existing plan with what a user can now do, what
  blocked or remained unfinished, the verified revision, and the next ordered
  step. Tests verify the behavior; passing a test is not itself parity. Keep
  source inspection, offline tests, live checks, and sustained use distinct.
- For a new or widened runtime dependency, explain why it's needed and review
  the resolved feature and lockfile diff on the affected hosts. Keep native,
  hosted, and test dependencies in their respective paths. Never pull in a
  second agent engine to add a client or host.
