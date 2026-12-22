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

bash scripts/walkthrough.sh --check
"$ion" --version
"$ion" use local smoke --wire chat --endpoint http://127.0.0.1:8080/v1
"$ion" models
"$ion" config

# Exercise print-mode validation offline before a journal can open.
help=$("$ion" --help)
for flag in --print --tools --read-only --thinking --compaction-hints --system-prompt --skill; do
    [[ $help == *"$flag"* ]]
done
if err=$("$ion" -p "" </dev/null 2>&1); then
    exit 1
fi
[[ $err == *"non-empty prompt"* ]]
journals=$(find "$ION_HOME" -name '*.db' -print)
[[ -z $journals ]]

# EOF cancels pending RPC replies, so keep stdin open through the handshake.
python3 - "$ion" <<'PY'
import json, signal, subprocess, sys


def timeout(*_):
    raise TimeoutError("protocol startup timed out")


def probe(mode, request):
    with subprocess.Popen([sys.argv[1], mode], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as proc:
        signal.alarm(10)
        try:
            print(json.dumps(request), file=proc.stdin, flush=True)
            reply = json.loads(proc.stdout.readline())
            proc.stdin.close()
            if proc.wait() or reply.get("id") != request["id"]:
                raise RuntimeError(reply)
            return reply
        finally:
            signal.alarm(0)
            if proc.poll() is None:
                proc.kill()


signal.signal(signal.SIGALRM, timeout)
status = probe("rpc", {"id": "smoke", "cmd": "status"})
if status["type"] != "status" or not status["session_id"]:
    raise RuntimeError(status)
init = probe("acp", {"jsonrpc": "2.0", "id": 1, "method": "initialize",
                     "params": {"protocolVersion": 1}})
if init["result"]["protocolVersion"] != 1:
    raise RuntimeError(init)
PY
