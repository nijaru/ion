"""Exercise the built CLI with a live in-memory Session and no Ion capture files."""
import errno
import fcntl
import json
import os
import pty
import select
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from terminal_fixture import CursorReplies, drain_terminal
from terminal_style import program_ready

root = Path(__file__).resolve().parent.parent
binary = Path(os.environ.get("ION_SMOKE_BIN", root / "target/debug/ion")).resolve()
requests = []


def no_storage():
    assert not (home / "sessions").exists(), list(home.rglob("*"))
    assert not list(temp.rglob("*")), list(temp.rglob("*"))


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        no_storage()  # Also check while operations are alive, not only at exit.
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.append(body)
        messages = body["messages"]
        user = next(message["content"] for message in reversed(messages) if message["role"] == "user")
        assert not any(tool["function"]["name"] == "subagent" for tool in body.get("tools", []))
        call = None
        if user == "MEMORY_CODING":
            if messages[-1]["role"] == "user":
                call = ("read", {"path": "note.txt"})
            else:
                tool = messages[-1]
                if tool["tool_call_id"] == "read":
                    assert "original-line" in tool["content"], tool
                    call = ("edit", {"path": "note.txt", "edits": [{"oldText": "original-line", "newText": "changed-line"}]})
                elif tool["tool_call_id"] == "edit":
                    assert (workspace / "note.txt").read_text() == "changed-line\n"
                    call = ("bash", {"command": "grep -qx changed-line note.txt && python3 -B -c 'import sys; sys.stdout.buffer.write(b\"MEMORY_BEGIN\" + b\"a\" * 80000 + bytes([255]) + b\"MEMORY_END\")'"})
                else:
                    assert tool["tool_call_id"] == "bash", tool
                    view = json.loads(tool["content"])["result"]
                    assert "MEMORY_BEGIN" not in view["output"] and "MEMORY_END" in view["output"]
                    assert "entry" in view and "stdout_file" not in view
        elif user == "MEMORY_OVER_BUDGET":
            if messages[-1]["role"] == "user":
                call = ("bash", {"command": "python3 -B -c 'print(\"BEGIN_QUOTA\" + \"z\" * (17 * 1024 * 1024) + \"END_QUOTA\")'"})
            else:
                assert messages[-1]["tool_call_id"] == "bash"
                result = json.loads(messages[-1]["content"])["result"]
                assert "BEGIN_QUOTA" not in result["output"] and "END_QUOTA" in result["output"]
                assert "entry" in result and "stdout_file" not in result
        elif user == "MEMORY_FOLLOWUP":
            assert any(message.get("content") == "MEMORY_HEADLESS" for message in messages), messages
        else:
            assert user in ("MEMORY_HEADLESS", "MEMORY_TUI"), user
        if call:
            name, arguments = call
            delta = {"tool_calls": [{"index": 0, "id": name, "type": "function",
                                     "function": {"name": name, "arguments": json.dumps(arguments)}}]}
            reason = "tool_calls"
        else:
            delta = {"content": "DONE_" + user}
            reason = "stop"
        events = [{"id": "fixture", "choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
                  {"id": "fixture", "choices": [{"index": 0, "delta": {}, "finish_reason": reason}]}]
        payload = b"".join(b"data: " + json.dumps(event).encode() + b"\n\n" for event in events) + b"data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


with tempfile.TemporaryDirectory(prefix="ion-no-session-") as temporary:
    work = Path(temporary).resolve()
    workspace, home, temp = (work / name for name in ("work", "ion", "tmp"))
    for directory in (workspace, home, temp):
        directory.mkdir()
    env = {key: os.environ[key] for key in ("PATH", "SHELL") if key in os.environ}
    env.update(ION_HOME=str(home), HOME=str(work / "home"), TMPDIR=str(temp),
               XDG_CONFIG_HOME=str(work / "config"), XDG_STATE_HOME=str(work / "state"))
    (workspace / "note.txt").write_text("original-line\n")

    def run(*args, check=True):
        return subprocess.run([binary, *args], cwd=workspace, env=env, check=check,
                              capture_output=True, text=True, timeout=25)

    # This real stdio peer emits diagnostics even before a tool is invoked.
    peer = workspace / "diagnostic-peer.py"
    peer.write_text('''import json, sys
print("owned memory-only diagnostic", file=sys.stderr, flush=True)
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name":"diagnostic", "version":"1"}}
    else:
        assert request["method"] == "tools/list", request
        result = {"tools": []}
    print(json.dumps({"jsonrpc":"2.0", "id":request["id"], "result":result}), flush=True)
''')
    run("mcp", "add", "diagnostic", sys.executable, "--", "-B", peer)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    worker = threading.Thread(target=server.serve_forever, daemon=True)
    worker.start()
    try:
        run("use", "memory", "fixture", "--endpoint", f"http://127.0.0.1:{server.server_port}/v1/chat/completions", "--wire", "chat-completions")
        for flag in ("--continue", "--resume", f"--session={work / 'forbidden.sqlite'}"):
            denied = run("--no-session", flag, "run", "MUST_NOT_RUN", check=False)
            assert denied.returncode and "--no-session conflicts" in denied.stderr, denied
        no_storage()
        child = subprocess.Popen([binary, "rpc", "--no-session"], cwd=workspace, env=env,
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        try:
            def record():
                assert select.select([child.stdout], [], [], 15)[0], "RPC read deadline"
                line = child.stdout.readline()
                assert line, (child.poll(), child.stderr.read() if child.poll() is not None else "RPC EOF")
                return json.loads(line)

            def until(predicate):
                for _ in range(500):
                    value = record()
                    if predicate(value):
                        return value
                raise AssertionError("RPC condition not reached")

            def call(command, success=True, **fields):
                child.stdin.write((json.dumps({"type": command, "id": command, **fields}) + "\n").encode())
                reply = until(lambda value: value["type"] == "response" and value.get("id") == command)
                assert reply["success"] == success, reply
                return reply.get("data") if success else reply["error"]

            ready = record()
            assert ready["type"] == "ready" and ready["persisted"] is False, ready
            id_ = ready["session"]
            key = {"scope": "smoke", "id": "original"}
            started = call("submit_request", key=key, message="MEMORY_CODING")
            assert started["disposition"] == "started", started
            outcome = until(lambda value: value["type"] == "turn_end")
            assert outcome["status"] == "completed", outcome
            assert len(requests) == 4
            state = call("get_state")
            assert not state["persisted"] and state["session"] == id_
            assert any(server["name"] == "diagnostic" and server["status"] == "available"
                       for server in state["mcp_servers"]), state["mcp_servers"]
            view = call("inspect")
            assert "DONE_MEMORY_CODING" in json.dumps(view) and view["unfinished"] is None
            results = [entry["data"]["result"] for entry in view["entries"] if entry["kind"] == "tool_result"]
            output = next(result for result in results if result["call_id"] == "bash")["outcome"]["output"]
            assert output["artifacts"][0]["bytes"] > 80000 and "stdout_file" not in output["value"], output
            assert "MEMORY_BEGIN" in output["value"]["stdout"] and "MEMORY_END" in output["value"]["stdout"]
            receipt = call("get_request", key=key)["receipt"]
            assert receipt["end"] == "completed", receipt
            repeat = call("submit_request", key=key, message="MEMORY_CODING")
            assert repeat["receipt"] == receipt and repeat["disposition"] == "existing" and len(requests) == 4
            assert call("get_context")["position"]["session"] == id_
            assert len(call("list_turns")) == 1
            assert "nonpersistent" in call("switch_session", success=False, session=id_)
            clone = call("clone_session")["session"]
            assert clone != id_ and call("get_request", key=key)["receipt"] is None
            assert "MEMORY_END" in json.dumps(call("inspect"))
            fork = call("fork", turn=1, after=True)["session"]
            assert fork != clone and len(call("list_turns")) == 1
            assert call("new_session")["session"] != fork and not call("list_turns")
            no_storage()
            child.stdin.close()
            assert child.wait(timeout=12) == 0, child.stderr.read()
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=8)
            for stream in (child.stdin, child.stdout, child.stderr):
                stream.close()
        no_storage()
        headless = run("run", "--no-session", "--json", "MEMORY_HEADLESS", "MEMORY_FOLLOWUP")
        records = [json.loads(line) for line in headless.stdout.splitlines()]
        session = next(value for value in records if value["type"] == "session")
        assert session["persisted"] is False
        end = records[-1]
        assert end["type"] == "run_end" and len(end["inputs"]) == 2, end
        assert all(item["status"] == "completed" for item in end["inputs"]), end
        assert not run("sessions").stdout and run("--session", session["id"], "inspect", check=False).returncode
        overflow = run("--no-session", "--json", "run", "MEMORY_OVER_BUDGET")
        records = [json.loads(line) for line in overflow.stdout.splitlines()]
        assert any(event["type"] == "final" and event["text"] == "DONE_MEMORY_OVER_BUDGET" for event in records)
        result = next(event["output"] for event in records if event["type"] == "tool_finished")
        assert "BEGIN_QUOTA" in result["stdout"] and "END_QUOTA" in result["stdout"]
        assert result["stdout_complete"] and result["stdout_truncated"] and result["stdout_omitted_bytes"] > 16 * 1024 * 1024
        assert result["stdout_artifact"] is None and "capture limit" in result["stdout_artifact_error"]
        assert "stdout_file" not in result
        no_storage()
        for mode in ("inline", "fullscreen"):
            master, slave = pty.openpty()
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))
            tty = os.ttyname(slave)
            # Acquire the controlling terminal in an exec'd launcher, not a
            # preexec_fn in this multithreaded fixture.
            launcher = ("import os,sys,fcntl,termios; os.setsid(); "
                        "fd=os.open(sys.argv[1], os.O_RDWR); "
                        "fcntl.ioctl(fd,termios.TIOCSCTTY,0); os.close(fd); "
                        "os.execv(sys.argv[2],sys.argv[2:])")
            chat = subprocess.Popen([sys.executable, "-c", launcher, tty, binary,
                                     "--no-session", "--tui-mode", mode, "chat"], cwd=workspace,
                                    env=env | {"TERM": "xterm-256color"},
                                    stdin=slave, stdout=slave, stderr=slave)
            os.close(slave)
            output = bytearray()
            cursor = CursorReplies()

            def collect():
                if select.select([master], [], [], 0.05)[0]:
                    data = os.read(master, 65536)
                    output.extend(data)
                    for reply in cursor.feed(data):
                        os.write(master, reply)

            def wait(predicate):
                deadline = time.monotonic() + 12
                while not predicate():
                    assert chat.poll() is None and time.monotonic() < deadline, (mode, chat.poll(), bytes(output[-2800:]))
                    collect()

            try:
                wait(lambda: program_ready(output) and "›".encode() in output)
                output.clear()
                os.write(master, b"MEMORY_TUI\r")
                wait(lambda: b"DONE_MEMORY_TUI" in output and program_ready(output))
                output.clear()
                os.write(master, b"/session\r")
                wait(lambda: b"(in memory)" in output and b"1 turn(s)" in output)
                output.clear()
                os.write(master, b"\x1bt")
                wait(lambda: b"DONE_MEMORY_TUI" in output and b"Transcript" in output)
                os.write(master, b"\x1b")
                output.clear()
                wait(lambda: "›".encode() in output)
                os.write(master, b"/quit\r")
                # Read until exit so final rendering cannot stall on PTY backpressure.
                deadline = time.monotonic() + 12
                while chat.poll() is None and time.monotonic() < deadline:
                    try:
                        collect()
                    except OSError as error:
                        if error.errno != errno.EIO:
                            raise
                        break
                assert chat.wait(timeout=5) == 0, bytes(output[-2800:])
                drain_terminal(master, output)
                assert b"To resume:" not in output, bytes(output[-2800:])
            finally:
                if chat.poll() is None:
                    chat.kill()
                    chat.wait(timeout=5)
                os.close(master)
            no_storage()
    finally:
        server.shutdown()
        worker.join(timeout=5)
        server.server_close()
print("Nonpersistent RPC, JSONL and TUI: coding, receipts, captures, branching and history without a disk journal or spill: OK")
