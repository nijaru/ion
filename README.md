# Ion

Ion is an unreleased v0 Rust agent engine and coding application. One sans-I/O turn engine with single-writer journals serves standalone terminal chat, headless CLI, stdio JSONL RPC / ACP, and an in-process Rust SDK.

## Workspace

`ion-wire` → `ion-core` → `ion-runtime` → `ion-coding` / `ion-proto` / `ion-tui` → `ion-cli`

- `crates/ion-wire` — provider-neutral messages, tool schemas, usage, and streaming wire adapters.
- `crates/ion-core` — sans-I/O `TurnMachine`, SQLite WAL `Journal` + `ArtifactStore`, detached `History`, context projection via `ContextConfig`, and semantic `Transcript`. Compiles natively and to `wasm32-unknown-unknown` (`--no-default-features`).
- `crates/ion-runtime` — Tokio driver, sole-writer `SessionActor`, disposable `Observer`, composable `RuntimeProfile` (tools, hooks, supervisor), and Tier-1/Tier-2 Rust SDK.
- `crates/ion-coding` — `read`, `write`, `edit`, `bash`, MCP discovery and activation, subagents, and opt-in Monty Code Mode (`--code-mode` in the CLI).
- `crates/ion-proto` — stdio JSONL RPC and ACP adapters over `Session` + `History` + `Observer`.
- `crates/ion-tui` — input-first terminal renderer with append-only inline scrollback and alternate-screen full history/fullscreen.
- `crates/ion-cli` — `ion` binary.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo check --locked -p ion-core --no-default-features --target wasm32-unknown-unknown
```

## License

MIT. See [LICENSE](LICENSE).
