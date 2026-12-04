"""Headless response settlement and stop signals under stdout/stderr pressure."""

import array
import fcntl
import hashlib
import json
import os
import select
import signal
import sqlite3
import subprocess
import tempfile
import termios
import threading
import time
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from itertools import product

root = Path(__file__).resolve().parent.parent
binary = Path(os.environ.get("ION_SMOKE_BIN", root / "target/debug/ion"))
refusal_requests = {}
refusal_text = "I cannot help with that 🦀."
length_requests = []
length_reply = "The parser keeps the original offset. 🦀\nNext, the error path "
optional_requests = []
optional_history = "h" * 36000
reserve_requests = []
reserve_stdout = "compiler notes\n" * 800
reserve_diagnostic = "parser.rs:17: expected an unchanged offset\n"
read_window_requests = []
read_window_lines = [f'const route_{i:03} = "é🦀"; // Preserve this record\r\n' for i in range(720)]
read_window_source = "".join(read_window_lines)
read_batch_requests = {2: [], 4: []}
edit_window_requests = []
edit_window_source = "".join(c * 4700 + "\n" for c in "abc") + "routing = off\n" + "".join(c * 4700 + "\n" for c in "def")
edit_window_updated = edit_window_source.replace("routing = off", "routing = on")
result_window_requests = []
manual_shell_requests = []
result_diagnostic = "FAIL parser expected an untouched byte offset, saw byte 191"
result_stderr = "parser.rs:17: integration test failed\n"
result_log = "".join(
    result_diagnostic + "\n" if index == 500
    else f"{index:04d} observed parser integration cleanup and position\n"
    for index in range(1000)
)
json_pressure_started = threading.Event()
final_pressure_started = threading.Event()


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        prompt = str(body["messages"][-1]["content"])
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def event(delta, reason=None, usage=None):
            data = {"id": "headless", "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
            if usage is not None:
                data["usage"] = usage
            self.wfile.write(b"data: " + json.dumps(data).encode() + b"\n\n")
            self.wfile.flush()

        try:
            group_prompt = next((str(message["content"]) for message in body["messages"] if message["role"] == "user" and "GROUP_TIMEOUT" in str(message["content"])), None)
            refusal_prompt = next((str(message["content"]) for message in reversed(body["messages"])
                                   if message["role"] == "user" and str(message["content"]).startswith("CHAT_REFUSAL_")), None)
            length_summary = not body.get("tools") and "LENGTH_RECOVERY_SEED" in prompt
            if length_summary or prompt in ("LENGTH_RECOVERY_SEED", "REVIEW_AT_OUTPUT_LIMIT", "CONTINUE_THE_REVIEW"):
                length_requests.append(body)
                if length_summary:
                    event({"content": "UNUSABLE_RECOVERY_SUMMARY"}, "length",
                          {"prompt_tokens": 80, "completion_tokens": 10})
                elif prompt == "LENGTH_RECOVERY_SEED":
                    event({"content": "Earlier review findings."}, "stop")
                elif prompt == "REVIEW_AT_OUTPUT_LIMIT":
                    event({"reasoning_content": "not part of the partial answer"})
                    event({"content": length_reply}, "length", {"prompt_tokens": 90, "completion_tokens": 11})
                else:
                    event({"content": "REVIEW_CONTINUED"}, "stop")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif body["model"] == "read-window-model":
                read_window_requests.append(body)
                self.read_window_step(body, event)
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif body["model"] in ("read-batch-2", "read-batch-4"):
                count = int(body["model"][-1])
                requests = read_batch_requests[count]
                requests.append(body)
                if len(requests) == 1:
                    event({"tool_calls": [
                        {"index": index, "id": f"read-{index}", "type": "function", "function": {
                            "name": "read", "arguments": json.dumps({"path": f"pkg/part-{index}.txt"}),
                        }} for index in range(count)
                    ]}, "tool_calls")
                else:
                    event({"content": "READ_BATCH_OK"}, "stop")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif body["model"] == "edit-window-model":
                edit_window_requests.append(body)
                self.edit_window_step(body, event)
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif body["model"] == "result-window-model":
                result_window_requests.append(body)
                self.result_window_step(body, event)
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif body["model"] == "manual-shell-model":
                manual_shell_requests.append(body)
                event({"content": "MANUAL_FAILURE_OBSERVED"}, "stop")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif body["model"] == "reserve-model":
                reserve_requests.append(body)
                if not body.get("tools"):
                    # A valid but lossy summary cannot substitute for the fresh error.
                    event({"content": "The parser test failed."}, "stop")
                elif len(reserve_requests) == 1:
                    event({"tool_calls": [{"index": 0, "id": "parser-test", "type": "function", "function": {
                        "name": "bash", "arguments": json.dumps({"command": "printf ran >> test-ran; cat stdout.log stderr.log; exit 1"})}}]},
                          "tool_calls", {"prompt_tokens": 3500, "completion_tokens": 50})
                else:
                    event({"content": "PARSER_FAILURE_OBSERVED"}, "stop")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif body["model"] == "optional-model":
                optional_requests.append(body)
                if not body.get("tools"):
                    event({"content": "AUX_INCOMPLETE_NEVER_CONTEXT"}, "length",
                          {"prompt_tokens": 500, "completion_tokens": 100})
                elif prompt == "SEED_OPTIONAL":
                    event({"content": optional_history}, "stop")
                elif body["messages"][-1]["role"] == "tool":
                    event({"content": "CODING_COMPLETED"}, "stop")
                else:
                    event({"tool_calls": [{"index": 0, "id": "optional-effect", "type": "function", "function": {
                        "name": "bash", "arguments": json.dumps({"command": "printf 'ONCE\\n' >> effect.txt", "timeout": 5})}}]}, "tool_calls")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif refusal_prompt is not None:
                requests = refusal_requests.setdefault(refusal_prompt, [])
                requests.append(body)
                if "INTERRUPTED" in refusal_prompt and len(requests) == 1:
                    event({"refusal": "NO_RETRY 🦀"})
                    return  # EOF without finish_reason must not hide observed refusal output.
                if "CORRUPT" in refusal_prompt and body["messages"][-1]["role"] != "tool":
                    event({"tool_calls": [{"index": 0, "id": "refusal-call", "type": "function", "function": {
                        "name": "bash", "arguments": json.dumps({"command": "printf ONCE > refusal-effect", "timeout": 5})}}]})
                    event({"refusal": 42}, "tool_calls")
                elif "COMPLETE" in refusal_prompt:
                    event({"content": None, "refusal": "I cannot "})
                    event({"refusal": "help with that 🦀."}, "stop")
                    event({"content": None, "refusal": ""}, "stop")
                else:
                    event({"content": "FOLLOWUP_READY"}, "stop")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif group_prompt is not None:
                if body["messages"][-1]["role"] == "tool":
                    event({"content": "Group timeout observed."}, "stop")
                else:
                    direct_exits = "DIRECT_EXIT" in group_prompt
                    command = (
                        "printf %s $$ > native.pid; "
                        "sh -c 'trap \"\" TERM PIPE; printf %s $$ > descendant.pid; touch native.ready; while :; do printf x; done' & "
                        "while [ ! -e native.ready ]; do sleep 0.01; done; "
                        + ("exit 0" if direct_exits else "exec sleep 30")
                    )
                    event({"tool_calls": [{"index": 0, "id": "group", "type": "function", "function": {"name": "bash", "arguments": json.dumps({"command": command, "timeout": 1})}}]}, "tool_calls")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            elif "BURST" in prompt:
                if prompt == "FINAL_PRESSURE_BURST":
                    final_pressure_started.set()
                deltas = [{"content": "x"}] * 5000 + [{}]
                records = [b"data: " + json.dumps({"id": "burst", "choices": [{"index": 0, "delta": delta, "finish_reason": "stop" if index == 5000 else None}]}).encode() + b"\n\n" for index, delta in enumerate(deltas)]
                self.wfile.write(b"".join(records) + b"data: [DONE]\n\n")
                self.wfile.flush()
            elif "TEXT_PRESSURE" in prompt:
                commands = [
                    "printf 'ONCE\\n' >> effects; python3 -c \"print('x' * 100000)\"",
                    "printf '%s\\n' $$ > native.pid; sh -c 'trap \"\" TERM; printf %s $$ > descendant.pid; touch native.ready; exec sleep 30' >/dev/null 2>&1 & exec sleep 30",
                    "touch unused",
                ]
                calls = [{"index": index, "id": f"call-{index}", "type": "function", "function": {"name": "bash", "arguments": json.dumps({"command": command, "timeout": 120})}} for index, command in enumerate(commands)]
                event({"tool_calls": calls}, "tool_calls")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
            else:
                if "JSON_PRESSURE" in prompt:
                    json_pressure_started.set()
                # Small valid model deltas create enough JSONL framing to fill
                # a pipe without relying on an oversized model answer.
                for _ in range(5000):
                    event({"content": "x"})
                    time.sleep(0.001)
                event({}, "stop")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass

    def read_window_step(self, body, event):
        assert body.get("tools"), "a source page forced compaction"
        step = len(read_window_requests)
        path = "pkg/routes.js"

        def read(identity, **selectors):
            event({"tool_calls": [{"index": 0, "id": identity, "type": "function", "function": {
                "name": "read", "arguments": json.dumps(dict(path=path, **selectors))}}]}, "tool_calls")

        if step == 1:
            read("first-page")
            return
        results = {m["tool_call_id"]: json.loads(m["content"])
                   for m in body["messages"] if m["role"] == "tool"}
        assert not results["first-page"]["is_error"]
        page = results["first-page"]["result"]
        offset = page["next_line"]
        assert page["path"] == path and page["start_line"] == 1 and page["has_more"]
        assert 1 < offset < len(read_window_lines)
        assert page["content"] == "".join(read_window_lines[:offset - 1])
        assert page["file_bytes"] == len(read_window_source.encode())
        assert page["base_digest"] == hashlib.sha256(read_window_source.encode()).hexdigest()
        assert "KEEP_ROUTE_RECORDS" in page["project_instructions"]["text"]
        assert len(json.dumps(page, ensure_ascii=False, separators=(",", ":")).encode()) <= 8192
        if step == 2:
            read("continue-page", offset=offset, limit=2)
        else:
            assert step in (3, 4), step
            following = results["continue-page"]["result"]
            assert not results["continue-page"]["is_error"]
            assert following["start_line"] == offset and following["next_line"] == offset + 2
            assert following["content"] == "".join(read_window_lines[offset - 1:offset + 1])
            assert following["base_digest"] == page["base_digest"]
            original_wire = read_window_requests[1]["messages"][-1]["content"]
            assert results["first-page"] == json.loads(original_wire)
            event({"content": "READ_PAGE_OK" if step == 3 else "READ_PAGE_REOPEN_OK"}, "stop")

    def edit_window_step(self, body, event):
        assert body.get("tools"), "a UI-only edit patch forced compaction"
        step = len(edit_window_requests)
        tools = [json.loads(m["content"]) for m in body["messages"] if m["role"] == "tool"]
        def call(name, arguments):
            event({"tool_calls": [{"index": 0, "id": f"edit-window-{step}", "type": "function",
                   "function": {"name": name, "arguments": json.dumps(arguments)}}]}, "tool_calls")

        path = "pkg/route.txt"
        if step == 1:
            declared = {tool["function"]["name"]: tool["function"] for tool in body["tools"]}
            for name in ("edit", "write"):
                assert "diff is retained separately" in declared[name]["description"], declared[name]
            call("read", {"path": path, "offset": 4, "limit": 1})
        elif step in (2, 3):
            read = tools[0]["result"]
            assert read["content"] == "routing = off\n" and "KEEP_ADJACENT_LINES" in read["project_instructions"]["text"]
            edits = [{"oldText": read["content"], "newText": "routing = on\n"}]
            if step == 3:
                assert tools[1]["is_error"], tools[1]
                diagnostic = tools[1]["result"]["error"]
                assert '"instance_path":"/edits"' in diagnostic and '"expected_types":["array"]' in diagnostic
                assert "routing = on" not in diagnostic, diagnostic
            call("edit", {"path": path, "base_digest": read["base_digest"],
                 "edits": json.dumps(edits) if step == 2 else edits})
        else:
            assert tools[2]["is_error"] is False, tools[2]
            receipt = tools[2]["result"]
            assert receipt["path"] == path and receipt["replacements"] == 1 and receipt["new_digest"]
            assert "KEEP_ADJACENT_LINES" in tools[0]["result"]["project_instructions"]["text"]
            assert "diff" not in receipt and "output_withheld" not in receipt, receipt
            if step == 4:
                call("bash", {"command": 'grep -qx "routing = on" pkg/route.txt && echo CHECK_PASSED'})
            else:
                assert step in (5, 6) and "CHECK_PASSED" in tools[3]["result"]
                event({"content": "REPAIR_OK" if step == 5 else "REOPEN_OK"}, "stop")

    def result_window_step(self, body, event):
        step = len(result_window_requests) - 1
        assert body.get("tools"), "oversized Bash output triggered compaction"

        def call(identity, name, **arguments):
            event({"tool_calls": [{"index": 0, "id": identity, "type": "function",
                                   "function": {"name": name, "arguments": json.dumps(arguments)}}]},
                  "tool_calls")

        if step == 0:
            call("test", "bash", command="printf ran >> test-ran; cat test.log test.stderr; exit 1")
            return

        results = {message["tool_call_id"]: json.loads(message["content"])
                   for message in body["messages"] if message["role"] == "tool"}
        test = results["test"]
        excerpt = test["result"]["output"]
        assert test["is_error"] and excerpt.endswith("Command exited with code 1"), test
        assert result_stderr in excerpt and "history" in test["result"]["notice"], test
        assert result_diagnostic not in excerpt and "0999 observed" in excerpt, test
        assert len(json.dumps(excerpt, ensure_ascii=False, separators=(",", ":")).encode()) <= 8192
        if step > 1:
            original_wire = result_window_requests[1]["messages"][-1]["content"]
            assert json.loads(original_wire) == test, "reopen changed the model-facing excerpt"
        if step == 1:
            event({"content": result_stderr.rstrip()}, "stop")
        elif step == 2:
            call("load-history", "tool_search", query="history", limit=1)
        elif step == 3:
            assert [tool["name"] for tool in results["load-history"]["result"]["loaded"]] == ["history"]
            # The fixture knows the approximate diagnostic position from the
            # original file. Fetch a small page around it including JSON framing.
            call("diagnostic", "history", action="read", entry=test["result"]["entry"],
                 offset=result_log.index(result_diagnostic), limit=2048)
        else:
            assert step == 4, step
            page = results["diagnostic"]
            assert not page["is_error"] and result_diagnostic in page["result"]["entry"]["content"], page
            event({"content": result_diagnostic}, "stop")

    def log_message(self, *_args):
        pass


def available(pipe):
    count = array.array("i", [0])
    fcntl.ioctl(pipe.fileno(), termios.FIONREAD, count, True)
    return count[0]


def entries(database):
    with closing(sqlite3.connect(f"file:{database}?mode=ro", uri=True)) as connection:
        return [dict(json.loads(body), entry=seq) for seq, body in connection.execute("SELECT seq, body FROM entries ORDER BY seq")]


def pressured_run(command, env, *, stdout):
    """Start with a full publication pipe, independent of event sizes."""
    read_fd, write_fd = os.pipe()
    padding = b"x" * 4096
    size = 0
    try:
        if hasattr(fcntl, "F_SETPIPE_SZ"):
            fcntl.fcntl(write_fd, fcntl.F_SETPIPE_SZ, 4096)
        os.set_blocking(write_fd, False)
        while True:
            try:
                size += os.write(write_fd, padding)
            except BlockingIOError:
                break
        os.set_blocking(write_fd, True)
        child = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL,
                                 stdout=write_fd if stdout else subprocess.PIPE,
                                 stderr=subprocess.PIPE if stdout else write_fd)
    except BaseException:
        os.close(read_fd)
        raise
    finally:
        os.close(write_fd)
    pipe = os.fdopen(read_fd, "rb", buffering=0)
    if stdout:
        child.stdout = pipe
    else:
        child.stderr = pipe
    return child, pipe, size


