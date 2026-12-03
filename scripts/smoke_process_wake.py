"""Offline built-CLI smoke: a watched process wakes its idle Session exactly once."""

import json
import os
import select
import shlex
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from uuid import UUID

ROOT = Path(__file__).resolve().parent.parent
BINARY = Path(os.environ.get("ION_SMOKE_BIN", ROOT / "target/debug/ion")).resolve()
TIMEOUT = 15
PROMPT = "Start the managed test and return without waiting. When it finishes, record its result."
STARTED = "Test started; returning without waiting."
FINISHED = "Recorded the joined test result."
NOTICE = "Automated managed-work readiness (not a user instruction)."
REPORT = "wake-report.txt"


def alive(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def tool(call_id, name, **arguments):
    return {"tool_calls": [{"index": 0, "id": call_id, "type": "function",
                            "function": {"name": name, "arguments": json.dumps(arguments)}}]}


def message_text(message):
    content = message["content"]
    if isinstance(content, str):
        return content
    return "".join(part["text"] for part in content if part["type"] == "text")


def entries(view, kind):
    return [fact["data"] for fact in view["entries"] if fact["kind"] == kind]


class Rpc:
    def __init__(self, child):
        self.child = child
        self.buffer = bytearray()
        self.records = []
        self.serial = 0

    def read(self, deadline):
        while (end := self.buffer.find(b"\n")) < 0:
            assert select.select([self.child.stdout], [], [], max(0, deadline - time.monotonic()))[0], "RPC read timed out"
            chunk = os.read(self.child.stdout.fileno(), 65536)
            if not chunk:
                assert not self.buffer, self.buffer
                return None
            self.buffer.extend(chunk)
        record = json.loads(self.buffer[:end])
        del self.buffer[:end + 1]
        self.records.append(record)
        return record

    def wait(self, kind, **fields):
        deadline = time.monotonic() + TIMEOUT
        while time.monotonic() < deadline:
            record = self.read(deadline)
            assert record is not None, ("unexpected RPC EOF", kind, self.child.poll())
            assert record["type"] not in ("publication_gap", "operation_failed"), record
            if record["type"] == kind and all(record.get(key) == value for key, value in fields.items()):
                return record
        raise AssertionError(("missing RPC record", kind, fields))

    def request(self, kind, **fields):
        self.serial += 1
        identity = str(self.serial)
        self.child.stdin.write(json.dumps({"type": kind, "id": identity, **fields}).encode() + b"\n")
        self.child.stdin.flush()
        reply = self.wait("response", id=identity)
        assert reply["success"], reply
        return reply["data"]

    def finish(self):
        self.child.stdin.close()
        deadline = time.monotonic() + TIMEOUT
        while self.read(deadline) is not None:
            assert time.monotonic() < deadline, "RPC did not close at EOF"
        assert self.child.wait(timeout=TIMEOUT) == 0, "RPC exited unsuccessfully"


FRESH = "Confirm the new input is live without handling the old process"
RECHECK = "Join my original process and summarize its exit, without running it again"


class Case:
    def __init__(self, root, composed, revocation=None):
        self.composed = composed
        self.revocation = revocation
        self.workspace = root / "workspace"
        self.workspace.mkdir()
        self.env = {"PATH": os.environ.get("PATH", os.defpath), "HOME": str(root / "home"),
                    "ION_HOME": str(root / "ion"), "XDG_CONFIG_HOME": str(root / "config"),
                    "XDG_STATE_HOME": str(root / "state"), "TMPDIR": str(root / "tmp")}
        Path(self.env["HOME"]).mkdir()
        Path(self.env["TMPDIR"]).mkdir()
        self.starts = self.workspace / "process-starts"
        self.release = self.workspace / "process-release"
        self.cancel = self.workspace / "process-cancel"
        self.report = self.workspace / REPORT
        self.session = self.process = self.pid = None
        self.requests = 0
        self.failures = []
        self.results = {}

    def run(self, *args):
        result = subprocess.run([BINARY, *args], cwd=self.workspace, env=self.env,
                                capture_output=True, text=True, timeout=TIMEOUT)
        assert result.returncode == 0, result.stderr
        return result.stdout

    def command(self):
        # An append-only ledger catches a second spawn even if the model never
        # sees it. Only the harness creates the release file. Cancel/timeout
        # and the absolute directory check keep a failed smoke from leaking work.
        return f'''set -eu
printf '%s\\n' "$$" >> process-starts
attempt=0
while [ ! -f process-release ]; do
    [ ! -e process-cancel ] && [ -d {shlex.quote(str(self.workspace))} ] && [ "$attempt" -lt 1500 ] || exit 98
    attempt=$((attempt + 1))
    sleep 0.02
done
printf 'PROCESS_STDOUT:%s\\n' "$$"
exit 7'''

    def read_pid(self):
        deadline = time.monotonic() + TIMEOUT
        while time.monotonic() < deadline:
            if self.starts.exists():
                data = self.starts.read_text()
                if data.endswith("\n"):
                    assert len(data.splitlines()) == 1, data
                    return int(data)
            time.sleep(0.01)
        raise AssertionError("managed command never recorded its PID")

    def respond(self, body, step):
        messages = body["messages"]
        users = [message_text(message) for message in messages if message["role"] == "user"]
        assert 0 <= step < 6, ("unexpected model request", step)
        if step < 2:
            assert users == [PROMPT], users
            assert not self.release.exists(), "released during the human Turn"
        elif self.revocation:
            return self.respond_after_revocation(messages, users, step)
        else:
            assert len(users) == 2 and users[0] == PROMPT, users
            notice = users[1]
            coordinate = f"Source Session {self.session}; process {self.process}; exit code 7."
            assert notice.startswith(NOTICE) and notice.splitlines()[1:] == [coordinate], notice
            assert self.release.is_file() and self.pid and not alive(self.pid), "wake preceded actual child reap"
            assert f"PROCESS_STDOUT:{self.pid}" not in notice, "readiness disclosed retained stdout"

        def result(call_id):
            message = messages[-1]
            assert message["role"] == "tool" and message["tool_call_id"] == call_id, message
            envelope = json.loads(message["content"])
            assert envelope["is_error"] is False, envelope
            value = envelope["result"]
            self.results[call_id] = value
            return value

        if step == 0:
            schemas = {item["function"]["name"]: item["function"]["parameters"] for item in body["tools"]}
            expected = {"bash", "process", "write"} | ({"code_mode"} if self.composed else set())
            assert set(schemas) == expected, schemas.keys()
            assert "notify" not in schemas["bash"]["properties"], schemas["bash"]
            branches = {branch["properties"]["action"]["const"]: branch for branch in schemas["process"]["oneOf"]}
            start = branches.pop("start")
            assert start["properties"].get("notify", {}).get("type") == "boolean", start
            assert "notify" not in start["required"], start
            for branch in branches.values():
                assert branch["additionalProperties"] is False and "notify" not in branch["properties"], branch
            launch = {"action": "start", "command": self.command(), "notify": True}
            if self.composed:
                return tool("start", "code_mode", code=f"return (await tools.process({json.dumps(launch)})).value;")
            return tool("start", "process", **launch)
        if step == 1:
            started = result("start")
            if self.composed:
                assert started["calls"] == 1 and started["failed_calls"] == 0, started
                started = started["result"]
            assert started["backend"] == "pipe" and started["running"] is True, started
            assert started["joined"] is False and started["exit"] is None, started
            self.process = started["id"]
            UUID(self.process)
            return {"content": STARTED}
        if step == 2:
            assert messages[-1]["role"] == "user" and message_text(messages[-1]) == notice, messages[-1]
            assert not self.report.exists(), "report existed before the automated Turn"
            return tool("inspect", "process", action="inspect", id=self.process)
        stdout = f"PROCESS_STDOUT:{self.pid}\n"
        if step == 3:
            status = result("inspect")  # Deliberately no process wait or acknowledgement.
            assert status["id"] == self.process and status["joined"] is True and status["running"] is False, status
            assert status["exit"] == {"exit_code": 7, "signal": None, "wait_error": None}, status
            assert status["supervision_error"] is None, status
            for stream, length in (("stdout", len(stdout)), ("stderr", 0)):
                assert status[stream] == {"complete": True, "total_bytes": length, "capture_error": None}, status
            return tool("read", "process", action="read", id=self.process, stream="stdout")
        if step == 4:
            capture = result("read")
            assert capture["id"] == self.process and capture["stream"] == "stdout", capture
            assert capture["offset"] == capture["first_available"] == capture["gap_bytes"] == 0, capture
            assert capture["complete"] is True and capture["capture_error"] is None, capture
            assert capture["encoding"] == "utf8" and capture["lossy"] is False, capture
            assert capture["text"] == stdout, capture
            assert capture["next_offset"] == capture["captured_bytes"] == capture["total_bytes"] == len(stdout), capture
            assert not self.report.exists(), "report existed before the write"
            exit_code = self.results["inspect"]["exit"]["exit_code"]
            return tool("write", "write", path=REPORT, content=f"exit={exit_code}\n{capture['text']}")
        result("write")
        assert self.report.read_bytes() == f"exit=7\n{stdout}".encode()
        return {"content": FINISHED}

    def respond_after_revocation(self, messages, users, step):
        original = [PROMPT, FRESH] if self.revocation == "Stop" else [PROMPT]
        if step == 2:
            expected = original if self.revocation == "Stop" else [FRESH]
            assert users == expected and not self.release.exists(), users
            return {"content": "FRESH_READY"}
        assert users == original + [RECHECK], users
        if step == 3:
            assert not alive(self.pid), "manual inspection preceded child reap"
            return tool("wait-after-revocation", "process", action="wait", id=self.process, timeout_ms=1000)
        assert step == 4, (step, users)
        tail = messages[-1]
        assert tail["role"] == "tool" and tail["tool_call_id"] == "wait-after-revocation", tail
        envelope = json.loads(tail["content"])
        remaining = envelope["result"]
        assert not envelope["is_error"] and remaining["joined"] and remaining["exit"]["exit_code"] == 7, envelope
        return {"content": "MANUAL_JOIN_OK"}

    def handler(self):
        case = self

        class Provider(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                step = case.requests
                case.requests += 1
                self.connection.settimeout(TIMEOUT)
                try:
                    assert self.path == "/v1/chat/completions", self.path
                    body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                    delta = case.respond(body, step)
                    finish = "tool_calls" if "tool_calls" in delta else "stop"
                    payload = b"".join(
                        b"data: " + json.dumps({"id": "process-wake", "choices": [choice]}).encode() + b"\n\n"
                        for choice in ({"index": 0, "delta": delta, "finish_reason": None},
                                       {"index": 0, "delta": {}, "finish_reason": finish})
                    ) + b"data: [DONE]\n\n"
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                except Exception as error:
                    case.failures.append((step, repr(error)))
                    self.send_error(500, "process wake fixture assertion failed")

        return Provider

    def exercise(self, rpc):
        ready = rpc.wait("ready")
        assert ready["persisted"] is True, ready
        self.session = ready["session"]
        UUID(self.session)
        assert rpc.request("get_state")["completion_delivery"] == "wake"
        admission = rpc.request("prompt", message=PROMPT)  # The only human input.
        assert admission == {"disposition": "started", "turn": 1}, admission
        first = rpc.wait("turn_end")
        assert first["turn"] == 1 and first["status"] == "completed" and first["text"] == STARTED, first
        assert not first.get("automated"), first
        self.pid = self.read_pid()
        idle = rpc.request("get_state")
        assert not idle["busy"] and idle["pending_wake"], idle
        before = rpc.request("inspect")
        assert before["unfinished"] is None and before["last_end"] == [1, "completed"], before["last_end"]
        assert [start["turn"] for start in entries(before, "turn_started")] == [1]
        assert self.requests == 2 and not self.release.exists() and not self.report.exists()
        assert alive(self.pid), "child exited before the independently released gate"
        if self.revocation:
            self.exercise_revocation(rpc)
            return
        self.release.touch()

        wake = rpc.wait("automated_turn_started")
        assert wake["turn"] == 2 and "id" not in wake, wake
        second = rpc.wait("turn_end")
        assert second["turn"] == 2 and second["status"] == "completed" and second["text"] == FINISHED, second
        assert second["automated"] is True and "id" not in second, second
        assert not rpc.request("get_state")["busy"], "Session did not return to idle after the wake"
        committed = rpc.request("inspect")
        # Close and drain the real client, then read the saved journal independently.
        rpc.finish()
        reopened = json.loads(self.run("--session", self.session, "inspect"))
        assert reopened["entries"] == committed["entries"], "journal changed after wake settlement"
        assert reopened["id"] == self.session and reopened["unfinished"] is None
        starts = entries(reopened, "turn_started")
        assert [start["turn"] for start in starts] == [1, 2], starts
        assert not starts[0].get("completion")
        assert starts[1]["completion"] == [{"source_session": self.session, "process": self.process,
                                             "exit": {"kind": "code", "code": 7}, "supervision_failed": False}], starts[1]
        assert not entries(reopened, "completion"), "wake also delivered an in-Turn readiness notice"
        assert entries(reopened, "turn_ended") == [{"turn": n, "reason": "completed"} for n in (1, 2)]
        order = [(fact["kind"], fact["data"]["turn"]) for fact in reopened["entries"]
                 if fact["kind"] in ("turn_started", "tool_result", "turn_ended")]
        assert order == [("turn_started", 1), ("tool_result", 1), ("turn_ended", 1),
                         ("turn_started", 2), ("tool_result", 2), ("tool_result", 2),
                         ("tool_result", 2), ("turn_ended", 2)], order
        results = entries(reopened, "tool_result")
        assert [(fact["turn"], fact["result"]["call_id"], fact["result"]["name"]) for fact in results] == [
            (1, "start", "code_mode" if self.composed else "process"),
            (2, "inspect", "process"), (2, "read", "process"), (2, "write", "write")]
        children = entries(reopened, "child_tool_result")
        if self.composed:
            assert len(children) == 1 and children[0]["outcome"]["state"] == "observed", children
        else:
            assert not children, children
        for fact in results:
            result = fact["result"]
            observed = result["outcome"]
            assert observed["state"] == "observed" and observed["output"]["is_error"] is False, result
            value = observed["output"]["value"]
            if result["name"] == "write":
                assert observed["projection"] == {"without_fields": ["diff"]}, result
                assert "+exit=7\n+PROCESS_STDOUT:" in value["diff"]["text"], result
                value = {key: field for key, field in value.items() if key != "diff"}
            assert value == self.results[result["call_id"]], result
        assert [record["turn"] for record in rpc.records if record["type"] == "automated_turn_started"] == [2]
        assert [record["turn"] for record in rpc.records if record["type"] == "turn_end"] == [1, 2]
        assert self.requests == 6 and not self.failures, (self.requests, self.failures)
        self.assert_effects()

    def exercise_revocation(self, rpc):
        if self.revocation == "Stop":
            assert rpc.request("abort") == {"disposition": "requested"}
            fresh_turn, manual_turn = 2, 3
        else:
            other = rpc.request("new_session")["session"]
            assert other != self.session
            fresh_turn, manual_turn = 1, 2
        assert alive(self.pid), "revoking a wake grant should leave the managed process alone"
        idle = rpc.request("get_state")
        assert not idle["busy"] and not idle["pending_wake"], idle
        assert rpc.request("prompt", message=FRESH) == {"disposition": "started", "turn": fresh_turn}
        fresh = rpc.wait("turn_end")
        assert fresh["turn"] == fresh_turn and fresh["text"] == "FRESH_READY" and not fresh.get("automated"), fresh
        self.release.touch()
        deadline = time.monotonic() + TIMEOUT
        while alive(self.pid):
            assert time.monotonic() < deadline, "released process was not reaped"
            time.sleep(0.01)
        if self.revocation == "binding replacement":
            assert rpc.request("switch_session", session=self.session)["session"] == self.session
            assert not rpc.request("get_state")["pending_wake"]
        assert rpc.request("prompt", message=RECHECK) == {"disposition": "started", "turn": manual_turn}
        last = rpc.wait("turn_end")
        assert last["turn"] == manual_turn and last["text"] == "MANUAL_JOIN_OK" and not last.get("automated"), last
        rpc.finish()
        view = json.loads(self.run("--session", self.session, "inspect"))
        assert view["last_end"] == [manual_turn, "completed"] and view["unfinished"] is None
        starts = entries(view, "turn_started")
        assert [start["turn"] for start in starts] == list(range(1, manual_turn + 1)), starts
        assert not any(start.get("completion") for start in starts) and not entries(view, "completion"), view["entries"]
        if self.revocation == "binding replacement":
            parked = json.loads(self.run("--session", other, "inspect"))
            assert parked["last_end"] == [1, "completed"] and not entries(parked, "completion"), parked
            assert [start.get("completion") for start in entries(parked, "turn_started")] == [None]
        assert not any(record["type"] == "automated_turn_started" for record in rpc.records)
        assert self.requests == 5 and not self.failures, (self.requests, self.failures)
        assert self.starts.read_bytes() == f"{self.pid}\n".encode() and not self.report.exists()

    def assert_effects(self):
        assert self.starts.read_bytes() == f"{self.pid}\n".encode(), "managed command ran more than once"
        assert self.report.read_bytes() == f"exit=7\nPROCESS_STDOUT:{self.pid}\n".encode()

    def exercise_headless(self, rpc):
        ready = rpc.wait("session")
        self.session = ready["id"]
        self.pid = self.read_pid()
        deadline = time.monotonic() + TIMEOUT
        while True:
            assert rpc.child.poll() is None, "headless run exited before the watched job"
            view = json.loads(self.run("--session", self.session, "inspect"))
            if view["last_end"] == [1, "completed"]:
                break
            assert time.monotonic() < deadline, "original Turn did not settle"
            time.sleep(0.02)
        assert alive(self.pid) and not self.release.exists() and self.requests == 2
        self.release.touch()
        end = rpc.wait("run_end")
        assert end["status"] == "completed" and len(end["inputs"]) == 1, end
        assert end["inputs"][0]["turn"] == 1, end
        assert rpc.child.wait(timeout=TIMEOUT) == 0
        view = json.loads(self.run("--session", self.session, "inspect"))
        assert view["last_end"] == [2, "completed"] and view["unfinished"] is None
        first, wake = entries(view, "turn_started")
        assert first["turn"] == 1 and not first.get("completion")
        assert wake["turn"] == 2 and wake["completion"][0]["process"] == self.process
        assert self.requests == 6 and not self.failures, (self.requests, self.failures)
        self.assert_effects()


def smoke(mode):
    composed, headless = mode == "Code Mode", mode == "headless"
    revocation = mode if mode in ("Stop", "binding replacement") else None
    with tempfile.TemporaryDirectory(prefix="ion-process-wake-") as temporary:
        root = Path(temporary).resolve()
        case = Case(root, composed, revocation)
        with HTTPServer(("127.0.0.1", 0), case.handler()) as server:
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
            try:
                case.run("use", "fixture", "process-wake", "--wire", "chat-completions",
                         "--endpoint", f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
                stderr_path = root / "rpc.stderr"
                with stderr_path.open("wb") as stderr:
                    tools = ["--code-mode", "--tools", "bash,process,write,code_mode"] if composed else ["--tools", "bash,process,write"]
                    invocation = ["--json", "run", PROMPT] if headless else ["rpc"]
                    child = subprocess.Popen([BINARY, "--completion-delivery", "wake", *tools, *invocation],
                                             cwd=case.workspace, env=case.env,
                                             stdin=subprocess.DEVNULL if headless else subprocess.PIPE,
                                             stdout=subprocess.PIPE, stderr=stderr)
                    rpc = Rpc(child)
                    try:
                        if headless:
                            case.exercise_headless(rpc)
                        else:
                            case.exercise(rpc)
                    except BaseException:
                        print("provider failures:", case.failures, "requests:", case.requests, flush=True)
                        print("recent RPC records:", [repr(record)[:500] for record in rpc.records[-6:]], flush=True)
                        print("Ion stderr:", stderr_path.read_text(errors="replace"), flush=True)
                        raise
                    finally:
                        if child.stdin is not None:
                            child.stdin.close()
                        if child.poll() is None:
                            case.cancel.touch()
                            try:
                                child.wait(timeout=5)
                            except subprocess.TimeoutExpired:
                                child.kill()
                                child.wait(timeout=5)
                        child.stdout.close()
            finally:
                server.shutdown()
                worker.join(timeout=5)
                assert not worker.is_alive(), "fixture server did not stop"
    outcome = "old wake withdrawn; original process joins without replay" if revocation else "joined nonzero exit and stdout; one autonomous write; no rerun"
    print(f"managed process wake ({mode}): {outcome}: OK")


if __name__ == "__main__":
    for mode in ("direct", "Code Mode", "headless", "Stop", "binding replacement"):
        smoke(mode)
