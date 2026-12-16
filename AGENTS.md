# Developing Ion

These instructions are for contributors to this repository. Ion’s built-in coding prompt lives in `crates/ion-coding/src/prompt.rs`.

Before changing or reviewing an agent workflow, terminal interaction, provider protocol, runtime, tool or SDK contract, follow the [implementation skill](.agents/skills/ion-reference-implementation/SKILL.md). The [workspace map](README.md#workspace) identifies the owning crate.

## Boundaries

- Dependencies flow from clients to runtime to core to wire. Keep `TurnMachine` sans-I/O. Isolate native storage behind `ion-core`’s `sqlite` feature. The crate must build for Wasm without default features; keep Tokio, network clients and UI out.
- Only `SessionActor` holds the journal writer lease. Saved sessions use SQLite WAL; in-memory sessions use `MemJournal`. Commit accepted input, assistant output, tool intent and observed outcomes before publication. A lost commit acknowledgement is `CommitUncertain`, not permission to repeat an effect.
- Detached `SqliteHistory` reads snapshots without taking writer custody. Dropping an `Observer` must not cancel work. Requesting stop is not proof that work has settled.

## Changes

Keep a single owner for each mutable fact. Prefer concrete types, short local names and modules split by responsibility. Explain non-obvious ordering, OS or terminal constraints in comments. Replace obsolete internal APIs with their callers rather than adding compatibility layers; preserve journal and replay semantics.

Use Rust regressions at the affected boundary. Before delivering code, run the [local checks](README.md#checks) against the [CI gates](.github/workflows/ci.yml). Live inference requires explicit maintainer approval. Never depend on a contributor’s credentials or personal settings for tests.