def exercise_final_retirement(work, env):
    workspace = work / "final-pressure"
    workspace.mkdir()
    child, pipe, padding = pressured_run(
        [binary, "--cwd", workspace, "run", "FINAL_PRESSURE_BURST"], env, stdout=True,
    )
    try:
        assert final_pressure_started.wait(timeout=8), "no model request after Session acquisition"
        database = session_database(work / "ion", workspace)
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            facts = entries(database)
            if facts and facts[-1]["kind"] == "turn_ended":
                break
            time.sleep(0.01)
        else:
            raise AssertionError("blocked stdout delayed Turn settlement")
        assert facts[-1]["data"]["reason"] == "completed", facts[-1]
        # Try the same exclusive OS lease as a second writer, without opening
        # another Turn. No bytes have been read from the publisher's full pipe.
        with open(str(database) + ".lock", "r+b") as lease:
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                try:
                    fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    time.sleep(0.01)
            else:
                raise AssertionError("blocked final output retained the Session writer lease")
        assert child.poll() is None and available(pipe) >= padding, "final output was not backpressured"
        output, stderr = child.communicate(timeout=5)
        assert child.returncode == 0 and output == b"x" * (padding + 5000) + b"\n", stderr
        assert entries(database) == facts, "draining output changed settled history"
    finally:
        if child.poll() is None:
            child.kill()
        child.communicate(timeout=5)
    print("Ion releases the Session writer before backpressured final output: OK")


