---
name: ion-reference-implementation
description: Use when selecting, changing, or assessing an Ion workflow or runtime, Session, tool, terminal, or client contract, including on resume.
---

# Ion behavior changes

## Select the work

- On fresh start, resume, or compaction, read the top of the active plan and
  the relevant accepted design. Use the current workflow status and next
  action, not a historical handoff or the newest completed slice. If evidence
  is missing, establish it before choosing a fix or claiming completion.
- Open the pinned stock Pi implementation and test for the equivalent
  workflow before choosing behavior. Source and tests are normally enough.
  Run the reference build only for an open question such as rendering or
  interaction timing. Record the revision, paths, observation, and any
  justified departure in the plan. Mark unavailable evidence as unverified.
  Match Pi's user and model conventions by default, not its ABI.
- Use other references only for named questions: fx for terminal behavior
  and built-binary checks, Codex for automation contracts, Strands for external
  Rust caller ergonomics, Pi Durable or Infinity for hosted waits. Review a
  material workflow or public contract change from the caller's point of view
  before implementing it. Don't change architecture to match a reference.
- Select the largest demonstrated everyday blocker, with custody and authority
  failures first. Name the entry point and independent result that will prove
  it fixed. Repair it at the shared owner rather than patching each client.

## During implementation

- Deliver the selected workflow improvement, not a feature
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
- Before handoff, update the plan's workflow status and next action. Record
  what changed, what the built Ion verified, and what was actually compared
  against the reference, with exact revisions. If the observed failure was
  deterministic, keep a focused regression test where it adds coverage.
- A scripted provider verifies harness mechanics, not unscripted coding.
  When an unresolved difference calls for a model-driven comparison, use
  equivalent inputs and the same approved route and effort where possible.
  Inspect what reached the model before blaming the harness or the model.
  Don't run live without approval. Don't infer product completion from a
  patch or one task; use the accepted criteria and keep unverified claims open.
- After a few related fixes, reassess the whole ordinary workflow and reorder
  the remaining work. Don't require a leaderboard, ABI clone, or adoption trial.
- For a new or widened runtime dependency, explain why it's needed and review
  the resolved feature and lockfile diff on the affected hosts. Keep native,
  hosted, and test dependencies in their respective paths. Never pull in a
  second agent engine to add a client or host.
