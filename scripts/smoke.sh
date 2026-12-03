#!/usr/bin/env bash
# Offline executable check of the real headless coding and reopen path.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROFILE=debug
if [[ "${1:-}" == --release ]]; then PROFILE=release; shift; fi
[[ $# == 0 ]] || { echo 'usage: scripts/smoke.sh [--release]' >&2; exit 2; }
BIN="${ION_SMOKE_BIN:-$ROOT/target/$PROFILE/ion}"
if [[ -z "${ION_SMOKE_BIN:-}" ]]; then
    if [[ "$PROFILE" == release ]]; then
        cargo build --quiet --locked --release -p ion
    else
        cargo build --quiet --locked -p ion
    fi
fi

WORK="$(mktemp -d "${ION_SMOKE_TMPDIR:-/tmp}/ion-smoke.XXXXXX")"
server_pid=
cleanup() {
    if [[ -n "$server_pid" ]]; then kill "$server_pid" 2>/dev/null || true; wait "$server_pid" 2>/dev/null || true; fi
    if [[ "${ION_SMOKE_KEEP:-0}" == 1 ]]; then echo "smoke files: $WORK" >&2; else rm -rf "$WORK"; fi
}
trap cleanup EXIT
mkdir -p "$WORK/workspace" "$WORK/home" "$WORK/config/ion" "$WORK/state/ion"
printf 'sample data\nsecond token\n' > "$WORK/workspace/data.txt"
# Conflicting legacy data must neither be consumed nor modified.
printf 'legacy-ion-data\n' > "$WORK/config/ion/models.json"
printf 'legacy-state\n' > "$WORK/state/ion/marker"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/config" XDG_STATE_HOME="$WORK/state"
unset ION_HOME
if "$BIN" --cwd "$WORK/workspace" inspect > "$WORK/missing.out" 2> "$WORK/missing.err"; then
    echo 'inspect accepted a nonexistent session' >&2; exit 1
fi
[[ ! -e "$HOME/.ion" ]] || { echo 'read-only inspect created session state' >&2; exit 1; }
python3 "$ROOT/scripts/smoke_provider.py" "$WORK/port" "$WORK/requests" > "$WORK/server.out" 2> "$WORK/server.err" &
server_pid=$!
for _ in {1..100}; do [[ -s "$WORK/port" ]] && break; sleep 0.05; done
[[ -s "$WORK/port" ]] || { cat "$WORK/server.err" >&2; echo 'mock provider did not start' >&2; exit 1; }
port="$(cat "$WORK/port")"

"$BIN" use smoke smoke-model --endpoint "http://127.0.0.1:$port/v1" --wire chat-completions > "$WORK/use.out"
"$BIN" --cwd "$WORK/workspace" doctor > "$WORK/doctor.out"
grep -q $'^ok\tmodel\tsmoke/smoke-model ' "$WORK/doctor.out"
[[ ! -e "$HOME/.ion/sessions" && ! -s "$WORK/requests" ]]
ION_CUSTOM_API_KEY=unrelated-key "$BIN" --cwd "$WORK/workspace" run 'Read data.txt, edit it, create created.txt, then verify both files with shell.' > "$WORK/first.out" 2> "$WORK/first.err"
[[ "$(cat "$WORK/workspace/data.txt")" == $'sample data updated\nsecond token updated' ]]
[[ "$(cat "$WORK/workspace/created.txt")" == 'created by ion' ]]
grep -q 'TASK_COMPLETE' "$WORK/first.out"
"$BIN" --cwd "$WORK/workspace" --continue inspect > "$WORK/first.json"

"$BIN" --cwd "$WORK/workspace" --continue run 'What did we finish previously?' > "$WORK/second.out" 2> "$WORK/second.err"
grep -q 'RESUMED' "$WORK/second.out"
"$BIN" --cwd "$WORK/workspace" --continue inspect > "$WORK/second.json"
python3 - "$WORK/first.json" "$WORK/second.json" "$WORK/requests" <<'PY'
import json, sys
first, second = (json.load(open(path)) for path in sys.argv[1:3])
assert first['unfinished'] is None and second['unfinished'] is None
first_kinds = [entry['kind'] for entry in first['entries']]
second_kinds = [entry['kind'] for entry in second['entries']]
assert first_kinds.count('tool_result') == 4
assert first_kinds.count('turn_started') == first_kinds.count('turn_ended') == 1
assert second_kinds.count('turn_started') == second_kinds.count('turn_ended') == 2
assert first_kinds.count('model_context_changed') == second_kinds.count('model_context_changed') == 1
assert second['entries'][:len(first['entries'])] == first['entries']
outcomes = [entry['data']['result']['outcome'] for entry in first['entries'] if entry['kind'] == 'tool_result']
for index, expected in [(1, (2, 2)), (2, (1, 0))]:
    outcome = outcomes[index]
    diff = outcome['output']['value']['diff']
    assert (diff['added'], diff['removed']) == expected, diff
    assert outcome['projection'] == {'without_fields': ['diff']}
requests = [json.loads(line) for line in open(sys.argv[3])]
assert len(requests) == 6, len(requests)
assert len([m for m in requests[-1]['messages'] if m['role'] == 'user']) == 2
delivered = [json.loads(message['content'])['result'] for message in requests[-1]['messages'] if message['role'] == 'tool']
for index in (1, 2):
    receipt = {k: v for k, v in outcomes[index]['output']['value'].items() if k != 'diff'}
    assert delivered[index] == receipt, 'reopen changed the model-facing receipt'
PY

# An explicit session owns its original working directory. A conflicting
# --cwd must fail before model or tool work instead of silently targeting it.
mkdir "$WORK/other-workspace"
session_db="$(find "$HOME/.ion/sessions" -name '*.sqlite' -print -quit)"
[[ -n "$session_db" ]]
if "$BIN" --cwd "$WORK/other-workspace" --session "$session_db" run 'Do not run this' \
    > "$WORK/wrong-cwd.out" 2> "$WORK/wrong-cwd.err"; then
    echo 'conflicting --cwd was accepted for an existing session' >&2; exit 1
fi
grep -q -- '--cwd does not match the session' "$WORK/wrong-cwd.err"
if "$BIN" --cwd "$WORK/other-workspace" --session "$session_db" inspect \
    > "$WORK/wrong-inspect.out" 2> "$WORK/wrong-inspect.err"; then
    echo 'conflicting --cwd was accepted for inspect' >&2; exit 1
fi
grep -q -- '--cwd does not match the session' "$WORK/wrong-inspect.err"
"$BIN" --session "$session_db" inspect > "$WORK/after-wrong-cwd.json"
cmp "$WORK/second.json" "$WORK/after-wrong-cwd.json"
"$BIN" --cwd "$WORK/workspace" --session "$session_db" clone > "$WORK/clone.out"
clone_id="$(awk '{print $NF}' "$WORK/clone.out")"
"$BIN" --cwd "$WORK/workspace" --session "$clone_id" inspect > "$WORK/clone.json"
python3 - "$WORK/second.json" "$WORK/clone.json" <<'PY'
import json, sys
source, clone = (json.load(open(path)) for path in sys.argv[1:])
assert source['entries'] == clone['entries']
assert clone['cwd'] == source['cwd']
PY
"$BIN" --session "$session_db" inspect > "$WORK/source-after-clone.json"
cmp "$WORK/second.json" "$WORK/source-after-clone.json"

kill "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true
server_pid=

# Read-only discovery is a native loadout, not shell authority. The mock
# provider drives ls/find/grep/read; the host-side oracle below checks the
# committed tool results and that the workspace was not mutated.
mkdir -p "$WORK/discovery-workspace/nested"
printf 'alpha\nbeta\n' > "$WORK/discovery-workspace/data.txt"
printf 'note without\nneedle here\n' > "$WORK/discovery-workspace/nested/note.txt"
ION_SMOKE_DISCOVERY=1 python3 "$ROOT/scripts/smoke_provider.py" "$WORK/discovery-port" "$WORK/discovery-requests" > "$WORK/discovery-server.out" 2> "$WORK/discovery-server.err" &
server_pid=$!
for _ in {1..100}; do [[ -s "$WORK/discovery-port" ]] && break; sleep 0.05; done
[[ -s "$WORK/discovery-port" ]] || { cat "$WORK/discovery-server.err" >&2; echo 'discovery mock provider did not start' >&2; exit 1; }
"$BIN" use smoke smoke-model --endpoint "http://127.0.0.1:$(cat "$WORK/discovery-port")/v1" --wire chat-completions > "$WORK/discovery-use.out"
"$BIN" --cwd "$WORK/discovery-workspace" --read-only run 'List, find, grep and read the workspace without mutations.' > "$WORK/discovery.out" 2> "$WORK/discovery.err"
grep -q 'DISCOVERY_SMOKE_OK' "$WORK/discovery.out"
python3 - "$WORK/discovery-requests" "$WORK/discovery-workspace" <<'PY'
import json, pathlib, sys
requests = [json.loads(line) for line in open(sys.argv[1])]
assert len(requests) == 5, len(requests)
expected_tools = {"read", "ls", "find", "grep", "web_fetch", "web_search", "history"}
for request in requests:
    assert {tool["function"]["name"] for tool in request["tools"]} == expected_tools
messages = requests[-1]["messages"]
results = [json.loads(message["content"]) for message in messages if message["role"] == "tool"]
assert len(results) == 4 and all(result["is_error"] is False for result in results), results
listing, found, grepped, read = (result["result"] for result in results)
assert {"data.txt", "nested"} <= {entry["name"] for entry in listing["entries"]}, listing
assert set(found["files"]) == {"data.txt", "nested/note.txt"}, found
assert len(grepped["matches"]) == 1, grepped
match = grepped["matches"][0]
assert match["path"] == "nested/note.txt" and match["line"] == 2 and "needle here" in match["text"], match
assert match["byte_offset"] == len("note without\n"), match
assert read["content"] == "needle here\n" and read["start_byte"] == match["byte_offset"], read
workspace = pathlib.Path(sys.argv[2])
assert {path.relative_to(workspace).as_posix() for path in workspace.rglob("*")} == {"data.txt", "nested", "nested/note.txt"}
assert (workspace / "data.txt").read_text() == "alpha\nbeta\n"
assert (workspace / "nested/note.txt").read_text() == "note without\nneedle here\n"
PY
kill "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true
server_pid=
python3 "$ROOT/scripts/smoke_provider.py" "$WORK/json-port" "$WORK/json-requests" > "$WORK/json-server.out" 2> "$WORK/json-server.err" &
server_pid=$!
for _ in {1..100}; do [[ -s "$WORK/json-port" ]] && break; sleep 0.05; done
[[ -s "$WORK/json-port" ]] || { cat "$WORK/json-server.err" >&2; echo 'JSON mock provider did not start' >&2; exit 1; }
"$BIN" use smoke smoke-model --endpoint "http://127.0.0.1:$(cat "$WORK/json-port")/v1/chat/completions" --wire chat-completions > "$WORK/json-use.out"
printf 'sample data\nsecond token\n' > "$WORK/other-workspace/data.txt"
"$BIN" --json --cwd "$WORK/other-workspace" run 'Read data.txt, edit it, create created.txt, then verify both files with shell.' > "$WORK/events.jsonl" 2> "$WORK/events.err"
python3 - "$WORK/events.jsonl" "$WORK/other-workspace" <<'PY'
import json, pathlib, sys
events = [json.loads(line) for line in open(sys.argv[1])]
assert events[0]['type'] == 'session' and pathlib.Path(events[0]['cwd']) == pathlib.Path(sys.argv[2]).resolve()
assert (events[-1]["type"], events[-1]["status"]) == ("run_end", "completed")
started = [event['call_id'] for event in events if event['type'] == 'tool_started']
finished = [event['call_id'] for event in events if event['type'] == 'tool_finished']
assert len(started) == 4 and started == finished
committed = [event for event in events if event['type'] == 'assistant_committed']
assert len(committed) == 5 and 'TASK_COMPLETE' in str(committed[-1]['content']), committed
for event in events:
    if event['type'] == 'tool_started':
        prior = events[:events.index(event)]
        assert any(event['call_id'] == call.get('ToolCall', {}).get('id') for record in prior
                   if record['type'] == 'assistant_committed' for call in record['content']), event
assert next(event['text'] for event in events if event['type'] == 'final') == 'TASK_COMPLETE'
assert pathlib.Path(sys.argv[2], 'data.txt').read_text() == 'sample data updated\nsecond token updated\n'
assert pathlib.Path(sys.argv[2], 'created.txt').read_text() == 'created by ion\n'
PY
printf 'PIPED_CONTEXT_MARKER\n' | "$BIN" --json --cwd "$WORK/other-workspace" --continue run 'What did we finish previously?' > "$WORK/piped-events.jsonl" 2> "$WORK/piped-events.err"
python3 - "$WORK/piped-events.jsonl" "$WORK/json-requests" <<'PY'
import json, sys
events = [json.loads(line) for line in open(sys.argv[1])]
assert (events[-1]["type"], events[-1]["status"]) == ("run_end", "completed")
assert next(event['text'] for event in events if event['type'] == 'final') == 'RESUMED'
requests = [json.loads(line) for line in open(sys.argv[2])]
assert 'PIPED_CONTEXT_MARKER\n\nWhat did we finish previously?' in requests[-1]['messages'][-1]['content']
PY
mkdir "$WORK/error-workspace"
if "$BIN" --json --cwd "$WORK/error-workspace" run 'Unexpected prompt' > "$WORK/error-events.jsonl" 2> "$WORK/error-events.err"; then
    echo 'JSON mode accepted a failed model request' >&2; exit 1
fi
python3 - "$WORK/error-events.jsonl" <<'PY'
import json, sys
events = [json.loads(line) for line in open(sys.argv[1])]
assert events[0]['type'] == 'session'
assert events[-1]['type'] == 'run_end' and events[-1]['status'] == 'failed'
assert 'provider returned HTTP 500' in events[-1]['error']
PY
kill "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true
server_pid=
ION_SMOKE_PARTIAL_FAILURE=1 python3 "$ROOT/scripts/smoke_provider.py" "$WORK/partial-port" "$WORK/partial-requests" > "$WORK/partial-server.out" 2> "$WORK/partial-server.err" &
server_pid=$!
for _ in {1..100}; do [[ -s "$WORK/partial-port" ]] && break; sleep 0.05; done
[[ -s "$WORK/partial-port" ]] || { cat "$WORK/partial-server.err" >&2; echo 'partial mock provider did not start' >&2; exit 1; }
"$BIN" use smoke smoke-model --endpoint "http://127.0.0.1:$(cat "$WORK/partial-port")/v1/chat/completions" --wire chat-completions > "$WORK/partial-use.out"
if "$BIN" --cwd "$WORK/workspace" run 'Return a final answer.' > "$WORK/partial.out" 2> "$WORK/partial.err"; then
    echo 'headless text mode accepted an unfinished model stream' >&2; exit 1
fi
[[ ! -s "$WORK/partial.out" ]] || { echo 'headless text mode published an uncommitted answer' >&2; exit 1; }
grep -q 'finish_reason' "$WORK/partial.err"
kill "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true
server_pid=
ION_SMOKE_STREAM_ERROR=1 python3 "$ROOT/scripts/smoke_provider.py" "$WORK/stream-error-port" "$WORK/stream-error-requests" > "$WORK/stream-error-server.out" 2> "$WORK/stream-error-server.err" &
server_pid=$!
for _ in {1..100}; do [[ -s "$WORK/stream-error-port" ]] && break; sleep 0.05; done
[[ -s "$WORK/stream-error-port" ]] || { cat "$WORK/stream-error-server.err" >&2; echo 'stream-error mock provider did not start' >&2; exit 1; }
"$BIN" use smoke smoke-model --endpoint "http://127.0.0.1:$(cat "$WORK/stream-error-port")/v1/chat/completions" --wire chat-completions > "$WORK/stream-error-use.out"
if "$BIN" --cwd "$WORK/workspace" run 'Return a final answer.' > "$WORK/stream-error.out" 2> "$WORK/stream-error.err"; then
    echo 'headless text mode accepted a provider stream error' >&2; exit 1
fi
[[ ! -s "$WORK/stream-error.out" ]] || { echo 'headless text mode published an uncommitted stream answer' >&2; exit 1; }
grep -q 'upstream disconnected' "$WORK/stream-error.err"
# The override selects both configuration and saved Sessions, without falling
# back to the default home or rewriting either default or legacy data.
cp "$HOME/.ion/models.json" "$WORK/default-models.json"
ION_HOME="$WORK/profile" "$BIN" use profile profile-model --endpoint http://127.0.0.1:1/v1 --wire chat-completions > "$WORK/profile-use.out"
ION_HOME="$WORK/profile" "$BIN" --session "$session_db" clone > "$WORK/profile-clone.out"
[[ -f "$WORK/profile/models.json" ]]
[[ -n "$(find "$WORK/profile/sessions" -name '*.sqlite' -print -quit)" ]]
ION_HOME="$WORK/profile" "$BIN" --cwd "$WORK/workspace" --continue inspect > "$WORK/profile-inspect.json"
cmp "$HOME/.ion/models.json" "$WORK/default-models.json"
grep -qx 'legacy-ion-data' "$WORK/config/ion/models.json"
grep -qx 'legacy-state' "$WORK/state/ion/marker"
if ION_HOME="" "$BIN" models > "$WORK/empty-home.out" 2> "$WORK/empty-home.err"; then
    echo 'empty ION_HOME was accepted' >&2; exit 1
fi
grep -q 'ION_HOME must not be empty' "$WORK/empty-home.err"
echo 'Ion default/override user home, offline coding and session reopen: OK'
