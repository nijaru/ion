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
"$ion" models
