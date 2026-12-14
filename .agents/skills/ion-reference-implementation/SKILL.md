---
name: ion-reference-implementation
description: Use when selecting, changing, or assessing an Ion workflow or a runtime, Session, tool, terminal, or client contract, including on resume.
---

# Ion implementation procedure

## Choose the work

Start from the requested workflow and the [workspace map](../../../README.md#workspace). When choosing or resuming roadmap work, check the current phase and relevant design constraints in the maintainer's project notes if available. Use the active plan, not an older handoff or a completed worker queue. If scope is unclear, ask before selecting work. Parked work requires maintainer approval.

Before deciding user-visible behavior, compare the [pinned stock Pi source](https://github.com/earendil-works/pi/tree/b1f64e1284573870c024037c21149245307e1715/packages) and its closest behavioral test. Start in `coding-agent` for workflows, `tui` for editing and rendering, or `ai` for providers. In a local Pi checkout, use `git show b1f64e1284:packages/<path>` rather than assuming HEAD matches. Explain intentional differences and any verification gap.

Use specialist references for specific questions: fx for input-first rendering and disclosure, Codex for protocol and execution boundaries, Strands for Rust SDK ergonomics, Infinity or Pi Durable for hosted suspension.

## Preserve ownership

Fix invalid state where it originates. Preserve these distinctions in Rust types:

- Unsent draft → keyed admission → committed input.
- Provisional `LiveTail` vs. committed `Item`.
- Stop requested vs. work joined and settled.
- `Unknown` outcome vs. confirmed failure or non-dispatch.

Validate and bound external input at the owning boundary. Never hold a synchronous lock or SQLite transaction across network, process, or host I/O.

## Verify the affected boundary

Use [deterministic fault cuts](../../../crates/ion-core/tests/sim.rs) for custody and recovery, loopback HTTP for provider behavior, the [external crate probe](../../../crates/ion-runtime/tests/sdk_external.rs) for SDK usability, and [PTY tests](../../../crates/ion-cli/tests/cli/terminal.rs) for terminal behavior. Synchronize on observable events rather than sleeps.

For changes to incremental or cached state, test equivalence at the consumer, not just the final state. Compare outbound messages across retry and reopen, or streamed rows and source offsets against a fresh render at each cut. In PTY tests, use `until_visible` for a message that may span cursor moves; use raw bytes for terminal protocol assertions.

Follow the [project checks and live-test restrictions](../../../AGENTS.md#checks). Passing one slice does not establish phase completion. When a phase completes, update the active plan's status table if authorized; otherwise report the evidence to the maintainer.
