---
name: ion-reference-implementation
description: Use when changing or reviewing Ion behavior, including terminal interactions, agent workflows, runtime, provider protocols, tools and SDK contracts. Skip unrelated housekeeping.
---

# Compare and verify an Ion workflow

## Before choosing a fix

1. Describe what the user is trying to finish. Reproduce the failure on the current build when possible. Trace the entry point through the [owning crates](../../../README.md#workspace), including other clients of the same decision.
2. Pick the closest reference: [Pi](https://github.com/earendil-works/pi) or [fx](https://github.com/vercel-labs/fx) for terminal interaction, [Codex](https://github.com/openai/codex) for client and session lifetimes, [Oppi](https://github.com/huggingface/oppi) or [Goose](https://github.com/block/goose) for tool and agent workflows. For wire behavior start with the provider’s contract. Compare a second approach when ownership or failure semantics differ.
3. Inspect the relevant implementation **and its tests** at the same revision. Check upstream HEAD with `git ls-remote <url> HEAD`; use the evaluated revision for benchmark claims. Trace one normal case and one interruption, refusal or boundary case. Identify who owns the state, when an effect can start and what the user sees afterward. Distinguish stock CLI behavior from extensions and SDK capabilities. If a reference is unavailable or has no analogue, say so and test the Ion contract directly.
4. Decide what to reuse and why Ion needs any difference. For example, restoring a cut buffer across a widget rebuild need not expose it in a different session. Prefer removing a competing decision over adding another flag. Check the [execution guarantees](../../../docs/architecture.md#one-place-decides-what-happens-next): a lost acknowledgement cannot authorize another effect. Never hold a synchronous lock or SQLite transaction across host I/O.

## Prove the result

Exercise the failing sequence and a neighboring case that must keep working. For a timing bug, control the order of events instead of adding a delay. Check actual effects independently of the model’s answer.

- **Terminal:** use the [PTY harness](../../../crates/ion/tests/cli/terminal.rs) with an isolated home and workspace. Check intermediate frames, not just the final screen. Try a second interaction while the first is pending, then return to the draft or reopen. Use the [terminal walkthrough](../../../docs/terminal-walkthrough.md) for exploratory qualification.
- **CLI and providers:** inspect the next request, files and saved results. Start with `cargo test --locked -p ion --test cli headless_sse_executes_coding_tools` for the coding loop.
- **Recovery:** use [simulated fault cuts](../../../crates/ion-session/tests/sim.rs). Compare the incremental view with a fresh projection after retry or reopen. Verify that stop, disconnect and settlement remain distinct.
- **Embedding:** exercise the [external SDK probe](../../../crates/ion-agent/tests/sdk_external.rs) rather than relying on crate-private helpers.

Scripted providers test mechanics, not model decisions. For an approved live test, use a disposable, contained workspace and give the goal rather than the solution.

Include the comparison in the user-facing result, not just a worker log: cite the reference revision and relevant path or test, the choice it informed, what you exercised in Ion and any untested gap. When delegating, ask for this evidence, check the cited behavior and rerun the critical case yourself. A test count alone is not workflow evidence.
