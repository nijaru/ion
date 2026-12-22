---
name: ion-reference-implementation
description: Use when changing or reviewing an Ion agent workflow, terminal interaction, provider protocol, runtime, tool or SDK contract. Not for unrelated housekeeping.
---

# Implement and verify an Ion workflow

Start with what the user needs to finish. Trace the entry point through the [owning crates](../../../README.md#workspace), including other clients that share the decision. For a defect, reproduce it on the current build when possible.

## Choose the design

Choose comparisons by the workflow or failure you need to understand. [Pi](https://github.com/earendil-works/pi), [fx](https://github.com/vercel-labs/fx), [Oppi](https://github.com/huggingface/oppi), [Codex](https://github.com/openai/codex) and [Goose](https://github.com/block/goose) are complete agents. Follow the same case across relevant implementations, from user input through execution to the visible result. Distinguish what ships in the terminal from what a separate SDK or host provides.

Check `git ls-remote https://github.com/<owner>/<repo>.git HEAD` and inspect matching source and tests. For benchmark claims use the evaluated revision and settings instead. Rankings don't isolate mechanisms.

For new workflows or recurring failures, trace a difficult case through the application, session and agent loop. Who decides, when do effects start, and what survives refusal or cancellation? Sketch a solution without Ion’s existing APIs before choosing what to reuse. A new abstraction should remove a decision from its callers.

For execution changes, trace the [same operation](../../../docs/architecture.md#one-place-decides-what-happens-next) through normal completion and a lost acknowledgement. Identify what the model sees, what the user can inspect and what a fresh owner can safely do. A client disconnect, a stop request and observed termination are different events.

Derive display and declarations from the state that authorizes the operation. Bound external input at entry. Don't hold a synchronous lock or SQLite transaction across host I/O.

## Verify the outcome

Check what actually ran, independently of the assistant’s account. Choose the relevant boundary:

- CLI: `cargo test --locked -p ion --test cli headless_sse_executes_coding_tools`. Inspect the next request, files and saved results.
- Terminal: use the [PTY harness](../../../crates/ion/tests/cli/terminal.rs) with an isolated home and workspace. Wait for visible state, not sleeps. Check intermediate frames as well as the settled view. Reserve raw byte assertions for protocol behavior.
- Recovery: [simulated fault cuts](../../../crates/ion-session/tests/sim.rs). Compare incremental results with a fresh projection after retry or reopen.
- Embedding: [external SDK probe](../../../crates/ion-agent/tests/sdk_external.rs).

Scripted providers test mechanics, not model decisions. Only with explicit maintainer approval, test those decisions in a disposable, contained workspace. Give the goal, not the solution, and check the result independently.
