# Developing Ion

These instructions are for contributors to this repository. Ion’s built-in coding prompt lives in `crates/ion-harness/src/prompt.rs`.

Before changing or reviewing an agent workflow, terminal interaction, provider protocol, runtime, tool or SDK contract, follow the [implementation skill](.agents/skills/ion-reference-implementation/SKILL.md). The [workspace map](README.md#workspace) identifies the owning crate.

## Current boundaries

The [architecture proposal](docs/architecture.md) describes target behavior, not a requirement to retain today’s types or create new crates. Preserve the guarantees below during changes. When replacing an owner, migrate its callers and update these boundaries together.

- Keep application workflows in `ion`, workspace policy in `ion-harness`, and generic execution in `ion-agent`. `ion-tui` is independent of the model and session crates. Keep `TurnMachine` sans-I/O. Isolate native storage behind `ion-session`’s `sqlite` feature. Both `ion-session` and `ion-ai` must build for Wasm without default features.
- Only `SessionActor` holds the journal writer lease. Saved sessions use SQLite WAL; in-memory sessions use `MemJournal`. Commit accepted input, assistant output, tool intent and observed outcomes before publication. A lost commit acknowledgement is `CommitUncertain`, not permission to repeat an effect.
- Detached `SqliteHistory` reads snapshots without taking writer custody. Dropping an `Observer` must not cancel work. Requesting stop is not proof that work has settled.

## Changes

Design from the user workflow, not the current crate layout. Replace obsolete subsystems rather than preserving them alongside their successors. Keep a single owner for each mutable fact. Prefer concrete types, short local names and modules split by responsibility. Explain non-obvious ordering, OS or terminal constraints in comments. Preserve journal and replay semantics, including stored tool identities.

Use Rust regressions at the affected boundary. Before delivering code, run the [local checks](README.md#checks) against the [CI gates](.github/workflows/ci.yml). Live inference requires explicit maintainer approval. Never depend on a contributor’s credentials or personal settings for tests.
