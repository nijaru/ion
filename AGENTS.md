# Developing Ion

Before choosing a fix or reviewing behavior, follow the [workflow comparison and verification procedure](.agents/skills/ion-reference-implementation/SKILL.md). Compare the same user action and failure path in a relevant reference first. If delegating, pass on that requirement and verify the returned evidence. This applies to terminal, runtime, provider, tool and SDK behavior, not routine housekeeping.

Use the [workspace map](README.md#workspace) to find the owner. Ion’s own model-facing instructions live in [prompt.rs](crates/ion-harness/src/prompt.rs), not here.

## Current boundaries

Preserve the [execution guarantees](docs/architecture.md), not the current crate layout.

- Keep CLI wiring in `ion`, terminal workflows in `ion-ui`, protocol adapters in `ion-proto`, workspace policy in `ion-harness`, and generic execution in `ion-agent`. `ion-tui` is independent of the model and session crates. Keep `TurnMachine` sans-I/O. Isolate native storage behind `ion-session`’s `sqlite` feature. `ion-session`, `ion-ai` and `ion-agent` must build for Wasm without default features.
- Only `SessionActor` holds the journal writer lease. Saved sessions use SQLite WAL; in-memory sessions use `MemJournal`. Commit accepted input, assistant output, tool intent and observed outcomes before publication. A lost commit acknowledgement is `CommitUncertain`, not permission to repeat an effect.
- Detached `SqliteHistory` reads snapshots without taking writer custody. Dropping an `Observer` must not cancel work. Requesting stop is not proof that work has settled.

## Changes

Give each mutable fact one owner. When replacing a subsystem, migrate callers, remove the old path and update these boundaries together. Preserve journal and replay semantics, including stored tool identities. Prefer concrete types, short local names and modules split by responsibility. Explain non-obvious ordering, OS or terminal constraints in comments.

Use Rust regressions at the affected boundary. Before delivering code, run the [local checks](README.md#checks) against the [CI gates](.github/workflows/ci.yml). Automated tests must be offline and independent of personal settings and credentials. Live inference requires explicit maintainer approval.