def session_database(state, workspace):
    matches = []
    for path in state.rglob("*.sqlite"):
        with closing(sqlite3.connect(f"file:{path}?mode=ro", uri=True)) as connection:
            header = json.loads(connection.execute("SELECT header FROM session WHERE id=1").fetchone()[0])
        if Path(header["cwd"]).resolve() == workspace.resolve():
            matches.append(path)
    assert len(matches) == 1, (workspace, matches)
    return matches[0]


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def running(pid):
    # Linux orphan zombies remain visible to kill(pid, 0), but cannot execute.
    result = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True)
    assert result.returncode in (0, 1) and not result.stderr, result
    state = result.stdout.strip()
    return bool(state) and not state.startswith("Z")


def wait_stopped(pid):
    # Group SIGKILL precedes root release, but grandchildren are not waitable.
    deadline = time.monotonic() + 2
    while running(pid):
        assert time.monotonic() < deadline, f"same-group descendant {pid} survived stop"
        time.sleep(0.01)


def cleanup(child, workspace):
    if child.poll() is None:
        child.kill()
        child.communicate(timeout=8)
    for name in ("native.pid", "descendant.pid"):
        pid_path = workspace / name
        if pid_path.exists():
            pid = int(pid_path.read_text())
            if running(pid):
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass


