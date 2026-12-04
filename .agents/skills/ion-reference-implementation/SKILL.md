---
name: ion-reference-implementation
description: Use when selecting, changing, or assessing an Ion workflow or runtime, Session, tool, terminal, or client contract, including on resume.
---

# Ion implementation procedure

## Select the work

- On start, resume, or compaction, read `~/github/nijaru/knowledge/projects/ion/design.md` and `implementation-plan.md`. Work strictly on the active phase; do not widen scope to parked modules without maintainer approval.
- Before choosing user-visible behavior, inspect the pinned stock Pi source/tests (`b1f64e1284` in `~/github/earendil-works/pi`). Use other references only for named questions: `fx` for input-first terminal rendering and disclosure, `Codex` for protocol/execution/sandbox boundaries, `Strands` for Rust SDK ergonomics, `Infinity` / `Pi Durable` for hosted suspension.
- Fix invalid state at the owning boundary rather than adding client-side guards or reconciliation layers.

## During implementation

- Preserve custody distinctions in concrete Rust types: unsent draft vs. keyed admission vs. committed input; provisional `LiveTail` vs. committed `Item`; stop request vs. joined settlement; `Unknown` effect vs. failed/not-sent effect.
- Validate and bound external input at the owning boundary. Never hold a synchronous lock or SQLite transaction across network, process, or host I/O.
- Keep files under ~400–600 LOC, use Rob Pike scoped naming, write comments only for non-obvious *why*, and delete dead code/callers immediately (zero shims).
- Verify at the real boundary: deterministic `TurnMachine` fault-cut simulation for custody/recovery, loopback HTTP for wire/runtime, external Cargo crate for Rust SDK, and Rust PTY tests for terminal behavior. Prefer observable synchronization over timing sleeps.
- Do not run live model requests without maintainer approval. Green CI or a single slice is progress, not product completion.
- Update the phase status table in `implementation-plan.md` when a phase completes. Keep it compact—no changelog walls.
