#!/usr/bin/env bash
# Shared by contributors and the Linux CI job. Audit runs separately on a schedule.
set -euo pipefail
cd "$(dirname "$0")/.."

run() {
    printf '\n> %s\n' "$*"
    "$@"
}

run cargo fmt --all -- --check
run cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
run cargo test --locked --workspace
run cargo test --locked --workspace --all-features
run cargo test --locked -p ion-tui
run cargo test --locked -p ion-session --no-default-features
run cargo test --locked -p ion-ai --no-default-features
for crate in ion-session ion-ai ion-agent; do
    run cargo check --locked -p "$crate" --no-default-features --target wasm32-unknown-unknown
done
CARGO_TARGET_WASM32_WASIP1_RUNNER="node $PWD/scripts/wasi-test.mjs" \
    run cargo test --locked -p ion-agent --lib --no-default-features --target wasm32-wasip1
CI=1 run bash scripts/smoke.sh
