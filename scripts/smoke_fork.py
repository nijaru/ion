"""Exercise selected-point Session forks through the built CLI and terminal."""

import errno
import fcntl
import json
import os
import pty
import select
import signal
import struct
import subprocess
import tempfile
import termios
import threading
import time
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from terminal_style import painted_text, program_ready


root = Path(__file__).resolve().parent.parent
binary = Path(os.environ.get("ION_SMOKE_BIN", root / "target/debug/ion"))


requests = []


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.append(request)
        latest = request["messages"][-1]
        delta = {"content": "FORK_OK"}
        finish = "stop"
        if latest["role"] == "user" and latest["content"] in ("Read original checkout", "Read moved checkout"):
            delta = {"tool_calls": [{
                "index": 0, "id": "read-original" if latest["content"] == "Read original checkout" else "read-moved",
                "type": "function", "function": {"name": "read", "arguments": '{"path":"probe.txt"}'},
            }]}
            finish = "tool_calls"
        events = [
            {"id": "fork", "choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
            {"id": "fork", "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]},
        ]
        payload = b"".join(b"data: " + json.dumps(event).encode() + b"\n\n" for event in events) + b"data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *_args):
        pass


def exercise_workspace_move(work, env):
    original = work / "checkout before move"
    moved = work / "checkout after move"
    original.mkdir()
    (original / "probe.txt").write_text("ORIGINAL_CHECKOUT_BYTES\n")

    def ion(cwd, *args, check=True):
        return subprocess.run([binary, *args], cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, check=check, timeout=15)

    def inspect(cwd, session):
        return json.loads(ion(cwd, "--session", session, "inspect").stdout)

    before = len(requests)
    first = ion(original, "--tools", "read", "run", "Read original checkout")
    source = first.stderr.split("[session: ")[1].split("]")[0]
    original_view = inspect(original, source)
    assert len(requests) == before + 2 and "ORIGINAL_CHECKOUT_BYTES" in requests[-1]["messages"][-1]["content"]
    source_provider_id = requests[-1]["session_id"]
    original.rename(moved)
    (moved / "probe.txt").write_text("MOVED_CHECKOUT_BYTES\n")

    missing = ion(moved, "--session", source, "run", "must not run", check=False)
    assert missing.returncode != 0 and "saved working directory is unavailable" in missing.stderr, missing
    assert "ion --session ID_OR_PATH --cwd NEW_DIR clone" in missing.stderr, missing
    refused = ion(moved, "--session", source, "--cwd", moved, "run", "must not run", check=False)
    assert refused.returncode != 0 and "--cwd does not match the session" in refused.stderr, refused
    assert inspect(moved, source) == original_view
    copied = ion(moved, "--session", source, "--cwd", moved, "clone").stdout.split()[-1]
    target = json.loads(ion(moved, "--continue", "inspect").stdout)
    assert copied != source and target["id"] == copied and Path(target["cwd"]) == moved.resolve(), target
    assert target["entries"] == original_view["entries"] and target["unfinished"] is None, target
    ready = json.loads(ion(moved, "--session", copied, "rpc").stdout.splitlines()[0])
    assert ready["type"] == "ready" and ready["session"] == copied and Path(ready["cwd"]) == moved.resolve(), ready
    assert len(requests) == before + 2, "refusal, clone, or passive reopen called the provider"

    ion(moved, "--session", copied, "run", "Read moved checkout")
    fresh, continuation = requests[-2:]
    assert len(requests) == before + 4
    assert {tool["function"]["name"] for tool in fresh["tools"]} == {"read"}, fresh["tools"]
    assert continuation["session_id"] == fresh["session_id"] != source_provider_id
    result = continuation["messages"][-1]
    assert result["role"] == "tool" and "MOVED_CHECKOUT_BYTES" in result["content"], result
    assert inspect(moved, source) == original_view and not original.exists(), "clone changed the source"
    print("Ion moved checkout: explicit clone, unchanged source, passive RPC, restricted read in new workspace: OK", flush=True)


with tempfile.TemporaryDirectory(prefix="ion-fork-") as temporary:
    work = Path(temporary)
    workspace = work / "workspace"
    workspace.mkdir()
    (workspace / ".git").mkdir()
    home = work / "home"
    home.mkdir()
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "HOME": str(home), "SHELL": "/bin/sh", "LANG": "en_US.UTF-8",
        "ION_HOME": str(work / "ion"), "XDG_CONFIG_HOME": str(work / "config"),
        "XDG_STATE_HOME": str(work / "state"), "XDG_CACHE_HOME": str(work / "cache"),
        "TMPDIR": str(work), "TERM": "xterm-256color",
    }
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        endpoint = f"http://127.0.0.1:{server.server_port}/v1/chat/completions"
        subprocess.run([binary, "use", "smoke", "fork-model", "--endpoint", endpoint, "--wire", "openrouter-chat"], env=env, check=True, capture_output=True)

        def ion(*args, check=True):
            return subprocess.run([binary, "--cwd", workspace, *args], env=env, capture_output=True, text=True, check=check)

        first = ion("run", "first request")
        assert first.stdout.strip() == "FORK_OK"
        source_id = first.stderr.split("[session: ")[1].split("]")[0]
        ion("--session", source_id, "run", "second request")
        source_provider_id = requests[0]["session_id"]
        assert requests[1]["session_id"] == source_provider_id
        assert len(source_provider_id) == 36
        listing = ion("--session", source_id, "turns").stdout
        assert "1\tended\tfirst request" in listing and "2\tended\tsecond request" in listing
        fork_id = ion("--session", source_id, "fork", "2").stdout.split()[-1]
        fork_view = json.loads(ion("--session", fork_id, "inspect").stdout)
        starts = [entry["data"]["turn"] for entry in fork_view["entries"] if entry["kind"] == "turn_started"]
        assert starts == [1], starts
        assert fork_view["last_model"] == {"provider": "smoke", "model": "fork-model"}
        ion("--session", fork_id, "run", "alternative second request")
        fork_provider_id = requests[-1]["session_id"]
        assert fork_provider_id != source_provider_id
        source_view = json.loads(ion("--session", source_id, "inspect").stdout)
        assert [entry["data"]["turn"] for entry in source_view["entries"] if entry["kind"] == "turn_started"] == [1, 2]
        # Failed confirmation does not undo a committed copy or retain its lease.
        for action, expected_turns, expected_messages in (
            (["clone"], [1, 2], source_view["messages"]),
            (["fork", "2"], [1], source_view["messages"][:2]),
        ):
            before_paths = set((work / "ion/sessions").rglob("*.sqlite"))
            before_requests = len(requests)
            reader, writer = os.pipe()
            os.close(reader)
            try:
                failed = subprocess.run([binary, "--cwd", workspace, "--session", source_id, *action], env=env, stdout=writer, stderr=subprocess.PIPE, timeout=8)
            finally:
                os.close(writer)
            assert failed.returncode == 1 and b"panicked" not in failed.stderr, failed
            children = set((work / "ion/sessions").rglob("*.sqlite")) - before_paths
            assert len(children) == 1, "failed confirmation lost or duplicated the saved copy"
            saved = children.pop()
            copied = json.loads(ion("--session", saved, "inspect").stdout)
            assert copied["id"] != source_id
            assert [entry["data"]["turn"] for entry in copied["entries"] if entry["kind"] == "turn_started"] == expected_turns
            assert copied["messages"] == expected_messages and copied["unfinished"] is None, copied
            assert copied["last_model"] == source_view["last_model"]
            reopened = subprocess.Popen([binary, "--cwd", workspace, "--session", copied["id"], "rpc"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
            try:
                assert select.select([reopened.stdout], [], [], 8)[0], "copied Session writer remained leased"
                ready = json.loads(reopened.stdout.readline())
                assert ready["type"] == "ready" and ready["session"] == copied["id"], ready
                reopened.stdin.close()
                assert reopened.wait(timeout=8) == 0, reopened.stderr.read()
            finally:
                if reopened.poll() is None:
                    reopened.kill()
                    reopened.wait(timeout=5)
            assert json.loads(ion("--session", source_id, "inspect").stdout) == source_view, "copy failure changed source facts"
            assert len(requests) == before_requests, "copy confirmation failure dispatched model work"
        after_id = ion("--session", source_id, "fork", "1", "--after").stdout.split()[-1]
        after_view = json.loads(ion("--session", after_id, "inspect").stdout)
        assert [entry["data"]["turn"] for entry in after_view["entries"] if entry["kind"] == "turn_started"] == [1]
        ion("--session", after_id, "run", "continue after first request")
        after_provider_id = requests[-1]["session_id"]
        clone_id = ion("--session", source_id, "clone").stdout.split()[-1]
        ion("--session", clone_id, "run", "continue cloned conversation")
        clone_provider_id = requests[-1]["session_id"]
        assert len({source_provider_id, fork_provider_id, after_provider_id, clone_provider_id}) == 4
        before_compact = len(requests)
        ion("--session", source_id, "compact")
        assert len(requests) > before_compact, "compaction did not call the provider"
        assert all(request["session_id"] == source_provider_id for request in requests[before_compact:])
        assert all(request["session_id"] not in json.dumps(request["messages"]) for request in requests)
        missing = ion("--session", source_id, "fork", "99", check=False)
        assert missing.returncode != 0 and "boundary" in missing.stderr

        rpc = subprocess.Popen([binary, "--cwd", workspace, "--session", source_id, "rpc"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        try:
            assert json.loads(rpc.stdout.readline())["type"] == "ready"
            rpc.stdin.write(b'{"id":"turns","type":"list_turns"}\n')
            rpc.stdin.flush()
            listed = json.loads(rpc.stdout.readline())
            assert [turn["turn"] for turn in listed["data"]] == [1, 2]
            rpc.stdin.write(b'{"id":"fork","type":"fork","turn":1,"after":true}\n')
            rpc.stdin.flush()
            forked = json.loads(rpc.stdout.readline())
            assert forked["success"] and forked["data"]["session"] != source_id
            rpc.stdin.close()
            assert rpc.wait(timeout=8) == 0
        finally:
            if rpc.poll() is None:
                rpc.kill()
                rpc.wait()

        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))

        def attach_terminal():
            os.setsid()
            fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

        child = subprocess.Popen([binary, "--cwd", workspace, "--session", source_id, "chat"], env={**env, "TERM": "xterm-256color"}, stdin=slave, stdout=slave, stderr=slave, preexec_fn=attach_terminal)
        os.close(slave)
        output = bytearray()
        sent = quit_sent = False
        deadline = time.monotonic() + 12
        try:
            while time.monotonic() < deadline:
                readable, _, _ = select.select([master], [], [], 0.05)
                if readable:
                    try:
                        data = os.read(master, 65536)
                    except OSError:
                        data = b""
                    output.extend(data)
                    if b"\x1b[6n" in data:
                        os.write(master, b"\x1b[2;1R")
                if b"\xe2\x80\xba" in output and program_ready(output) and not sent:
                    assert b"\x1b[?1049h" not in output, "fork smoke entered alternate screen at inline startup"
                    os.write(master, b"/fork 2\r")
                    sent = True
                if sent and b"Forked as" in output and program_ready(output) and not quit_sent:
                    # Clear the restored draft, then use a distinct quit shortcut.
                    os.write(master, b"\x03\x03\x04\x04")
                    quit_sent = True
                if child.poll() is not None:
                    break
            child.wait(timeout=5)
            assert child.returncode == 0 and b"Forked as" in output, output[-1200:]
        finally:
            if child.poll() is None:
                child.send_signal(signal.SIGKILL)
                child.wait()
            os.close(master)
        # The no-argument picker exposes only committed ended Turns, and choosing
        # one copies facts without dispatching the restored Turn.
        source_before = json.loads(ion("--session", source_id, "inspect").stdout)
        before_paths = set((work / "ion/sessions").rglob("*.sqlite"))
        before_requests = len(requests)
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        child = subprocess.Popen([binary, "--cwd", workspace, "--session", source_id, "chat"], env={**env, "TERM": "xterm-256color"}, stdin=slave, stdout=slave, stderr=slave, preexec_fn=attach_terminal)
        os.close(slave)
        output = bytearray()
        picker_sent = selected = quit_sent = False
        deadline = time.monotonic() + 12
        try:
            while time.monotonic() < deadline:
                readable, _, _ = select.select([master], [], [], 0.05)
                if readable:
                    try:
                        data = os.read(master, 65536)
                    except OSError as error:
                        if error.errno != errno.EIO:
                            raise
                        data = b""
                    output.extend(data)
                    if b"\x1b[6n" in data:
                        os.write(master, b"\x1b[2;1R")
                if b"\xe2\x80\xba" in output and program_ready(output) and not picker_sent:
                    os.write(master, b"/fork-after\r")
                    picker_sent = True
                if picker_sent and b"Fork after Turn" in output and b"Turn 1  ended completed" in output and b"Turn 2  ended completed" in output and not selected:
                    os.write(master, b"\r")
                    selected = True
                if selected and b"Forked as" in output and program_ready(output) and not quit_sent:
                    os.write(master, b"\x04\x04")
                    quit_sent = True
                if child.poll() is not None:
                    break
            child.wait(timeout=5)
            assert child.returncode == 0 and b"Forked as" in output, output[-1200:]
        finally:
            if child.poll() is None:
                child.send_signal(signal.SIGKILL)
                child.wait()
            os.close(master)
        assert len(requests) == before_requests, "picked /fork-after dispatched Turn work"
        children = set((work / "ion/sessions").rglob("*.sqlite")) - before_paths
        assert len(children) == 1, "picked /fork-after did not save exactly one copy"
        picked = json.loads(ion("--session", children.pop(), "inspect").stdout)
        assert [entry["data"]["turn"] for entry in picked["entries"] if entry["kind"] == "turn_started"] == [1, 2]
        assert picked["messages"] == source_before["messages"]
        assert picked["unfinished"] is None
        assert picked["last_model"] == source_before["last_model"]
        assert json.loads(ion("--session", source_id, "inspect").stdout) == source_before, "picked /fork-after changed source facts"

        # The normalized image carries a coordinate note. Fork restoration must
        # keep that note with its image, not fold it into the editable prompt.
        def png_chunk(kind, payload):
            return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", zlib.crc32(kind + payload) & 0xffffffff)

        picture = workspace / "wide.png"
        picture.write_bytes(b"\x89PNG\r\n\x1a\n" + png_chunk(b"IHDR", struct.pack(">IIBBBBB", 2001, 1, 8, 6, 0, 0, 0)) + png_chunk(b"IDAT", zlib.compress(b"\x00" + b"\xff\x00\x00\xff" * 2001)) + png_chunk(b"IEND", b""))
        subprocess.run([binary, "use", "smoke", "fork-model", "--endpoint", endpoint, "--wire", "openrouter-chat", "--images"], env=env, check=True, capture_output=True)
        image_prompt = "common heading " * 16 + "\nPreserve image coordinates."
        image_turn = ion("--image", "wide.png", "run", image_prompt)
        image_session = image_turn.stderr.split("[session: ")[1].split("]")[0]
        original = requests[-1]["messages"][-1]["content"]
        assert [part["type"] for part in original] == ["text", "text", "image_url"]
        image_view = json.loads(ion("--session", image_session, "inspect").stdout)
        image_entry = next(index + 1 for index, entry in enumerate(image_view["entries"]) if entry["kind"] == "turn_started")
        image_affinity = requests[-1]["session_id"]
        restore_commands = (
            (b"/fork 1\r", b"Forked as"),
            (b"/tree\r", b"Context selected"),
            (f"/tree {image_entry}\r".encode(), b"Context selected"),
        )
        for command, notice, mode in ((command, notice, mode) for command, notice in restore_commands for mode in ("inline", "fullscreen")):
            master, slave = pty.openpty()
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
            child = subprocess.Popen([binary, "--cwd", workspace, "--session", image_session, "--tui-mode", mode, "chat"], env={**env, "TERM": "xterm-256color"}, stdin=slave, stdout=slave, stderr=slave, preexec_fn=attach_terminal)
            os.close(slave)
            output = bytearray()
            fork_sent = search_sent = selected = submit_sent = quit_sent = False
            before = len(requests)
            deadline = time.monotonic() + 12
            try:
                while time.monotonic() < deadline:
                    readable, _, _ = select.select([master], [], [], 0.05)
                    if readable:
                        try:
                            data = os.read(master, 65536)
                        except OSError as error:
                            if error.errno != errno.EIO:
                                raise
                            data = b""
                        output.extend(data)
                        if b"\x1b[6n" in data:
                            os.write(master, b"\x1b[2;1R")
                    if b"\xe2\x80\xba" in output and program_ready(output) and not fork_sent:
                        os.write(master, command)
                        fork_sent = True
                    if command == b"/tree\r" and fork_sent and b"Explore context" in output and not search_sent:
                        assert len(requests) == before, "opening context search dispatched model work"
                        # Search metadata and text beyond both the first line and
                        # the 120-character preview. Quotes identify the exact
                        # source entry even after another branch restores it.
                        query = f'"entry {image_entry} · edit before" preserve coordinates'
                        os.write(master, query.encode())
                        search_sent = True
                    filtered = painted_text(output) if search_sent and not selected else ""
                    if search_sent and query in filtered and "1 match(es)" in filtered and program_ready(output) and not selected:
                        assert len(requests) == before, "filtering context search dispatched model work"
                        os.write(master, b"\r")
                        output.clear()
                        selected = True
                    if fork_sent and notice in output and program_ready(output) and not submit_sent:
                        assert len(requests) == before, "fork dispatched restored input"
                        os.write(master, b"\r")
                        output.clear()
                        submit_sent = True
                    if submit_sent and len(requests) > before and b"FORK_OK" in output and not quit_sent:
                        assert len(requests) == before + 1
                        assert requests[-1]["messages"][-1]["content"] == original, "history selection changed prompt/image-note associations"
                        if command.startswith(b"/tree"):
                            assert requests[-1]["session_id"] == image_affinity, "context navigation changed logical transport affinity"
                        # Visible answer text can precede Host settlement.
                        # Explicit quit joins either state; Ctrl-C only stops active work.
                        os.write(master, b"\x04\x04")
                        quit_sent = True
                    if child.poll() is not None:
                        break
                assert quit_sent, (mode, fork_sent, submit_sent, len(requests) - before, output[-1200:])
                child.wait(timeout=5)
                assert child.returncode == 0, output[-1200:]
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=5)
                os.close(master)
        tree_view = json.loads(ion("--session", image_session, "inspect").stdout)
        assert tree_view["entries"][:len(image_view["entries"])] == image_view["entries"], "tree rewrote original facts"
        selections = [entry["data"]["head_entry"] for entry in tree_view["entries"] if entry["kind"] == "context_selected"]
        original_parent = max((entry for entry in image_view["context_path"] if entry < image_entry), default=0)
        assert selections == [original_parent] * 4, "picker and direct selection must restore the same boundary"
        # Export through the passive CLI after a real same-Session branch change.
        # A hidden branch must not survive inside HTML's source or media payload.
        selected = tree_view["context_path"][-1]
        assert tree_view["entries"][selected - 1]["kind"] == "turn_ended"
        ion("--session", image_session, "run", "HIDDEN_ALTERNATIVE_EXPORT")
        rpc = subprocess.Popen([binary, "--cwd", workspace, "--session", image_session, "rpc"], env=env,
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        try:
            assert json.loads(rpc.stdout.readline())["type"] == "ready"
            rpc.stdin.write(b'{"id":"position","type":"get_context"}\n')
            rpc.stdin.flush()
            position = json.loads(rpc.stdout.readline())["data"]["position"]
            rpc.stdin.write((json.dumps({"id": "select", "type": "navigate_context", "expected": position,
                                        "head_entry": selected}) + "\n").encode())
            rpc.stdin.flush()
            assert json.loads(rpc.stdout.readline())["success"]
            rpc.stdin.close()
            assert rpc.wait(timeout=8) == 0, rpc.stderr.read()
        finally:
            if rpc.poll() is None:
                rpc.kill()
                rpc.wait(timeout=5)
        before = json.loads(ion("--session", image_session, "inspect").stdout)
        assert "HIDDEN_ALTERNATIVE_EXPORT" in json.dumps(before), "fixture lost the alternative"
        before_requests = len(requests)
        html_path = workspace / "selected branch.HTML"
        exported_path = ion("--session", image_session, "export", html_path.name).stdout.strip()
        assert Path(exported_path) == Path(before["cwd"]) / html_path.name, (exported_path, before["cwd"])
        assert Path(exported_path).resolve() == html_path.resolve()
        exported = html_path.read_text()
        assert exported.startswith("<!DOCTYPE html>")
        assert "HIDDEN_ALTERNATIVE_EXPORT" not in exported
        assert original[-1]["image_url"]["url"] in exported, "HTML lost the saved image"
        assert "FORK_OK" in exported
        assert html_path.stat().st_mode & 0o777 == 0o600
        refused = ion("--session", image_session, "export", html_path.name, check=False)
        assert refused.returncode != 0 and html_path.read_text() == exported
        text = ion("--session", image_session, "export").stdout
        assert text.startswith("Ion transcript\n") and "[image: image/png]" in text
        assert "HIDDEN_ALTERNATIVE_EXPORT" not in text and "data:image" not in text
        assert json.loads(ion("--session", image_session, "inspect").stdout) == before, "export changed Session facts"
        assert len(requests) == before_requests, "export dispatched model work"
        # An older selected branch must be safe to browse and accept unchanged.
        # Fork candidates retain all recorded Turns, but default to the newest.
        sentinel = workspace / "current-files.txt"
        sentinel.write_text("Current workspace — not a historical snapshot. 🦀\n")
        latest_turn = next(entry["data"]["turn"] for entry in reversed(before["entries"])
                           if entry["kind"] == "turn_started")
        for mode in ("inline", "fullscreen"):
            before_paths = set((work / "ion/sessions").rglob("*.sqlite"))
            before_requests = len(requests)
            master, slave = pty.openpty()
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
            child = subprocess.Popen([binary, "--cwd", workspace, "--session", image_session,
                                      "--tui-mode", mode, "chat"], env=env, stdin=slave,
                                     stdout=slave, stderr=slave, preexec_fn=attach_terminal)
            os.close(slave)
            output = bytearray()
            stage = "startup"
            deadline = time.monotonic() + 15
            try:
                while time.monotonic() < deadline:
                    readable, _, _ = select.select([master], [], [], 0.05)
                    if readable:
                        try:
                            data = os.read(master, 65536)
                        except OSError as error:
                            if error.errno != errno.EIO:
                                raise
                            data = b""
                        output.extend(data)
                        if b"\x1b[6n" in data:
                            os.write(master, b"\x1b[2;1R")
                    if stage == "startup" and b"\xe2\x80\xba" in output and program_ready(output):
                        # Two distinct Escape reports, not the ambiguous bare ESC ESC byte pair.
                        os.write(master, b"\x1b[27u\x1b[27u")
                        output.clear()
                        stage = "tree"
                    elif stage == "tree" and b"Explore context" in output and program_ready(output):
                        os.write(master, b"\r")
                        output.clear()
                        stage = "keep"
                    elif stage == "keep":
                        assert b"Context selected" not in output, "accepting /tree's initial choice changed context"
                        # Keeping context is a local action, not a new busy/idle
                        # operation. Wait for its receipt and painted composer.
                        if b"Context unchanged" in output and b"\xe2\x80\xba" in output:
                            os.write(master, b"/fork\r")
                            output.clear()
                            stage = "fork"
                    elif stage == "fork" and b"Fork before Turn" in output and b"Enter select" in output and program_ready(output):
                        os.write(master, b"\r")
                        output.clear()
                        stage = "restored"
                    elif (stage == "restored" and b"Forked as" in output and program_ready(output)
                          and "HIDDEN_ALTERNATIVE_EXPORT" in painted_text(output)):
                        # Cancel the draft without submitting, then exit normally.
                        os.write(master, b"\x03\x03\x04\x04")
                        stage = "exit"
                    if child.poll() is not None:
                        break
                assert stage == "exit", (mode, stage, output[-1600:])
                assert child.wait(timeout=5) == 0, output[-1600:]
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait(timeout=5)
                os.close(master)
            assert len(requests) == before_requests, "browsing/forking dispatched restored input"
            assert json.loads(ion("--session", image_session, "inspect").stdout) == before, "default tree/fork changed source facts"
            children = set((work / "ion/sessions").rglob("*.sqlite")) - before_paths
            assert len(children) == 1, "default fork lost or duplicated a saved copy"
            copied = json.loads(ion("--session", children.pop(), "inspect").stdout)
            copied_turns = [entry["data"]["turn"] for entry in copied["entries"] if entry["kind"] == "turn_started"]
            assert copied_turns[-1] == latest_turn - 1 and latest_turn not in copied_turns, copied_turns
            assert copied["messages"] == before["messages"]
            assert sentinel.read_text() == "Current workspace — not a historical snapshot. 🦀\n"
        print("Ion fork/clone, safe navigation defaults, selected HTML/text export, provider affinity, terminal control and image-note restoration: OK")
        exercise_workspace_move(work, env)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
