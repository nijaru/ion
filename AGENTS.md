# Developing Ion

Ion is a local-first coding agent. Find the owner in the [workspace map](README.md#workspace). This file guides contributors. Model-facing rules belong in the [harness prompt](crates/ion-harness/src/prompt.rs) or tool declarations.

## Choose the work

- **Explanation, review or plan:** stay read-only unless asked to implement. Trace the actual entry point and callers. Distinguish observed behavior, design intent and proposals.
- **Features, fixes, refactors and behavioral reviews:** compare the workflow below before choosing a design. Trace the user action through every affected client.
- **Docs, catalog, build or CI only:** check the authoritative source, examples and affected commands. Skip unrelated agent comparisons. Use the [catalog refresh procedure](docs/model-catalog.md#updating-the-snapshot) for generated metadata and keep [CI](.github/workflows/ci.yml) and local checks aligned.

## Compare the workflow

Reproduce a defect on the current build when possible. Compare the same action and a failure case in the closest reference: [Pi](https://github.com/earendil-works/pi) or [fx](https://github.com/vercel-labs/fx) for terminal flows, [Codex](https://github.com/openai/codex) for session lifetimes, [Oppi](https://github.com/huggingface/oppi) or [Goose](https://github.com/block/goose) for tools. Start with the provider’s contract for wire behavior.

Check upstream HEAD (`git ls-remote <url> HEAD`) and inspect source and tests at the same revision. For benchmark claims use the evaluated revision. Trace who owns the state, when an effect starts and what survives interruption. Distinguish the stock CLI from extensions and SDK capabilities. Compare a second approach if the ownership models differ. If no analogue is available, say so and test Ion’s contract directly.

When delegating, require the reference revision, path or test and the decision it informs. Verify the evidence and rerun the critical case yourself. Include the comparison, any intentional difference and untested gaps in the user-facing result.

## Preserve the [execution guarantees](docs/architecture.md)

- Give each mutable fact one owner. When replacing a subsystem, migrate callers and remove the old path. Preserve journal and replay semantics, including tool identities. Explain non-obvious ordering, OS and terminal constraints in comments.
- Only `SessionActor` holds the journal writer lease. Commit accepted input, assistant output, tool intent and observed results before publication. `CommitUncertain` is not permission to repeat an effect. Never hold a synchronous lock or SQLite transaction across host I/O.
- Detached history reads and observers do not own execution. Disconnect is not cancellation; a stop request is not settlement.
- Keep `TurnMachine` sans-I/O, SQLite feature-gated and `ion-tui` independent of model and session crates. Preserve no-default Wasm builds of `ion-session`, `ion-ai` and `ion-agent`.

## Verify at the affected boundary

Add a Rust regression for the failing sequence and check a neighboring case that must keep working. Control event order rather than adding sleeps.

- **Terminal:** use the [PTY harness](crates/ion/tests/cli/terminal.rs). Assert visible state on rendered frames, not raw diffs. Reserve byte checks for wire protocols. Type during work, then return to the draft or reopen. Use the [walkthrough](docs/terminal-walkthrough.md) for exploratory runs.
- **CLI, tools and providers:** compare the [next request](crates/ion/tests/cli/loopback.rs), journal and actual files. The model’s answer is not execution evidence.
- **Recovery and SDK:** compare [fault cuts and replay](crates/ion-session/tests/sim.rs) with a fresh projection. Check the [external SDK caller](crates/ion-agent/tests/sdk_external.rs) for public API changes.

Run `bash scripts/check.sh` and `cargo audit --file Cargo.lock` before delivering code ([prerequisites](README.md#checks)). Tests must run offline without personal settings or credentials. Live inference requires explicit maintainer approval and a contained, disposable workspace. Report what actually ran; a passing suite does not qualify untested workflows.
