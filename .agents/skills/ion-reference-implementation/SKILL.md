---
name: ion-reference-implementation
description: Use when changing or reviewing an Ion agent workflow, terminal interaction, runtime, tool or SDK contract. Not for unrelated housekeeping.
---

# Implement and verify an Ion workflow

## Start with the user's task

Trace the entry point through the [owning crates](../../../README.md#workspace) to an observable outcome. Read the relevant tests and callers, including alternate clients that share the decision. Reproduce a defect on the existing build when possible. Distinguish the model's description of an action from the actual request, tool invocation and effect.

Compare the matching [stock Pi implementation and nearest test](https://github.com/earendil-works/pi/tree/b1f64e1284573870c024037c21149245307e1715/packages). Use `git show b1f64e1284:packages/<path>` in a Pi checkout. Start with `coding-agent` for workflows, `tui` for editing or `ai` for provider behavior. Consult [fx](https://github.com/vercel-labs/fx/tree/main/src) for coding tools, input and terminal presentation; use [Codex](https://github.com/openai/codex/tree/main/codex-rs) for Rust execution, streaming or protocol boundaries when relevant. Record revisions for comparisons. Compare equivalent tasks, not similarly named features. Prefer stock usability over API parity; explain meaningful departures.

## Simplify the owner

Identify what changes together. Derive display and declarations from the state that authorizes the operation. Keep unsent drafts, pending admissions and committed messages distinct. A provisional `LiveTail` is not a durable `Item`; an unknown effect is neither a failure nor a safe retry. Bound external input where it enters. Don't hold a synchronous lock or SQLite transaction over host I/O.

## Verify the result

Run the smallest relevant check first. Examples from the repository root:

- Real CLI with a scripted provider: `cargo test --locked -p ion --test cli headless_sse_executes_coding_tools`. Inspect the next outbound request and verify files and saved history independently.
- Terminal: `cargo test --locked -p ion --test cli interactive_skill_completion`. Use the [PTY harness](../../../crates/ion-cli/tests/cli/terminal.rs) with an isolated home and workspace. Wait for visible state, not sleeps. Inspect intermediate frames during streaming, resize and cancellation; use raw bytes for protocol assertions only.
- Custody and recovery: [simulated fault cuts](../../../crates/ion-core/tests/sim.rs). Embedding: [external SDK probe](../../../crates/ion-runtime/tests/sdk_external.rs). Compare incremental results with a fresh projection at the consumer, including after retry or reopen.

Scripted calls verify mechanics, not whether a model chooses the right tool. With approval, give a live model a task with an independently checkable outcome in a disposable, contained workspace. Don't supply the solution. Report what was tested, what failed and what remains unverified. Finish with the [workspace checks](../../../README.md#checks).