def exercise_refusals(work, env):
    # An interrupted readable refusal is observed output, not a pre-output
    # transport failure eligible for an automatic replacement request.
    workspace = work / "refusal-interrupted"
    workspace.mkdir()
    prompt = "CHAT_REFUSAL_INTERRUPTED"
    child = subprocess.run([binary, "--cwd", workspace, "--json", "run", prompt], env=env,
                           stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
    records = [json.loads(line) for line in child.stdout.splitlines()]
    assert child.returncode == 1 and len(refusal_requests[prompt]) == 1, (child.returncode, len(refusal_requests[prompt]), child.stdout, child.stderr)
    assert [record for record in records if record["type"] == "text_delta"] == [
        dict(type="text_delta", block=0, text="NO_RETRY 🦀")], records
    facts = entries(session_database(work / "ion", workspace))
    assert not any(fact["kind"] in ("assistant", "tool_result") for fact in facts), facts
    assert facts[-1]["kind"] == "turn_ended" and "failed" in facts[-1]["data"]["reason"], facts[-1]

    # Even an already complete provisional call cannot execute if a later
    # known semantic field is invalid in the same response.
    workspace = work / "refusal-corrupt"
    workspace.mkdir()
    prompt = "CHAT_REFUSAL_CORRUPT"
    child = subprocess.run([binary, "--cwd", workspace, "--json", "run", prompt], env=env,
                           stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
    assert child.returncode == 1 and len(refusal_requests[prompt]) == 1, (child.returncode, child.stdout, child.stderr)
    assert not (workspace / "refusal-effect").exists(), "invalid response admitted a provisional call"
    facts = entries(session_database(work / "ion", workspace))
    assert not any(fact["kind"] in ("assistant", "tool_result") for fact in facts), facts
    assert facts[-1]["kind"] == "turn_ended" and "failed" in facts[-1]["data"]["reason"], facts[-1]

    for json_output in (True, False):
        workspace = work / f"refusal-complete-{json_output}"
        workspace.mkdir()
        prompt = f"CHAT_REFUSAL_COMPLETE_{json_output}"
        command = [binary, "--cwd", workspace] + (["--json"] if json_output else [])
        child = subprocess.run(command + ["run", prompt], env=env, stdin=subprocess.DEVNULL,
                               capture_output=True, text=True, timeout=15)
        assert child.returncode == 0 and len(refusal_requests[prompt]) == 1, (child.returncode, child.stdout, child.stderr)
        if json_output:
            records = [json.loads(line) for line in child.stdout.splitlines()]
            assert [record for record in records if record["type"] == "text_delta"] == [
                dict(type="text_delta", block=0, text="I cannot "),
                dict(type="text_delta", block=0, text="help with that 🦀.")], records
            assert next(record["text"] for record in records if record["type"] == "final") == refusal_text, records
            assert (records[-1]["type"], records[-1]["status"]) == ("run_end", "completed"), records[-1]
        else:
            assert child.stdout == refusal_text + "\n", (child.stdout, child.stderr)
        database = session_database(work / "ion", workspace)
        snapshot = entries(database)
        assert [fact["data"]["message"]["content"] for fact in snapshot if fact["kind"] == "assistant"] == [[{"Text": refusal_text}]], snapshot
        assert not any(fact["kind"] == "tool_result" for fact in snapshot), snapshot
        inspection = subprocess.run([binary, "--session", database, "inspect"], env=env,
                                    stdin=subprocess.DEVNULL, capture_output=True, check=True, text=True, timeout=15)
        assert json.loads(inspection.stdout)["entries"] == snapshot
        followup = f"CHAT_REFUSAL_REOPEN_{json_output}"
        reopened = subprocess.run([binary, "--cwd", workspace, "--session", database, "run", followup], env=env,
                                  stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
        assert reopened.returncode == 0 and reopened.stdout == "FOLLOWUP_READY\n", (reopened.stdout, reopened.stderr)
        assert len(refusal_requests[followup]) == 1, refusal_requests[followup]
        assistant = [message for message in refusal_requests[followup][0]["messages"] if message["role"] == "assistant"]
        assert len(assistant) == 1 and assistant[0]["content"] == refusal_text, assistant
        facts = entries(database)
        assert facts[:len(snapshot)] == snapshot and sum(fact["kind"] == "turn_started" for fact in facts) == 2, facts
        assert not any(fact["kind"] == "tool_result" for fact in facts), facts
    print("Ion headless refusal output, continuation, and response admission: OK")


def exercise_output_limit(work, env, recovery=False):
    workspace = work / f"output-limit-{recovery}"
    workspace.mkdir()
    length_requests.clear()

    def ion(*args):
        return subprocess.run([binary, "--cwd", workspace, *args], env=env, stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, timeout=15)

    if recovery:
        seed = ion("run", "LENGTH_RECOVERY_SEED")
        assert seed.returncode == 0, seed
    expected_requests = 3 if recovery else 1
    failed = ion(*(["--continue"] if recovery else []), "--json", "run", "REVIEW_AT_OUTPUT_LIMIT")
    events = [json.loads(line) for line in failed.stdout.splitlines()]
    assert failed.returncode == 1 and len(length_requests) == expected_requests, failed
    if recovery:
        assert not length_requests[-1].get("tools"), "expected a tool-free recovery summary"
        assert not any(event["type"] in ("response_restarted", "context_compacted") for event in events), events
        assert [e["reason"] for e in events if e["type"] == "context_compaction_skipped"] == ["invalid summary: model output limit reached"], events
    assert events[-1]["type"] == "run_end" and events[-1]["status"] == "failed", events[-1]
    assert not any(event["type"] in ("final", "tool_started") for event in events), events
    reply, ended = [event for event in events if event["type"] in ("assistant_committed", "turn_ended")]
    assert reply["type"] == "assistant_committed" and reply["content"] == [{"Text": length_reply}], reply
    assert ended["type"] == "turn_ended" and ended["reason"] == {"failed": "output_limit_reached"}, ended

    database = session_database(work / "ion", workspace)
    before = entries(database)
    assistant, end = before[-2:]
    assert assistant["kind"] == "assistant" and assistant["data"]["termination"] == {"Incomplete": "MaxOutputTokens"}, before
    saved_message = assistant["data"]["message"]
    assert saved_message["content"] == [{"Text": length_reply}] and not saved_message.get("provider_replay"), saved_message
    assert end["kind"] == "turn_ended" and end["data"]["reason"] == {"failed": "output_limit_reached"}, end
    assert not any(entry["kind"] in ("tool_result", "compacted") for entry in before), before
    assert [entry["data"]["purpose"] for entry in before if entry["kind"] == "uncommitted_usage"] == (["compaction"] if recovery else []), before
    assert assistant["data"]["usage"]["output_tokens"] == 11, assistant
    passive = ion("--session", database, "inspect")
    assert passive.returncode == 0 and json.loads(passive.stdout)["entries"] == before, passive
    assert len(length_requests) == expected_requests, "passive inspection contacted the provider"

    resumed = ion("--session", database, "run", "CONTINUE_THE_REVIEW")
    assert resumed.returncode == 0 and resumed.stdout == "REVIEW_CONTINUED\n", resumed
    assert len(length_requests) == expected_requests + 1, length_requests
    partial = [m["content"] for m in length_requests[-1]["messages"] if m["role"] == "assistant"]
    assert partial == (["Earlier review findings."] if recovery else []) + [length_reply], partial
    assert entries(database)[:len(before)] == before, "continuation rewrote the incomplete response"
    print(f"Ion output limit (recovery summary attempted: {recovery}): failed Turn, usable prefix and next-Turn context without replay: OK")


def exercise_optional_compaction(work, endpoint):
    for json_output in (True, False):
        sandbox = work / f"optional-{json_output}"
        workspace = sandbox / "workspace"
        workspace.mkdir(parents=True)
        (workspace / ".git").mkdir()  # Bound instruction discovery to this fixture.
        env = {key: os.environ[key] for key in ("PATH", "SHELL", "TMPDIR") if key in os.environ}
        env.update(HOME=str(sandbox / "home"), ION_HOME=str(sandbox / "ion"),
                   XDG_CONFIG_HOME=str(sandbox / "config"), XDG_STATE_HOME=str(sandbox / "state"))
        # The retained history fits with a positive, clamped output budget, but
        # consumes more than half the full coding application's available room.
        subprocess.run([binary, "use", "optional-fixture", "optional-model", "--endpoint", endpoint,
                        "--wire", "chat-completions", "--context-window", "22000", "--max-output-tokens", "16000"],
                       env=env, capture_output=True, check=True)
        optional_requests.clear()
        seed = subprocess.run([binary, "--cwd", workspace, "run", "SEED_OPTIONAL"], env=env,
                              stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
        assert seed.returncode == 0 and seed.stdout == optional_history + "\n", (seed.returncode, seed.stderr)
        database = session_database(sandbox / "ion", workspace)
        before = entries(database)
        command = [binary, "--cwd", workspace, "--session", database] + (["--json"] if json_output else [])
        child = subprocess.run(command + ["run", "FINISH_OPTIONAL"], env=env,
                               stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
        assert child.returncode == 0, (child.returncode, child.stdout[-3000:], child.stderr)
        assert (workspace / "effect.txt").read_text() == "ONCE\n", "coding effect was omitted or replayed"
        if json_output:
            records = [json.loads(line) for line in child.stdout.splitlines()]
            skips = [record for record in records if record["type"] == "context_compaction_skipped"]
            assert skips == [dict(type="context_compaction_skipped", reason="invalid summary: model output limit reached")] * 2, skips
            assert (records[-1]["type"], records[-1]["status"]) == ("run_end", "completed"), records[-1]
            assert next(record["text"] for record in records if record["type"] == "final") == "CODING_COMPLETED"
        else:
            assert child.stdout == "CODING_COMPLETED\n", child.stdout
            assert child.stderr.count("Auto-compaction skipped:") == 2, child.stderr
            assert child.stderr.count("existing context retained") == 2, child.stderr
        assert len(optional_requests) == 5, "one optional attempt per model/tool step; no hidden retries"
        for request in (optional_requests[1], optional_requests[3]):
            assert not request.get("tools"), "auxiliary request advertised effect authority"
        for request in (optional_requests[2], optional_requests[4]):
            assert request.get("tools") and 0 < request["max_completion_tokens"] < 16000, request.keys()
            assert any(message["role"] == "assistant" and message["content"] == optional_history for message in request["messages"])
            assert "AUX_INCOMPLETE_NEVER_CONTEXT" not in json.dumps(request["messages"])
        facts = entries(database)
        assert facts[:len(before)] == before, "optional failure rewrote existing history"
        assert not any(fact["kind"] == "compacted" for fact in facts), "rejected summary committed a cut"
        assert sum(fact["kind"] == "tool_result" for fact in facts) == 1, "auxiliary call gained execution authority"
        usage = [fact["data"]["usage"] for fact in facts if fact["kind"] == "uncommitted_usage"]
        assert len(usage) == 2 and sum(item["output_tokens"] for item in usage) == 200, usage
        assert facts[-1]["kind"] == "turn_ended" and facts[-1]["data"]["reason"] == "completed", facts[-1]
        reopened = subprocess.run([binary, "--session", database, "inspect"], env=env,
                                  stdin=subprocess.DEVNULL, capture_output=True, check=True, text=True, timeout=15)
        assert json.loads(reopened.stdout)["entries"] == facts and entries(database) == facts
        assert len(optional_requests) == 5, "passive reopening dispatched model work"
    print("Ion optional compaction failure, clamped coding effects, accounting and reopening: OK")


def exercise_active_result_reserve(work, endpoint):
    workspace = work / "active-result-reserve"
    workspace.mkdir()
    database = workspace / "session.sqlite"
    (workspace / "stdout.log").write_text(reserve_stdout)
    (workspace / "stderr.log").write_text(reserve_diagnostic)
    env = {key: os.environ[key] for key in ("PATH", "SHELL", "TMPDIR") if key in os.environ}
    env.update(HOME=str(workspace / "home"), ION_HOME=str(workspace / "ion"))

    def invoke(*args):
        result = subprocess.run([binary, *args], env=env, cwd=workspace, stdin=subprocess.DEVNULL,
                                capture_output=True, text=True, timeout=20)
        assert result.returncode == 0, (result.stdout, result.stderr)
        return result.stdout

    invoke("use", "fixture", "reserve-model", "--endpoint", endpoint, "--wire", "chat-completions",
           "--context-window", "8192", "--max-output-tokens", "512")
    reply = invoke("--session", database, "run", "Run the parser test and check its failure.")
    assert reply == "PARSER_FAILURE_OBSERVED\n", reply
    assert len(reserve_requests) == 2, "optional reserve compaction replaced the active test output"
    continuation = reserve_requests[-1]
    assert continuation["tools"] and continuation["max_completion_tokens"] == 512
    wire = continuation["messages"][-1]
    assert (wire["role"], wire["tool_call_id"]) == ("tool", "parser-test"), wire.keys()
    test = json.loads(wire["content"])
    assert test["is_error"] and test["result"]["output"].endswith("Command exited with code 1")
    assert reserve_diagnostic in test["result"]["output"]
    assert len(test["result"]["output"]) < len(reserve_stdout)

    before = entries(database)
    [observed] = [entry["data"]["result"]["outcome"] for entry in before if entry["kind"] == "tool_result"]
    assert observed["state"] == "observed" and observed["output"]["value"]["exit_code"] == 1
    assert observed["output"]["value"]["stdout"] == reserve_stdout + reserve_diagnostic
    assert not any(entry["kind"] == "compacted" for entry in before)
    assert json.loads(invoke("--session", database, "inspect"))["entries"] == before
    assert entries(database) == before and len(reserve_requests) == 2
    assert (workspace / "test-ran").read_text() == "ran"
    print("Ion active tool result: bounded failed-test tail reaches model without needing compaction: OK")


def exercise_result_window(work, endpoint):
    workspace = work / "test-window"
    workspace.mkdir()
    database = workspace / "session.sqlite"
    (workspace / "test.log").write_text(result_log)
    (workspace / "test.stderr").write_text(result_stderr)
    env = {key: os.environ[key] for key in ("PATH", "SHELL", "TMPDIR") if key in os.environ}
    env.update(HOME=str(workspace / "home"), ION_HOME=str(workspace / "ion"))

    def invoke(*args):
        result = subprocess.run([binary, *args], env=env, cwd=workspace, stdin=subprocess.DEVNULL,
                                capture_output=True, text=True, timeout=20)
        assert result.returncode == 0, (result.stdout, result.stderr)
        return result.stdout

    invoke("use", "fixture", "result-window-model", "--endpoint", endpoint, "--wire", "chat-completions",
           "--context-window", "8192", "--max-output-tokens", "512")
    assert invoke("--session", database, "run", "Run the parser integration test.") == result_stderr
    assert len(result_window_requests) == 2, "the oversized test result triggered a summary"
    before = json.loads(invoke("--session", database, "inspect"))["entries"]
    result = next(entry for entry in before if entry["kind"] == "tool_result")
    observed = result["data"]["result"]["outcome"]
    assert observed["state"] == "observed"
    value = observed["output"]["value"]
    assert value["stdout"] == result_log + result_stderr and value["stderr"] == "" and value["exit_code"] == 1
    wire = json.loads(result_window_requests[1]["messages"][-1]["content"])["result"]
    assert wire["entry"] == result["entry"]
    assert observed["projection"] == {"text": {"text": wire["output"], "truncated": True}}
    assert len(result_window_requests) == 2, "passive inspection generated"
    reply = invoke("--session", database, "run", "Read the saved diagnostic near row 500 without retesting.")
    assert reply == result_diagnostic + "\n"
    after = json.loads(invoke("--session", database, "inspect"))["entries"]
    assert after[:len(before)] == before
    assert len(result_window_requests) == 5 and all(request.get("tools") for request in result_window_requests)
    assert not any(entry["kind"] == "compacted" for entry in after)
    assert (workspace / "test-ran").read_text() == "ran"
    print("Ion oversized test result: inline diagnostic, exact saved output after reopen, no replay: OK")


def exercise_manual_shell_context(work, endpoint):
    workspace = work / "manual-shell"
    workspace.mkdir()
    database = workspace / "session.sqlite"
    env = {key: os.environ[key] for key in ("PATH", "SHELL") if key in os.environ}
    env.update(HOME=str(workspace / "home"), ION_HOME=str(workspace / "ion"), TMPDIR=str(workspace))
    diagnostic = "packing_test: expected 5 bundles, observed 4 🦀\n"
    colored_diagnostic = "\x1b[31;1m" + diagnostic.rstrip("\n") + "\x1b[0m\r\n"
    log = "".join(f"checked case {i:04}: the packing assignment kept its stripe unchanged\n" for i in range(1200)) + colored_diagnostic
    (workspace / "test.log").write_bytes(log.encode())
    # More invisible bytes than fit in the route's raw tail, but only two
    # visible lines. A late scrub would lose the first line.
    short_log = "FIRST_VISIBLE\r\n" + "\x1b[0m" * 4000 + "\x1b]8;;link-target\x07SMALL_RECEIPT\x1b]8;;\x1b\\\r\n"
    (workspace / "short.log").write_bytes(short_log.encode())

    def invoke(*args):
        return subprocess.run([binary, *args], cwd=workspace, env=env, check=True,
                              capture_output=True, text=True, timeout=20).stdout

    invoke("use", "fixture", "manual-shell-model", "--endpoint", endpoint, "--wire", "chat-completions",
           "--context-window", "8192", "--max-output-tokens", "512")
    with subprocess.Popen([binary, "--session", database, "rpc"], cwd=workspace, env=env,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0) as rpc:
        def read():
            assert select.select([rpc.stdout], [], [], 8)[0], "shell RPC timed out"
            return json.loads(rpc.stdout.readline())

        def shell(command, *, excluded=False):
            request = {"type": "shell", "id": "test", "command": command, "exclude_from_context": excluded}
            rpc.stdin.write(json.dumps(request).encode() + b"\n")
            response = read()
            assert response["success"] and response["data"]["disposition"] == "started", response
            record = read()
            while record["type"] != "shell_end":
                record = read()
            assert record["id"] == "test"
            return record

        try:
            assert read()["type"] == "ready"
            short = shell("cat short.log")
            long = shell("printf 'ran\\n' >> test-ran; printf 'TEST_STDOUT\\n'; cat test.log >&2; exit 7")
            private = shell("printf 'PRIVATE_RECEIPT\\n'", excluded=True)
            rpc.stdin.close()
            assert rpc.wait(timeout=8) == 0, rpc.stderr.read()
        finally:
            if rpc.poll() is None:
                rpc.kill()
                rpc.wait(timeout=8)

    assert short["status"] == private["status"] == "completed" and long["status"] == "failed"
    assert short["outcome"]["output"]["value"]["stdout"] == short_log
    output = long["outcome"]["output"]
    assert output["value"]["exit_code"] == 7 and output["value"]["stdout"] == "TEST_STDOUT\n"
    reference = output["artifacts"][output["value"]["stderr_artifact"]]
    with closing(sqlite3.connect(f"{database.as_uri()}?mode=ro", uri=True)) as db:
        retained = b"".join(chunk for chunk, in db.execute(
            "SELECT body FROM artifact_chunks WHERE artifact=? ORDER BY byte_offset", (reference["id"],)))
    assert reference["label"] == "stderr" and retained == log.encode()
    Path(output["value"]["stderr_file"]).unlink()
    before = entries(database)
    settled = [entry["data"] for entry in before if entry["kind"] == "user_shell_settled"]
    assert [item["outcome"] for item in settled] == [item["outcome"] for item in (short, long, private)]
    assert settled[0]["model_text"] == {"text": "FIRST_VISIBLE\nSMALL_RECEIPT\n", "truncated": False}
    assert "model_text" not in settled[2]
    tail = settled[1]["model_text"]
    assert tail["truncated"] and len(tail["text"].encode()) <= 8192
    assert not manual_shell_requests
    saved = database.read_bytes()
    assert json.loads(invoke("--session", database, "inspect"))["entries"] == before
    assert database.read_bytes() == saved and not manual_shell_requests
    assert invoke("--session", database, "run", "Why did my tests fail?") == "MANUAL_FAILURE_OBSERVED\n"
    request, = manual_shell_requests
    transcript = [message["content"] for message in request["messages"] if message["role"] == "user"]
    assert len(transcript) == 3 and "FIRST_VISIBLE\nSMALL_RECEIPT\n" in transcript[0] and transcript[2] == "Why did my tests fail?"
    assert all("\x1b" not in message and "\r" not in message for message in transcript)
    text = transcript[1]
    assert tail["text"] in text and diagnostic in text and "Command exited with code 7" in text
    assert "checked case 1199" in text and "checked case 0000" not in text
    assert f"Output truncated. The original observation is saved at Session entry {settled[1]['admission_entry']}" in text
    assert "PRIVATE_RECEIPT" not in json.dumps(request) and "stderr_file" not in text
    after = entries(database)
    assert after[:len(before)] == before and not any(item["kind"] == "compacted" for item in after)
    assert (workspace / "test-ran").read_text() == "ran\n"
    print("Ion shared manual shell: bounded failure after reopen, exact saved artifact, private elision and no replay: OK")


def exercise_read_window(work, endpoint):
    workspace = work / "read-window"
    target = workspace / "pkg"
    target.mkdir(parents=True)
    (target / "routes.js").write_bytes(read_window_source.encode())
    (target / "AGENTS.md").write_text("KEEP_ROUTE_RECORDS: keep routing records exact.\n")
    env = {key: os.environ[key] for key in ("PATH", "SHELL", "TMPDIR") if key in os.environ}
    env.update(HOME=str(workspace / "home"), ION_HOME=str(workspace / "ion"))
    database = workspace / "session.sqlite"

    def invoke(*args):
        result = subprocess.run([binary, *args], cwd=workspace, env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, text=True, timeout=20)
        assert result.returncode == 0, (result.stdout[-2000:], result.stderr)
        return result.stdout

    invoke("use", "fixture", "read-window-model", "--endpoint", endpoint, "--wire", "chat-completions",
           "--context-window", "8192", "--max-output-tokens", "512")
    assert invoke("--session", database, "run", "Inspect the routing records.") == "READ_PAGE_OK\n"
    before = entries(database)
    first, following = [fact["data"]["result"]["outcome"] for fact in before if fact["kind"] == "tool_result"]
    raw = first["output"]["value"]
    assert raw["content"] == read_window_source and not raw["has_more"]
    page = json.loads(read_window_requests[1]["messages"][-1]["content"])["result"]
    assert first["projection"] == {"page": page}
    assert raw["project_instructions"] == page["project_instructions"]
    assert following["projection"] == "observed", "a fitting read was paged"
    assert json.loads(invoke("--session", database, "inspect"))["entries"] == before
    assert entries(database) == before and len(read_window_requests) == 3
    assert invoke("--session", database, "run", "Confirm the saved pages; do not read again.") == "READ_PAGE_REOPEN_OK\n"
    after = entries(database)
    assert after[:len(before)] == before and len(read_window_requests) == 4
    assert not any(fact["kind"] in ("tool_result", "compacted") for fact in after[len(before):])
    print("Ion large source read: exact bounded page, advancing cursor, and retained original after reopen: OK")


def exercise_read_batch(work, endpoint):
    for count in (2, 4):
        workspace = work / f"read-batch-{count}"
        target = workspace / "pkg"
        target.mkdir(parents=True)
        (target / "AGENTS.md").write_text("Retain parcel descriptions exactly.\n")
        sources = {
            f"pkg/part-{index}.txt": "".join(
                f"line-{line:04}: module {index} maps parcels 🦀 using the observed inventory list\r\n"
                for line in range(90)
            ) for index in range(count)
        }
        for path, source in sources.items():
            (workspace / path).write_bytes(source.encode())
        env = {key: os.environ[key] for key in ("PATH", "SHELL", "TMPDIR") if key in os.environ}
        env.update(HOME=str(workspace / "home"), ION_HOME=str(workspace / "ion"))
        database = workspace / "session.sqlite"

        def invoke(*args):
            result = subprocess.run([binary, *args], cwd=workspace, env=env, stdin=subprocess.DEVNULL,
                                    capture_output=True, text=True, timeout=20)
            assert result.returncode == 0, (result.stdout[-2000:], result.stderr)
            return result.stdout

        invoke("use", "fixture", f"read-batch-{count}", "--endpoint", endpoint, "--wire", "chat-completions",
               "--context-window", "8192", "--max-output-tokens", "768")
        assert invoke("--session", database, "run", "Compare the parcel descriptions.") == "READ_BATCH_OK\n"
        requests = read_batch_requests[count]
        assert len(requests) == 2, (count, [bool(request.get("tools")) for request in requests])
        initial, next_request = requests
        assert initial["tools"] and next_request["tools"], "an auxiliary summary replaced the batch"
        results = [message for message in next_request["messages"] if message["role"] == "tool"]
        before = entries(database)
        saved = [fact["data"]["result"] for fact in before if fact["kind"] == "tool_result"]
        assert len(results) == len(saved) == count
        for (path, source), fact, message in zip(sources.items(), saved, results, strict=True):
            assert fact["call_id"] == message["tool_call_id"]
            outcome = fact["outcome"]
            raw = outcome["output"]["value"]
            view = json.loads(message["content"])["result"]
            assert raw["content"] == source and raw["path"] == view["path"] == path
            assert raw["base_digest"] == view["base_digest"]
            assert raw["project_instructions"] == view["project_instructions"]
            if count == 2:
                assert outcome["projection"] == "observed" and view == raw
            else:
                assert outcome["projection"] == {"page": view} and view["has_more"]
                assert view["start_line"] == 1 and view["next_line"] > 10
                assert view["content"] == "".join(source.splitlines(keepends=True)[:view["next_line"] - 1])
        assert not any(fact["kind"] == "compacted" for fact in before)
        snapshot = database.read_bytes()
        assert json.loads(invoke("--session", database, "inspect"))["entries"] == before
        assert database.read_bytes() == snapshot and len(read_batch_requests[count]) == 2
    print("Ion native read batches: full fitting reads, exact paged prefixes and scoped facts before compaction: OK")


def exercise_edit_window(work, endpoint):
    workspace = work / "edit-window"
    target = workspace / "pkg"
    target.mkdir(parents=True)
    (target / "route.txt").write_text(edit_window_source)
    (target / "AGENTS.md").write_text("KEEP_ADJACENT_LINES: repair the flag without changing neighboring data.\n")
    env = {key: os.environ[key] for key in ("PATH", "SHELL", "TMPDIR") if key in os.environ}
    env.update(HOME=str(workspace / "home"), ION_HOME=str(workspace / "ion"))

    def invoke(*args):
        return subprocess.run([binary, *args], cwd=workspace, env=env, check=True,
                              capture_output=True, text=True, timeout=20).stdout

    invoke("use", "fixture", "edit-window-model", "--endpoint", endpoint, "--wire", "chat-completions",
           "--context-window", "8192", "--max-output-tokens", "512")
    assert invoke("run", "Repair the routing flag and verify it.") == "REPAIR_OK\n"
    before = json.loads(invoke("--continue", "inspect"))["entries"]
    assert len(edit_window_requests) == 5
    rejected, observed = [entry["data"]["result"]["outcome"] for entry in before
                          if entry["kind"] == "tool_result" and entry["data"]["result"]["name"] == "edit"]
    assert rejected["state"] == "not_dispatched" and '"expected_types":["array"]' in rejected["reason"], rejected
    patch = observed["output"]["value"]["diff"]["text"]
    assert len(patch) > 28_000 and "+routing = on" in patch
    assert invoke("--continue", "run", "Confirm the saved result; do not rerun the test.") == "REOPEN_OK\n"
    after = json.loads(invoke("--continue", "inspect"))["entries"]
    assert after[:len(before)] == before and len(edit_window_requests) == 6
    assert (target / "route.txt").read_text() == edit_window_updated
    assert not any(entry["kind"] == "compacted" for entry in after)
    print("Ion native edit: type mismatch recovery, scoped wire receipt, exact retained patch, and reopen without replay: OK")


with tempfile.TemporaryDirectory(prefix="ion-headless-") as temporary:
    work = Path(temporary)
    env = {key: os.environ[key] for key in ("PATH", "SHELL", "TMPDIR") if key in os.environ}
    env.update(HOME=str(work / "home"), ION_HOME=str(work / "ion"), XDG_CONFIG_HOME=str(work / "config"), XDG_STATE_HOME=str(work / "state"))
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        endpoint = f"http://127.0.0.1:{server.server_port}/v1/chat/completions"
        subprocess.run([binary, "use", "headless-smoke", "model", "--endpoint", endpoint, "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        exercise_result_window(work, endpoint)
        exercise_manual_shell_context(work, endpoint)
        exercise_read_window(work, endpoint)
        exercise_read_batch(work, endpoint)
        exercise_edit_window(work, endpoint)
        exercise_active_result_reserve(work, endpoint)
        exercise_optional_compaction(work, endpoint)
        exercise_refusals(work, env)
        exercise_output_limit(work, env)
        exercise_output_limit(work, env, recovery=True)
        exercise_final_retirement(work, env)
        burst_workspace = work / "burst"
        burst_workspace.mkdir()
        burst = subprocess.run([binary, "--cwd", burst_workspace, "--json", "run", "BURST"], env=env, stdin=subprocess.DEVNULL, capture_output=True, timeout=15)
        assert burst.returncode == 0, burst.stderr
        burst_records = [json.loads(line) for line in burst.stdout.splitlines()]
        assert (burst_records[-1]["type"], burst_records[-1]["status"]) == ("run_end", "completed"), burst_records[-3:]
        visible = "".join(record["text"] for record in burst_records if record["type"] == "text_delta")
        gaps = [record for record in burst_records if record["type"] == "observation_gap"]
        # Provisional progress is bounded and may overflow even with a draining
        # reader if scheduling lets a burst get ahead. Loss must be explicit;
        # the committed final below must still be complete and exact.
        assert len(visible) <= 5000 and visible == "x" * len(visible), (len(visible), gaps)
        if len(visible) < 5000:
            assert gaps and sum(record["skipped"] for record in gaps) > 0, (len(visible), gaps)
        assert next(record["text"] for record in burst_records if record["type"] == "final") == "x" * 5000
        for direct_exits in (False, True):
            workspace = work / f"group-timeout-{direct_exits}"
            workspace.mkdir()
            child = subprocess.Popen([binary, "--cwd", workspace, "--json", "run", "GROUP_TIMEOUT" + (" DIRECT_EXIT" if direct_exits else "")], env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            try:
                stdout, stderr = child.communicate(timeout=10)
                assert child.returncode == 0, (stdout, stderr)
                database = session_database(work / "ion", workspace)
                facts = entries(database)
                results = [fact["data"]["result"]["outcome"] for fact in facts if fact["kind"] == "tool_result"]
                assert len(results) == 1 and results[0]["state"] == "observed", results
                output = results[0]["output"]["value"]
                assert output["timed_out"] and not output["cancelled"] and output["wait_error"] is None, output
                assert output["exit_code"] == (0 if direct_exits else None), output
                assert output["signal"] == (None if direct_exits else signal.SIGTERM), output
                assert facts[-1]["kind"] == "turn_ended" and facts[-1]["data"]["reason"] == "completed", facts[-1]
                descendant = int((workspace / "descendant.pid").read_text())
                wait_stopped(descendant)
                assert not alive(int((workspace / "native.pid").read_text())), "direct child was not reaped"
                # A fresh reader must recover exactly the same committed outcome.
                reopened = json.loads(subprocess.run([binary, "--cwd", workspace, "--session", database, "inspect"], env=env, capture_output=True, check=True).stdout)
                assert reopened["entries"] == facts, "read-only reopen changed the timeout outcome"
            finally:
                cleanup(child, workspace)
        for json_output, stop_signal in product((True, False), (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)):
            workspace = work / (("json" if json_output else "text") + f"-{stop_signal}")
            workspace.mkdir()
            command = [binary, "--cwd", workspace]
            if json_output:
                command.append("--json")
                json_pressure_started.clear()
            child, pipe, padding = pressured_run(command + ["run", "JSON_PRESSURE" if json_output else "TEXT_PRESSURE"], env, stdout=json_output)
            native_pid = None
            writer_probe = None
            try:
                if hasattr(fcntl, "F_SETPIPE_SZ"):
                    # Linux pipe page/atomic-write rules can stall a writer well
                    # below byte capacity. Probe kernel writability, without
                    # writing data or consuming the recipient's buffered output.
                    descriptor = 1 if json_output else 2
                    writer_probe = os.open(f"/proc/{child.pid}/fd/{descriptor}", os.O_WRONLY | os.O_NONBLOCK | os.O_CLOEXEC)
                deadline = time.monotonic() + 8
                previous = -1
                unchanged_since = time.monotonic()
                while time.monotonic() < deadline:
                    assert child.poll() is None, "headless exited before output pressure"
                    count = available(pipe)
                    if count != previous:
                        previous = count
                        unchanged_since = time.monotonic()
                    blocked = writer_probe is None or not select.select([], [writer_probe], [], 0)[1]
                    # The pipe is already full before Ion starts. JSON must
                    # observe the HTTP request, which follows durable Turn
                    # admission. Text must also observe both native effects.
                    started = json_pressure_started.is_set() if json_output else (workspace / "native.ready").exists()
                    if count > 0 and blocked and started and time.monotonic() - unchanged_since >= 0.2:
                        break
                    time.sleep(0.01)
                else:
                    raise AssertionError(f"fixture did not establish output pressure and required work: json={json_output}, available={previous}, started={started}")
                if not json_output:
                    # A prior cancelled Session must not become this test's
                    # oracle because a checkpoint/touch changed its file mtime.
                    previous = session_database(work / "ion", work / f"json-{stop_signal}")
                    stamp = time.time_ns() + 10_000_000_000
                    os.utime(previous, ns=(stamp, stamp))
                database = session_database(work / "ion", workspace)
                child.send_signal(stop_signal)
                deadline = time.monotonic() + 4
                facts = []
                while time.monotonic() < deadline:
                    facts = entries(database)
                    if facts and facts[-1]["kind"] == "turn_ended":
                        break
                    time.sleep(0.02)
                assert facts[-1]["kind"] == "turn_ended" and facts[-1]["data"]["reason"] == "cancelled", "output pressure prevented durable headless cancellation"
                if (workspace / "native.pid").exists():
                    native_pid = int((workspace / "native.pid").read_text())
                    assert not alive(native_pid), "headless settled before reaping owned native work"
                    descendant = int((workspace / "descendant.pid").read_text())
                    wait_stopped(descendant)
                if writer_probe is not None:
                    os.close(writer_probe)
                    writer_probe = None
                while padding:
                    data = pipe.read(padding)
                    assert data and data == b"x" * len(data), "fixture padding was not preserved"
                    padding -= len(data)
                stdout, stderr = child.communicate(timeout=8)
                assert child.returncode == 1, (stdout, stderr)
                if json_output:
                    records = [json.loads(line) for line in stdout.splitlines()]
                    assert records[0]["type"] == "session", records
                    end = records[-1]
                    assert end["type"] == "run_end" and end["status"] == "cancelled", records[-3:]
                    assert end["inputs"] == [
                        {"disposition": "settled", "turn": 1, "status": "cancelled", "stop_requested": True},
                    ], end
                    assert sum(record["type"] == "turn_ended" for record in records) == 1
                else:
                    assert stdout == b"", "headless published an uncommitted final answer"
                    assert (workspace / "effects").read_text() == "ONCE\n"
                    assert not (workspace / "unused").exists()
                    outcomes = [fact["data"]["result"]["outcome"]["state"] for fact in facts if fact["kind"] == "tool_result"]
                    assert outcomes[0] == "observed" and outcomes[-1] == "not_dispatched", outcomes
            finally:
                if writer_probe is not None:
                    os.close(writer_probe)
                cleanup(child, workspace)
        # Plain passive inspection never acquired a startup terminal and must
        # retain default TERM handling, even with its output pipe left unread.
        workspace = work / f"text-{signal.SIGTERM}"
        database = session_database(work / "ion", workspace)
        snapshot = entries(database)
        child = subprocess.Popen([binary, "--session", database, "inspect"], env=env,
                                 stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            if hasattr(fcntl, "F_SETPIPE_SZ"):
                fcntl.fcntl(child.stdout.fileno(), fcntl.F_SETPIPE_SZ, 4096)
            deadline = time.monotonic() + 5
            previous, unchanged_since = -1, time.monotonic()
            while time.monotonic() < deadline:
                assert child.poll() is None, "inspection exited before owned output pressure"
                count = available(child.stdout)
                if count != previous:
                    previous, unchanged_since = count, time.monotonic()
                if count >= 4096 and time.monotonic() - unchanged_since >= 0.2:
                    break
                time.sleep(0.01)
            else:
                raise AssertionError("passive inspection did not establish output pressure")
            child.send_signal(signal.SIGTERM)
            stdout, stderr = child.communicate(timeout=5)
            assert child.returncode == -signal.SIGTERM, (child.returncode, stdout, stderr)
            assert entries(database) == snapshot, "passive termination changed recorded work"
        finally:
            if child.poll() is None:
                child.kill()
            child.communicate(timeout=5)
        for json_output in (True, False):
            workspace = work / ("broken-json" if json_output else "broken-text")
            workspace.mkdir()
            command = [binary, "--cwd", workspace]
            if json_output:
                command.append("--json")
            # Establish backpressure independently of the size of human tool previews.
            # This test drops a reader while publication is pending, not an idle pipe.
            child, pipe, _ = pressured_run(command + ["run", "TEXT_PRESSURE"], env, stdout=json_output)
            try:
                deadline = time.monotonic() + 8
                while not (workspace / "native.ready").exists() and time.monotonic() < deadline:
                    assert child.poll() is None, "headless exited before native work started"
                    time.sleep(0.01)
                assert (workspace / "native.ready").exists(), "native fixture did not start"
                native_pid = int((workspace / "native.pid").read_text())
                pipe.close()
                if json_output:
                    child.stdout = None
                else:
                    child.stderr = None
                stdout, stderr = child.communicate(timeout=8)
                assert child.returncode == 1, (child.returncode, stdout, stderr)
                assert not alive(native_pid), "broken output dropped owned native work"
                database = session_database(work / "ion", workspace)
                facts = entries(database)
                assert facts[-1]["kind"] == "turn_ended" and facts[-1]["data"]["reason"] == "cancelled", facts[-1]
                outcomes = [fact["data"]["result"]["outcome"] for fact in facts if fact["kind"] == "tool_result"]
                assert [outcome["state"] for outcome in outcomes] == ["observed", "observed", "not_dispatched"], outcomes
                assert outcomes[1]["output"]["value"]["cancelled"] is True, outcomes[1]
                assert (workspace / "effects").read_text() == "ONCE\n" and not (workspace / "unused").exists()
            finally:
                cleanup(child, workspace)
    finally:
        server.shutdown()
        server.server_close()
print("Ion headless backpressure cancellation and durable settlement: OK")
