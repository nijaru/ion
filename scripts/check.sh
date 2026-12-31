#!/usr/bin/env bash
# Default to full qualification. Pushes and PRs use the shorter offline gate.
set -euo pipefail
cd "$(dirname "$0")/.."

run() {
    printf '\n> %s\n' "$*"
    "$@"
}

case ${1:-full} in
    quick|full) mode=${1:-full} ;;
    *) echo "usage: $0 [quick|full]" >&2; exit 2 ;;
esac

run cargo fmt --all -- --check
run cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
if [[ $mode == quick ]]; then
    # Omit real-terminal processes, not the deterministic UI and rendering tests.
    run cargo test --locked --workspace --all-features --exclude ion-ui -- --skip loopback::terminal::
    ui=(--lib)
    for path in crates/ion-ui/tests/*.rs; do
        name=${path##*/}
        case $name in
            pty.rs|terminal.rs) continue ;;
        esac
        ui+=(--test "${name%.rs}")
    done
    run cargo test --locked -p ion-ui "${ui[@]}"
else
    # The workspace already unifies code-mode and frame-observer in default builds.
    run cargo test --locked --workspace --all-features
    run cargo test --locked -p ion-tui
    run cargo test --locked -p ion-session --no-default-features
    run cargo test --locked -p ion-ai --no-default-features
fi
for crate in ion-session ion-ai ion-agent; do
    run cargo check --locked -p "$crate" --no-default-features --target wasm32-unknown-unknown
done
if [[ $mode == full ]]; then
    CARGO_TARGET_WASM32_WASIP1_RUNNER="node $PWD/scripts/wasi-test.mjs" \
        run cargo test --locked -p ion-agent --lib --no-default-features --target wasm32-wasip1
fi
CI=1 run bash scripts/smoke.sh
