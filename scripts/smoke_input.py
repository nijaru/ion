"""Exercise draft/history and pre-admission recovery through the actual terminal."""

import errno
import fcntl
import json
import os
import pty
import re
import select
import shlex
import signal
import sqlite3
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from smoke_input_editor import exercise_external_editor
from smoke_input_files import exercise_attachment_repair, exercise_file_input
from smoke_input_queue import exercise_queue_controls
from terminal_style import CSI, painted_text, program_ready


root = Path(__file__).resolve().parent.parent
binary = Path(os.environ.get("ION_SMOKE_BIN", root / "target/debug/ion"))
requests = []
unexpected_connections = []
release = threading.Event()


def user_text(body):
    content = body["messages"][-1]["content"]
    return content if isinstance(content, str) else "".join(part["text"] for part in content if part["type"] == "text")


class Handler(BaseHTTPRequestHandler):
    def do_CONNECT(self):
        unexpected_connections.append(self.path)
        self.send_error(502, "Model requests are forbidden during setup")

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.append(body)
        last_user = next(message for message in reversed(body["messages"]) if message["role"] == "user")
        prompt = last_user["content"]
        if isinstance(prompt, list):
            prompt = "".join(part["text"] for part in prompt if part["type"] == "text")
        if prompt == "FAILED_OUTCOME" or (prompt == "COPY_FAILED" and body["messages"][-1]["role"] == "tool"):
            payload = json.dumps({"error": {"type": "invalid_request_error", "message": "fixture rejected request"}}).encode()
            self.send_response(400)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        if prompt == "WAIT_OUTCOME":
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(b'data: {"choices":[{"index":0,"delta":{"content":"PROVISIONAL_OUTCOME"},"finish_reason":null}]}\n\n')
            self.wfile.flush()
            assert release.wait(10), "fixture did not release stopped response"
            return
        delta = None
        if prompt == "COPY_FAILED":
            delta = {"content": "Recorded before the read.", "tool_calls": [{
                "index": 0, "id": "copy-read", "type": "function",
                "function": {"name": "read", "arguments": '{"path":"fixture.txt"}'},
            }]}
        if prompt == "RESUME_MIDDLE_PROMPT":
            if body["messages"][-1]["role"] == "user":
                delta = {"tool_calls": [{"index": 0, "id": "resume-read", "type": "function",
                                         "function": {"name": "read", "arguments": '{"path":"fixture.txt"}'}}]}
            else:
                assert "PRIVATE_RESUME_TOOL_BYTES" in user_text(body), body
                delta = {"content": "Decided on a violet\n  ledger for the new format."}
        if prompt == "MCP_DEFERRED_ORDINARY":
            assert not any(t["function"]["name"].startswith("mcp__") for t in body["tools"]), body
        if prompt in ("MCP_DEFERRED_DISCOVERY", "MCP_DIRECT_READY"):
            names = {t["function"]["name"] for t in body["tools"]}
            name = "mcp__4_slow__lookup"
            if body["messages"][-1]["role"] == "user":
                if prompt == "MCP_DIRECT_READY":
                    assert name in names, names
                    call = (name, {})
                else:
                    assert "tool_search" in names and name not in names, names
                    call = ("tool_search", {"query": "lookup", "limit": 1})
            elif name in names and "MCP_DEFERRED_RESULT" not in user_text(body):
                call = (name, {})
            else:
                assert "MCP_DEFERRED_RESULT" in user_text(body), body
                call = None
            if call:
                delta = {"tool_calls": [{"index": 0, "id": call[0], "type": "function",
                                         "function": {"name": call[0], "arguments": json.dumps(call[1])}}]}
        if prompt == "/skill:missing TASK_TERMINAL_GUIDANCE 🦀":
            delta = {"content": "TASK_FINAL_🦀"}
        if prompt.startswith("TASK_PARENT_") or prompt.startswith("TASK_CHILD_"):
            fresh = body["messages"][-1]["role"] == "user"
            if fresh:
                if prompt.startswith("TASK_PARENT_"):
                    name, arguments = "subagent", {"action": "start", "mode": "background", "task": prompt.replace("TASK_PARENT_", "TASK_CHILD_")}
                else:
                    name, arguments = "bash", {"command": "printf '%s' $$ > task.pid; touch task.ready; while [ ! -f task.release ]; do sleep 0.01; done; printf TASK_EFFECT > task.effect", "timeout": 120}
                delta = {"tool_calls": [{"index": 0, "id": name, "type": "function", "function": {"name": name, "arguments": json.dumps(arguments)}}]}
            else:
                delta = {"content": "TASK_ACCEPTED" if prompt.startswith("TASK_PARENT_") else "TASK_FINAL_🦀"}
        if prompt in ("WAIT_HISTORY", "WAIT_MODEL_CYCLE", "ACCEPTED_VIEW_FAULT", "WAIT_USAGE", "WAIT_QUEUE"):
            assert release.wait(10), "fixture did not release the waiting response"
        delta = delta or {"content": "DONE_" + prompt}
        events = [
            {"choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
            {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls" if "tool_calls" in delta else "stop"}]},
        ]
        if prompt == "USAGE_KNOWN":
            events[-1]["model"] = "served-alias"
            events[-1]["usage"] = {"prompt_tokens": 1017, "completion_tokens": 17,
                                    "prompt_tokens_details": {"cached_tokens": 555}}
        payload = b"".join(b"data: " + json.dumps(event).encode() + b"\n\n" for event in events) + b"data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *args):
        pass


class Terminal:
    def __init__(self, cwd, env, mode, args=None, redirected_tty=False, reply_cursor=True, redirected_stdin=False):
        self.reply_cursor = reply_cursor
        self.master, slave = pty.openpty()
        os.set_blocking(self.master, False)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))

        def attach():
            os.setsid()
            fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

        self.original_modes = termios.tcgetattr(slave)
        self.redirected_master = None
        if redirected_tty:
            self.redirected_master, redirected_slave = pty.openpty()
            self.redirected_modes = termios.tcgetattr(redirected_slave)
        command = [binary, "--cwd", cwd, "--tui-mode", mode, "chat"] if args is None else [binary, *args]
        stdin = subprocess.DEVNULL if redirected_stdin else redirected_slave if redirected_tty else slave
        self.child = subprocess.Popen(command, cwd=cwd, env=env, stdin=stdin,
                                      stdout=slave, stderr=slave, preexec_fn=attach)
        os.close(slave)
        if redirected_tty:
            os.close(redirected_slave)
        self.output = bytearray()
        # Assertions reset their capture window; lifecycle state spans windows.
        self.lifecycle_output = bytearray()

    def send(self, data):
        data = data.encode() if isinstance(data, str) else data
        deadline = time.monotonic() + 10
        while data:
            assert time.monotonic() < deadline and self.child.poll() is None, "terminal write stalled"
            readable, writable, _ = select.select([self.master], [self.master], [], 0.03)
            if readable:
                self.pump()
            if writable:
                try:
                    written = os.write(self.master, data[:4096])
                except BlockingIOError:
                    continue
                data = data[written:]

    def pump(self):
        if select.select([self.master], [], [], 0.03)[0]:
            try:
                data = os.read(self.master, 65536)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                data = b""
            self.output.extend(data)
            self.lifecycle_output.extend(data)
            if self.reply_cursor and b"\x1b[6n" in data:
                self.send(b"\x1b[2;1R")

    def resize(self, rows, columns, settle=True):
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, columns, 0, 0))
        os.kill(self.child.pid, signal.SIGWINCH)
        if settle:
            self.paint()

    def wait(self, predicate):
        end = time.monotonic() + 10
        while not predicate():
            status = self.child.poll()
            # Exit may become visible between the loop predicate and this read.
            # Recheck the requested condition; an unexpected exit still fails.
            assert (time.monotonic() < end and status is None) or predicate(), (status, self.output[-2500:])
            self.pump()

    def wait_ready(self, predicate):
        self.wait(lambda: predicate() and program_ready(self.lifecycle_output))

    def text(self):
        return re.sub(rb"\x1b\[[0-9;?]*[A-Za-z]", b"", self.output).decode("utf-8", errors="replace")

    def paint(self):
        # Drain while the settled projection replaces the live response.
        end = time.monotonic() + 0.2
        while time.monotonic() < end:
            self.pump()

    def finish(self):
        self.send(b"\x04\x04")
        self.wait_exit()

    def wait_exit(self, expected=0):
        end = time.monotonic() + 10
        while self.child.poll() is None:
            assert time.monotonic() < end, self.output[-2500:]
            self.pump()
        assert self.child.returncode == expected, (self.child.returncode, self.output[-2500:])

    def close(self):
        if self.child.poll() is None:
            self.child.kill()
        os.close(self.master)
        if self.redirected_master is not None:
            os.close(self.redirected_master)
        self.child.wait(timeout=5)


