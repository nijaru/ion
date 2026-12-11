#!/usr/bin/env bash
set -euo pipefail

if [[ $# -gt 0 ]]; then
    case $1 in
        /*) ion=$1 ;;
        *) ion="$PWD/$1" ;;
    esac
fi
cd "$(dirname "$0")/.."
if [[ $# -eq 0 ]]; then
    cargo build --locked --bin ion
    ion="${CARGO_TARGET_DIR:-target}/debug/ion"
fi

export ION_HOME
ION_HOME=$(mktemp -d)
trap 'rm -rf -- "$ION_HOME"' EXIT

"$ion" --version
"$ion" use local smoke --wire chat --endpoint http://127.0.0.1:8080/v1
"$ion" doctor
doctor_json=$("$ion" doctor --json)
[[ $doctor_json == *'"execution_policy":"Unsandboxed"'* ]]
"$ion" models

# Exercise print-mode validation offline before a journal can open.
help=$("$ion" --help)
for flag in --print --tools --read-only --thinking --compaction-hints --system-prompt --skill; do
    [[ $help == *"$flag"* ]]
done
if err=$("$ion" -p "" </dev/null 2>&1); then
    exit 1
fi
[[ $err == *"non-empty prompt"* ]]
[[ -z $(find "$ION_HOME/sessions" -name '*.db' -print) ]]
