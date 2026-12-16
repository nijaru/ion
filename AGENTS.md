# Developing Ion

These instructions are for contributors to this repository. Ion’s built-in coding prompt lives in `crates/ion-coding/src/prompt.rs`.

Before changing or reviewing an agent workflow, terminal interaction, provider protocol, runtime, tool or SDK contract, follow the [implementation skill](.agents/skills/ion-reference-implementation/SKILL.md). The [workspace map](README.md#workspace) identifies the owning crate.

## Boundaries

- Keep one sans-I/O turn engine. Dependencies flow from clients to runtime to core to wire. Keep Tokio, OS operations, network clients and UI out of `ion-core`; it must build for wasm without default features.
- Only `SessionActor` holds the journal writer lease. Saved sessions use SQLite WAL; in-memory sessions use `MemJournal`. Commit accepted input, assistant output, tool intent and observed outcomes before publication. A lost commit acknowledgement is `CommitUncertain`, not permission to repeat an effect.
- Detached `History` reads snapshots without taking writer custody. Dropping an `Observer` must not cancel work. Requesting stop is not proof that work has settled.

## Changes

When failures recur across a workflow, reconsider the subsystem before patching another path. Preserve observable guarantees, not the existing internal design. Keep a single owner for each mutable fact. Prefer concrete types, short local names and modules split by responsibility. Explain non-obvious ordering, OS or terminal constraints in comments. Replace obsolete internal APIs with their callers rather than adding compatibility layers; preserve journal and replay semantics.

Use Rust regressions at the affected boundary. Run the [local checks](README.md#checks) and verify the [CI gates](.github/workflows/ci.yml) before delivery. Live inference requires explicit maintainer approval. Never depend on a contributor’s credentials or personal settings for tests.
