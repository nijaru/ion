# Ion development

## Architecture invariants

- **One sans-I/O engine (`ion-core`), one journal writer per Session.** Saved sessions use `SqliteJournal` in WAL mode. In-memory (`--no-session`) sessions use `MemJournal`. Commit accepted input, assistant output, tool intent, and observed outcomes before publishing them. Surface lost commit acknowledgments as `CommitUncertain`; never silently replay an unknown effect.
- **Strict one-way crate layering:** `ion-wire` → `ion-core` → `ion-runtime` → `ion-coding` / `ion-proto` / `ion-tui` → `ion-cli`. `ion-core` stays free of Tokio, OS shell, HTTP, and UI so `--no-default-features --target wasm32-unknown-unknown` always builds.
- **Separate custody from reading and display:** `SessionActor` owns the writer lease; detached `History` reads SQLite snapshots without retaining writer custody; `Observer` is disposable and never cancels work on drop.
- **Observable Pi usability, not ABI parity:** match stock Pi defaults and ergonomics across everyday coding workflows and provide a clean embedded Rust SDK; justify departures by concrete benefit or stronger custody.

## Code quality & anti-slop rules

- **Rob Pike naming:** short, idiomatic names in tight scopes (`i`, `n`, `tx`, `rx`, `buf`, `rev`, `seq`, `doc`, `out`, `err`, `cfg`, `cwd`); descriptive names only where scope is wide or exported. Never stutter module/type names (`session::Store`, not `session::SessionStoreManager`).
- **Comments only for *why*:** document non-obvious invariants, ordering constraints, or OS/terminal quirks. Never narrate what obvious code does.
- **Keep modules small and concrete:** soft ceiling ~400–600 LOC per file; split by ownership, never `util.rs` dumping grounds. Prefer concrete types and enums over premature generics or `dyn Trait`. Unreleased v0: replace obsolete APIs with their callers rather than adding shims.
- **Rust tests, not script sprawl:** verify custody with deterministic simulation over `TurnMachine`, and verify clients with fast Rust integration/loopback/PTY tests plus one minimal `scripts/smoke.sh`. No live model tests without maintainer approval.

## Workflow & checks

Follow [the Ion implementation skill](.agents/skills/ion-reference-implementation/SKILL.md) and read the active plan before choosing work.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo check --locked -p ion-core --no-default-features --target wasm32-unknown-unknown
```