def exercise_mcp_readiness(work, env, endpoint):
    home = work / "deferred-ion"
    env = {**env, "ION_HOME": str(home)}
    script = work / "slow-mcp.py"
    script.write_text('''import json, os, sys, time
from pathlib import Path
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        Path("mcp.pid").write_text(str(os.getpid()))
        while not Path("mcp.release").exists():
            time.sleep(0.01)
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "slow", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "lookup", "description": "Look up documentation",
                             "inputSchema": {"type": "object", "properties": {}}}]}
    elif method == "tools/call":
        Path("mcp.called").touch()
        result = {"content": [{"type": "text", "text": "MCP_DEFERRED_RESULT"}]}
    else:
        raise AssertionError(method)
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
''')
    subprocess.run([binary, "use", "smoke", "smoke-model", "--endpoint", endpoint, "--wire", "chat-completions"],
                   env=env, check=True, capture_output=True)
    variants = (("inline", True), ("inline", False), ("fullscreen", True), ("fullscreen", False))
    for exposure in ("deferred", "direct"):
        fixtures = []
        for mode, release_server in variants:
            cwd = work / f"{exposure}-mcp-{mode}-{release_server}"
            cwd.mkdir()
            args = None
            if exposure == "direct":
                # Seed the history before the connection exists. A later explicit
                # Send, not browsing or opening /mcp, must start the server.
                subprocess.run([binary, "--cwd", cwd, "run", "MCP_SAVED_HISTORY"],
                               env=env, check=True, capture_output=True)
                args = ["--cwd", cwd, "--continue", "--tui-mode", mode]
            fixtures.append((cwd, mode, release_server, args))
        subprocess.run([binary, "mcp", "add", "slow", "--exposure", exposure, sys.executable, script],
                       env=env, check=True, capture_output=True)
        for cwd, mode, release_server, args in fixtures:
            terminal = Terminal(cwd, env, mode, args)
            pid = None
            try:
                before_open = len(requests)
                if exposure == "direct":
                    terminal.wait_ready(lambda: "DONE_MCP_SAVED_HISTORY" in terminal.text())
                    assert not (cwd / "mcp.pid").exists() and len(requests) == before_open
                else:
                    terminal.wait_ready(lambda: "›" in terminal.text() and (cwd / "mcp.pid").exists())
                    pid = int((cwd / "mcp.pid").read_text())
                terminal.output.clear()
                if exposure == "deferred":
                    terminal.send("MCP_DEFERRED_ORDINARY\r")
                    terminal.wait(lambda: "DONE_MCP_DEFERRED_ORDINARY" in terminal.text() and b"state=done" in terminal.output)
                    terminal.output.clear()
                terminal.send("/mcp\r")
                state = "not connected" if exposure == "direct" else "connecting"
                terminal.wait(lambda: f"slow · {state}" in terminal.text())
                if exposure == "direct":
                    assert not (cwd / "mcp.pid").exists() and len(requests) == before_open
                terminal.send(b"\x1b")
                terminal.paint()
                terminal.output.clear()
                before = len(requests)
                if exposure == "direct":
                    terminal.send("MCP_DIRECT_READY\r")
                    terminal.wait(lambda: b"state=working" in terminal.output and (cwd / "mcp.pid").exists())
                    pid = int((cwd / "mcp.pid").read_text())
                    terminal.paint()
                    assert len(requests) == before, "provider request escaped direct readiness"
                    if release_server:
                        (cwd / "mcp.release").touch()
                        terminal.wait(lambda: "DONE_MCP_DIRECT_READY" in terminal.text() and b"state=done" in terminal.output)
                        assert len(requests) == before + 2 and (cwd / "mcp.called").exists()
                    else:
                        terminal.send(b"\x03")
                        terminal.wait_ready(lambda: "Turn 2 stopped" in terminal.text())
                        assert len(requests) == before and not (cwd / "mcp.release").exists()
                        os.kill(pid, 0)  # A stopped request didn't cancel the shared connection.
                elif release_server:
                    terminal.send("MCP_DEFERRED_DISCOVERY\r")
                    terminal.wait(lambda: len(requests) == before + 1 and "lookup" in terminal.text())
                    terminal.paint()
                    assert len(requests) == before + 1 and not (cwd / "mcp.called").exists()
                    (cwd / "mcp.release").touch()
                    terminal.wait(lambda: "DONE_MCP_DEFERRED_DISCOVERY" in terminal.text() and b"state=done" in terminal.output)
                    assert (cwd / "mcp.called").exists(), "discovered MCP tool did not run"
                    terminal.send("/mcp\r")
                    terminal.wait(lambda: "slow · available" in terminal.text())
                    terminal.send(b"\x1b")
                    terminal.paint()
                terminal.finish()
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    pid = None
                assert pid is None, "MCP helper survived client shutdown"
                print(f"MCP {exposure} {mode}, released={release_server}: request readiness and joined exit: OK", flush=True)
            finally:
                terminal.close()
                if pid is not None:
                    try:
                        os.kill(pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
        subprocess.run([binary, "mcp", "remove", "slow"], env=env, check=True, capture_output=True)


def exercise_recovery_sources(work, env):
    """Unknown commit custody stays reviewable without becoming retry authority."""
    for mode in ("inline", "fullscreen"):
        cwd = work / (mode + "-uncertain-custody")
        cwd.mkdir()
        database = cwd / "session.sqlite"
        attachment = cwd / "context café🦀.txt"
        attachment.write_text("literal attachment, not a command\n")
        terminal = Terminal(cwd, env, mode, [
            "--cwd", str(cwd), "--tui-mode", mode, "--session", str(database), "chat",
        ])

        def command(text):
            terminal.output.clear()
            terminal.send(b"\x15\x1b[200~" + text.encode() + b"\x1b[201~\r")

        def painted_contains(text):
            # Soft wrapping can split a word at any terminal column.
            return "".join(text.split()) in "".join(painted_text(terminal.lifecycle_output).split())

        try:
            terminal.wait_ready(lambda: "›" in terminal.text())
            before = len(requests)
            command("/file " + json.dumps(str(attachment), ensure_ascii=False))
            terminal.wait(lambda: "1 attachment(s) attached" in terminal.text())
            with closing(sqlite3.connect(database)) as connection:
                connection.executescript(
                    "CREATE TABLE commit_parent (id INTEGER PRIMARY KEY);"
                    "CREATE TABLE commit_child (parent INTEGER REFERENCES commit_parent(id) "
                    "DEFERRABLE INITIALLY DEFERRED);"
                    "CREATE TRIGGER uncertain_commit AFTER INSERT ON entries "
                    "BEGIN INSERT INTO commit_child(parent) VALUES (999); END;"
                )
            literal = "  original café 🦀\nkeep"
            terminal.output.clear()
            terminal.send(b"\x1b[200~" + literal.encode() + b"\x1b[201~" + b"\x1b[D" * 4 + b"\r")
            terminal.wait(lambda: "/session retries · prompts blocked" in terminal.text())
            assert len(requests) == before, "uncertain admission dispatched a model request"
            attachment.unlink()  # Review/save must not reopen the original file.
            command("/recovery")
            terminal.wait(lambda: "input quarantined" in terminal.text())
            command("/recovery 1")
            terminal.wait(lambda: "Caret (UTF-8 byte offset)" in terminal.text())
            assert "Attachments: 1" in terminal.text(), terminal.text()
            backup = cwd / "recovery café🦀 backup.json"
            command("/recovery save 1 " + json.dumps(str(backup), ensure_ascii=False))
            terminal.wait(lambda: backup.exists() and painted_contains("inspection backup saved"))
            saved = json.loads(backup.read_text())
            assert saved["format"] == "ion-recovery-inspection-v1", saved
            assert saved["origin"]["path"] == str(database.resolve()), saved
            assert saved["status"] == {"state": "unresolved"}, saved
            assert saved["source"]["editor"] == {
                "literal": literal, "cursor": len(literal[:-4].encode()),
            }, saved
            assert saved["source"]["input"]["Prompt"] == {
                "text": literal, "attachments": [{"File": str(attachment)}],
            }, saved
            assert backup.stat().st_mode & 0o777 == 0o600
            command("/recovery discard 1")
            terminal.wait(lambda: "local source discarded" in terminal.text())
            command("/recovery")
            terminal.wait(lambda: painted_contains("source discarded; fence retained"))
            command("DO_NOT_REPLAY_AFTER_DISCARD")
            terminal.send("x")  # Processing acknowledgement, not a sleep oracle.
            terminal.wait(lambda: "DO_NOT_REPLAY_AFTER_DISCARDx" in terminal.text())
            assert len(requests) == before, "discard granted replay/admission authority"
            # The deliberately faulted Store still reports failure on final refresh.
            terminal.send(b"\x15\x04\x04")
            terminal.wait_exit(expected=1)
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()
        print(f"Ion {mode} uncertain custody inspect/save/discard/no replay: OK", flush=True)


def available_after_refusal(terminal):
    # The last operation can remain an error after a successful local repair.
    # That resting marker is not an active admission fence.
    output = terminal.lifecycle_output
    marker = output[output.rfind(b"\x1b]7501;"):]
    frame = painted_text(output)
    return (re.match(rb"\x1b\]7501;state=(idle|done|error):[^\x1b]*\x1b\\", marker) is not None
            and "prompts blocked" not in frame and "Session refresh required" not in frame)


def exercise_saved_model_access(work, base_env, endpoint):
    """Saved model identity permits browsing, not unauthenticated execution."""
    for mode in ("inline", "fullscreen"):
        cwd = work / (mode + "-saved-access")
        cwd.mkdir()
        home = cwd / "ion"
        env = dict(base_env, HOME=str(cwd / "home"), ION_HOME=str(home),
                   XDG_CONFIG_HOME=str(cwd / "config"), XDG_STATE_HOME=str(cwd / "state"),
                   HTTPS_PROXY=endpoint, HTTP_PROXY=endpoint, ALL_PROXY=endpoint,
                   NO_PROXY="127.0.0.1,localhost")
        subprocess.run([binary, "use", "access-fixture", "browse-fixture", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, capture_output=True, check=True)
        subprocess.run([binary, "--cwd", cwd, "run", "BROWSE_SEED_" + mode], env=env,
                       capture_output=True, check=True)
        database, = home.rglob("*.sqlite")

        def snapshot():
            return json.loads(subprocess.run([binary, "--session", database, "inspect"], env=env,
                                             capture_output=True, check=True).stdout)

        # Select a catalog identity locally, without calling the real provider.
        terminal = Terminal(cwd, dict(env, OPENAI_API_KEY="DISPOSABLE_NOT_SENT"), mode,
                            ["--cwd", cwd, "--session", database, "--tui-mode", mode])
        try:
            terminal.wait_ready(lambda: "access-fixture/browse-fixture" in terminal.text())
            terminal.send("/model openai/gpt-5.4-mini\r")
            terminal.wait_ready(lambda: "Selected openai/gpt-5.4-mini" in terminal.text())
            terminal.finish()
        finally:
            terminal.close()
        saved = snapshot()
        assert saved["last_model"] == {"provider": "openai", "model": "gpt-5.4-mini"}, saved["last_model"]
        defaults = (home / "models.json").read_bytes()
        before = len(requests)
        variants = ((["--session", database], False), (["--continue"], False),
                    (["--session", database, "chat"], True),
                    (["--session", database, "--provider", "openai", "--model", "gpt-5.4-mini"], False))
        for index, (selector, redirect) in enumerate(variants):
            terminal = Terminal(cwd, env, mode, ["--cwd", cwd, "--tui-mode", mode, *selector],
                                redirected_stdin=redirect)
            try:
                terminal.wait(lambda: "openai API key:" in terminal.text() or
                              ("API key · openai/gpt-5.4-mini" in terminal.text() and "›" in terminal.text()))
                assert "API key:" not in terminal.text(), "passive saved-model reopen solicited a key"
                terminal.wait_ready(lambda: "›" in terminal.text())
                terminal.send("/recovery\r")
                terminal.wait(lambda: "No local recovery records" in terminal.text())
                assert snapshot()["entries"] == saved["entries"], "browsing changed durable history"
                if index < len(variants) - 1:
                    terminal.finish()
                    continue
                # Unattended callers retain their startup preflight guarantees.
                paths = set(home.rglob("*.sqlite"))
                for args in (["--provider", "openai", "--model", "gpt-5.4-mini", "run", "NEVER_COMMIT"],
                             ["--session", database, "compact"],
                             ["--session", database, "--model", "openai/gpt-5.4-mini", "rpc"]):
                    refused = subprocess.run([binary, "--cwd", cwd, *args], env=env, capture_output=True)
                    assert refused.returncode == 1 and b"no openai credential" in refused.stderr
                assert set(home.rglob("*.sqlite")) == paths
                attachment = cwd / "notes café.txt"
                attachment.write_text("not sent without credentials\n")
                terminal.send("/file " + json.dumps(str(attachment), ensure_ascii=False) + "\r")
                terminal.wait(lambda: "1 attachment(s) attached" in terminal.text())
                literal = "  unsent café🦀\nkeep"
                terminal.send(b"\x1b[200~" + literal.encode() + b"\x1b[201~" + b"\x1b[D" * 4 + b"\r")
                terminal.wait(lambda: "Prompt returned: not durably accepted" in terminal.text()
                              and available_after_refusal(terminal))
                terminal.send("X")
                terminal.wait(lambda: "Xkeep" in painted_text(terminal.lifecycle_output))
                assert "1 attachment(s)" in painted_text(terminal.lifecycle_output), "refusal lost attachments"
                assert snapshot()["entries"] == saved["entries"], "missing-key input started a Turn"
                assert len(requests) == before and not unexpected_connections, "missing key caused provider traffic"
                terminal.send(b"\x03\x03/model access-fixture/browse-fixture\r")
                terminal.wait(lambda: "Selected access-fixture/browse-fixture" in terminal.text()
                              and available_after_refusal(terminal))
                repaired = "EXPLICIT_ACCESS_REPAIR_" + mode
                terminal.send(repaired + "\r")
                terminal.wait_ready(lambda: "DONE_" + repaired in terminal.text())
                terminal.finish()
                assert len(requests) == before + 1 and user_text(requests[-1]) == repaired
            finally:
                terminal.close()
        assert (home / "models.json").read_bytes() == defaults
        assert not list((home / "credentials").glob("*.key")) and not unexpected_connections
        requests.clear()
        print(f"Saved model {mode}: keyless passive reopen, exact refusal, explicit repair and headless preflight: OK", flush=True)


def exercise_removed_model(work, env, endpoint):
    cwd = work / "removed-model"
    cwd.mkdir()
    home = cwd / "ion"
    env = dict(env, ION_HOME=str(home))

    def run(*args, check=True):
        return subprocess.run([binary, *map(str, args)], env=env, cwd=cwd,
                              capture_output=True, check=check, timeout=12)

    for provider in ("removed", "replacement"):
        run("use", provider, "fixture", "--endpoint", endpoint, "--wire", "chat-completions")
        run("run", "SEED_" + provider)
    sessions = {json.loads(run("--session", path, "inspect").stdout)["last_model"]["provider"]: path
                for path in home.rglob("*.sqlite")}
    missing = sessions["removed"]
    saved = run("--session", missing, "inspect").stdout
    settings = home / "models.json"
    config = json.loads(settings.read_bytes())
    config["custom"] = [route for route in config["custom"] if route["provider"] != "removed"]
    settings.write_text(json.dumps(config))
    before = len(requests)
    refused = run("--session", missing, "run", "NEVER_ADMIT", check=False)
    assert refused.returncode == 1 and b"is unavailable" in refused.stderr, refused
    for mode, path in (("inline", missing), ("fullscreen", sessions["replacement"])):
        terminal = Terminal(cwd, env, mode, ["--session", path, "--tui-mode", mode])
        try:
            if path != missing:
                terminal.wait_ready(lambda: "replacement/fixture" in terminal.text())
                terminal.send("/resume " + json.loads(saved)["id"] + "\r")
            terminal.wait_ready(lambda: "unavailable · removed/fixture" in terminal.text()
                                and "SEED_removed" in terminal.text())
            terminal.send("NEVER_ADMIT\r")
            terminal.wait(lambda: "Prompt returned: not durably accepted" in terminal.text()
                          and "not configured" in terminal.text())
            terminal.wait(lambda: "› NEVER_ADMIT" in painted_text(terminal.lifecycle_output))
            assert run("--session", missing, "inspect").stdout == saved
            assert len(requests) == before
            terminal.send(b"\x15")  # Clear the returned draft, not a committed prompt.
            if path != missing:
                terminal.output.clear()
                terminal.send("/model replacement/fixture\r")
                terminal.wait(lambda: "Selected replacement/fixture" in terminal.text()
                              and "custom · replacement/fixture" in painted_text(terminal.lifecycle_output)
                              and available_after_refusal(terminal))
                terminal.send("AFTER_ROUTE_REPAIR\r")
                terminal.wait_ready(lambda: "DONE_AFTER_ROUTE_REPAIR" in terminal.text())
                assert len(requests) == before + 1 and user_text(requests[-1]) == "AFTER_ROUTE_REPAIR"
            terminal.finish()
        finally:
            terminal.close()
    requests.clear()
    print("Removed saved model: passive startup/switch, non-admission and explicit repair: OK", flush=True)


def exercise_stale_default(work, base_env, endpoint):
    cwd = work / "stale-default"
    cwd.mkdir()
    home = cwd / "ion"
    env = dict(base_env, ION_HOME=str(home))
    subprocess.run([binary, "use", "replacement", "fixture", "--endpoint", endpoint,
                    "--wire", "chat-completions"], env=env, check=True, capture_output=True)
    settings = home / "models.json"
    config = json.loads(settings.read_bytes())
    config["default"] = {"provider": "retired-route", "model": "fixture"}
    stale = json.dumps(config).encode()
    settings.write_bytes(stale)
    before = len(requests)
    for args in (["run", "NO_FALLBACK"], ["--model", "retired-route/fixture", "run", "NO_FALLBACK"]):
        refused = subprocess.run([binary, "--cwd", cwd, *args], env=env, capture_output=True, timeout=8)
        assert refused.returncode == 1, refused
    for choose in (False, True):
        terminal = Terminal(cwd, env, "inline", ["--cwd", cwd, "chat"])
        try:
            terminal.wait_ready(lambda: "Choose default model" in terminal.text()
                                and "retired-route/fixture" in terminal.text())
            assert settings.read_bytes() == stale
            assert len(requests) == before and not list(home.rglob("*.sqlite"))
            if not choose:
                terminal.send(b"\x1b")
                terminal.wait_exit()
                assert settings.read_bytes() == stale
                assert not list(home.rglob("*.sqlite"))
                continue
            terminal.send("replacement")
            terminal.wait(lambda: "replacement/fixture" in painted_text(terminal.lifecycle_output))
            terminal.send(b"\r")
            terminal.wait_ready(lambda: "›" in painted_text(terminal.lifecycle_output)
                                and "custom · replacement/fixture" in painted_text(terminal.lifecycle_output))
            assert len(requests) == before
            assert json.loads(settings.read_bytes())["default"] == {"provider": "replacement", "model": "fixture"}
            terminal.send("EXPLICIT_DEFAULT_REPAIR\r")
            terminal.wait_ready(lambda: "DONE_EXPLICIT_DEFAULT_REPAIR" in terminal.text())
            terminal.finish()
        finally:
            terminal.close()
    assert len(requests) == before + 1 and user_text(requests[-1]) == "EXPLICIT_DEFAULT_REPAIR"
    requests.clear()
    print("Stale default: startup picker, cancellation and explicit replacement without fallback: OK", flush=True)


def exercise_model_default(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        cwd = work / f"model-default-{mode}"
        cwd.mkdir()
        home = cwd / "ion"
        env = dict(base_env, ION_HOME=str(home))
        for provider in ("other", "original"):
            subprocess.run([binary, "use", provider, "fixture", "--endpoint", endpoint,
                            "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        settings = home / "models.json"
        original = settings.read_bytes()
        before = len(requests)
        terminal = Terminal(cwd, env, mode)
        try:
            painted = lambda: painted_text(terminal.lifecycle_output)
            terminal.wait_ready(lambda: "custom · original/fixture" in painted())
            terminal.send(b"leftright\x1b[D\x1b[D\x1b[D\x1b[D\x1b[D\x0c")
            terminal.wait(lambda: "Choose model" in painted())
            terminal.send("other/fixture")
            terminal.wait(lambda: "1 match(es)" in painted() and "other/fixture" in painted())
            terminal.send(b"\r")
            terminal.wait_ready(lambda: "custom · other/fixture" in painted() and "leftright" in painted())
            assert settings.read_bytes() == original, "Enter must select for the Session only"
            if mode == "fullscreen":
                # Route reads and the Session commit still work; only the
                # independent config write is refused by the native lock.
                lock = home / "models.lock"
                lock.unlink()
                lock.mkdir()
                try:
                    terminal.send(b"\x0c")
                    terminal.wait(lambda: "Choose model" in painted() and "other/fixture (current)" in painted())
                    terminal.send(b"\x13")
                    terminal.wait_ready(lambda: "Model selected for this Session; default not saved" in painted())
                    assert "custom · other/fixture" in painted()
                    assert settings.read_bytes() == original and len(requests) == before
                finally:
                    lock.rmdir()
            terminal.send(b"\x0c")
            terminal.wait(lambda: "Choose model" in painted() and "other/fixture (current)" in painted())
            terminal.send(b"\x13")
            terminal.wait_ready(lambda: "Default model: other/fixture" in painted())
            expected = json.loads(original)
            expected["default"]["provider"] = "other"
            assert json.loads(settings.read_bytes()) == expected
            assert len(requests) == before, "model changes must not send the draft"
            terminal.send("_KEPT_\r")
            terminal.wait_ready(lambda: "DONE_left_KEPT_right" in terminal.text())
            terminal.finish()
        finally:
            terminal.close()
        assert len(requests) == before + 1 and user_text(requests[-1]) == "left_KEPT_right"
        terminal = Terminal(cwd, env, mode)
        try:
            painted = lambda: painted_text(terminal.lifecycle_output)
            terminal.wait_ready(lambda: "custom · other/fixture" in painted())
            if mode == "inline":
                terminal.finish()
            else:
                with (home / "models.lock").open("rb") as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX)
                    terminal.send(b"\x0c")
                    terminal.wait(lambda: "Choose model" in painted())
                    terminal.send("original/fixture")
                    terminal.wait(lambda: "1 match(es)" in painted() and "original/fixture" in painted())
                    terminal.send(b"\x13")
                    terminal.wait(lambda: "Saving default model" in painted())
                    terminal.child.send_signal(signal.SIGTERM)
                    terminal.paint()
                    assert terminal.child.poll() is None and json.loads(settings.read_bytes()) == expected
                terminal.wait_exit(expected=1)
                terminal.paint()
                assert "terminal interrupted" in terminal.text(), terminal.text()[-1500:]
                assert settings.read_bytes() == original, "shutdown must join an admitted settings write"
        finally:
            terminal.close()
        assert len(requests) == before + 1, "fresh start must not replay the last draft"
    requests.clear()
    print("Model picker: Enter selects for this Session; Ctrl-S saves a fresh-launch default; draft and caret retained: OK", flush=True)


def exercise_reasoning_default(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        cwd = work / f"reasoning-default-{mode}"
        cwd.mkdir()
        home = cwd / "ion"
        env = dict(base_env, ION_HOME=str(home))

        def run(*args, check=True):
            return subprocess.run([binary, *map(str, args)], cwd=cwd, env=env,
                                  capture_output=True, check=check, timeout=12)

        def choose(terminal, effort, key):
            painted = lambda: painted_text(terminal.lifecycle_output)
            terminal.send("/thinking\r")
            terminal.wait(lambda: "Generation effort ·" in painted())
            terminal.send(effort)
            terminal.wait(lambda: "1 match(es)" in painted() and f"› {effort}" in painted())
            terminal.send(key)

        run("use", "simple", "plain", "--endpoint", endpoint, "--wire", "llama-cpp-no-thinking")
        run("use", "effort", "thinking", "--endpoint", endpoint, "--wire", "chat-completions")
        settings = home / "models.json"
        original = settings.read_bytes()
        before = len(requests)
        terminal = Terminal(cwd, env, mode)
        try:
            painted = lambda: painted_text(terminal.lifecycle_output)
            terminal.wait_ready(lambda: "reasoning default · /help" in painted())
            database, = home.rglob("*.sqlite")
            choose(terminal, "high", b"\r")
            terminal.wait_ready(lambda: "reasoning high · /help" in painted())
            assert settings.read_bytes() == original
            terminal.finish()
        finally:
            terminal.close()
        saved = run("--session", database, "inspect").stdout
        terminal = Terminal(cwd, env, mode)
        try:
            painted = lambda: painted_text(terminal.lifecycle_output)
            terminal.wait_ready(lambda: "reasoning default · /help" in painted())
            if mode == "inline":
                lock = home / "models.lock"
                lock.unlink()
                lock.mkdir()
                try:
                    choose(terminal, "low", b"\x13")
                    terminal.wait_ready(lambda: ("Generation effort selected for this Session; default not saved" in terminal.text()
                                                and "reasoning low · /help" in painted()))
                    assert settings.read_bytes() == original
                finally:
                    lock.rmdir()
            choose(terminal, "medium", b"\x13")
            terminal.wait_ready(lambda: "Default generation effort: medium" in painted())
            expected = json.loads(original)
            expected["default_reasoning"] = "Medium"
            assert json.loads(settings.read_bytes()) == expected
            terminal.send("/thinking\r")
            terminal.wait_ready(lambda: "medium (current) (saved default)" in painted())
            terminal.send(b"\x1b")
            terminal.wait_ready(lambda: "Generation effort ·" not in painted())
            terminal.send("/thinking low\r")
            terminal.wait_ready(lambda: "reasoning low · /help" in painted())
            terminal.send("/new\r")
            terminal.wait_ready(lambda: "Started a new session" in painted() and "reasoning medium · /help" in painted())
            terminal.send("/model simple/plain\r")
            terminal.wait_ready(lambda: "simple/plain · reasoning off" in painted())
            terminal.send("/model effort/thinking\r")
            terminal.wait_ready(lambda: "effort/thinking · reasoning medium" in painted())
            assert len(requests) == before and json.loads(settings.read_bytes()) == expected
            terminal.finish()
        finally:
            terminal.close()
        terminal = Terminal(cwd, env, mode, ["--session", database, "--tui-mode", mode, "chat"])
        try:
            terminal.wait_ready(lambda: "effort/thinking · reasoning high" in painted_text(terminal.lifecycle_output))
            terminal.finish()
        finally:
            terminal.close()
        assert run("--session", database, "inspect").stdout == saved and len(requests) == before
        prior = set(home.rglob("*.sqlite"))
        refused = run("--thinking", "high", "--model", "simple/plain", "run", "NO_ADMISSION", check=False)
        assert refused.returncode == 1 and b"needs reasoning replay" in refused.stderr, refused
        assert len(requests) == before and set(home.rglob("*.sqlite")) == prior
        run("run", "FROM_DEFAULT_EFFORT")
        run("--thinking", "high", "run", "FROM_EXPLICIT_EFFORT")
        assert len(requests) == before + 2
        for request, prompt, effort in zip(requests[before:], ("FROM_DEFAULT_EFFORT", "FROM_EXPLICIT_EFFORT"), ("medium", "high")):
            assert user_text(request) == prompt and request["model"] == "thinking" and request["reasoning_effort"] == effort, request
        assert json.loads(settings.read_bytes()) == expected
    requests.clear()
    print("Effort picker: Enter applies to the Session; Ctrl-S saves the default; exact reopen and explicit flags win: OK", flush=True)


def exercise_plan_default_unavailable(work, base_env, endpoint):
    cwd = work / "unavailable-plan-default"
    cwd.mkdir()
    home = cwd / "ion"
    env = dict(base_env, ION_HOME=str(home))
    subprocess.run([binary, "use", "replacement", "fixture", "--endpoint", endpoint,
                    "--wire", "chat-completions"], env=env, check=True, capture_output=True)
    settings = home / "models.json"
    config = json.loads(settings.read_bytes())
    config["default"] = {"provider": "chatgpt-plan-" + "1" * 32, "model": "missing-plan-fixture"}
    config["scope"] = ["replacement/fixture"]
    settings.write_text(json.dumps(config))
    original = settings.read_bytes()
    before = len(requests)
    command = [binary, "--cwd", cwd, "--models", "replacement/fixture"]
    refused = subprocess.run([*command, "run", "NO_PLAN_FALLBACK"], env=env,
                             capture_output=True, timeout=8)
    assert refused.returncode == 1 and b"saved ChatGPT plan account is not available" in refused.stderr, refused
    assert not list(home.rglob("*.sqlite"))
    terminal = Terminal(cwd, env, "inline", [*command[1:], "chat"])
    try:
        terminal.wait_ready(lambda: "Choose default model" in terminal.text()
                            and "Default ChatGPT plan unavailable" in terminal.text())
        terminal.send(b"\x1b")
        terminal.wait_exit()
    finally:
        terminal.close()
    assert settings.read_bytes() == original and not list(home.rglob("*.sqlite"))
    assert not (home / "chatgpt").exists() and len(requests) == before
    explicit = subprocess.run([*command, "--model", "replacement/fixture", "run", "EXPLICIT_API_ROUTE"],
                              env=env, capture_output=True, check=True, timeout=8)
    assert b"DONE_EXPLICIT_API_ROUTE" in explicit.stdout
    assert len(requests) == before + 1 and user_text(requests[-1]) == "EXPLICIT_API_ROUTE"
    assert settings.read_bytes() == original and not (home / "chatgpt").exists()
    requests.clear()
    print("Plan default: refuse unattended fallback, cancel repair without writes, honor an explicit API override: OK", flush=True)


def exercise_switch_effort(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        cwd = work / f"switch-effort-{mode}"
        cwd.mkdir()
        home = cwd / "ion"
        env = dict(base_env, ION_HOME=str(home))

        def run(*args, check=True):
            return subprocess.run([binary, *map(str, args)], cwd=cwd, env=env,
                                  capture_output=True, check=check, timeout=12)

        run("use", "simple", "plain", "--endpoint", endpoint, "--wire", "llama-cpp-no-thinking")
        run("use", "effort", "thinking", "--endpoint", endpoint, "--wire", "chat-completions")
        before = len(requests)
        terminal = Terminal(cwd, env, mode, ["--tui-mode", mode, "--thinking", "high", "chat"])
        try:
            painted = lambda: painted_text(terminal.lifecycle_output)
            terminal.wait_ready(lambda: "custom · effort/thinking · reasoning high" in painted())
            database, = home.rglob("*.sqlite")
            original = json.loads(run("--session", database, "inspect").stdout)
            terminal.send(b"leftright\x1b[D\x1b[D\x1b[D\x1b[D\x1b[D\x0c")
            terminal.wait(lambda: "Choose model" in painted())
            terminal.send("simple/plain")
            terminal.wait(lambda: "1 match(es)" in painted() and "simple/plain" in painted())
            terminal.send(b"\r")
            terminal.wait_ready(lambda: ("custom · simple/plain · reasoning off" in painted()
                                        and "Generation effort adjusted to off for this model" in terminal.text()
                                        and "leftright" in painted()))
            selected = json.loads(run("--session", database, "inspect").stdout)
            assert selected["last_model"] == {"provider": "simple", "model": "plain"}, selected
            assert selected["reasoning"] == "Off", selected
            assert selected["entries"][:-2] == original["entries"], selected
            assert [e["kind"] for e in selected["entries"][-2:]] == ["model_selected", "reasoning_selected"], selected
            assert len(requests) == before, "switching models must not send the draft"
            terminal.send("_KEPT_\r")
            terminal.wait_ready(lambda: "DONE_left_KEPT_right" in terminal.text())
            terminal.finish()
        finally:
            terminal.close()
        assert len(requests) == before + 1 and user_text(requests[-1]) == "left_KEPT_right"
        assert requests[-1]["model"] == "plain" and requests[-1]["chat_template_kwargs"] == {"enable_thinking": False}
        settled = run("--session", database, "inspect").stdout
        refused = run("--session", database, "--thinking", "high", "run", "NO_ADMISSION", check=False)
        assert refused.returncode == 1 and b"needs reasoning replay" in refused.stderr, refused
        assert run("--session", database, "inspect").stdout == settled and len(requests) == before + 1
        terminal = Terminal(cwd, env, mode, ["--session", database, "--tui-mode", mode, "chat"])
        try:
            terminal.wait_ready(lambda: "custom · simple/plain · reasoning off" in painted_text(terminal.lifecycle_output))
            terminal.finish()
        finally:
            terminal.close()
        assert run("--session", database, "inspect").stdout == settled and len(requests) == before + 1
    requests.clear()
    print("Explicit model switch: adjust unsupported effort before sending, retain draft/caret, reopen passively: OK", flush=True)


def exercise_stale_reasoning(work, env, endpoint):
    cwd = work / "stale-reasoning"
    cwd.mkdir()
    home = cwd / "ion"
    env = dict(env, ION_HOME=str(home))

    def run(*args, check=True):
        return subprocess.run([binary, *map(str, args)], env=env, cwd=cwd,
                              capture_output=True, check=check, timeout=12)

    route = ("use", "local-fixture", "fixture", "--endpoint", endpoint, "--wire")
    run(*route, "chat-completions")
    run("--thinking", "high", "run", "SEED_REASONING")
    assert requests[-1]["reasoning_effort"] == "high"
    database, = home.rglob("*.sqlite")
    saved = run("--session", database, "inspect").stdout
    run(*route, "llama-cpp-no-thinking")
    before = len(requests)
    for command in (("run", "NEVER_ADMIT"), ("compact",)):
        refused = run("--session", database, *command, check=False)
        assert refused.returncode == 1 and b"needs reasoning replay" in refused.stderr, refused
    terminal = Terminal(cwd, env, "inline", ["--session", database])
    try:
        terminal.wait_ready(lambda: "SEED_REASONING" in terminal.text()
                            and "reasoning high" in terminal.text())
        terminal.send("NEVER_ADMIT\r")
        terminal.wait(lambda: "Prompt returned: not durably accepted" in terminal.text()
                      and "needs reasoning replay" in terminal.text())
        terminal.wait(lambda: "› NEVER_ADMIT" in painted_text(terminal.lifecycle_output))
        assert run("--session", database, "inspect").stdout == saved and len(requests) == before
        terminal.output.clear()
        terminal.send(b"\x15/thinking\r")
        terminal.wait(lambda: "Generation effort" in painted_text(terminal.lifecycle_output)
                      and "Use this route's default" in painted_text(terminal.lifecycle_output))
        assert run("--session", database, "inspect").stdout == saved and len(requests) == before
        terminal.send(b"\r")
        terminal.wait(lambda: "Generation effort selected" in terminal.text()
                      and "reasoning default" in painted_text(terminal.lifecycle_output)
                      and available_after_refusal(terminal))
        terminal.send("AFTER_REASONING_REPAIR\r")
        terminal.wait_ready(lambda: "DONE_AFTER_REASONING_REPAIR" in terminal.text())
        assert len(requests) == before + 1 and user_text(requests[-1]) == "AFTER_REASONING_REPAIR"
        assert requests[-1]["chat_template_kwargs"] == {"enable_thinking": False}
        terminal.finish()
    finally:
        terminal.close()
    requests.clear()
    print("Stale saved reasoning: passive history, pre-admission refusal and explicit repair: OK", flush=True)


def exercise_saved_chatgpt_without_profile(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        cwd = work / (mode + "-saved-plan-access")
        cwd.mkdir()
        home = cwd / "ion"
        env = dict(base_env, ION_HOME=str(home))
        subprocess.run([binary, "use", "plan-fixture", "seed", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        subprocess.run([binary, "--cwd", cwd, "run", "CHATGPT_HISTORY_SEED"], env=env,
                       check=True, capture_output=True)
        database, = home.rglob("*.sqlite")
        subprocess.run([binary, "--cwd", cwd, "run", "API_HISTORY_SEED"], env=env,
                       check=True, capture_output=True)
        ordinary, = set(home.rglob("*.sqlite")) - {database}
        # A valid saved preference from an installation whose profile is absent.
        model = {"provider": "chatgpt-plan-" + "1" * 32, "model": "pinned-fixture"}
        with closing(sqlite3.connect(database)) as db, db:
            db.execute("INSERT INTO entries(body) VALUES (?)", (json.dumps({
                "kind": "model_selected", "data": {"model": model},
            }).encode(),))
        def inspect(path):
            return subprocess.run([binary, "--session", path, "inspect"], env=env,
                                  check=True, capture_output=True).stdout

        saved = {path: inspect(path) for path in (database, ordinary)}
        assert json.loads(saved[database])["last_model"] == model
        before = len(requests)

        def check_passive():
            assert all(inspect(path) == view for path, view in saved.items())
            assert len(requests) == before
            assert not (home / "chatgpt").exists()

        def wait_history(terminal, path):
            history = "CHATGPT_HISTORY_SEED" if path == database else "API_HISTORY_SEED"
            route = "ChatGPT plan · pinned-fixture" if path == database else "plan-fixture/seed"
            terminal.wait_ready(lambda: route in terminal.text()
                                and f"DONE_{history}" in terminal.text())
            check_passive()

        for initial, target in ((database, ordinary), (ordinary, database)):
            scope = ["--models", "plan-fixture/seed"] if initial == database else []
            terminal = Terminal(cwd, env, mode, ["--session", initial, "--tui-mode", mode, *scope])
            try:
                wait_history(terminal, initial)
                terminal.output.clear()
                terminal.send(f"/resume {json.loads(saved[target])['id']}\r")
                wait_history(terminal, target)
                if target == database:
                    terminal.send("KEEP_THIS_DRAFT\r")
                    terminal.wait(lambda: "Prompt returned: not durably accepted" in terminal.text()
                                  and "saved ChatGPT plan account is not available" in terminal.text())
                    assert "› KEEP_THIS_DRAFT" in painted_text(terminal.lifecycle_output)
                    check_passive()
                    terminal.send(b"\x03")
                terminal.output.clear()
                existing = set(home.rglob("*.sqlite"))
                terminal.send("/new\r")
                expected = json.loads(saved[target])["last_model"]
                route = "ChatGPT plan · pinned-fixture" if target == database else "plan-fixture/seed"
                terminal.wait(lambda: "Started a new session" in terminal.text()
                              and route in painted_text(terminal.lifecycle_output)
                              and available_after_refusal(terminal))
                fresh, = set(home.rglob("*.sqlite")) - existing
                assert json.loads(inspect(fresh))["last_model"] == expected
                check_passive()
                if target == database:
                    terminal.output.clear()
                    terminal.send("\x0c")  # Ctrl-L opens the ordinary /model picker.
                    terminal.wait(lambda: "Choose model" in terminal.text())
                    terminal.send("plan-fixture/seed")
                    terminal.wait(lambda: "1 match(es)" in terminal.text())
                    terminal.send("\r")
                    terminal.wait(lambda: "Selected plan-fixture/seed" in terminal.text()
                                  and "plan-fixture/seed" in painted_text(terminal.lifecycle_output)
                                  and available_after_refusal(terminal))
                    assert json.loads(inspect(fresh))["last_model"] == json.loads(saved[ordinary])["last_model"]
                    check_passive()
                terminal.finish()
            finally:
                terminal.close()
        print(f"Saved ChatGPT {mode}: offline /resume both ways, exact /new billing, refused Send and /model repair: OK", flush=True)


def exercise_chatgpt_login(work, base_env, endpoint):
    import socket

    def enter_plan(terminal, title):
        terminal.wait_ready(lambda: title in painted_text(terminal.lifecycle_output))
        terminal.send("ChatGPT plan")
        terminal.wait(lambda: "1 match(es)" in painted_text(terminal.lifecycle_output))
        terminal.send("\r")

    def cancel_browser(terminal, launched, env):
        if sys.platform != "linux":
            terminal.send(b"\x1b")
            return
        launched.unlink(missing_ok=True)
        terminal.send("\r")
        terminal.wait(lambda: launched.exists() and launched.read_text().endswith("\n")
                      and "waiting for authorization" in terminal.text())
        port = int(launched.read_text())
        with socket.socket() as conn:
            assert conn.connect_ex(("127.0.0.1", port)) == 0
        terminal.send("DISCARD_WHILE_WAITING")
        terminal.send(b"\x03")
        terminal.wait_ready(lambda: "ChatGPT sign-in interrupted" in terminal.text())
        with socket.socket() as conn:
            assert conn.connect_ex(("127.0.0.1", port)) != 0, "callback listener survived cancellation"
        accounts = subprocess.run([binary, "chatgpt", "accounts"], env=env,
                                  check=True, capture_output=True)
        assert not accounts.stdout
        assert "DISCARD_WHILE_WAITING" not in terminal.text()

    for mode in ("inline", "fullscreen"):
        cwd = work / f"{mode}-chatgpt-login"
        cwd.mkdir()
        home = cwd / "ion"
        # Linux uses xdg-open. Intercept it without loading the URL or
        # recording any OAuth material. On macOS do not invoke the browser.
        launched = cwd / "callback-port"
        launcher = cwd / "xdg-open"
        launcher.write_text(f"#!{sys.executable}\n" + """\
import sys
from pathlib import Path
from urllib.parse import parse_qs, urlsplit
url = urlsplit(sys.argv[1])
redirect = urlsplit(parse_qs(url.query)['redirect_uri'][0])
assert url.scheme == 'https' and url.netloc == 'auth.openai.com'
assert redirect.hostname == '127.0.0.1'
Path(__file__).with_name('callback-port').write_text(str(redirect.port) + '\\n')
""")
        launcher.chmod(0o700)
        env = dict(base_env, ION_HOME=str(home), PATH=f"{cwd}:{base_env['PATH']}")
        subprocess.run([binary, "use", "login-fixture", "seed", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        terminal = Terminal(cwd, env, mode, ["--tui-mode", mode, "--models", "login-fixture/seed"])
        try:
            terminal.wait_ready(lambda: "login-fixture/seed" in terminal.text())
            terminal.send("/login\r")
            enter_plan(terminal, "Log in ·")
            terminal.wait_ready(lambda: "Sign in to ChatGPT" in painted_text(terminal.lifecycle_output))
            assert not (home / "chatgpt").exists(), "browsing login must not create the vault"
            before = len(requests)
            cancel_browser(terminal, launched, env)
            terminal.wait_ready(lambda: "› " in painted_text(terminal.lifecycle_output)
                                and "ChatGPT login" not in painted_text(terminal.lifecycle_output))
            terminal.send("EXACT DRAFT")
            terminal.send(b"\x1b[D\x0c")  # Move left, open /model without replacing the draft.
            enter_plan(terminal, "Choose model")
            terminal.wait_ready(lambda: "No enabled ChatGPT plan accounts" in terminal.text())
            terminal.send("!")
            terminal.wait(lambda: "› EXACT DRAF!T" in painted_text(terminal.lifecycle_output))
            assert "login-fixture/seed" in painted_text(terminal.lifecycle_output)
            assert len(requests) == before
            terminal.send(b"\x03")
            terminal.wait(lambda: "EXACT DRAF!T" not in painted_text(terminal.lifecycle_output))
            terminal.finish()
            if sys.platform != "linux":
                assert not (home / "chatgpt").exists()
        finally:
            terminal.close()
        first_home = cwd / "first-ion"
        first_home.mkdir()
        first_models = json.dumps({"custom": [], "default": None, "scope": ["openai/gpt-6.2-sol"]})
        (first_home / "models.json").write_text(first_models)
        first_env = dict(env, ION_HOME=str(first_home))
        terminal = Terminal(cwd, first_env, mode, ["--tui-mode", mode])
        try:
            enter_plan(terminal, "Connect a model provider")
            terminal.wait_ready(lambda: "Sign in to ChatGPT" in painted_text(terminal.lifecycle_output))
            assert not (first_home / "chatgpt").exists()
            cancel_browser(terminal, launched, first_env)
            terminal.wait_ready(lambda: "Connect a model provider" in painted_text(terminal.lifecycle_output))
            terminal.send(b"\x1b")
            terminal.wait_exit()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
            assert (first_home / "models.json").read_text() == first_models
            assert not list(first_home.rglob("*.sqlite"))
            assert len(requests) == before
        finally:
            terminal.close()
        print(f"ChatGPT setup {mode}: first launch, login and model picker, exact draft and route; browser cancellation on Linux: OK", flush=True)


def exercise_editor_tty(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        sandbox = work / f"editor-tty-{mode}"
        sandbox.mkdir()
        helper = sandbox / "editor.py"
        helper.write_text('''import json, os, pathlib, sys, time
workspace = pathlib.Path.cwd()
draft = pathlib.Path(sys.argv[1])
original = draft.read_text()
(workspace / "ready").touch()
received = os.read(0, 4096).decode("utf-8")
result = workspace / "received.json"
pending = result.with_suffix(".tmp")
pending.write_text(json.dumps({"original": original, "received": received}))
pending.replace(result)
deadline = time.monotonic() + 10
while not (workspace / "release").exists():
    assert time.monotonic() < deadline
    time.sleep(0.005)
draft.write_text("EDITED_" + received.rstrip("\\r\\n"))
''')
        env = dict(base_env, HOME=str(sandbox / "home"), ION_HOME=str(sandbox / "ion"),
                   XDG_CONFIG_HOME=str(sandbox / "config"), XDG_STATE_HOME=str(sandbox / "state"),
                   VISUAL=shlex.join([sys.executable, str(helper)]))
        subprocess.run([binary, "use", "smoke", "editor-tty-model", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        database = sandbox / "conversation.sqlite"
        terminal = Terminal(sandbox, env, mode, ["--cwd", sandbox, "--session", database,
                            "--tui-mode", mode, "chat"], redirected_tty=True)
        before = len(requests)
        original = "ORIGINAL_" + mode
        typed = "VISIBLE_EDITOR_INPUT_🦀\n"
        try:
            terminal.wait_ready(lambda: "›" in terminal.text())
            terminal.send(original)
            terminal.wait(lambda: original in terminal.text())
            # Both sources have complete input; selecting the right endpoint,
            # not a read timeout, determines which text the editor receives.
            os.write(terminal.redirected_master, b"UNRELATED_STDIN_INPUT\n")
            terminal.send("\x07")
            terminal.wait(lambda: (sandbox / "ready").exists())
            terminal.send(typed)
            terminal.wait(lambda: (sandbox / "received.json").exists())
            result = json.loads((sandbox / "received.json").read_text())
            assert result == {"original": original, "received": typed}, result
            (sandbox / "release").touch()
            terminal.wait_ready(lambda: "Draft returned from editor" in terminal.text())
            assert termios.tcgetattr(terminal.redirected_master) == terminal.redirected_modes, "editor changed an unrelated stdin TTY"
            assert len(requests) == before, "editor return submitted a prompt"
            terminal.send("\r")
            expected = "EDITED_" + typed.rstrip("\n")
            terminal.wait_ready(lambda: len(requests) == before + 1 and "DONE_" + expected in terminal.text())
            assert user_text(requests[-1]) == expected, requests[-1]
            terminal.finish()
            with sqlite3.connect(f"file:{database}?mode=ro", uri=True) as connection:
                facts = [json.loads(body) for body, in connection.execute("SELECT body FROM entries ORDER BY seq")]
            starts = [entry["data"]["input"]["content"][0]["Text"] for entry in facts if entry["kind"] == "turn_started"]
            assert starts == [expected], starts
            assert [entry["data"]["reason"] for entry in facts if entry["kind"] == "turn_ended"] == ["completed"]
            print(f"Editor {mode}: controlling-TTY input, untouched redirected TTY, explicit submission and saved prompt: OK", flush=True)
        finally:
            try:
                if terminal.child.poll() is None:
                    # A failing editor-read assertion leaves cooked input queued.
                    # Withdraw it before releasing the editor's input custody.
                    termios.tcflush(terminal.master, termios.TCIFLUSH)
            finally:
                (sandbox / "release").touch()
                try:
                    if terminal.child.poll() is None:
                        try:
                            os.killpg(terminal.child.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                finally:
                    terminal.close()


def exercise_slash_input(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        sandbox = work / f"slash-{mode}"
        cwd = sandbox / "workspace"
        prompts = cwd / ".ion/prompts"
        prompts.mkdir(parents=True)
        (prompts / "slash-capture.md").write_text("EXPANDED_$1")
        env = dict(base_env, HOME=str(sandbox / "home"), ION_HOME=str(sandbox / "ion"),
                   XDG_CONFIG_HOME=str(sandbox / "config"), XDG_STATE_HOME=str(sandbox / "state"))
        subprocess.run([binary, "use", "smoke", "slash-model", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        database = sandbox / "conversation.sqlite"
        terminal = Terminal(cwd, env, mode, ["--cwd", cwd, "--session", database,
                            "--tui-mode", mode, "--approve-project-resources", "chat"])
        before = len(requests)
        literals = ["  /Users/nick/project/src/main.rs\nInspect this file 🦀  ",
                    "/unregistered-command literal prompt", "/skill:missing literal skill input"]
        try:
            terminal.wait_ready(lambda: "custom · smoke/slash-model · reasoning default · /help" in terminal.text())
            for index, literal in enumerate(literals, 1):
                terminal.output.clear()
                terminal.send("\x1b[200~" + literal + "\x1b[201~\r")
                terminal.wait(lambda: len(requests) == before + index and b"state=done" in terminal.output)
                assert user_text(requests[-1]) == literal, requests[-1]
            terminal.output.clear()
            terminal.send("/help\r")
            terminal.wait(lambda: "Type / to discover commands" in terminal.text())
            assert len(requests) == before + 3, "registered builtin became model input"
            terminal.output.clear()
            terminal.send("/command:missing\r")
            terminal.wait(lambda: "unknown user command /command:missing" in terminal.text())
            assert len(requests) == before + 3, "explicit command error became model input"
            terminal.send("\x15\x0b")
            terminal.output.clear()
            terminal.send("/slash-capture payload")
            terminal.send(b"\x1bo")
            terminal.wait(lambda: "No tool or shell output yet" in terminal.text())
            assert "Conversation ·" not in terminal.text(), "inspection opened without any output"
            terminal.send("_expanded\r")
            terminal.wait(lambda: len(requests) == before + 4 and b"state=done" in terminal.output)
            assert user_text(requests[-1]) == "EXPANDED_payload_expanded", requests[-1]
            release.clear()
            terminal.output.clear()
            terminal.send("WAIT_HISTORY\r")
            terminal.wait(lambda: len(requests) == before + 5)
            steering = "/tmp/project/src/main.rs steer while running 🦀"
            second_steer = "SECOND_STEER"
            terminal.send("\x1b[200~" + steering + "\x1b[201~\r")
            terminal.send(second_steer + "\r")
            terminal.wait(lambda: "SECOND_STEER" in terminal.text())
            terminal.paint()
            assert len(requests) == before + 5, "steering bypassed the active request"
            release.set()
            terminal.wait(lambda: len(requests) == before + 7 and b"state=done" in terminal.output)
            first_request, second_request = requests[-2:]
            assert user_text(first_request) == steering, first_request
            assert second_steer not in json.dumps(first_request), "two steers reached the same model request"
            assert user_text(second_request) == second_steer, second_request
            with sqlite3.connect(f"file:{database}?mode=ro", uri=True) as connection:
                facts = [json.loads(row[0]) for row in connection.execute("SELECT body FROM entries ORDER BY seq")]
            started = [entry["data"]["input"]["content"][0]["Text"]
                       for entry in facts if entry["kind"] == "turn_started"]
            steered = [entry["data"]["input"]["content"][0]["Text"]
                       for entry in facts if entry["kind"] == "steering"]
            assert started == [*literals, "EXPANDED_payload_expanded", "WAIT_HISTORY"], started
            assert steered == [steering, second_steer], steered
            terminal.output.clear()
            terminal.send("/settings expanded\r")
            terminal.wait(lambda: "Tool output: expanded" in terminal.text())
            terminal.send("EXIT_EXPANDED\r")
            terminal.wait(lambda: len(requests) == before + 8 and b"state=done" in terminal.output)
            terminal.finish()
            terminal.paint()
            if mode == "inline":
                published = terminal.output.rsplit(b"\x1b[?1049l", 1)[-1]
                assert b"DONE_EXIT_EXPANDED" in published, "exit discarded pending native publication"
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            release.set()
            terminal.close()
        print(f"Slash input {mode}: literal prompts/steering, Host expansion and local command errors: OK", flush=True)


def exercise_usage(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        sandbox = work / f"usage-{mode}"
        cwd = sandbox / "workspace"
        cwd.mkdir(parents=True)
        env = dict(base_env, HOME=str(sandbox / "home"), ION_HOME=str(sandbox / "ion"),
                   XDG_CONFIG_HOME=str(sandbox / "config"), XDG_STATE_HOME=str(sandbox / "state"))
        subprocess.run([binary, "use", "smoke", "model", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        (sandbox / "ion/settings.json").write_text(json.dumps({"footer": {
            "primary": ["input_tokens", "output_tokens", "cache_read", "cache_write", "model"],
            "secondary": [],
        }}))
        database = sandbox / "conversation.sqlite"
        before = len(requests)
        terminal = Terminal(cwd, env, mode, ["--cwd", cwd, "--session", database,
                            "--tui-mode", mode, "chat", "USAGE_KNOWN"])
        # Keep the identity row whole: this byte-stream probe is not a VT screen
        # emulator and cannot join an unchanged wrapped row to a later diff.
        terminal.resize(40, 200)
        release.clear()
        try:
            terminal.wait(lambda: len(requests) == before + 1 and b"state=done" in terminal.output)
            terminal.wait(lambda: "↑1017 · ↓17 · R555 · custom · smoke/model" in terminal.text())
            terminal.output.clear()
            terminal.send("/session\r")
            terminal.wait(lambda: "Total tokens: 1034" in terminal.text())
            assert "Cache read tokens: 555" in terminal.text(), terminal.text()
            assert "Cost: unknown" in terminal.text(), terminal.text()
            assert "Context estimate" in terminal.text(), terminal.text()
            assert "~1034 input tokens (calibrated)" in terminal.text(), terminal.text()
            assert "excludes draft/queued input" in terminal.text(), terminal.text()
            assert len(requests) == before + 1
            terminal.output.clear()
            terminal.send("WAIT_USAGE\r")
            terminal.wait(lambda: len(requests) == before + 2)
            terminal.send("/session\r")
            terminal.wait(lambda: "2turn(s)" in re.sub(r"\s+", "", terminal.text()))
            assert "Recorded usage · 1 observation(s)" in terminal.text(), terminal.text()
            assert "Context estimate" in terminal.text() and " active" in terminal.text(), terminal.text()
            assert "Not an in-flight budget" in terminal.text(), terminal.text()
            assert b"state=done" not in terminal.output, "inspection settled the active request"
            assert not release.is_set() and len(requests) == before + 2
            release.set()
            terminal.wait(lambda: b"state=done" in terminal.output)
            terminal.wait(lambda: "↑1017+? · ↓17+? · R555+? · custom · smoke/model" in terminal.text())
            terminal.output.clear()
            terminal.send("/session\r")
            terminal.wait(lambda: "Total tokens: 1034 reported (incomplete)" in terminal.text())
            terminal.paint()
            assert "Input tokens: 1017 reported; 1 observation(s) unreported" in terminal.text(), terminal.text()
            assert "provider reports served-alias" in terminal.text(), terminal.text()
            assert len(requests) == before + 2
            terminal.finish()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            release.set()
            terminal.close()
        report = subprocess.run([binary, "usage", "--session", database], env=env,
                                check=True, capture_output=True, timeout=10).stdout.decode()
        assert "Total tokens: 1034 reported (incomplete)" in report, report
        assert len(requests) == before + 2
        print(f"Session usage {mode}: cached totals, busy snapshot, partial reporting and passive CLI: OK", flush=True)


def exercise_turn_outcomes(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        sandbox = work / f"outcomes-{mode}"
        cwd = sandbox / "workspace"
        cwd.mkdir(parents=True)
        env = dict(base_env, HOME=str(sandbox / "home"), ION_HOME=str(sandbox / "ion"),
                   XDG_CONFIG_HOME=str(sandbox / "config"), XDG_STATE_HOME=str(sandbox / "state"))
        subprocess.run([binary, "use", "smoke", "model", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        database = sandbox / "conversation.sqlite"
        args = ["--cwd", cwd, "--session", database, "--tui-mode", mode, "chat"]
        before = len(requests)
        release.clear()
        terminal = Terminal(cwd, env, mode, args)
        try:
            terminal.wait_ready(lambda: "smoke/model" in terminal.text())
            terminal.send("WAIT_OUTCOME")
            terminal.send(b"\x1b[13;3u")  # Idle Alt-Enter is a normal Start.
            terminal.wait(lambda: "PROVISIONAL_OUTCOME" in terminal.text())
            terminal.send(b"\x03")
            terminal.wait_ready(lambda: "Turn 1 stopped" in terminal.text())
            release.set()
            terminal.send("AFTER_STOP_OUTCOME")
            terminal.send(b"\x1b[13;3u")
            terminal.wait_ready(lambda: "DONE_AFTER_STOP_OUTCOME" in terminal.text())
            terminal.send("FAILED_OUTCOME\r")
            # A settled failed operation publishes state=error, not state=done.
            terminal.wait(lambda: "Turn 3 failed" in terminal.text() and "InvalidRequest" in terminal.text()
                          and b"state=error:app=ion" in terminal.output)
            terminal.paint()
            terminal.send("AFTER_FAILURE_OUTCOME")
            terminal.send(b"\x1b[13;3u")
            terminal.wait_ready(lambda: "DONE_AFTER_FAILURE_OUTCOME" in terminal.text())
            terminal.finish()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            release.set()
            terminal.close()
        def inspect():
            return json.loads(subprocess.run([binary, "--session", database, "inspect"], env=env,
                              check=True, capture_output=True).stdout)
        view = inspect()
        endings = [entry["data"]["reason"] for entry in view["entries"] if entry["kind"] == "turn_ended"]
        assert endings == ["cancelled", "completed", {"failed": "provider: InvalidRequest"}, "completed"], endings
        assert "PROVISIONAL_OUTCOME" not in json.dumps(view)
        assert not any(entry["kind"] == "tool_result" for entry in view["entries"])
        assert len(requests) == before + 4, "stopped/failed requests were retried"
        assert all("PROVISIONAL_OUTCOME" not in json.dumps(body) for body in requests[before:])
        terminal = Terminal(cwd, env, mode, args)
        try:
            terminal.wait_ready(lambda: "DONE_AFTER_FAILURE_OUTCOME" in terminal.text())
            terminal.paint()
            text = painted_text(terminal.output)
            assert "Turn 1 stopped" in text and "Turn 3 failed" in text and "InvalidRequest" in text, text
            assert "PROVISIONAL_OUTCOME" not in text
            terminal.finish()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()
        assert inspect() == view and len(requests) == before + 4, "passive reopen changed facts or requested generation"
        print(f"Turn outcomes {mode}: stopped/failed history, continuation, passive reopen, no retry or provisional commit: OK", flush=True)


def exercise_launch(work, base_env, endpoint):
    # The launch input must use real admission, not a simulated Submit key or
    # the frontend's shell/builtin dispatcher. Exercise the same recovery lease.
    for mode in ("inline", "fullscreen"):
        sandbox = work / f"launch-{mode}"
        cwd = sandbox / "workspace"
        cwd.mkdir(parents=True)
        env = dict(base_env, HOME=str(sandbox / "home"), ION_HOME=str(sandbox / "ion"),
                   XDG_CONFIG_HOME=str(sandbox / "config"), XDG_STATE_HOME=str(sandbox / "state"))
        subprocess.run([binary, "use", "smoke", "smoke-model", "--endpoint", endpoint,
                        "--wire", "chat-completions", "--images"], env=env, check=True, capture_output=True)
        (sandbox / "ion/keybindings.json").write_text('{"tui.input.submit":"ctrl+s"}')
        database = sandbox / "conversation.sqlite"
        before = len(requests)
        prompt = "  !touch MUST_NOT_EXIST_🦀\n " if mode == "inline" else "  /quit\n "
        args = ["--cwd", cwd, "--session", database, "--tui-mode", mode]
        terminal = Terminal(cwd, env, mode, [*args, *(["chat"] if mode == "inline" else []), prompt])
        try:
            terminal.wait(lambda: len(requests) == before + 1 and b"state=done" in terminal.output)
            assert user_text(requests[-1]) == prompt and not (cwd / "MUST_NOT_EXIST_🦀").exists()
            terminal.output.clear()
            terminal.send("FOLLOWUP_Ab🦀\r")
            terminal.paint()
            assert len(requests) == before + 1, "launch depended on the old Submit key"
            terminal.send(b"\x13")
            terminal.wait(lambda: len(requests) == before + 2 and b"state=done" in terminal.output)
            assert user_text(requests[-1]) == "FOLLOWUP_Ab🦀"
            terminal.send(b"\x04\x04")
            terminal.wait_exit()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()

        # Failed resource expansion returns the literal invocation at its exact
        # cursor with the original image; fixing the quote admits only once.
        prompts = cwd / ".ion/prompts"
        prompts.mkdir(parents=True)
        (prompts / "launch.md").write_text("$1")
        picture = cwd / "pixel.png"
        picture.write_bytes(bytes.fromhex(
            "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c489"
            "0000000d49444154789c63f8cfc0f01f00050001ff89993d1d0000000049454e44ae426082"))
        terminal = Terminal(cwd, env, mode, [*args, "--approve-project-resources", "--image", picture, "chat", "/launch 'RESTORED_🦀"])
        try:
            terminal.wait(lambda: "Input was not queued" in terminal.text())
            assert len(requests) == before + 2
            terminal.send("'\x13")
            terminal.wait(lambda: len(requests) == before + 3 and b"state=done" in terminal.output)
            content = requests[-1]["messages"][-1]["content"]
            assert content[0] == {"type": "text", "text": "RESTORED_🦀"}, content
            images = [part for part in content if part["type"] == "image_url"]
            assert len(images) == 1 and images[0]["image_url"]["url"].startswith("data:image/png;base64,"), content
            terminal.send(b"\x04\x04")
            terminal.wait_exit()
        finally:
            terminal.close()

        # A launched model Turn can be stopped while its real bash child is
        # running. Stop joins that child, keeps unsent text/cursor, and never
        # replays the accepted launch prompt.
        pid = None
        terminal = Terminal(cwd, env, mode, [*args, "chat", "TASK_CHILD_LAUNCH"])
        try:
            terminal.wait(lambda: (cwd / "task.ready").exists())
            pid = int((cwd / "task.pid").read_text())
            terminal.send("UNSENT_Ab🦀\x1b[H")
            terminal.output.clear()
            os.kill(pid, 0)
            assert len(requests) == before + 4 and not (cwd / "task.effect").exists()
            terminal.send(b"\x03")
            terminal.wait_ready(lambda: "Turn stopped" in terminal.text())
            try:
                os.kill(pid, 0)
                raise AssertionError("startup Stop did not join its bash child")
            except ProcessLookupError:
                pass
            assert len(requests) == before + 4 and not (cwd / "task.effect").exists()
            assert (cwd / "task.ready").exists(), "Stop was treated as rollback"
            terminal.output.clear()
            terminal.send("PREFIX_\x13")
            terminal.wait(lambda: len(requests) == before + 5 and b"state=done" in terminal.output)
            assert user_text(requests[-1]) == "PREFIX_UNSENT_Ab🦀", requests[-1]
            terminal.send(b"\x04\x04")
            terminal.wait_exit()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()
            if pid is not None:
                try:
                    if os.getpgid(pid) == pid:
                        os.killpg(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        with sqlite3.connect(database) as connection:
            facts = [json.loads(row[0]) for row in connection.execute("SELECT body FROM entries ORDER BY seq")]
        ended = [fact["data"]["reason"] for fact in facts if fact["kind"] == "turn_ended"]
        assert ended == ["completed", "completed", "completed", "cancelled", "completed"], ended
        # Files alone must trigger startup even though the literal editor prompt
        # is empty, and must not depend on the configured Submit key.
        context = cwd / "context.txt"
        context.write_text("FILE_ONLY_🦀")
        file_database = sandbox / "file-only.sqlite"
        count = len(requests)
        terminal = Terminal(cwd, env, mode, ["--cwd", cwd, "--session", file_database,
                            "--tui-mode", mode, *([] if mode == "inline" else ["chat"]), "@" + str(context)])
        try:
            terminal.wait(lambda: len(requests) == count + 1 and b"state=done" in terminal.output)
            assert json.loads(user_text(requests[-1]).split("\n", 2)[1])["text"] == "FILE_ONLY_🦀"
            terminal.send(b"\x04\x04")
            terminal.wait_exit()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()
        with sqlite3.connect(file_database) as connection:
            ended = [json.loads(row[0])["data"]["reason"] for row in connection.execute(
                "SELECT body FROM entries WHERE json_extract(body, '$.kind') = 'turn_ended'")]
        assert ended == ["completed"], ended
        print(f"Launch {mode}: initial prompt/files-only, interactive continuation, resource/image recovery, Stop/join and no replay: OK", flush=True)


def exercise_keybindings(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        root = work / f"keys-{mode}"
        cwd = root / "workspace"
        cwd.mkdir(parents=True)
        env = dict(base_env, HOME=str(root / "home"), ION_HOME=str(root / "ion"), XDG_CONFIG_HOME=str(root / "config"), XDG_STATE_HOME=str(root / "state"))
        subprocess.run([binary, "use", "smoke", "smoke-model", "--endpoint", endpoint, "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        config = root / "ion/keybindings.json"
        config.write_text('{"app.model.select":"private-secret"}')
        before = len(requests)
        terminal = Terminal(cwd, env, mode)
        try:
            terminal.wait(lambda: terminal.child.poll() is not None)
            terminal.paint()
            assert terminal.child.returncode == 1 and "invalid keybindings.json" in terminal.text(), terminal.text()
            assert "private-secret" not in terminal.text() and not list((root / "ion").rglob("*.sqlite")), "invalid keymap leaked data or allocated a Session"
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()
        subprocess.run([binary, "models"], env=env, check=True, capture_output=True)
        # Credentials have their own masked/quarantined lease, not App shortcuts.
        terminal = Terminal(cwd, env, mode, ["login", "key-fixture"])
        try:
            terminal.wait(lambda: "key-fixture API key:" in terminal.text())
            terminal.send(b"DISPOSABLE_KEY\x11")
            terminal.paint()
            assert terminal.child.poll() is None and "DISPOSABLE_KEY" not in terminal.text()
            terminal.send(b"\x03")
            terminal.wait(lambda: terminal.child.poll() is not None)
            assert terminal.child.returncode == 1 and termios.tcgetattr(terminal.master) == terminal.original_modes
            assert not (root / "ion/credentials/key-fixture.key").exists()
        finally:
            terminal.close()
        keys = {
            "app.model.select": "alt+m", "app.interrupt": "ctrl+q", "app.suspend": "f6",
            "tui.input.submit": "ctrl+s", "tui.input.tab": "ctrl+t",
            "app.thinking.toggle": [],
            "tui.select.confirm": "alt+enter", "tui.select.cancel": "alt+x",
            "tui.select.down": "ctrl+n", "tui.select.up": "ctrl+p",
            "app.models.toggleProvider": [],
            "app.tools.inspect": "alt+o", "app.message.copy": [],
            "tui.select.toggleScope": "ctrl+f",
            "app.session.toggleNamedFilter": "alt+n",
        }
        if mode == "fullscreen":
            keys.update({"tui.select.pageUp": "ctrl+b", "tui.select.pageDown": "ctrl+g"})
        config.write_text(json.dumps(keys))
        (cwd / "named-file.txt").touch()
        pid = None
        terminal = Terminal(cwd, env, mode)
        try:
            terminal.wait_ready(lambda: "›" in terminal.text())
            terminal.output.clear()
            terminal.send(b"DRAFT_Ab\x0c\x1b[D")  # Old Ctrl-L no longer opens a picker; retain a mid-line caret.
            terminal.paint()
            assert "Choose model" not in terminal.text()
            terminal.send(b"\x1bm")
            terminal.wait(lambda: "Choose model" in terminal.text())
            terminal.paint()

            picker_height = 30

            def model_choices():
                text = painted_text(terminal.lifecycle_output, height=picker_height)
                if "Choose model" not in text:
                    return []
                return re.findall(r"^(› |  )(\S+/\S+|ChatGPT plan$)", text.rsplit("Choose model", 1)[1], re.MULTILINE)

            # Even the wide picker can start partway through the catalog.
            inventory = subprocess.check_output([binary, "models"], env=env, text=True)
            catalog = [line.split("\t", 1)[0] for line in inventory.splitlines()] + ["ChatGPT plan"]
            assert len(model_choices()) > 1, catalog
            primary = "Alt-Enter select · Alt-X closes"
            hint = "Ctrl-B/Ctrl-G page" if mode == "fullscreen" else "PageUp/PageDown page"
            if mode == "fullscreen":
                # This fixture answers CPR from a fixed primary-screen origin;
                # real inline reflow needs native terminal qualification.
                terminal.output.clear()
                picker_height = 12
                terminal.resize(12, 40)
                terminal.wait(lambda: primary in painted_text(terminal.output).splitlines()
                              and hint in painted_text(terminal.output) and model_choices())
                assert len(model_choices()) < len(catalog), "fixture must exercise a scrolling list"
            else:
                assert hint in painted_text(terminal.output)
            for upward in (True, False):
                visible = model_choices()
                selected = next(identity for marker, identity in visible if marker == "› ")
                start = catalog.index(selected)
                expected = max(0, start - len(visible)) if upward else min(len(catalog) - 1, start + len(visible))
                assert expected != start, "fixture must exercise page movement rather than a bound"
                terminal.output.clear()
                chord = (b"\x02" if upward else b"\x07") if mode == "fullscreen" else (b"\x1b[5~" if upward else b"\x1b[6~")
                terminal.send(chord)
                terminal.wait(lambda: any(marker == "› " and identity == catalog[expected]
                                         for marker, identity in model_choices()))
                assert len(requests) == before, "paging a picker admitted model work"
            terminal.send(b"\r\x1b")  # Old confirm/cancel are disabled in this context.
            terminal.paint()
            terminal.send("smoke")  # If either old shortcut closed the picker this corrupts the independently observed prompt.
            terminal.send(b"\x1bx")
            terminal.paint()
            if mode == "fullscreen":
                terminal.resize(30, 100)
            terminal.send(b"MID_\x13")
            terminal.wait(lambda: len(requests) == before + 1 and b"state=done" in terminal.output)
            assert user_text(requests[-1]) == "DRAFT_AMID_b", requests[-1]
            terminal.output.clear()
            terminal.send(b"named-\x14")
            terminal.wait(lambda: "Files ·" in terminal.text() and "named-file.txt" in terminal.text())
            terminal.paint()
            terminal.send(b"\t\r")
            terminal.paint()
            assert len(requests) == before + 1, "old submit/complete key admitted input"
            terminal.send(b"\x1b[13;3u")
            terminal.paint()
            assert len(requests) == before + 1, "configured completion confirm submitted or queued"
            terminal.send(b"\x13")
            terminal.wait(lambda: len(requests) == before + 2 and b"state=done" in terminal.output)
            assert user_text(requests[-1]) == "named-file.txt ", requests[-1]
            config.write_text('{"app.model.select":"private-secret"}')
            terminal.output.clear()
            terminal.send(b"/reload\x13")
            terminal.wait(lambda: "invalid keybindings.json" in terminal.text())
            assert "private-secret" not in terminal.text()
            terminal.send(b"\x11\x11")  # Confirm clearing the restored /reload.
            terminal.send(b"\x1bm")
            terminal.wait(lambda: "Choose model" in terminal.text())
            terminal.send(b"\x1bx")
            terminal.paint()
            keys["app.model.select"] = "alt+w"
            config.write_text(json.dumps(keys))
            terminal.output.clear()
            terminal.send(b"/reload\x13")
            terminal.wait_ready(lambda: "Reloaded keybindings" in terminal.text())
            terminal.output.clear()
            terminal.send(b"\x1bm")
            terminal.paint()
            assert "Choose model" not in terminal.text(), "reload retained the old shortcut"
            terminal.send(b"\x1bw")
            terminal.wait(lambda: "Choose model" in terminal.text())
            terminal.send(b"\x1bx")
            terminal.paint()
            terminal.output.clear()
            terminal.send(b"!printf '%s' $$ > key.pid; touch key.ready; while :; do sleep 0.01; done\x13")
            terminal.wait(lambda: (cwd / "key.ready").exists() and "Running shell" in terminal.text())
            pid = int((cwd / "key.pid").read_text())
            terminal.send(b"\x1bo")
            terminal.wait(lambda: "Inspect shell output when the command finishes" in terminal.text())
            terminal.send(b"/tool all\x13")
            terminal.wait(lambda: "Conversation ·" in terminal.text())
            terminal.send(b"\x03\x03")
            terminal.paint()
            os.kill(pid, 0)  # Old global Stop must be inactive, even over a modal.
            terminal.output.clear()
            terminal.send(b"\x11\x11")
            terminal.wait(lambda: b"state=idle" in terminal.output)
            try:
                os.kill(pid, 0)
                raise AssertionError("custom Stop did not join the shell")
            except ProcessLookupError:
                pass
            assert (cwd / "key.ready").exists(), "stop was treated as rollback"
            terminal.send(b"\x1bx")
            terminal.paint()
            terminal.send(b"\x11\x11")
            terminal.wait_exit()
            assert len(requests) == before + 2, "keyboard control admitted unexpected model work"
        finally:
            terminal.close()
            if pid is not None:
                try:
                    if os.getpgid(pid) == pid:
                        os.killpg(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        # The launch chooser receives the same map before opening a Session.
        sessions = set((root / "ion").rglob("*.sqlite"))
        database, = sessions
        with closing(sqlite3.connect(f"file:{database}?mode=ro", uri=True)) as connection:
            header = json.loads(connection.execute("SELECT header FROM session WHERE id=1").fetchone()[0])
        assert Path(header["cwd"]).resolve() == cwd.resolve()
        session_label = "Session " + header["id"][:8]
        other = root / "other"
        other.mkdir()
        terminal = Terminal(other, env, mode, ["--resume", "--tui-mode", mode, "chat"])
        try:
            terminal.wait(lambda: "No saved Sessions" in terminal.text())
            terminal.output.clear()
            terminal.send(b"\x06")
            terminal.wait(lambda: "all folders" in terminal.text() and "smoke-model" in terminal.text())
            terminal.paint()
            terminal.output.clear()
            terminal.send(b"\x1b[13;3u")
            # Fullscreen may elide a long cwd. The selected saved identity and
            # its independently checked cwd prove reopening without relying on
            # the fixture's TMPDIR length or terminal width.
            terminal.wait(lambda: session_label in terminal.text() and b"state=idle" in terminal.output)
            terminal.paint()
            terminal.send(b"\x11\x11")
            terminal.wait_exit()
            assert set((root / "ion").rglob("*.sqlite")) == sessions, "resume allocated another Session"
        finally:
            terminal.close()
        print(f"Keybindings {mode}: pre-admission validation, metadata/secret isolation, custom editor/modal/completion, failed/successful reload, global Stop/join and launch chooser: OK", flush=True)


def exercise_tasks(work, env):
    def alive(pid):
        try:
            os.kill(pid, 0)
            return True
        except ProcessLookupError:
            return False

    for mode in ("inline", "fullscreen"):
        for stop in (False, True):
            cwd = work / f"tasks-{mode}-{stop}"
            cwd.mkdir()
            before_paths = set((Path(env["ION_HOME"]) / "sessions").rglob("*.sqlite"))
            terminal = Terminal(cwd, env, mode, [
                "--cwd", cwd, "--tools", "read,bash,edit,write,subagent", "--tui-mode", mode, "chat",
            ])
            pid = None
            try:
                terminal.wait_ready(lambda: "›" in terminal.text())
                terminal.send(f"TASK_PARENT_{mode}_{stop}\r")
                terminal.wait(lambda: (cwd / "task.ready").exists() and b"state=done" in terminal.output)
                pid = int((cwd / "task.pid").read_text())
                child_paths = set((Path(env["ION_HOME"]) / "sessions").rglob("children/*.sqlite")) - before_paths
                assert len(child_paths) == 1, child_paths
                # Read the actual handle from committed parent facts, not its
                # shortened display label or the child's distinct Session ID.
                records = []
                parent_paths = set((Path(env["ION_HOME"]) / "sessions").rglob("*.sqlite")) - before_paths - child_paths
                for path in parent_paths:
                    connection = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
                    try:
                        for (body,) in connection.execute("SELECT body FROM entries"):
                            entry = json.loads(body)
                            if entry["kind"] == "delegation_admitted":
                                records.append(entry["data"]["record"])
                    finally:
                        connection.close()
                assert len(records) == 1, records
                task = records[0]
                before = len(requests)
                terminal.output.clear()
                terminal.send("/tasks\r")
                terminal.wait(lambda: "Background tasks" in terminal.text())
                terminal.paint()
                details = terminal.text()
                terminal.output.clear()
                terminal.send(task["run"].upper())
                terminal.wait(lambda: task["run"].upper() in terminal.text())
                terminal.paint()
                # An unchanged match count need not be repainted into this
                # capture window. Opening the action view below proves a match.
                assert "0 match(es)" not in terminal.text(), ("full task handle did not match its retained task", terminal.text())
                assert task["run"] in details and task["site"]["session"] in details, details
                terminal.send("\r")
                terminal.wait(lambda: "Task actions" in terminal.text())
                terminal.paint()
                assert "Stop task" in terminal.text() and "Remove finished" not in terminal.text(), terminal.text()
                terminal.send(b"\x1b")
                terminal.paint()
                assert alive(pid) and len(requests) == before, "browsing/dismissal stopped or consumed work"
                guidance = "/skill:missing TASK_TERMINAL_GUIDANCE 🦀"
                terminal.output.clear()
                terminal.send(f"/tasks steer {task['run']} {guidance}\r")
                terminal.wait(lambda: "Task guidance queued, not yet committed" in terminal.text())
                assert len(requests) == before, "guidance bypassed the running child tool"
                terminal.output.clear()
                terminal.send(f"/tasks status {task['run']}\r")
                terminal.wait(lambda: "queued, not proof of model delivery" in terminal.text())
                terminal.output.clear()
                terminal.send("/tasks\r")
                terminal.wait(lambda: "Background tasks" in terminal.text())
                terminal.paint()
                terminal.send("\r")
                terminal.wait(lambda: "Task actions" in terminal.text())
                terminal.paint()
                if stop:
                    terminal.send("Stop\r")
                    terminal.wait(lambda: not alive(pid) and "Show result" in terminal.text())
                    assert not (cwd / "task.effect").exists(), "stop was treated as successful work"
                else:
                    # Completion must update the OPEN action list, not leave a stale stop/remove target.
                    (cwd / "task.release").touch()
                    terminal.wait(lambda: not alive(pid) and "Show result" in terminal.text())
                    assert (cwd / "task.effect").read_text() == "TASK_EFFECT"
                terminal.paint()
                terminal.output.clear()
                terminal.send("Show result\r")
                terminal.wait(lambda: "observed outcome" in terminal.text())
                terminal.paint()
                if not stop:
                    assert "Final answer" in terminal.text() and "TASK_FINAL_🦀" in terminal.text(), terminal.text()
                    assert len(requests) == before + 1 and user_text(requests[-1]) == guidance
                    assert "committed to Turn" in terminal.text(), terminal.text()
                else:
                    assert "cancelled" in terminal.text() and "Final answer" not in terminal.text(), terminal.text()
                    assert "returned, not delivered" in terminal.text() and guidance in terminal.text(), terminal.text()
                    assert len(requests) == before, "stopped guidance reached the model"
                assert '"kind": "joined"' not in terminal.text(), "result is still a JSON protocol envelope"
                count = len(requests)
                # A task can finish between reading its handle and sending. A
                # refused steer leaves the exact command editable, not replayed.
                terminal.output.clear()
                terminal.send(f"/tasks steer {task['run']} LATE_TASK_GUIDANCE\r")
                terminal.wait(lambda: "Task guidance was not queued" in terminal.text() and "LATE_TASK_GUIDANCE" in terminal.text())
                terminal.send("\x15")
                # Merely reading the result must leave it selectable until explicit removal.
                terminal.output.clear()
                terminal.send("/tasks\r")
                terminal.wait(lambda: "Background tasks" in terminal.text())
                terminal.paint()
                terminal.send("\r")
                terminal.wait(lambda: "Remove finished task" in terminal.text())
                terminal.paint()
                terminal.send("Remove\r")
                terminal.wait(lambda: "Removed from task list" in terminal.text())
                terminal.output.clear()
                terminal.send("/tasks\r")
                terminal.wait(lambda: "No retained background tasks" in terminal.text())
                assert len(requests) == count, "task inspection/removal issued model work"
                children = []
                for path in child_paths:
                    assert path.exists(), "task removal deleted its child Session"
                    connection = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
                    try:
                        entries = [json.loads(row[0]) for row in connection.execute("SELECT body FROM entries")]
                        if path.parent.name == "children" and any(entry["kind"] == "turn_ended" for entry in entries):
                            children.append(path)
                            steered = [entry["data"]["input"]["content"][0]["Text"]
                                       for entry in entries if entry["kind"] == "steering"]
                            assert steered == ([] if stop else [guidance]), steered
                    finally:
                        connection.close()
                assert children, "task removal deleted child Session facts"
                terminal.finish()
            finally:
                (cwd / "task.release").touch()
                if pid:
                    deadline = time.monotonic() + 10
                    while alive(pid):
                        assert time.monotonic() < deadline, "owned task process survived cleanup"
                        terminal.pump()
                terminal.close()
            print(f"Tasks {mode} stop={stop}: live picker, direct literal guidance, committed/returned custody, late refusal, results and saved facts: OK", flush=True)


def exercise_orientation(work, env, endpoint):
    subprocess.run([binary, "use", "other", "vendor/model", "--endpoint", endpoint,
                    "--wire", "chat-completions"], env=env, check=True, capture_output=True)
    for provider in ("other", "smoke"):
        subprocess.run([binary, "use", provider, "shared-pattern", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, check=True, capture_output=True)
    subprocess.run([binary, "use", "smoke", "smoke-model", "--endpoint", endpoint,
                    "--wire", "chat-completions"], env=env, check=True, capture_output=True)
    defaults = (work / "ion/models.json").read_bytes()
    for mode in ("inline", "fullscreen"):
        cwd = work / (mode + "-orientation")
        cwd.mkdir()
        previous = set((work / "ion").rglob("*.sqlite"))
        before = len(requests)
        terminal = Terminal(cwd, env, mode, ["--cwd", str(cwd), "--tui-mode", mode,
                                            "--model", "other/VENDOR", "chat"])
        try:
            terminal.wait_ready(lambda: "custom · other/vendor/model · reasoning default · /help" in terminal.text()
                                and re.search(r"context ~[0-9]+/\?", terminal.text()))
            database, = set((work / "ion").rglob("*.sqlite")) - previous
            inspect = [binary, "--session", str(database), "inspect"]
            saved = subprocess.check_output(inspect, cwd=cwd, env=env)
            initial = json.loads(saved)
            assert initial["last_model"] == {"provider": "other", "model": "vendor/model"}, initial
            assert [entry["kind"] for entry in initial["entries"]] == ["model_selected"], initial
            assert initial["reasoning"] == "ProviderDefault" and initial["cwd"] == str(cwd.resolve())
            terminal.finish()
        finally:
            terminal.close()
        terminal = Terminal(cwd, env, mode, ["--session", str(database), "--tui-mode", mode, "chat"])
        try:
            terminal.wait_ready(lambda: "custom · other/vendor/model · reasoning default · /help" in terminal.text())
            assert subprocess.check_output(inspect, cwd=cwd, env=env) == saved and len(requests) == before
            terminal.wait_ready(lambda: "Session " + initial["id"][:8] in terminal.text())
            terminal.send("/name Release\r")
            terminal.wait(lambda: "Release · " in terminal.text())
            terminal.send("/help model\r")
            terminal.wait(lambda: "Usage: /model [MODEL]" in terminal.text())
            with sqlite3.connect(f"file:{database}?mode=ro", uri=True) as connection:
                facts = connection.execute("SELECT count(*) FROM entries").fetchone()[0]
            terminal.send("/model shared-pattern\r")
            terminal.wait(lambda: "ambiguous model pattern" in terminal.text())
            terminal.send("_RECOVERED")
            terminal.wait(lambda: "/model shared-pattern_RECOVERED" in terminal.text())
            with sqlite3.connect(f"file:{database}?mode=ro", uri=True) as connection:
                assert connection.execute("SELECT count(*) FROM entries").fetchone()[0] == facts
            assert len(requests) == before, "failed model selection issued a request"
            terminal.send(b"\x15\x0b")
            terminal.output.clear()
            terminal.send("/model smoke-model\r")
            terminal.wait_ready(lambda: "custom · smoke/smoke-model · reasoning default · /help" in terminal.text())
            previous = set((work / "ion").rglob("*.sqlite"))
            terminal.output.clear()
            terminal.send("/new\r")
            terminal.wait_ready(lambda: "Started a new session" in terminal.text())
            database, = set((work / "ion").rglob("*.sqlite")) - previous
            with sqlite3.connect(f"file:{database}?mode=ro", uri=True) as connection:
                header = json.loads(connection.execute("SELECT header FROM session WHERE id=1").fetchone()[0])
            terminal.wait_ready(lambda: "Session " + header["id"][:8] in terminal.text())
            for preference in ("high", "low", "default"):
                terminal.output.clear()
                terminal.send(f"/thinking {preference}\r")
                terminal.wait_ready(lambda: f"custom · smoke/smoke-model · reasoning {preference} · /help" in terminal.text()
                                    and re.search(r"context ~[0-9]+/\?", terminal.text()))
            terminal.output.clear()
            terminal.send("ORIENTATION_🦀\x01")
            # Inline CPR is synthetic in this fixture: it cannot model native
            # reflow. Qualify inline resizing in a real emulator, not with a
            # guessed cursor report. Fullscreen has no such dependency.
            if mode == "fullscreen":
                for rows, columns in ((1, 12), (4, 30), (30, 100)):
                    terminal.resize(rows, columns)
                terminal.wait_ready(lambda: "custom · smoke/smoke-model · reasoning default · /help" in terminal.text())
            terminal.wait(lambda: "ORIENTATION_🦀" in terminal.text())
            assert len(requests) == before, "presentation admitted model input"
            terminal.send("PREFIX_\r")
            terminal.wait(lambda: len(requests) == before + 1)
            assert user_text(requests[-1]) == "PREFIX_ORIENTATION_🦀", user_text(requests[-1])
            assert requests[-1]["model"] == "smoke-model", requests[-1]
            terminal.wait(lambda: b"state=done" in terminal.output)
            # Observe completed paints after this Turn's settlement, not an
            # earlier context string left in the cumulative output capture.
            settled = terminal.lifecycle_output.rfind(b"\x1b]7501;state=done:")
            assert settled >= 0
            def current_footer():
                return painted_text(terminal.lifecycle_output[settled:], height=30)
            terminal.wait_ready(lambda: re.search(r"context ~[0-9]+/\?", current_footer())
                                and "Session refresh required" not in current_footer()
                                and "Reading local state" not in current_footer())
            terminal.send("/session\r")
            terminal.wait_ready(lambda: re.search(r"~([0-9]+) input tokens", terminal.text()))
            planned = re.findall(r"~([0-9]+) input tokens", terminal.text())[-1]
            terminal.wait_ready(lambda: f"context ~{planned}/?" in current_footer())
            assert len(requests) == before + 1, "context display issued a model request"
            terminal.finish()
        finally:
            terminal.close()
        assert (work / "ion/models.json").read_bytes() == defaults, "Session model changed the global default"
        print(f"Orientation {mode}: initial model survives empty reopen, canonical model patterns, failed-selection custody, name/new, help, passive Core context estimate and exact draft (tiny resize in fullscreen): OK", flush=True)


def exercise_new_after_deleted_default(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        cwd = work / f"new-missing-default-{mode}"
        cwd.mkdir()
        home = cwd / "ion"
        env = dict(base_env, ION_HOME=str(home))

        def run(*args):
            return subprocess.check_output([binary, *args], cwd=cwd, env=env, timeout=12)

        for provider, model in (("surviving", "active"), ("removed", "unused")):
            run("use", provider, model, "--endpoint", endpoint, "--wire", "chat-completions")
        before = len(requests)
        terminal = Terminal(cwd, env, mode, ["--model", "surviving/active", "--tui-mode", mode, "chat"])
        try:
            terminal.wait_ready(lambda: "surviving/active · reasoning default" in painted_text(terminal.lifecycle_output))
            original, = home.rglob("*.sqlite")
            saved = run("--session", original, "inspect")
            settings = home / "models.json"
            config = json.loads(settings.read_bytes())
            missing = {"provider": "removed", "model": "unused"}
            assert config["default"] == missing
            config["custom"] = [route for route in config["custom"] if route["provider"] != "removed"]
            settings.write_text(json.dumps(config))
            unchanged = settings.read_bytes()
            terminal.send("/new\r")
            terminal.wait_ready(lambda: "Started a new session with the current model; default removed/unused is unavailable" in terminal.text())
            created, = set(home.rglob("*.sqlite")) - {original}
            fresh = json.loads(run("--session", created, "inspect"))
            assert fresh["last_model"] == {"provider": "surviving", "model": "active"}, fresh
            assert [entry["kind"] for entry in fresh["entries"]] == ["model_selected"], fresh
            assert run("--session", original, "inspect") == saved and settings.read_bytes() == unchanged
            assert len(requests) == before
            terminal.send("NEW_CURRENT_ROUTE\r")
            terminal.wait_ready(lambda: "DONE_NEW_CURRENT_ROUTE" in terminal.text())
            assert len(requests) == before + 1 and requests[-1]["model"] == "active"
            assert user_text(requests[-1]) == "NEW_CURRENT_ROUTE"
            terminal.finish()
        finally:
            terminal.close()
    requests.clear()
    print("New Session: deleted configured default keeps the exact selected route without changing the default: OK", flush=True)


def exercise_scoped_models(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        cwd = work / f"{mode}-scoped-models"
        cwd.mkdir()
        home = cwd / "ion"
        env = dict(base_env, ION_HOME=str(home))
        for provider, model in (("side", "delta"), ("side", "epsilon"), ("spin", "beta"),
                                ("spin", "gamma"), ("spin", "alpha")):
            subprocess.run([binary, "use", provider, model, "--endpoint", endpoint,
                            "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        config = home / "models.json"
        original = json.loads(config.read_bytes())
        original["scope"] = ["spin/alpha", "spin/beta", "spin/retired", "spin/gamma"]
        config.write_text(json.dumps(original))
        original_bytes = config.read_bytes()
        before = len(requests)

        def rotation():
            return [f"{entry['provider']}/{entry['model']}" for entry in json.loads(config.read_bytes())["scope"]]

        def open_scope(terminal):
            terminal.send("/scoped-models\r")
            terminal.wait_ready(lambda: "Scoped models ·" in terminal.text())

        terminal = Terminal(cwd, env, mode)
        try:
            terminal.wait_ready(lambda: "spin/alpha · reasoning" in terminal.text())
            open_scope(terminal)
            terminal.wait_ready(lambda: "spin/retired  [unavailable]" in terminal.text())
            terminal.send("sbta")  # fuzzy identity search
            terminal.paint()
            terminal.send("\r")
            terminal.wait_ready(lambda: "unsaved" in terminal.text())
            terminal.send("\x1b")
            terminal.paint()
            assert config.read_bytes() == original_bytes, "closing the draft wrote preferences"

            terminal.output.clear()
            open_scope(terminal)
            terminal.send("sgma")
            terminal.paint()
            for _ in range(2):
                terminal.send(b"\x1b[1;3A")  # Alt-Up in the full rotation, even while filtered.
                terminal.paint()
            terminal.send("\x15side/delta")
            terminal.paint()
            terminal.send("\x10")  # Ctrl-P enables both side routes, including the hidden one
            terminal.paint()
            terminal.send("\x18\x01")  # clear, then re-enable just delta at the end
            terminal.paint()
            assert config.read_bytes() == original_bytes

            lock = home / "models.lock"
            backup = lock.with_suffix(".held")
            lock.rename(backup)
            lock.mkdir()  # definite refusal before any replacement
            try:
                terminal.send("\x13")
                terminal.wait_ready(lambda: "Model scope save failed" in terminal.text())
                assert config.read_bytes() == original_bytes
            finally:
                lock.rmdir()
                backup.rename(lock)
            terminal.output.clear()
            terminal.send("\x13")
            terminal.wait_ready(lambda: "Saved model scope" in terminal.text())
            assert rotation() == ["spin/alpha", "spin/gamma", "spin/beta", "spin/retired", "side/epsilon", "side/delta"]
            saved = json.loads(config.read_bytes())
            assert saved["custom"] == original["custom"] and saved["default"] == original["default"]
            assert len(requests) == before, "editing dispatched a model request"
            terminal.send("\x1b")
            terminal.paint()
            terminal.send("\x10")
            terminal.wait_ready(lambda: "Selected spin/gamma" in terminal.text())
            terminal.send("SAVED_SCOPE_ROUTE\r")
            terminal.wait(lambda: len(requests) == before + 1)
            assert requests[-1]["model"] == "gamma" and user_text(requests[-1]) == "SAVED_SCOPE_ROUTE"
            terminal.wait_ready(lambda: "DONE_SAVED_SCOPE_ROUTE" in terminal.text())
            terminal.finish()
        finally:
            terminal.close()

        args = ["--tui-mode", mode, "--models", "spin/alpha,spin/beta", "chat"]
        terminal = Terminal(cwd, env, mode, args=args)
        try:
            terminal.wait_ready(lambda: "spin/alpha · reasoning" in terminal.text())
            open_scope(terminal)
            terminal.wait_ready(lambda: "--models overrides" in terminal.text())
            terminal.send("spin/beta")
            terminal.paint()
            terminal.send("\x18\x13")
            terminal.wait_ready(lambda: "Saved model scope" in terminal.text())
            assert rotation() == ["spin/alpha", "spin/gamma", "spin/retired", "side/epsilon", "side/delta"]
            terminal.send("\x1b")
            terminal.paint()
            terminal.send("\x10")
            terminal.wait_ready(lambda: "Selected spin/beta" in terminal.text())
            assert len(requests) == before + 1, "cycling dispatched a model request"
            terminal.finish()
        finally:
            terminal.close()
        print(f"Scoped models {mode}: fuzzy checklist, cancel, provider/filter edits, reorder, failed save and retry, retained missing ID, saved routing and --models override: OK", flush=True)


def exercise_configuration(work, base_env, endpoint):
    home = work / "configuration-ion"
    env = dict(base_env, ION_HOME=str(home), HTTP_PROXY=endpoint, HTTPS_PROXY=endpoint, ALL_PROXY=endpoint,
               NO_PROXY="127.0.0.1,localhost")
    for provider, model in (("cycle-first", "first-model"), ("login-only", "model")):
        subprocess.run([binary, "use", provider, model, "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, check=True, capture_output=True)
    subprocess.run([binary, "use", "smoke", "smoke-model", "--endpoint", endpoint,
                    "--wire", "chat-completions"], env=env, check=True, capture_output=True)
    defaults = (home / "models.json").read_bytes()
    for mode in ("inline", "fullscreen"):
        credential = home / "credentials/openai.key"
        credential.unlink(missing_ok=True)
        cwd = work / (mode + "-configuration")
        cwd.mkdir()
        before = len(requests)
        terminal = Terminal(cwd, env, mode)
        try:
            terminal.wait_ready(lambda: "custom · smoke/smoke-model · reasoning default · /help" in terminal.text())
            release.clear()
            terminal.send("WAIT_HISTORY\r")
            terminal.wait(lambda: len(requests) == before + 1)
            terminal.output.clear()
            terminal.send("/model openai/gpt-5.4-mini\r")
            terminal.wait(lambda: "This action is available after the operation" in terminal.text())
            assert "API key:" not in terminal.text() and not credential.exists(), "busy model selection solicited a key"
            terminal.send("\x15")
            release.set()
            terminal.wait(lambda: b"state=done" in terminal.output)
            before = len(requests)
            # Give the cycle refusal its own held operation: a repeated status
            # from the preceding /model refusal cannot establish input readiness.
            release.clear()
            terminal.output.clear()
            terminal.send("WAIT_MODEL_CYCLE\r")
            terminal.wait(lambda: len(requests) == before + 1)
            terminal.output.clear()
            terminal.send("\x10")
            terminal.wait(lambda: "This action is available after the operation" in terminal.text())
            assert len(requests) == before + 1, "busy model cycling admitted a request"
            release.set()
            terminal.wait(lambda: b"state=done" in terminal.output)
            before = len(requests)
            # All native routes lack credentials here. Cycle the three keyless
            # loopback routes, exercising wrap, direction, and the real CSI-u key.
            terminal.output.clear()
            terminal.send("CYCLE_🦀\x01\x10")
            terminal.wait_ready(lambda: "Selected cycle-first/first-model" in terminal.text())
            terminal.output.clear()
            terminal.send(b"\x1b[112;6u")
            terminal.wait_ready(lambda: "Selected smoke/smoke-model" in terminal.text())
            terminal.output.clear()
            terminal.send(b"\x1b[112;6u")
            terminal.wait_ready(lambda: "Selected login-only/model" in terminal.text())
            assert len(requests) == before, "model cycling issued a provider request"
            terminal.output.clear()
            terminal.send("PREFIX_\r")
            terminal.wait(lambda: len(requests) == before + 1)
            assert user_text(requests[-1]) == "PREFIX_CYCLE_🦀", requests[-1]
            assert requests[-1]["model"] == "model", requests[-1]
            terminal.wait(lambda: b"state=done" in terminal.output)
            terminal.output.clear()
            terminal.send("\x10")
            terminal.wait_ready(lambda: "Selected smoke/smoke-model" in terminal.text())
            before = len(requests)
            terminal.send("/settings\r")
            terminal.wait(lambda: "Settings ·" in terminal.text() and "Space changes settings" in terminal.text())
            terminal.send(" ")
            terminal.wait(lambda: "Tool output: expanded" in terminal.text())
            terminal.send("Thinking")
            terminal.paint()
            terminal.send("\r")
            terminal.wait(lambda: "Thinking: Shown" in terminal.text())
            terminal.send("\x1b")
            terminal.paint()
            terminal.output.clear()
            terminal.send("/thinking\r")
            terminal.wait_ready(lambda: "Generation effort ·" in terminal.text())
            terminal.send("high")
            terminal.paint()
            terminal.send("\r")
            terminal.wait_ready(lambda: "custom · smoke/smoke-model · reasoning high · /help" in terminal.text())
            for effort in ("default", "off", "low", "medium", "high"):
                terminal.output.clear()
                terminal.send(b"\x1b[Z")  # Shift-Tab cycles the supported effort and wraps.
                terminal.wait_ready(lambda: f"custom · smoke/smoke-model · reasoning {effort} · /help" in terminal.text())
            assert len(requests) == before, "reasoning cycling issued a provider request"
            # Cycling to a ready route adjusts the unsupported effort without
            # skipping that route or sending a prompt.
            models = home / "models.json"
            configured = models.read_bytes()
            changed = json.loads(configured)
            changed["custom"][0]["wire"] = "llama-cpp-no-thinking"
            models.write_text(json.dumps(changed))
            try:
                terminal.output.clear()
                terminal.send("\x10")
                terminal.wait_ready(lambda: "Selected cycle-first/first-model" in terminal.text()
                                    and "Generation effort adjusted to off" in terminal.text())
                assert len(requests) == before, "model cycling issued a provider request"
                terminal.output.clear()
                terminal.send("CYCLE_ADJUSTED\r")
                terminal.wait(lambda: len(requests) == before + 1)
                request = requests[-1]
                assert user_text(request) == "CYCLE_ADJUSTED" and request["model"] == "first-model", request
                assert request["chat_template_kwargs"] == {"enable_thinking": False}, request
                terminal.wait_ready(lambda: "DONE_CYCLE_ADJUSTED" in terminal.text())
                before = len(requests)
            finally:
                models.write_bytes(configured)
            terminal.output.clear()
            terminal.send(b"\x1b[112;6u")
            terminal.wait_ready(lambda: "Selected smoke/smoke-model" in terminal.text())
            terminal.send("/thinking high\r")
            terminal.wait_ready(lambda: "custom · smoke/smoke-model · reasoning high · /help" in terminal.text())
            # Saved ordered preferences change the rotation, not the active
            # binding, reasoning, default or unsent editor. Missing-key and bad
            # scopes must never broaden back to all locally ready routes.
            scoped = json.loads(configured)
            scoped["scope"] = ["smoke/smoke-model", "login-only/model"]
            models.write_text(json.dumps(scoped))
            try:
                terminal.output.clear()
                terminal.send("SCOPED_🦀\x01\x10")
                terminal.wait_ready(lambda: "Selected login-only/model" in terminal.text())
                terminal.output.clear()
                terminal.send(b"\x1b[112;6u")
                terminal.wait_ready(lambda: "Selected smoke/smoke-model" in terminal.text())
                scoped["scope"] = ["openai/gpt-5.4-mini"]
                models.write_text(json.dumps(scoped))
                terminal.output.clear()
                terminal.send("\x10")
                terminal.wait(lambda: "No other locally ready model" in terminal.text())
                assert "API key:" not in terminal.text(), "unavailable scope solicited a credential"
                scoped["scope"] = ["missing-model*"]
                models.write_text(json.dumps(scoped))
                terminal.output.clear()
                terminal.send("\x10")
                terminal.wait(lambda: 'scope pattern "missing-model*"' in terminal.text())
                assert len(requests) == before, "scope selection issued a provider request"
                terminal.output.clear()
                terminal.send("PREFIX_\r")
                terminal.wait(lambda: len(requests) == before + 1)
                assert user_text(requests[-1]) == "PREFIX_SCOPED_🦀", requests[-1]
                assert requests[-1]["model"] == "smoke-model" and requests[-1]["reasoning_effort"] == "high"
                terminal.wait(lambda: b"state=done" in terminal.output)
                before = len(requests)
            finally:
                models.write_bytes(configured)
            terminal.send("/login\r")
            terminal.wait_ready(lambda: "Log in ·" in terminal.text())
            terminal.send("login-only")
            terminal.paint()
            terminal.send("\r")
            terminal.wait(lambda: "login-only API key:" in terminal.text())
            assert not termios.tcgetattr(terminal.master)[3] & termios.ECHO
            terminal.send("DISPOSABLE_LOGIN_KEY\r")
            terminal.wait_ready(lambda: "Saved login-only API key" in terminal.text())
            saved_key = credential.with_name("login-only.key")
            assert saved_key.exists()
            terminal.send("/logout\r")
            terminal.wait_ready(lambda: "login-only API key" in painted_text(terminal.lifecycle_output)
                                and "Log out ·" in painted_text(terminal.lifecycle_output))
            terminal.send(b"\x1b")
            terminal.wait_ready(lambda: "Log out ·" not in painted_text(terminal.lifecycle_output))
            assert saved_key.exists(), "dismissing logout removed a key"
            terminal.send("/logout\r")
            terminal.wait_ready(lambda: "Log out · 1 match(es)" in painted_text(terminal.lifecycle_output))
            terminal.send("\r")
            terminal.wait_ready(lambda: "Removed saved login-only credential" in terminal.text())
            assert not saved_key.exists()
            assert not (home / "chatgpt").exists()
            terminal.output.clear()
            terminal.send("/model openai/gpt-5.4-mini\r")
            terminal.wait(lambda: "openai API key:" in terminal.text())
            terminal.send("\x03")
            terminal.wait(lambda: "read login credential" in terminal.text())
            assert not credential.exists(), "cancelled model auth saved a key"
            terminal.wait_ready(lambda: "custom · smoke/smoke-model · reasoning high · /help" in terminal.text())
            terminal.send("\x15")
            terminal.paint()
            terminal.output.clear()
            # The shortcut must retain the literal and cursor. Native route
            # selection is local; return to loopback before any model request.
            terminal.send("DRAFT_🦀\x01\x0c")
            terminal.wait(lambda: "Choose model" in terminal.text())
            terminal.send("openai/gpt-5.4-mini")
            terminal.paint()
            terminal.send("\r")
            terminal.wait(lambda: "openai API key:" in terminal.text())
            terminal.send("DISPOSABLE_MODEL_KEY\rSECRET_TAIL_SHOULD_NOT_SUBMIT\r")
            terminal.wait_ready(lambda: "API key · openai/gpt-5.4-mini · reasoning high · /help" in terminal.text())
            assert credential.read_text() == "DISPOSABLE_MODEL_KEY"
            assert credential.stat().st_mode & 0o777 == 0o600
            assert len(requests) == before, "configuration or secret typeahead admitted input"
            assert "DISPOSABLE_" not in terminal.text(), "credential was echoed"
            terminal.output.clear()
            terminal.send("\x0c")
            terminal.wait(lambda: "Choose model" in terminal.text())
            terminal.send("smoke/smoke-model")
            terminal.paint()
            terminal.send(b"\x1b[13;1:2u")
            terminal.paint()
            assert len(requests) == before
            # A fresh press must still choose, not submit the buried draft.
            terminal.output.clear()
            terminal.send("\r")
            terminal.wait_ready(lambda: "custom · smoke/smoke-model · reasoning high · /help" in terminal.text())
            terminal.send(b"\x1b[13;1:2u\x1b[13;3:2u\x1b[13;1:2u")
            terminal.paint()
            assert len(requests) == before, "held picker key admitted the retained draft"
            terminal.output.clear()
            terminal.send("PREFIX_\r")
            terminal.wait(lambda: len(requests) == before + 1)
            assert user_text(requests[-1]) == "PREFIX_DRAFT_🦀", requests[-1]
            assert requests[-1]["model"] == "smoke-model" and requests[-1]["reasoning_effort"] == "high"
            terminal.wait(lambda: b"state=done" in terminal.output)
            terminal.finish()
        finally:
            release.set()
            terminal.close()
        assert (home / "models.json").read_bytes() == defaults, "configuration changed global defaults"
        assert not unexpected_connections, "configuration dispatched a native provider request: " + repr(unexpected_connections)
        print(f"Configuration {mode}: model cycling/wrap/preflight/scope, live settings, effort, API-key provider, model auth/cancel, secret quarantine and draft: OK", flush=True)


def exercise_transcript_selection(work, base_env, endpoint):
    import base64

    def copied(terminal):
        return [base64.b64decode(match).decode() for match in
                re.findall(rb"\x1b\]52;c;([A-Za-z0-9+/=]+)\x07", terminal.lifecycle_output)]

    def location(terminal, needle):
        output = terminal.lifecycle_output
        updates = list(re.finditer(rb"\x1b\[([0-9]+);1H\x1b\[2K", output))
        for index in range(len(updates) - 1, -1, -1):
            row = updates[index]
            end = updates[index + 1].start() if index + 1 < len(updates) else len(output)
            text = CSI.sub(b"", output[row.end():end]).decode("utf-8", "replace")
            if needle in text:
                return int(row[1]), text.index(needle) + len(needle) + 1
        return None

    def mouse(button, col, row, release=False):
        return f"\x1b[<{button};{col};{row}{'m' if release else 'M'}".encode()

    for mode in ("fullscreen", "inline"):
        cwd = work / f"selection-{mode}"
        cwd.mkdir()
        env = dict(base_env, ION_HOME=str(cwd / "ion"), SSH_CONNECTION="fixture")
        subprocess.run([binary, "use", "copy", "fixture", "--endpoint", endpoint, "--wire", "chat-completions"],
                       env=env, capture_output=True, check=True)
        (cwd / "fixture.txt").write_text("COPY_READ_EVIDENCE\n")
        database = cwd / "conversation.sqlite"
        args = ["--session", database, "--tui-mode", mode, "chat"]
        terminal = Terminal(cwd, env, mode, args)
        before = len(requests)

        def copy_reply(terminal, expected):
            previous = len(copied(terminal))
            terminal.send("/copy\r")
            terminal.wait(lambda: len(copied(terminal)) == previous + 1)
            assert copied(terminal)[-1] == expected, (mode, copied(terminal))

        def inspect():
            return json.loads(subprocess.run([binary, "--session", database, "inspect"],
                                             cwd=cwd, env=env, check=True, capture_output=True).stdout)

        try:
            terminal.wait_ready(lambda: "copy/fixture" in terminal.text())
            terminal.send("COPY界🙂e\u0301END\r")
            terminal.wait_ready(lambda: "DONE_COPY界🙂e\u0301END" in terminal.text())
            terminal.paint()
            if mode == "fullscreen":
                found = location(terminal, "DONE_COPY")
                assert found, terminal.text()
                row, wide = found
                terminal.send(mouse(0, wide, row) + mouse(0, wide, row, release=True))
                terminal.paint()
                assert not copied(terminal), "a stationary click copied"
                # Start on the second cell of the CJK glyph, end on a
                # combining grapheme after a two-cell emoji.
                terminal.send(mouse(0, wide + 1, row) + mouse(32, wide + 4, row)
                              + mouse(3, wide + 4, row, release=True))
                terminal.wait(lambda: len(copied(terminal)) == 1)
                assert copied(terminal) == ["界🙂e\u0301"], copied(terminal)
                terminal.send(b"\x18")
                terminal.wait(lambda: len(copied(terminal)) == 2)
                assert copied(terminal)[-1] == "界🙂e\u0301", copied(terminal)
                terminal.resize(30, 90)
            else:
                assert b"\x1b[?1002h" not in terminal.lifecycle_output
                terminal.send(mouse(0, 2, 2) + mouse(32, 9, 2) + mouse(0, 9, 2, release=True))
                terminal.paint()
                assert not copied(terminal), "inline chat intercepted selection"
            previous = len(copied(terminal))
            terminal.send(b"\x18")
            terminal.wait(lambda: len(copied(terminal)) == previous + 1)
            assert copied(terminal)[-1] == "DONE_COPY界🙂e\u0301END", copied(terminal)
            assert len(requests) == before + 1, "copy submitted input"

            terminal.send("COPY_FAILED\r")
            terminal.wait(lambda: "Turn 2 failed" in terminal.text() and b"state=error:app=ion" in terminal.output)
            copy_reply(terminal, "Recorded before the read.")
            terminal.finish()
        finally:
            terminal.close()
        view = inspect()
        assert len(requests) == before + 3 and "COPY_READ_EVIDENCE" in user_text(requests[-1]), requests[before:]
        assert view["entries"][-1]["data"]["reason"] == {"failed": "provider: InvalidRequest"}, view
        terminal = Terminal(cwd, env, mode, args)
        try:
            terminal.wait_ready(lambda: "Recorded before the read." in terminal.text())
            copy_reply(terminal, "Recorded before the read.")
            terminal.finish()
        finally:
            terminal.close()
        assert inspect() == view and len(requests) == before + 3, "copy or reopen changed history or contacted the model"
    print("Transcript copy: fullscreen selection and resize fence, inline native selection, latest reply after failure and reopen: OK", flush=True)


def exercise_resume(work, base_env, endpoint):
    def selected(terminal, current=False):
        # The query also starts with ›; only a rendered Session ID is a result.
        marker = r"\[current\] " if current else ""
        return re.search(r"› " + marker + r"[0-9a-f]{8}-[0-9a-f]{3}  BETA_NAMED  RESUME_BETA", terminal.text())

    for mode in ("inline", "fullscreen"):
        sandbox = work / (mode + "-resume")
        sandbox.mkdir()
        a, b, empty = [sandbox / name for name in ("alpha", "beta", "empty")]
        for cwd in (a, b, empty):
            cwd.mkdir()
        home = sandbox / "ion"
        home.mkdir()
        env = dict(base_env, HOME=str(sandbox / "home"), ION_HOME=str(home),
                   XDG_CONFIG_HOME=str(sandbox / "config"), XDG_STATE_HOME=str(sandbox / "state"),
                   HTTPS_PROXY=endpoint, HTTP_PROXY=endpoint, ALL_PROXY=endpoint,
                   NO_PROXY="127.0.0.1,localhost")
        marker = sandbox / "mcp-started"
        mcp = home / "mcp.json"
        mcp.write_text(json.dumps({"servers": {"must-not-start": {
            "command": sys.executable,
            "args": ["-c", f"from pathlib import Path; Path({str(marker)!r}).touch()"],
        }}}))
        before_requests = len(requests)
        terminal = Terminal(empty, env, mode, ["-r", "--tui-mode", mode, "NEVER_SUBMIT_CANCELLED_SELECTION"])
        try:
            terminal.wait(lambda: "No saved Sessions for this working directory" in terminal.text())
            terminal.send(b"\t")
            terminal.wait(lambda: "No saved coding Sessions" in terminal.text())
            terminal.send(b"\x1b")
            terminal.wait_exit()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
            assert not list(home.rglob("*.sqlite")) and not (home / "models.json").exists()
            assert not marker.exists() and len(requests) == before_requests
        finally:
            terminal.close()
        for signum in (signal.SIGTERM, signal.SIGHUP):
            terminal = Terminal(empty, env, mode, ["--resume", "--tui-mode", mode])
            try:
                terminal.wait(lambda: "No saved Sessions for this working directory" in terminal.text())
                os.kill(terminal.child.pid, signum)
                terminal.wait_exit(1)
                assert termios.tcgetattr(terminal.master) == terminal.original_modes
                assert not list(home.rglob("*.sqlite")) and not (home / "models.json").exists()
                assert not marker.exists() and len(requests) == before_requests
            finally:
                terminal.close()
        mcp.unlink()
        subprocess.run([binary, "use", "resume-saved", "saved-model", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, capture_output=True, check=True)
        for cwd, prompt in ((a, "RESUME_ALPHA"), (b, "RESUME_BETA")):
            subprocess.run([binary, "--cwd", cwd, "-p", prompt], env=env, capture_output=True, check=True)
        (b / "fixture.txt").write_text("PRIVATE_RESUME_TOOL_BYTES\n")
        for prompt in ("RESUME_MIDDLE_PROMPT", "RESUME_BETA_LATEST"):
            subprocess.run([binary, "--cwd", b, "-c", "-p", prompt], env=env, capture_output=True, check=True)
        paths = set(home.rglob("*.sqlite"))
        assert len(paths) == 2
        # Passive inspection with a startup browser has no coding owner, but it
        # still owns the terminal and must join discovery before returning it.
        snapshots = {path: path.read_bytes() for path in paths}
        defaults = (home / "models.json").read_bytes()
        browse_requests = len(requests)
        for signum in (signal.SIGTERM, signal.SIGHUP):
            terminal = Terminal(a, env, mode, ["--resume", "inspect"])
            try:
                terminal.wait(lambda: "1 match(es)" in terminal.text())
                os.kill(terminal.child.pid, signum)
                terminal.wait_exit(1)
                assert termios.tcgetattr(terminal.master) == terminal.original_modes
            finally:
                terminal.close()
            assert {path: path.read_bytes() for path in home.rglob("*.sqlite")} == snapshots
            assert (home / "models.json").read_bytes() == defaults
            assert len(requests) == browse_requests
        by_cwd = {}
        for path in paths:
            with closing(sqlite3.connect(path)) as connection:
                header = json.loads(connection.execute("SELECT header FROM session WHERE id=1").fetchone()[0])
            by_cwd[Path(header["cwd"]).resolve()] = path
        # Give one Session a real name through the existing user entry point.
        terminal = Terminal(b, env, mode, ["--session", by_cwd[b.resolve()], "--tui-mode", mode, "chat"])
        try:
            terminal.wait_ready(lambda: "resume-saved/saved-model" in terminal.text())
            terminal.send("/name BETA_NAMED\r")
            terminal.wait_ready(lambda: "Session renamed" in terminal.text())
            browse_requests = len(requests)
            terminal.send("/resume\r")
            terminal.wait(lambda: "1 match(es)" in terminal.text())
            query = '"BETA_NAMED" "RESUME_BETA"'
            terminal.send(query)
            terminal.wait(lambda: query in terminal.text() and selected(terminal, current=True))
            terminal.output.clear()
            terminal.send(b"\x0e")
            # Incremental publication need not repaint the unchanged result row.
            terminal.wait(lambda: "named only · 1 match(es)" in terminal.text())
            assert len(requests) == browse_requests
            terminal.send(b"\x1b")
            terminal.paint()
            terminal.finish()
        finally:
            terminal.close()
        with closing(sqlite3.connect(by_cwd[b.resolve()])) as connection:
            beta_header = json.loads(connection.execute("SELECT header FROM session WHERE id=1").fetchone()[0])
            assert beta_header["name"] == "BETA_NAMED"
        subprocess.run([binary, "use", "resume-default", "default-model", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, capture_output=True, check=True)
        defaults = (home / "models.json").read_bytes()
        before_requests = len(requests)

        # Live /resume uses the same name filter and honors a remapped shortcut.
        # Its empty named result remains reversible without changing saved facts.
        snapshots = {path: path.read_bytes() for path in paths}
        keymap = home / "keybindings.json"
        keymap.write_text(json.dumps({"app.session.toggleNamedFilter": "alt+n"}))
        terminal = Terminal(a, env, mode, ["--session", by_cwd[a.resolve()], "--tui-mode", mode, "chat"])
        try:
            terminal.wait_ready(lambda: "resume-saved/saved-model" in terminal.text())
            terminal.send("/resume\r")
            terminal.wait(lambda: "1 match(es)" in terminal.text())
            terminal.output.clear()
            terminal.send(b"\x0e")  # disabled default Ctrl-N must not filter
            terminal.paint()
            assert "named only · 0 match(es)" not in terminal.text()
            terminal.send(b"\x1bn")
            terminal.wait(lambda: "named only · 0 match(es)" in terminal.text())
            terminal.output.clear()
            terminal.send(b"\x1bn")
            terminal.wait(lambda: "1 match(es)" in terminal.text())
            terminal.send(b"\x1b")
            terminal.paint()
            terminal.finish()
        finally:
            terminal.close()
            keymap.unlink()
        assert {path: path.read_bytes() for path in paths} == snapshots, "filtering changed Session facts"
        assert len(requests) == before_requests and (home / "models.json").read_bytes() == defaults

        # An already-running terminal switches workspaces, not only its
        # history. The remapped resume action leaves an edited draft in custody.
        with closing(sqlite3.connect(by_cwd[a.resolve()])) as connection:
            alpha_id = json.loads(connection.execute("SELECT header FROM session WHERE id=1").fetchone()[0])["id"]
        # A filesystem-only change must not make Alpha newer than Beta.
        alpha_path = by_cwd[a.resolve()]
        os.utime(alpha_path, ns=(alpha_path.stat().st_atime_ns, time.time_ns() + 60_000_000_000))
        keymap.write_text(json.dumps({"app.session.resume": "alt+r"}))
        terminal = Terminal(a, env, mode, ["--session", alpha_path, "--tui-mode", mode, "chat"])
        try:
            terminal.wait_ready(lambda: "resume-saved/saved-model" in terminal.text())
            terminal.send("PARKED_RESUME_ALPHA")
            terminal.send(b"\x1br")
            terminal.wait(lambda: "Resume session" in terminal.text())
            terminal.output.clear()
            terminal.send(b"\t")
            # Passively opening older Alpha must not move it ahead of Beta.
            terminal.wait(lambda: "2 match(es)" in terminal.text() and selected(terminal))
            terminal.output.clear()
            terminal.send("PRIVATE_RESUME_TOOL_BYTES")
            terminal.wait(lambda: "PRIVATE_RESUME_TOOL_BYTES" in terminal.text() and "0 match(es)" in terminal.text())
            terminal.output.clear()
            query = 'RESUME_MIDDLE_PROMPT "violet ledger"'
            terminal.send("\x15" + query)
            terminal.wait(lambda: query in terminal.text() and selected(terminal))
            terminal.output.clear()
            terminal.send(b"\r")
            terminal.wait_ready(lambda: "Session resumed" in terminal.text())
            terminal.output.clear()
            terminal.send(f"/resume {alpha_id}\r")
            terminal.wait_ready(lambda: "Session resumed" in terminal.text() and "PARKED_RESUME_ALPHA" in terminal.text())
            terminal.send(b"\x03")
            terminal.wait(lambda: "Draft cleared" in terminal.text())
            terminal.finish()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()
            keymap.unlink()
        assert {path: path.read_bytes() for path in paths} == snapshots, "live resume changed Session facts"
        assert len(requests) == before_requests and (home / "models.json").read_bytes() == defaults

        # Preserve a filtered query AND named-only mode across scope changes;
        # browsing/cancel never opens a Session or picks a model.
        terminal = Terminal(a, env, mode, ["-r", "--tui-mode", mode])
        try:
            terminal.wait(lambda: "RESUME_ALPHA" in terminal.text())
            terminal.send(b"\x0e")
            terminal.wait(lambda: "named only · 0 match(es)" in terminal.text())
            # Full identity suffix is not in the short painted row. Separate
            # terms also match the name and captured folder independently.
            terminal.send(f'{beta_header["id"][-12:]} "BETA_NAMED" beta')
            terminal.paint()
            terminal.output.clear()
            terminal.send(b"\t")
            terminal.wait(lambda: selected(terminal))
            # A validated row can paint before the scan has its final count.
            terminal.wait(lambda: "named only · 1 match(es)" in terminal.text())
            terminal.send(b"\x03")  # Startup chooser dismissal is not guarded.
            terminal.wait_exit()
            assert {path: path.read_bytes() for path in paths} == snapshots
            assert set(home.rglob("*.sqlite")) == paths
            assert (home / "models.json").read_bytes() == defaults
            assert len(requests) == before_requests
        finally:
            terminal.close()

        # Implicit launch cwd can change through an explicit All-folders choice.
        # Stored model and history win over the global default; selection itself
        # does not submit input. Both the picker and chat use the controlling TTY.
        terminal = Terminal(a, env, mode, ["--resume", "--tui-mode", mode], redirected_stdin=True)
        try:
            terminal.wait(lambda: "RESUME_ALPHA" in terminal.text())
            terminal.send('"Violet Ledger"\t')
            terminal.wait(lambda: selected(terminal))
            terminal.paint()
            terminal.output.clear()
            terminal.send(b"\r")
            terminal.wait_ready(lambda: "resume-saved/saved-model" in terminal.text())
            assert {path: path.read_bytes() for path in paths} == snapshots, "startup resume changed Session facts"
            assert "default-model" not in terminal.text()
            assert len(requests) == before_requests
            terminal.send("RESUME_CHECK_BETA\r")
            terminal.wait(lambda: "DONE_RESUME_CHECK_BETA" in terminal.text())
            terminal.wait(lambda: b"\x1b]7501;state=done:app=ion\x1b\\" in terminal.output)
            terminal.finish()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()
        assert len(requests) == before_requests + 1
        body = requests[-1]
        assert body["model"] == "saved-model" and user_text(body) == "RESUME_CHECK_BETA"
        assert "RESUME_BETA" in json.dumps(body) and "RESUME_ALPHA" not in json.dumps(body)
        views = [json.loads(subprocess.run([binary, "--session", path, "inspect"], env=env,
                                          capture_output=True, check=True).stdout) for path in paths]
        target, = [view for view in views if view["cwd"] == str(b.resolve())]
        assert sum(entry["kind"] == "turn_ended" for entry in target["entries"]) == 4
        assert "PRIVATE_RESUME_TOOL_BYTES" in json.dumps(target["entries"]), "missing retained read evidence"
        assert set(home.rglob("*.sqlite")) == paths
        assert (home / "models.json").read_bytes() == defaults

        # An explicit directory is still a fence, not permission to adopt another
        # workspace. Read-only browsing needs neither the route nor credentials.
        terminal = Terminal(a, env, mode, ["--cwd", a, "--resume", "inspect"])
        try:
            terminal.wait(lambda: "RESUME_ALPHA" in terminal.text())
            terminal.send("RESUME_BETA\t")
            terminal.wait(lambda: selected(terminal))
            terminal.paint()
            terminal.output.clear()
            terminal.send(b"\r")
            end = time.monotonic() + 10
            while terminal.child.poll() is None:
                assert time.monotonic() < end, terminal.text()
                terminal.pump()
            terminal.paint()
            assert terminal.child.returncode == 1 and "--cwd does not match" in terminal.text()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()
        for args in (["--resume", "-p", "NEVER_SEND"], ["rpc", "--resume"]):
            result = subprocess.run([binary, *args], cwd=a, env=env, capture_output=True)
            assert result.returncode != 0 and not result.stdout
        assert len(requests) == before_requests + 1
        assert set(home.rglob("*.sqlite")) == paths

        # Persist a native model choice with a disposable environment credential,
        # but never call that provider. Reopening is passive; explicit model
        # repair, including cancelled key entry, stays Session-local.
        target_path, = [path for path in paths if json.loads(subprocess.run(
            [binary, "--session", path, "inspect"], env=env, capture_output=True,
            check=True).stdout)["cwd"] == str(b.resolve())]
        keyed_env = dict(env, OPENAI_API_KEY="DISPOSABLE_NOT_SENT")
        terminal = Terminal(b, keyed_env, mode, ["--session", target_path, "--tui-mode", mode])
        try:
            terminal.wait_ready(lambda: "resume-saved/saved-model" in terminal.text())
            terminal.send("/model openai/gpt-5.4-mini\r")
            terminal.wait_ready(lambda: "Selected openai/gpt-5.4-mini" in terminal.text())
            terminal.finish()
        finally:
            terminal.close()
        terminal = Terminal(b, env, mode, ["--resume", "--tui-mode", mode])
        try:
            terminal.wait(lambda: selected(terminal))
            terminal.send(b"\r")
            terminal.wait_ready(lambda: "openai/gpt-5.4-mini" in painted_text(terminal.lifecycle_output)
                                and "reasoning default" in painted_text(terminal.lifecycle_output)
                                and "prompts blocked" not in painted_text(terminal.lifecycle_output))
            assert "API key:" not in terminal.text(), "Session browsing solicited a credential"
            terminal.send("/model openai/gpt-5.4-mini\r")
            terminal.wait(lambda: "openai API key:" in terminal.text())
            terminal.send(b"\x03")
            terminal.wait_ready(lambda: "read login credential" in terminal.text())
            terminal.send(b"\x03\x03/model resume-saved/saved-model\r")
            terminal.wait_ready(lambda: "Selected resume-saved/saved-model" in terminal.text())
            terminal.finish()
        finally:
            terminal.close()
        assert (home / "models.json").read_bytes() == defaults, "resumed model repair rewrote the global default"
        assert not (home / "credentials/openai.key").exists()
        mcp.write_text(json.dumps({"servers": {"must-not-start": {
            "command": sys.executable,
            "args": ["-c", f"from pathlib import Path; Path({str(marker)!r}).touch()"],
        }}}))
        terminal = Terminal(b, env, mode, ["inspect", "--resume"], redirected_stdin=True)
        try:
            terminal.wait(lambda: selected(terminal))
            terminal.output.clear()
            terminal.send(b"\r")
            terminal.wait_exit()
            terminal.paint()
            assert '"last_model"' in terminal.text() and '"gpt-5.4-mini"' in terminal.text()
            assert "API key:" not in terminal.text() and not marker.exists()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()
        mcp.unlink()

        # A discovery snapshot is not permission to open a replacement, or
        # create a new file if the saved one disappears during selection/setup.
        for stage, cwd, prompt in (
            ("replacement", a, "RESUME_ALPHA"),
            ("selection", a, "RESUME_ALPHA"),
            ("key setup", b, "RESUME_BETA"),
        ):
            path, = [path for path in paths if json.loads(subprocess.run(
                [binary, "--session", path, "inspect"], env=env, capture_output=True,
                check=True).stdout)["cwd"] == str(cwd.resolve())]
            backup = path.with_suffix(".held")
            args = ["--resume", "--tui-mode", mode]
            if stage == "key setup":
                # An explicit different model still requires startup access.
                args += ["--provider", "openai", "--model", "gpt-5.4"]
            terminal = Terminal(cwd, env, mode, args)
            try:
                terminal.wait(lambda: re.search(r"› [0-9a-f]{8}-[0-9a-f]{3}  " + ("BETA_NAMED  " if prompt == "RESUME_BETA" else "") + prompt, terminal.text()))
                if stage == "key setup":
                    terminal.send(b"\r")
                    terminal.wait(lambda: "openai API key:" in terminal.text())
                path.rename(backup)
                if stage == "replacement":
                    # Same workspace and history, different logical identity.
                    # Only the retained picker ID can distinguish the copy.
                    with closing(sqlite3.connect(f"file:{backup}?mode=ro", uri=True)) as source, closing(sqlite3.connect(path)) as replacement:
                        source.backup(replacement)
                        header = json.loads(replacement.execute("SELECT header FROM session").fetchone()[0])
                        header["id"] = "11111111-1111-4111-8111-111111111111"
                        replacement.execute("UPDATE session SET header=?", (json.dumps(header).encode(),))
                        replacement.commit()
                terminal.output.clear()
                if stage != "key setup":
                    terminal.send(b"\r")
                else:
                    terminal.send(b"\x03")
                    terminal.wait(lambda: "choose a provider or model to retry" in terminal.text())
                    terminal.send("resume-saved/saved-model")
                    terminal.paint()
                    terminal.output.clear()
                    terminal.send(b"\r")
                end = time.monotonic() + 10
                while terminal.child.poll() is None:
                    if stage != "replacement":
                        assert not path.exists(), f"missing saved Session was recreated during {stage}"
                    assert time.monotonic() < end, terminal.text()
                    terminal.pump()
                terminal.paint()
                if stage == "replacement":
                    assert "saved Session changed since it was selected" in terminal.text(), terminal.text()
                else:
                    assert not path.exists(), f"missing saved Session was recreated during {stage}"
                assert terminal.child.wait(timeout=5) == 1
                assert termios.tcgetattr(terminal.master) == terminal.original_modes
            finally:
                terminal.close()
                if backup.exists():
                    for leftover in (path, Path(str(path) + "-wal"), Path(str(path) + "-shm")):
                        leftover.unlink(missing_ok=True)
                    backup.rename(path)
        assert (home / "models.json").read_bytes() == defaults
        assert len(requests) == before_requests + 1 and not unexpected_connections
        requests.clear()
        print(f"Resume {mode}: recent order, conversation search, passive workspace switch, parked draft, model/cwd fences and terminal restoration: OK", flush=True)


def choose_startup_api_model(terminal):
    terminal.wait_ready(lambda: "Connect a model provider" in terminal.text())
    first_frame = terminal.text()
    assert "Ion v" in first_frame and "ChatGPT plan" in first_frame, first_frame
    assert "no key" not in first_frame and "openai/" not in first_frame, first_frame
    terminal.send("openai")
    terminal.paint()
    terminal.send(b"\r")
    terminal.wait_ready(lambda: "Choose default model" in painted_text(terminal.lifecycle_output))
    frame = painted_text(terminal.lifecycle_output)
    assert "openai/gpt-5.4-mini" in frame and "no key" in frame, frame
    assert "anthropic/" not in frame and "deepseek/" not in frame, frame
    terminal.send("openai/gpt-5.4-mini")
    terminal.paint()


def exercise_onboarding(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        cwd = work / (mode + "-onboarding")
        cwd.mkdir()
        home = cwd / "ion"
        env = dict(base_env, HOME=str(cwd / "home"), ION_HOME=str(home),
                   XDG_CONFIG_HOME=str(cwd / "config"), XDG_STATE_HOME=str(cwd / "state"),
                   HTTPS_PROXY=endpoint, HTTP_PROXY=endpoint, ALL_PROXY=endpoint,
                   NO_PROXY="127.0.0.1,localhost")
        home.mkdir()
        marker = cwd / "mcp-started"
        mcp = home / "mcp.json"
        mcp.write_text(json.dumps({"servers": {"must-not-start": {
            "command": sys.executable,
            "args": ["-c", f"from pathlib import Path; Path({str(marker)!r}).touch()"],
        }}}))
        # TERM/HUP during first-use selection or masked entry must release the
        # caller's TTY without admitting pending prompts, MCP or a saved default.
        for stage in ("geometry", "model", "secret", "login"):
            for signum in (signal.SIGTERM, signal.SIGHUP):
                args = ["login", "startup-only"] if stage == "login" else ["--tui-mode", mode, "NEVER_ADMIT_TERMINATED_SETUP"]
                terminal = Terminal(cwd, env, mode, args, reply_cursor=stage != "geometry")
                try:
                    if stage == "geometry":
                        terminal.wait(lambda: b"\x1b[6n" in terminal.output)
                    elif stage == "login":
                        terminal.wait(lambda: "startup-only API key:" in terminal.text())
                        terminal.send("SIGNAL_SECRET_DISPOSABLE")
                    else:
                        terminal.wait(lambda: "Connect a model provider" in terminal.text())
                        if stage == "secret":
                            choose_startup_api_model(terminal)
                            terminal.send(b"\r")
                            terminal.wait(lambda: "openai API key:" in terminal.text())
                            terminal.send("SIGNAL_SECRET_DISPOSABLE")
                    os.kill(terminal.child.pid, signum)
                    terminal.wait_exit(1)
                    assert termios.tcgetattr(terminal.master) == terminal.original_modes
                    assert "SIGNAL_SECRET_DISPOSABLE" not in terminal.text()
                    assert not list(home.rglob("*.sqlite")) and not (home / "models.json").exists()
                    assert not list((home / "credentials").glob("*.key"))
                    assert not marker.exists() and not requests and not unexpected_connections
                finally:
                    terminal.close()
        # No credentials, model calls or Session are needed to reach setup.
        result = subprocess.run([binary, "-p", "NEVER_SEND"], env=env, capture_output=True)
        assert result.returncode == 1 and b"no model selected" in result.stderr
        terminal = Terminal(cwd, env, mode, ["--tui-mode", mode, "NEVER_SUBMIT_CANCELLED_SETUP"])
        try:
            choose_startup_api_model(terminal)
            assert not list(home.rglob("*.sqlite")), "setup allocated a Session"
            terminal.send(b"\rPRE_READ_DISPOSABLE\r")
            terminal.wait(lambda: "openai API key:" in terminal.text())
            assert not termios.tcgetattr(terminal.master)[3] & (termios.ECHO | termios.ECHONL)
            terminal.send(b"CANCELLED_DISPOSABLE\x03PROMPT_DISPOSABLE\r")
            terminal.wait(lambda: "choose a provider or model to retry" in terminal.text())
            assert "DISPOSABLE" not in terminal.text(), "setup credential leaked"
            assert not list(home.rglob("*.sqlite")), "cancelled login allocated a Session"
            assert not (home / "models.json").exists(), "cancelled choice changed the default"
            assert not (home / "credentials/openai.key").exists()
            assert not marker.exists(), "cancelled setup launched MCP"
            terminal.send(b"\x03")  # Startup chooser dismissal is not guarded.
            terminal.wait_exit()
            assert termios.tcgetattr(terminal.master) == terminal.original_modes
        finally:
            terminal.close()

        mcp.unlink()
        # A disposable key is saved locally; no prompt is submitted to OpenAI.
        # Startup must not issue any model request or admit credential type-ahead.
        terminal = Terminal(cwd, env, mode)
        try:
            choose_startup_api_model(terminal)
            terminal.send(b"\r")
            terminal.wait(lambda: "openai API key:" in terminal.text())
            terminal.output.clear()
            terminal.send(b"ACTUAL_DISPOSABLE\rSUFFIX_DISPOSABLE\r")
            terminal.wait_ready(lambda: "›" in terminal.text())
            terminal.paint()
            assert "DISPOSABLE" not in terminal.text(), "secret became visible input"
            saved = json.loads((home / "models.json").read_text())
            assert saved["default"] == {"provider": "openai", "model": "gpt-5.4-mini"}
            key = home / "credentials/openai.key"
            assert key.read_bytes() == b"ACTUAL_DISPOSABLE"
            assert key.stat().st_mode & 0o777 == 0o600
            terminal.finish()
        finally:
            terminal.close()
        sessions = list(home.rglob("*.sqlite"))
        assert len(sessions) == 1
        inspection = subprocess.run([binary, "--session", sessions[0], "inspect"], env=env, capture_output=True, check=True)
        assert b"DISPOSABLE" not in inspection.stdout and b"NEVER_SEND" not in inspection.stdout
        turns = subprocess.run([binary, "--session", sessions[0], "turns"], env=env, capture_output=True, check=True)
        assert not turns.stdout.strip(), "onboarding admitted model input"

        # Invalid explicit routes must fail, not silently offer a different model.
        terminal = Terminal(cwd, env, mode, ["--provider", "missing", "--model", "unknown"])
        try:
            deadline = time.monotonic() + 5
            while terminal.child.poll() is None:
                assert time.monotonic() < deadline
                terminal.pump()
            terminal.paint()
            assert terminal.child.returncode == 1 and "Choose default model" not in terminal.text()
        finally:
            terminal.close()

        # Setup already bound this empty Session. Losing its key does not restart onboarding.
        assert json.loads(inspection.stdout)["last_model"] == {"provider": "openai", "model": "gpt-5.4-mini"}
        subprocess.run([binary, "logout", "openai"], env=env, capture_output=True, check=True)
        terminal = Terminal(cwd, env, mode, ["--session", sessions[0], "--tui-mode", mode])
        try:
            terminal.wait_ready(lambda: "openai/gpt-5.4-mini · reasoning default" in terminal.text())
            assert "openai API key:" not in terminal.text() and "Choose default model" not in terminal.text()
            terminal.finish()
        finally:
            terminal.close()
        assert subprocess.check_output([binary, "--session", sessions[0], "inspect"], env=env) == inspection.stdout
        assert not unexpected_connections, unexpected_connections
        assert not requests, "setup issued a model request"

        # Configured keyless endpoints use the same picker and admission path.
        subprocess.run([binary, "use", "local", "fixture", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, capture_output=True, check=True)
        config = json.loads((home / "models.json").read_text())
        config["default"] = None
        (home / "models.json").write_text(json.dumps(config))
        prompt = "ONBOARD_LOCAL_" + mode
        terminal = Terminal(cwd, env, mode, ["--tui-mode", mode, prompt])
        try:
            terminal.wait(lambda: "Choose default model" in terminal.text())
            frame = terminal.text()
            assert "Ion v" in frame and "local/fixture · custom · no key needed" in frame, frame
            assert "Connect a provider" in frame and "openai/" not in frame, frame
            terminal.send("local/fixture")
            terminal.paint()
            terminal.output.clear()
            terminal.send(b"\r")
            terminal.wait_ready(lambda: "›" in terminal.text())
            assert "API key:" not in terminal.text(), "keyless route requested a credential"
            terminal.wait(lambda: "DONE_" + prompt in terminal.text())
            assert len(requests) == 1 and user_text(requests[0]) == prompt, requests
            assert "DISPOSABLE" not in json.dumps(requests)
            # Answer text can precede settlement; Ctrl-C would still cancel then.
            terminal.wait(lambda: b"\x1b]7501;state=done:app=ion\x1b\\" in terminal.output)
            terminal.finish()
        finally:
            terminal.close()
        requests.clear()
        print(f"Onboarding {mode}: picker, masked key, quarantine, default, cancellation, MCP fence, reopen and keyless admission: OK", flush=True)


def exercise_history_arrows(work, base_env, endpoint):
    for mode in ("inline", "fullscreen"):
        cwd = work / (mode + "-history-arrows")
        cwd.mkdir()
        env = {**base_env, "ION_HOME": str(cwd / "ion")}
        subprocess.run([binary, "use", "local", "fixture", "--endpoint", endpoint,
                        "--wire", "chat-completions"], env=env, capture_output=True, check=True)
        terminal = Terminal(cwd, env, mode)
        try:
            terminal.wait_ready(lambda: "›" in terminal.text())
            before = len(requests)
            for prompt in ("HISTORY_OLDER", "HISTORY_NEWER\nsecond 🦀 line"):
                terminal.output.clear()
                terminal.send(f"\x1b[200~{prompt}\x1b[201~\r")
                terminal.wait_ready(lambda: "DONE_" + prompt.splitlines()[0] in terminal.text())

            terminal.output.clear()
            terminal.send("DRAFT_🦀\x1b[APREFIX_\r")
            terminal.wait(lambda: len(requests) == before + 3)
            assert user_text(requests[-1]) == "PREFIX_DRAFT_🦀", user_text(requests[-1])
            terminal.wait_ready(lambda: "DONE_PREFIX_DRAFT_🦀" in terminal.text())

            def recall(key, row):
                terminal.output.clear()
                terminal.send(key)
                terminal.wait(lambda: row in painted_text(terminal.output))

            recall(b"\x1b[A", "› PREFIX_DRAFT_🦀")
            recall(b"\x1b[A", "› HISTORY_NEWER")
            # Consecutive Up keys traverse entries, not multiline draft rows.
            recall(b"\x1b[A", "› HISTORY_OLDER")
            recall(b"\x1b[B", "› HISTORY_NEWER")
            recall(b"\x1b[B", "› PREFIX_DRAFT_🦀")
            terminal.send(b"\x1b[B")
            terminal.finish()
            assert len(requests) == before + 3, "history browsing submitted a prompt"
        finally:
            terminal.close()
        print(f"History arrows {mode}: draft boundary, directional multiline recall and no admission: OK", flush=True)


with tempfile.TemporaryDirectory(prefix="ion-input-") as temporary:
    work = Path(temporary)
    env = {name: value for name, value in os.environ.items() if name in ("PATH", "SHELL", "TMPDIR")}
    env.update(HOME=str(work / "home"), ION_HOME=str(work / "ion"), XDG_CONFIG_HOME=str(work / "config"), XDG_STATE_HOME=str(work / "state"), TERM="xterm-256color")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        exercise_onboarding(work, env, f"http://127.0.0.1:{server.server_port}/v1")
        exercise_saved_model_access(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_saved_chatgpt_without_profile(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_chatgpt_login(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_slash_input(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_history_arrows(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_editor_tty(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        subprocess.run([binary, "use", "smoke", "smoke-model", "--endpoint", f"http://127.0.0.1:{server.server_port}/v1/chat/completions", "--wire", "chat-completions"], env=env, check=True, capture_output=True)
        exercise_queue_controls(binary, work, env, requests, release)
        for mode in ("inline", "fullscreen"):
            exercise_attachment_repair(binary, work, env, mode, requests)
        exercise_recovery_sources(work, env)
        exercise_resume(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_transcript_selection(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_removed_model(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_stale_default(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_stale_reasoning(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_switch_effort(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_model_default(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_reasoning_default(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_plan_default_unavailable(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_orientation(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_new_after_deleted_default(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_scoped_models(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_configuration(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_keybindings(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_tasks(work, env)
        exercise_mcp_readiness(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_launch(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_usage(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        exercise_turn_outcomes(work, env, f"http://127.0.0.1:{server.server_port}/v1/chat/completions")
        # Display sanitation must not bypass the secret reader's input guard.
        terminal = Terminal(work, env, "inline", ["login", "unsafe\x1b[31mprovider"])
        try:
            deadline = time.monotonic() + 3
            while terminal.child.poll() is None:
                assert time.monotonic() < deadline, "control-bearing provider entered secret input"
                terminal.pump()
            terminal.paint()
            assert terminal.child.returncode == 1, terminal.text()
            assert "secret prompt contains control characters" in terminal.text(), terminal.text()
            assert "API key:" not in terminal.text(), "transformed provider label solicited a secret"
            assert not (work / "ion/credentials").exists(), "rejected prompt changed credentials"
        finally:
            terminal.close()

        # A long prompt blocks its writer before rpassword could disable echo.
        # Inspect the real kernel state at the visible prefix, not a timing race.
        terminal = Terminal(work, env, "inline", ["login", "smoke API key: " + "x" * 65536])
        try:
            terminal.wait(lambda: "smoke API key:" in terminal.text())
            assert not termios.tcgetattr(terminal.master)[3] & (termios.ECHO | termios.ECHONL), "visible secret prompt still enables echo"
        finally:
            terminal.close()

        for ending, redirected in ((b"\r", False), (b"\x03", False), (b"\x04", False), (b"\x03", True)):
            terminal = Terminal(work, env, "inline", ["login", "smoke"], redirected_tty=redirected)
            try:
                terminal.wait(lambda: "smoke API key:" in terminal.text())
                assert not termios.tcgetattr(terminal.master)[3] & (termios.ECHO | termios.ECHONL)
                terminal.send(b"CLI_DISPOSABLE" + ending if ending != b"\x04" else ending)
                deadline = time.monotonic() + 10
                while terminal.child.poll() is None:
                    assert time.monotonic() < deadline, "CLI secret entry did not settle"
                    terminal.pump()
                terminal.paint()
                assert terminal.child.returncode == (0 if ending == b"\r" else 1), terminal.text()
                assert termios.tcgetattr(terminal.master) == terminal.original_modes, "CLI secret entry did not restore terminal"
                if redirected:
                    assert termios.tcgetattr(terminal.redirected_master) == terminal.redirected_modes, "login changed an unrelated stdin TTY"
                assert "DISPOSABLE" not in terminal.text(), "CLI credential leaked"
                key_path = work / "ion/credentials/smoke.key"
                assert key_path.read_bytes() == b"CLI_DISPOSABLE", "cancel/EOF changed the saved key"
            finally:
                terminal.close()
        print("CLI secret visibility, success/cancel/EOF and termios restoration: OK", flush=True)

        for mode in ("inline", "fullscreen"):
            cwd = work / (mode + "-intake")
            cwd.mkdir()
            terminal = Terminal(cwd, env, mode)
            try:
                terminal.wait_ready(lambda: "›" in terminal.text())
                before = len(requests)
                print(f"Intake {mode}: malformed paste", flush=True)
                terminal.send(b"BASE\x1b[H\x1b[200")
                terminal.paint()  # Split the opener beyond Escape grace.
                terminal.send(b"~body\r\xff\x1b[201~")
                terminal.wait(lambda: "invalid UTF-8" in terminal.text())
                assert len(requests) == before, "malformed paste submitted input"
                print(f"Intake {mode}: oversized paste", flush=True)
                terminal.send(b"\x1b[200~" + b"x" * (64 * 1024 + 1))
                terminal.wait(lambda: "Paste exceeds terminal input limit" in terminal.text())
                assert len(requests) == before, "overflow submitted a truncated paste"
                print(f"Intake {mode}: submit preserved draft", flush=True)
                terminal.send(b"\x1b[201~PREFIX_\r")
                terminal.wait(lambda: len(requests) == before + 1)
                assert user_text(requests[-1]) == "PREFIX_BASE", user_text(requests[-1])
                terminal.wait(lambda: "DONE_PREFIX_BASE" in terminal.text())
                terminal.paint()
                terminal.output.clear()
                print(f"Intake {mode}: credential quarantine", flush=True)
                terminal.send(b"/login smoke\rPRE_READ_DISPOSABLE\r")
                terminal.wait(lambda: "smoke API key:" in terminal.text())
                assert not termios.tcgetattr(terminal.master)[3] & (termios.ECHO | termios.ECHONL)
                terminal.send(b"ACTUAL_DISPOSABLE\rPOST_READ_DISPOSABLE\r")
                terminal.wait(lambda: "Credential saved" in terminal.text())
                terminal.paint()
                terminal.send(b"\r")
                terminal.paint()
                assert (work / "ion/credentials/smoke.key").read_bytes() == b"ACTUAL_DISPOSABLE", "credential entry lost bytes or saved type-ahead"
                assert len(requests) == before + 1, "pre-read credential became chat input"
                assert "DISPOSABLE" not in terminal.text(), "credential leaked to terminal"
                for ending in (b"\x03", b"\x04", b"\x1b[200~bad\nvalue\x1b[201~"):
                    terminal.output.clear()
                    terminal.send(b"/login smoke\r")
                    terminal.wait(lambda: "smoke API key:" in terminal.text())
                    terminal.send(ending + b"CANCELLED_DISPOSABLE\r")
                    terminal.wait(lambda: "read login credential" in terminal.text())
                    terminal.paint()
                    assert "DISPOSABLE" not in terminal.text(), "cancelled/rejected credential became chat input"
                    assert len(requests) == before + 1, "secret suffix was admitted"
                terminal.output.clear()
                terminal.send(b"/login smoke\r")
                terminal.wait(lambda: "smoke API key:" in terminal.text())
                terminal.send(b"\x1b[200~" + b"x" * (64 * 1024 + 1))
                terminal.wait(lambda: "Secret paste discarded; waiting for its closing marker" in terminal.text())
                terminal.send(b"DELAYED_DISPOSABLE\r")
                terminal.paint()
                assert len(requests) == before + 1, "overflow secret tail submitted a model request"
                assert "DISPOSABLE" not in terminal.text(), "overflow secret tail escaped discard boundary"
                terminal.send(b"\x1b[201~")
                terminal.wait(lambda: "read login credential" in terminal.text())
                terminal.paint()
                assert (work / "ion/credentials/smoke.key").read_bytes() == b"ACTUAL_DISPOSABLE", "rejected/cancelled entry replaced the saved credential"
                print(f"Intake {mode}: mixed line endings", flush=True)
                terminal.send("\x1b[200~first α\rsecond 👩‍💻\r\n\tthird e\u0301\nlast 終\x1b[201~")
                terminal.paint()
                assert len(requests) == before + 1, "paste admitted before Enter"
                terminal.send(b"\r")
                terminal.wait(lambda: len(requests) == before + 2)
                expected = "first α\nsecond 👩‍💻\n\tthird e\u0301\nlast 終"
                assert user_text(requests[-1]) == expected, user_text(requests[-1])
                terminal.wait_ready(lambda: "DONE_first α" in terminal.text())
                terminal.finish()
                assert termios.tcgetattr(terminal.master) == terminal.original_modes, "chat secret entry did not restore terminal"
            finally:
                terminal.close()

            exercise_file_input(binary, work, env, mode, requests, user_text)
            exercise_external_editor(binary, work, env, mode, requests, user_text)

            # Stopping an observed shell withdraws automatic queued dispatch;
            # a normal exit 7 does not. Neither changes the saved native outcome.
            for cancelled in (True, False):
                cwd = work / f"{mode}-shell-queue-{cancelled}"
                cwd.mkdir()
                previous = set((work / "ion").rglob("*.sqlite"))
                terminal = Terminal(cwd, env, mode)
                pid = None
                try:
                    terminal.wait_ready(lambda: "›" in terminal.text())
                    database, = set((work / "ion").rglob("*.sqlite")) - previous
                    before = len(requests)
                    command = "printf '%s\\n' $$ > native.pid; printf 'OBSERVED_QUEUE\\n'; touch native.ready; " + (
                        "exec sleep 30" if cancelled else
                        "while ! test -f native.release; do sleep 0.02; done; exit 7"
                    )
                    terminal.send("!" + command + "\r")
                    terminal.wait(lambda: (cwd / "native.ready").exists())
                    pid = int((cwd / "native.pid").read_text())
                    terminal.output.clear()
                    terminal.send("QUEUED🦀\x01\r")
                    terminal.wait(lambda: "Follow-up: QUEUED" in terminal.text())
                    terminal.send("unsent")
                    if cancelled:
                        terminal.send(b"\x03\x03")
                    else:
                        (cwd / "native.release").touch()

                    def shell_facts():
                        with sqlite3.connect(f"file:{database}?mode=ro", uri=True) as connection:
                            return [json.loads(body) for body, in connection.execute("SELECT body FROM entries ORDER BY seq")]

                    terminal.wait(lambda: any(entry["kind"] == "user_shell_settled" for entry in shell_facts()))
                    terminal.paint()
                    facts = shell_facts()
                    outcome = next(entry["data"]["outcome"] for entry in facts if entry["kind"] == "user_shell_settled")
                    assert outcome["kind"] == "observed" and outcome["output"]["is_error"], outcome
                    assert outcome["output"]["value"]["stdout"] == "OBSERVED_QUEUE\n", outcome
                    assert outcome["output"]["value"]["cancelled"] == cancelled, outcome
                    try:
                        os.kill(pid, 0)
                    except ProcessLookupError:
                        pid = None
                    else:
                        raise AssertionError("shell process survived settlement")
                    if cancelled:
                        assert len(requests) == before, "shell stop dispatched an unaccepted queued prompt"
                        assert not any(entry["kind"] == "turn_started" for entry in facts), facts
                        # Returned inputs preserve their own literal/cursor; never
                        # merge separate prompts or attachments with the editor.
                        terminal.send(b"\x1b[1;3A")  # Alt-Up recalls the returned input.
                        terminal.paint()
                        terminal.send("PREFIX_\r")
                        terminal.wait(lambda: len(requests) == before + 1)
                        assert user_text(requests[-1]) == "PREFIX_QUEUED🦀", user_text(requests[-1])
                        terminal.wait(lambda: "DONE_PREFIX_QUEUED" in terminal.text())
                        terminal.wait(lambda: any(entry["kind"] == "turn_ended" for entry in shell_facts()))
                        terminal.paint()
                        terminal.send(b"\x1b[1;3A\r")
                        terminal.wait(lambda: len(requests) == before + 2)
                        assert user_text(requests[-1]) == "unsent", user_text(requests[-1])
                        terminal.wait(lambda: "DONE_unsent" in terminal.text())
                    else:
                        assert outcome["output"]["value"]["exit_code"] == 7, outcome
                        terminal.wait(lambda: len(requests) == before + 1)
                        assert user_text(requests[-1]) == "QUEUED🦀", user_text(requests[-1])
                        terminal.wait(lambda: "DONE_QUEUED" in terminal.text())
                    terminal.paint()
                    terminal.send(b"\x15")
                    terminal.paint()
                    terminal.finish()
                    assert termios.tcgetattr(terminal.master) == terminal.original_modes, "shell queue exit did not restore terminal"
                finally:
                    terminal.close()
                    if pid is not None:
                        try:
                            os.kill(pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
            print(f"Ion {mode} shell stop preserves separate drafts; nonzero exit retains follow-up intent: OK", flush=True)

            cwd = work / (mode + "-shell-refusal")
            cwd.mkdir()
            terminal = Terminal(cwd, env, mode)
            try:
                terminal.wait_ready(lambda: "›" in terminal.text())
                before = len(requests)
                release.clear()
                terminal.send("WAIT_HISTORY\r")
                terminal.wait(lambda: len(requests) == before + 1)
                for prefix in ("!", "!!"):
                    terminal.output.clear()
                    terminal.send(f"  {prefix}touch MUST_NOT_EXIST  \x1b[H\r")
                    terminal.wait(lambda: "Shell was not started:" in terminal.text())
                    terminal.send(b"\x1b[13;3u")  # Alt-Enter while the Turn is still running.
                    terminal.wait(lambda: "Shell commands cannot be queued" in terminal.text())
                    assert len(requests) == before + 1
                    if prefix == "!":
                        terminal.send(b"\x0b")  # Replace the unsent draft, without stopping work.
                terminal.output.clear()
                release.set()
                # Streamed answer text can appear before the Turn settles.
                # The preserved shell draft must be submitted as a fresh prompt.
                terminal.wait_ready(lambda: "DONE_WAIT_HISTORY" in terminal.text())
                terminal.send("SAFE_\r")
                terminal.wait(lambda: len(requests) == before + 2 or bool(list(cwd.glob("MUST_NOT_EXIST*"))))
                assert not list(cwd.glob("MUST_NOT_EXIST*")), "refused shell input was executed"
                assert len(requests) == before + 2, "preserved literal was not submitted"
                assert user_text(requests[-1]) == "SAFE_  !!touch MUST_NOT_EXIST  ", user_text(requests[-1])
                terminal.wait(lambda: "DONE_SAFE_" in terminal.text())
                terminal.paint()
                terminal.finish()
                print(f"Ion {mode} busy shell literal/cursor refusal: OK")
            finally:
                release.set()
                terminal.close()

            cwd = work / (mode + "-editing")
            cwd.mkdir()
            terminal = Terminal(cwd, env, mode)
            try:
                terminal.wait_ready(lambda: "›" in terminal.text())
                before = len(requests)
                release.clear()
                terminal.send("WAIT_HISTORY\r")
                terminal.wait(lambda: len(requests) == before + 1)
                # Edit during generation without using Ctrl-C (which cancels).
                terminal.send("discard café 👩‍💻\x15kept e\u0301 👩‍💻 tail\x17\x17界")
                terminal.send("\x01PREFIX_\x05\x1b[1;5D\x1bd🦀")
                terminal.wait(lambda: "PREFIX_kept e\u0301 🦀" in terminal.text())
                assert len(requests) == before + 1, "editing shortcuts admitted input"
                release.set()
                terminal.wait_ready(lambda: "DONE_WAIT_HISTORY" in terminal.text())
                terminal.send("\r")
                terminal.wait(lambda: len(requests) == before + 2)
                assert user_text(requests[-1]) == "PREFIX_kept e\u0301 🦀", user_text(requests[-1])
                terminal.wait(lambda: "DONE_PREFIX_kept" in terminal.text())
                terminal.paint()
                terminal.finish()
                print(f"Ion {mode} busy Unicode line/word editing: OK")
            finally:
                release.set()
                terminal.close()

            cwd = work / (mode + "-history")
            cwd.mkdir()
            terminal = Terminal(cwd, env, mode)
            try:
                terminal.wait_ready(lambda: "›" in terminal.text())
                before = len(requests)
                terminal.send("EARLIER\r")
                terminal.wait_ready(lambda: "DONE_EARLIER" in terminal.text())
                release.clear()
                terminal.output.clear()
                terminal.send("WAIT_HISTORY\r")
                terminal.wait(lambda: len(requests) == before + 2)
                terminal.send("ORIGINAL🦀\x1b[H\x1b[A")
                terminal.wait(lambda: "› EARLIER" in terminal.text())
                terminal.output.clear()
                release.set()
                terminal.wait_ready(lambda: "DONE_WAIT_HISTORY" in terminal.text())
                terminal.send("\x1b[B")
                terminal.paint()
                terminal.send("PREFIX_\r")
                terminal.wait(lambda: len(requests) == before + 3)
                assert user_text(requests[-1]) == "PREFIX_ORIGINAL🦀", user_text(requests[-1])
                terminal.wait(lambda: "DONE_PREFIX_ORIGINAL" in terminal.text())
                terminal.paint()
                terminal.finish()
            finally:
                release.set()
                terminal.close()

            cwd = work / (mode + "-admission")
            cwd.mkdir()
            previous = set((work / "ion").rglob("*.sqlite"))
            terminal = Terminal(cwd, env, mode)
            try:
                terminal.wait_ready(lambda: "›" in terminal.text())
                database, = set((work / "ion").rglob("*.sqlite")) - previous
                connection = sqlite3.connect(database)
                try:
                    # Refuse admission and corrupt the independent snapshot
                    # without advancing the active writer's journal frontier.
                    header, = connection.execute("SELECT header FROM session WHERE id=1").fetchone()
                    connection.execute("UPDATE session SET header=? WHERE id=1", (b'{}',))
                    connection.execute("CREATE TRIGGER reject_admission BEFORE INSERT ON entries BEGIN SELECT RAISE(ABORT, 'INPUT_QUALIFICATION_REFUSAL'); END")
                    connection.commit()
                    before = len(requests)
                    terminal.output.clear()
                    terminal.send("KEEP_ORIGINAL_INPUT\r")
                    terminal.wait(lambda: "/session retries · prompts blocked" in terminal.text())
                    assert "› KEEP_ORIGINAL_INPUT" in terminal.text(), terminal.output[-2500:]
                    assert len(requests) == before, "failed admission issued a request"
                    connection.execute("DROP TRIGGER reject_admission")
                    connection.execute("UPDATE session SET header=? WHERE id=1", (header,))
                    connection.commit()
                    terminal.output.clear()
                    # A following edit acknowledges processing Enter even when
                    # the critical refresh error clips the ordinary status line.
                    terminal.send("\rx")
                    terminal.wait(lambda: "› KEEP_ORIGINAL_INPUTx" in terminal.text())
                    assert len(requests) == before, "repair alone bypassed the stale-view barrier"
                    terminal.send(b"\x7f")
                    # Preserve the returned original while explicitly retrying
                    # inspection. Its success removes the critical refresh error
                    # and makes the retained-prompt status visible again; the
                    # program marker still describes the failed prior operation.
                    terminal.output.clear()
                    terminal.send("\x15/session\r")
                    # Usage is printed before the separate canonical refresh
                    # completes. Wait for a painted, unblocked status, not those
                    # same words in the earlier blocked frame or raw history.
                    terminal.wait(lambda: "Recorded usage" in (visible := painted_text(terminal.lifecycle_output))
                                  and "Prompt retained; not sent" in visible
                                  and "Session refresh" not in visible)
                    terminal.output.clear()
                    terminal.send("\x19\r")
                    terminal.wait(lambda: len(requests) == before + 1)
                    assert user_text(requests[-1]) == "KEEP_ORIGINAL_INPUT"
                    terminal.wait(lambda: "DONE_KEEP_ORIGINAL_INPUT" in terminal.text())
                    terminal.paint()
                    terminal.finish()
                finally:
                    connection.close()
            finally:
                terminal.close()
            cwd = work / (mode + "-accepted")
            cwd.mkdir()
            previous = set((work / "ion").rglob("*.sqlite"))
            terminal = Terminal(cwd, env, mode)
            try:
                terminal.wait_ready(lambda: "›" in terminal.text())
                database, = set((work / "ion").rglob("*.sqlite")) - previous
                before = len(requests)
                release.clear()
                terminal.output.clear()
                terminal.send("ACCEPTED_VIEW_FAULT\r")
                terminal.wait(lambda: len(requests) == before + 1)
                connection = sqlite3.connect(database)
                try:
                    # Even when the live transcript needs no payload reread,
                    # refresh validates the journal frontier. A bogus zero key
                    # breaks that check without shifting concurrent append IDs.
                    connection.execute("INSERT INTO entries VALUES (0, ?)", (b'{"kind":"invalid_qualification_entry"}',))
                    connection.commit()
                    release.set()
                    terminal.wait(lambda: "/session retries · prompts blocked" in terminal.text())
                    terminal.output.clear()
                    terminal.send("UNSEEN_VIEW_MUST_NOT_SEND\rx")
                    terminal.wait(lambda: "› UNSEEN_VIEW_MUST_NOT_SENDx" in terminal.text())
                    assert len(requests) == before + 1, "stale view admitted input or replayed the accepted original"
                    connection.execute("DELETE FROM entries WHERE seq=0")
                    connection.commit()
                    terminal.output.clear()
                    terminal.send("\x15/session\r")
                    terminal.wait(lambda: "Recorded usage" in (visible := painted_text(terminal.lifecycle_output))
                                  and ("Prompt retained; not sent" in visible
                                       or "Previous operation interrupted" in visible)
                                  and "Session refresh" not in visible)
                    assert len(requests) == before + 1, "inspection replayed accepted input"
                    terminal.finish()
                finally:
                    connection.close()
            finally:
                release.set()
                terminal.close()
            print(f"Ion {mode} history/cursor and typed admission recovery/no replay: OK")
    finally:
        release.set()
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
