"""Reconcile a real RPC publication gap, including an oversized committed fact."""
import base64
import json
import os
import select
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

root = Path(__file__).resolve().parent.parent
binary = Path(os.environ.get("ION_SMOKE_BIN", root / "target/debug/ion")).resolve()
frame_limit = 256 * 1024
escaped_id = "\x01" * 1024


class Model(BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        event = {"id": "entries-fixture", "choices": [{"index": 0, "delta": {"content": "CUT_DONE"}, "finish_reason": "stop"}]}
        payload = b"data: " + json.dumps(event).encode() + b"\n\ndata: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *args):
        pass


class Rpc:
    def __init__(self, *args):
        self.child = subprocess.Popen([binary, *args, "rpc"], cwd=workspace, env=env,
                                      stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        self.buffer = bytearray()

    def __enter__(self):
        return self

    def __exit__(self, kind, value, trace):
        if self.child.poll() is None:
            self.child.kill()
            self.child.wait(timeout=5)
        for stream in (self.child.stdin, self.child.stdout, self.child.stderr):
            stream.close()

    def send(self, command, id=None, **fields):
        # write() on an unbuffered pipe may write only part of a large prompt.
        data = memoryview(json.dumps({"type": command, "id": id or command, **fields}).encode() + b"\n")
        while data:
            data = data[self.child.stdin.write(data):]

    def read(self):
        deadline = time.monotonic() + 15
        while (end := self.buffer.find(b"\n")) < 0:
            assert select.select([self.child.stdout], [], [], max(0, deadline - time.monotonic()))[0], "RPC output timed out"
            data = os.read(self.child.stdout.fileno(), 65536)
            assert data, self.child.poll()
            self.buffer.extend(data)
        record = json.loads(self.buffer[:end])
        del self.buffer[:end + 1]
        if record.get("command") == "get_entries":
            assert end + 1 <= frame_limit, end + 1
        return record

    def until(self, predicate):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            record = self.read()
            if predicate(record):
                return record
        raise AssertionError("RPC condition timed out")

    def command(self, command, success=True, **fields):
        self.send(command, **fields)
        reply = self.until(lambda record: record.get("type") == "response" and record.get("id") == fields.get("id", command))
        assert reply["success"] == success, reply.get("error")
        return reply.get("data") if success else reply.get("error")

    def turn(self, text):
        self.command("prompt", message=text)
        result = self.until(lambda record: record.get("type") == "turn_end")
        assert result["status"] == "completed", result

    def close(self):
        self.child.stdin.close()
        # No outstanding delivery in these cases.
        assert self.child.wait(timeout=8) == 0, self.child.stderr.read()


def drain(rpc, page):
    cut = (page["position"], page["unfinished"])
    facts = []
    pending = None
    while True:
        assert (page["position"], page["unfinished"]) == cut
        if fragment := page.get("fragment"):
            entry, offset, total = (fragment[field] for field in ("entry", "offset", "total"))
            assert not page["entries"]
            if pending is None:
                pending = (entry, total, bytearray())
            assert pending[:2] == (entry, total) and len(pending[2]) == offset
            decoded = base64.b64decode(fragment["data"], validate=True)
            assert decoded
            pending[2].extend(decoded)
            assert len(pending[2]) <= total
            if len(pending[2]) == total:
                fact = json.loads(pending[2])
                assert fact["entry"] == page["bookmark"]["entry"] == entry
                facts.append(fact)
                pending = None
            else:
                assert page["bookmark"]["entry"] == entry - 1
        else:
            assert pending is None
            facts.extend(page["entries"])
            if page["entries"]:
                assert page["bookmark"]["entry"] == facts[-1]["entry"]
        if page["next"] is None:
            assert pending is None and page["bookmark"]["entry"] == cut[0]["revision"]
            return facts, page["bookmark"]
        page = rpc.command("get_entries", id=escaped_id, cursor=page["next"])


def exercise(persisted):
    with Rpc(*([] if persisted else ["--no-session"])) as rpc:
        ready = rpc.read()
        assert ready["type"] == "ready" and ready["persisted"] == persisted
        assert ready["publication"]["entry_frame_bytes"] == frame_limit
        initial, anchor = drain(rpc, rpc.command("get_entries"))
        assert anchor["session"] == ready["session"]
        rpc.turn("LARGE_FACT_START" + "\x1f" * 90000 + "LARGE_FACT_END")
        # Keep stdout blocked behind a fragment while the normal and inspection
        # lanes are over capacity. Abort must still get its own reply.
        rpc.send("get_entries", id=escaped_id, since=anchor)
        assert select.select([rpc.child.stdout], [], [], 15)[0]
        states, inspections = 80, 5
        for i in range(states):
            rpc.send("get_state", id=f"state-{i}")
        for i in range(inspections):
            rpc.send("get_context", id=f"inspect-{i}")
        rpc.send("abort")
        seen = set()
        accounted = 0
        deadline = time.monotonic() + 15
        # Abort has a reserved lane, so its reply is not a barrier for reads
        # accepted before it. Account for every probe before sending more work.
        while seen != {"page", "gap", "abort"} or accounted < states + inspections:
            assert time.monotonic() < deadline, (seen, accounted)
            record = rpc.read()
            if record.get("id") == escaped_id:
                assert record["success"], record.get("error")
                first = record["data"]
                assert first.get("fragment") and first["next"]
                assert first["bookmark"] == anchor
                seen.add("page")
            if record["type"] == "publication_gap":
                assert record["resync"] == "get_entries" and record["commands_not_admitted"] > 0, record
                accounted += record["commands_not_admitted"]
                seen.add("gap")
            if record["type"] == "response" and record.get("id", "").startswith(("state-", "inspect-")):
                accounted += 1
            if record.get("id") == "abort":
                assert record["success"], record
                seen.add("abort")
        assert accounted == states + inspections
        # A refused switch leaves the current continuation valid.
        assert rpc.command("switch_session", success=False, session="no-such-session.sqlite")
        # Create an append between pages, including a new selected head.
        rpc.turn("AFTER_CUT")
        suffix, fixed = drain(rpc, first)
        assert suffix and fixed["entry"] == first["position"]["revision"]
        live = rpc.command("get_entries", since=fixed)
        rest, current = drain(rpc, live)
        assert live["position"]["revision"] > fixed["entry"] and rest
        assert live["position"]["head_entry"] != first["position"]["head_entry"]
        full = initial + suffix + rest
        assert [fact["entry"] for fact in full] == list(range(1, current["entry"] + 1))
        assert full == rpc.command("inspect")["entries"]
        assert "invalid get_entries" in rpc.command("get_entries", success=False, unexpected=True)
        oversized = "x" * 1025
        rpc.send("get_entries", id=oversized)
        denied = rpc.until(lambda item: item.get("command") == "get_entries")
        assert not denied["success"] and "id" not in denied, denied
        assert rpc.command("get_entries", success=False, since=anchor | {"entry": current["entry"] + 1})
        stale = rpc.command("get_entries", since=anchor)["next"]
        assert stale is not None
        other = rpc.command("new_session")["session"]
        assert other != ready["session"]
        assert "cursor" in rpc.command("get_entries", success=False, cursor=stale)
        assert rpc.command("get_entries", success=False, since=current)
        if persisted:
            assert rpc.command("switch_session", session=ready["session"])["session"] == ready["session"]
            assert "cursor" in rpc.command("get_entries", success=False, cursor=stale)
        rpc.close()
    if persisted:
        with Rpc("--session", ready["session"]) as reopened:
            assert reopened.read()["session"] == ready["session"]
            tail = reopened.command("get_entries", since=fixed)
            assert drain(reopened, tail) == (rest, current)
            reopened.close()


with tempfile.TemporaryDirectory(prefix="ion-rpc-entries-") as temporary:
    work = Path(temporary)
    workspace = work / "workspace"
    workspace.mkdir()
    env = {name: os.environ[name] for name in ("PATH", "SHELL", "TMPDIR") if name in os.environ}
    env.update(HOME=str(work / "home"), ION_HOME=str(work / "ion"),
               XDG_CONFIG_HOME=str(work / "config"), XDG_STATE_HOME=str(work / "state"))
    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        subprocess.run([binary, "use", "entries", "test", "--endpoint", f"http://127.0.0.1:{server.server_port}/v1/chat/completions",
                        "--wire", "chat-completions"], env=env, cwd=workspace, check=True, capture_output=True, timeout=10)
        exercise(False)
        assert not (work / "ion/sessions").exists()
        exercise(True)
    finally:
        server.shutdown()
        thread.join(timeout=5)
        server.server_close()
print("RPC committed reconciliation: bounded LF frames, real publication gap, pinned cut, exact fragments, stale cursors and saved reopen: OK")
