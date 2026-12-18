---
name: ion-reference-implementation
description: Use when changing or reviewing an Ion agent workflow, terminal interaction, provider protocol, runtime, tool or SDK contract. Not for unrelated housekeeping.
---

# Implement and verify an Ion workflow

Start with what the user needs to finish. Trace the entry point through the [owning crates](../../../README.md#workspace), including other clients that share the decision. For a defect, reproduce it on the current build when possible.

## Choose the design

Choose references by the decision. Compare [Pi](https://github.com/earendil-works/pi) and [fx](https://github.com/vercel-labs/fx) for everyday coding and terminal workflows, [Oppi](https://github.com/huggingface/oppi) against Pi for model-visible instructions and results, and [Codex](https://github.com/openai/codex) for Rust scheduling and client lifetimes. For execution inside different hosts, distinguish Pi’s `packages/durable` and fx’s `sdk` from their ordinary CLIs. Check `git ls-remote https://github.com/<owner>/<repo>.git HEAD` and read the matching source and nearby tests. When explaining benchmark results, use the evaluated revision and settings instead. A ranking alone doesn't identify which mechanism helped.

For a new workflow or recurring failures, design the whole interaction before choosing a patch boundary. Trace one difficult case through the references: who owns each decision, when effects happen, and what survives refusal or cancellation? Look for machinery they avoid and identify any guarantee they give up. A difference alone isn't a defect.

Sketch what you'd build today without Ion's internal APIs. Trace the application, session and agent loop together before fixing a client boundary. Judge a new abstraction by which decisions callers no longer make. Compare that design with the current path. Keep working mechanisms that fit; replace the subsystem outright when its assumptions cause recurring failures. Migrate callers and remove the superseded path together. Preserve behavioral regressions and recovery guarantees, not tests of obsolete internals. Preserve Ion’s guarantees even where the references differ.

For execution changes, trace the [same operation](../../../docs/architecture.md#one-place-decides-what-happens-next) through normal completion and a lost acknowledgement. Identify what the model sees, what the user can inspect and what a fresh owner can safely do. A client disconnect, a stop request and observed termination are different events.

Derive display and declarations from the state that authorizes the operation. Bound external input at entry. Don't hold a synchronous lock or SQLite transaction across host I/O.

## Verify the outcome

Check what actually ran, independently of the assistant’s account. Choose the relevant boundary:

- CLI: `cargo test --locked -p ion --test cli headless_sse_executes_coding_tools`. Inspect the next request, files and saved results.
- Terminal: use the [PTY harness](../../../crates/ion/tests/cli/terminal.rs) with an isolated home and workspace. Wait for visible state, not sleeps. Check intermediate frames as well as the settled view. Reserve raw byte assertions for protocol behavior.
- Recovery: [simulated fault cuts](../../../crates/ion-session/tests/sim.rs). Compare incremental results with a fresh projection after retry or reopen.
- Embedding: [external SDK probe](../../../crates/ion-agent/tests/sdk_external.rs).

Scripted providers test mechanics, not model decisions. Only with explicit maintainer approval, test those decisions in a disposable, contained workspace. Give the goal, not the solution, and check the result independently.
