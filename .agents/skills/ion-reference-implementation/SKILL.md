---
name: ion-reference-implementation
description: Use when changing or reviewing an Ion agent workflow, terminal interaction, provider protocol, runtime, tool or SDK contract. Not for unrelated housekeeping.
---

# Implement and verify an Ion workflow

## Start with the user's task

Trace the entry point through the [owning crates](../../../README.md#workspace) to an observable outcome. Read the relevant tests and callers, including alternate clients that share the decision. Reproduce a defect on the existing build when possible. Distinguish the model's description of an action from the actual request, tool invocation and effect.

## Compare current implementations

Use the latest upstream [Pi](https://github.com/earendil-works/pi), [fx](https://github.com/vercel-labs/fx) and [Codex](https://github.com/openai/codex) for each comparison. Check `git ls-remote https://github.com/<owner>/<repo>.git HEAD` before relying on a local checkout. Read the relevant implementation and nearby tests. Past revisions document evidence, not compatibility targets.

Compare the same task across implementations. Start in Pi’s `packages/{coding-agent,tui,ai}` for workflows, editing and providers, fx’s `src` for tools, terminal behavior and gateway validation, and Codex’s `codex-rs` for Rust execution and streaming. Distinguish protocol-specific behavior from shared guarantees. Prefer stock usability over API parity; explain meaningful departures.

## Choose the scope before coding

For recurring failures, start from the workflow you would build today. Compare how the references own state, order effects and recover from refusal or cancellation. Trace those decisions through Ion’s clients and runtime. Identify what can be removed, then choose between a local change, substantial refactor and replacement. Keep existing machinery only where it earns its cost, including guarantees the references do not provide.

Deliver a complete improvement to that workflow. For example, test that queued input is dispatched once or returned to the user across admission, interruption and settlement, rather than adding a guard and a test per error variant. Use focused checks while iterating and run the full gates on the coherent change. Judge progress by the user-visible capability or failure class addressed.

## Simplify the owner

Identify what changes together. Derive display and declarations from the state that authorizes the operation. Keep unsent drafts, pending admissions and committed messages distinct. A provisional `LiveTail` is not a durable `Item`; an unknown effect is neither a failure nor a safe retry. Bound external input where it enters. Don't hold a synchronous lock or SQLite transaction over host I/O.

## Verify the result

Run the smallest relevant check first. Examples from the repository root:

- Real CLI with a scripted provider: `cargo test --locked -p ion --test cli headless_sse_executes_coding_tools`. Inspect the next outbound request and verify files and saved history independently.
- Terminal: `cargo test --locked -p ion --test cli interactive_skill_completion`. Use the [PTY harness](../../../crates/ion-cli/tests/cli/terminal.rs) with an isolated home and workspace. Wait for visible state, not sleeps. Inspect intermediate frames during streaming, resize and cancellation; use raw bytes for protocol assertions only.
- Custody and recovery: [simulated fault cuts](../../../crates/ion-core/tests/sim.rs). Embedding: [external SDK probe](../../../crates/ion-runtime/tests/sdk_external.rs). Compare incremental results with a fresh projection at the consumer, including after retry or reopen.

Scripted calls verify mechanics, not whether a model chooses the right tool. With approval, give a live model a task with an independently checkable outcome in a disposable, contained workspace. Don't supply the solution. Report what was tested, what failed and what remains unverified. Finish with the [workspace checks](../../../README.md#checks).
