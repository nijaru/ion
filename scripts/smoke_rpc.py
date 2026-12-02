"""Exercise the built long-lived JSONL client against a local streaming route."""

import array
import base64
import fcntl
import hashlib
import json
import os
import select
import socket
import sqlite3
import signal
import struct
import subprocess
import tempfile
import termios
import threading
import time
import zlib
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


root = Path(__file__).resolve().parent.parent
binary = Path(os.environ.get("ION_SMOKE_BIN", root / "target/debug/ion"))
requests = []
summary_requests = []
queue_failure_release = threading.Event()


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.append(body)
        if any(message.get("role") == "system" and isinstance(message.get("content"), str)
               and message["content"].startswith("Summarize the conversation")
               for message in body["messages"]):
            summary_requests.append(body)
            if len(summary_requests) == 1:
                # Recovery must use the upstream reason even beyond the bounded
                # diagnostic prefix, not treat the router's generic text as final.
                payload = json.dumps({"error": {"code": 400, "message": "Provider returned error. " * 30,
                    "metadata": {"raw": "Input length and max_tokens exceed context limit"}}}).encode()
                self.send_response(400)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return
        users = [message for message in body["messages"] if message.get("role") == "user"]
        slow = bool(users) and "SLOW" in str(users[-1].get("content"))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def event(delta, reason=None):
            payload = {"id": "rpc", "choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
            self.wfile.write(b"data: " + json.dumps(payload).encode() + b"\n\n")
            self.wfile.flush()

        try:
            if users and "FAIL_QUEUED" in str(users[-1].get("content")):
                event({"content": "PROVISIONAL"})
                assert queue_failure_release.wait(8), "queued-input fixture was not released"
                event({}, "content_filter")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
                return
            if users and "IO_SETTLEMENT" in str(users[-1].get("content")):
                arguments = {"command": "printf '%s\\n' $$ > io.pid; printf 'OBSERVED_BEFORE_DISCONNECT\\n'; touch io.ready; exec sleep 30", "timeout": 120}
                event({"tool_calls": [
                    {"index": 0, "id": "io-call", "type": "function", "function": {"name": "bash", "arguments": json.dumps(arguments)}},
                    {"index": 1, "id": "unused-io", "type": "function", "function": {"name": "bash", "arguments": json.dumps({"command": "touch io.unused"})}},
                ]}, "tool_calls")
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()
                return
            event({"content": "PROVISIONAL" if slow else "RPC_OK"})
            if slow:
                time.sleep(2)
            event({}, "stop")
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()
        except BrokenPipeError:
            pass

    def log_message(self, *_args):
        pass


def closed_stdout(args, env):
    reader, writer = os.pipe()
    os.close(reader)
    try:
        return subprocess.run([binary, *args], env=env, stdout=writer, stderr=subprocess.PIPE, timeout=8)
    finally:
        os.close(writer)


def send(child, command):
    child.stdin.write(json.dumps(command).encode() + b"\n")
    child.stdin.flush()


def read(child):
    assert select.select([child.stdout], [], [], 8)[0], "RPC output timed out"
    line = child.stdout.readline()
    assert line, f"RPC ended unexpectedly: {child.poll()}"
    return json.loads(line)


def until(child, predicate):
    records = []
    while True:
        record = read(child)
        records.append(record)
        if predicate(record):
            return records


def read_response(child):
    # Sequential command replies can interleave with live-view invalidations.
    return until(child, lambda record: record["type"] == "response")[-1]


def until_all(child, *predicates):
    records = []
    remaining = list(predicates)
    while remaining:
        record = read(child)
        records.append(record)
        remaining = [predicate for predicate in remaining if not predicate(record)]
    return records


def returned_prompt(record, text, attachments=()):
    # Host returns the literal editor input, not its expanded/prepared Message.
    assert record["input"] == {"Prompt": {"text": text, "attachments": list(attachments)}}, record


def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)


def tiny_png():
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(b"\x00\xff\x00\x00\xff"))
            + chunk(b"IEND", b""))


def exercise_saved_plan(work, base_env, endpoint):
    cwd = work / "saved-plan-rpc"
    cwd.mkdir()
    env = dict(base_env, ION_HOME=str(cwd / "ion"))
    configured = {"provider": "rpc-repair", "model": "fixture"}
    plan = {"provider": "chatgpt-plan-" + "3" * 32, "model": "missing-fixture"}
    ordinary, saved = cwd / "ordinary.sqlite", cwd / "plan.sqlite"

    def ion(*args):
        return subprocess.run([binary, "--cwd", cwd, *args], env=env, check=True,
                              capture_output=True, timeout=10).stdout

    subprocess.run([binary, "use", configured["provider"], configured["model"], "--endpoint", endpoint,
                    "--wire", "chat-completions"], env=env, check=True, capture_output=True, timeout=10)
    ion("--session", ordinary, "run", "ORDINARY_RPC_HISTORY")
    ion("--session", saved, "run", "PLAN_RPC_HISTORY")
    with closing(sqlite3.connect(saved)) as db, db:
        db.execute("INSERT INTO entries(body) VALUES (?)", (json.dumps({
            "kind": "model_selected", "data": {"model": plan},
        }).encode(),))
    original = {path: ion("--session", path, "inspect") for path in (ordinary, saved)}
    before = len(requests)
    child = subprocess.Popen([binary, "--cwd", cwd, "--session", saved, "rpc"], env=env,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
    try:
        ready = read(child)
        assert ready["type"] == "ready" and ready["session"] == json.loads(original[saved])["id"]

        def call(kind, **fields):
            send(child, {"id": kind, "type": kind, **fields})
            reply = read_response(child)
            assert reply["id"] == kind and reply["success"], reply
            return reply.get("data")

        assert call("get_state")["model"] == plan
        assert call("inspect") == json.loads(original[saved])
        models = {(row["provider"], row["model"]) for row in call("list_models")}
        assert (plan["provider"], plan["model"]) in models
        assert (configured["provider"], configured["model"]) in models
        send(child, {"id": "repair-input", "type": "prompt", "message": "  RETAIN_RPC_DRAFT 🦀  "})
        returned = until(child, lambda r: r.get("id") == "repair-input" and r["type"] == "uncommitted_prompt")[-1]
        returned_prompt(returned, "  RETAIN_RPC_DRAFT 🦀  ")
        assert call("switch_session", session=str(ordinary))["model"] == configured
        assert call("switch_session", session=str(saved))["model"] == plan
        assert all(ion("--session", path, "inspect") == original[path] for path in original)
        assert len(requests) == before and not (cwd / "ion/chatgpt").exists()
        assert call("set_model", **configured)["model"] == configured
        assert len(requests) == before, "model repair must not replay the returned input"
        send(child, {"id": "explicit", "type": "prompt", "message": "RPC_REPAIRED"})
        assert until(child, lambda r: r["type"] == "turn_end")[-1]["status"] == "completed"
        assert len(requests) == before + 1
        assert requests[-1]["messages"][-1]["content"] == "RPC_REPAIRED"
        assert "RETAIN_RPC_DRAFT" not in str(requests[-1])
    finally:
        child.stdin.close()
        assert child.wait(timeout=8) == 0, child.stderr.read()
    assert json.loads(ion("--session", saved, "inspect"))["last_model"] == configured
    print("RPC saved plan: offline history and model inventory, refused input, exact repair without replay: OK")


with tempfile.TemporaryDirectory(prefix="ion-rpc-") as temporary:
    work = Path(temporary)
    workspace = work / "workspace"
    workspace.mkdir()
    (workspace / ".git").mkdir()
    (workspace / "pixel.png").write_bytes(tiny_png())
    prompts = workspace / ".ion" / "prompts"
    prompts.mkdir(parents=True)
    (prompts / "check.md").write_text("Check $1.\n")
    env = {key: os.environ[key] for key in ("PATH", "SHELL", "TMPDIR") if key in os.environ}
    env.update(HOME=str(work / "home"), ION_HOME=str(work / "ion"), XDG_CONFIG_HOME=str(work / "config"), XDG_STATE_HOME=str(work / "state"))
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    child = None
    try:
        endpoint = f"http://127.0.0.1:{server.server_port}/v1/chat/completions"
        exercise_saved_plan(work, env, endpoint)
        requests.clear()
        subprocess.run([binary, "use", "rpc-smoke", "rpc-model", "--endpoint", endpoint, "--wire", "chat-completions", "--images", "--context-window", "131072", "--max-output-tokens", "512"], env=env, check=True, capture_output=True)
        subprocess.run([binary, "use", "rpc-alt", "alt-model", "--endpoint", endpoint, "--wire", "chat-completions", "--images", "--context-window", "262144", "--max-output-tokens", "1024"], env=env, check=True, capture_output=True)
        # Even a custom route's window must constrain the real coding entry point.
        capacity_workspace = work / "capacity"
        capacity_workspace.mkdir()
        subprocess.run([binary, "use", "rpc-bounded", "tiny", "--endpoint", endpoint, "--wire", "chat-completions", "--context-window", "1", "--max-output-tokens", "1"], env=env, check=True, capture_output=True)
        bounded = subprocess.run([binary, "--cwd", capacity_workspace, "run", "MUST_NOT_DISPATCH"], env=env, capture_output=True, timeout=8)
        assert bounded.returncode == 1 and not requests, (bounded.stderr, requests)
        subprocess.run([binary, "use", "rpc-small", "small", "--endpoint", endpoint, "--wire", "chat-completions", "--context-window", "8192", "--max-output-tokens", "512"], env=env, check=True, capture_output=True)
        small = subprocess.run([binary, "--cwd", capacity_workspace, "--tools", "read", "run", "SMALL_CONTEXT"], env=env, capture_output=True, timeout=8)
        assert small.returncode == 0 and b"RPC_OK" in small.stdout, small.stderr
        assert len(requests) == 1 and 0 < requests[0]["max_completion_tokens"] <= 512, requests
        requests.clear()
        subprocess.run([binary, "use", "rpc-smoke", "rpc-model"], env=env, check=True, capture_output=True)
        # Publication fails normally; a committed selection is not rolled back.
        listing_failure = closed_stdout(["models"], env)
        confirmation_failure = closed_stdout(["use", "rpc-alt", "alt-model"], env)
        applied = json.loads((work / "ion/models.json").read_text())
        assert applied["default"] == {"provider": "rpc-alt", "model": "alt-model"}, applied
        for failure in (listing_failure, confirmation_failure):
            assert failure.returncode == 1 and b"panicked" not in failure.stderr, failure
            assert failure.stderr, "CLI did not report its publication failure"
        subprocess.run([binary, "use", "rpc-smoke", "rpc-model"], env=env, check=True, capture_output=True)
        # A settled, owned Session: never detach a live SQLite file from its WAL.
        controls = "\t\n\x1b\x07\x85\x9b\x7f"
        locator = "LOCATOR" + controls + "雪"
        model_id = "MODEL" + controls + "雪"
        selected = subprocess.run([binary, "use", "rpc-text", model_id, "--endpoint", endpoint, "--wire", "chat-completions"], env=env, check=True, capture_output=True).stdout.decode()
        directory = work / "ion/sessions" / hashlib.sha256(os.fsencode(workspace.resolve())).hexdigest()
        directory.mkdir(parents=True)
        fixture = directory / (locator + ".sqlite")
        subprocess.run([binary, "--cwd", workspace, "--session", fixture, "run", "TEXT_PREVIEW"], env=env, check=True, capture_output=True)
        exact = json.loads(subprocess.run([binary, "--cwd", workspace, "--session", fixture, "inspect"], env=env, check=True, capture_output=True).stdout)
        assert exact["last_model"]["model"] == model_id, exact
        config = json.loads((work / "ion/models.json").read_text())
        assert config["default"]["model"] == model_id, config
        assert next(route for route in config["custom"] if route["provider"] == "rpc-text")["model"] == model_id, config
        probe = subprocess.Popen([binary, "--cwd", workspace, "--session", fixture, "rpc"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        try:
            assert read(probe)["type"] == "ready"
            send(probe, {"id": "text-list", "type": "list_sessions"})
            entries = read_response(probe)["data"]
            entry = next(item for item in entries if item["id"] == exact["id"])
            assert entry["model"]["model"] == model_id, entry
            send(probe, {"id": "text-inspect", "type": "inspect"})
            assert read_response(probe)["data"] == exact
        finally:
            probe.stdin.close()
            assert probe.wait(timeout=8) == 0, probe.stderr.read()
        rows = subprocess.run([binary, "--cwd", workspace, "sessions"], env=env, check=True, capture_output=True).stdout.decode()
        expected = f"{exact['id']}\t\t1 turn(s)\trpc-text/MODEL       雪\tTEXT_PREVIEW\n"
        assert rows == expected, f"plain sessions row integrity fault: {rows!r}"
        by_identity = json.loads(subprocess.run([binary, "--cwd", workspace, "--session", exact["id"], "inspect"], env=env, check=True, capture_output=True).stdout)
        assert by_identity == exact
        assert selected == "Selected rpc-text/MODEL       雪\n", repr(selected)
        listing = subprocess.run([binary, "models"], env=env, check=True, capture_output=True).stdout.decode()
        assert "rpc-text/MODEL       雪\t" in listing, repr(listing)
        assert not any(ord(ch) < 32 and ch not in "\t\n" or 127 <= ord(ch) <= 159 for ch in listing), repr(listing)
        subprocess.run([binary, "use", "rpc-smoke", "rpc-model"], env=env, check=True, capture_output=True)
        requests.clear()
        resource_workspace = work / ("RESOURCE" + controls + "雪")
        resource_prompts = resource_workspace / ".ion/prompts"
        resource_prompts.mkdir(parents=True)
        (resource_prompts / "plain.md").write_text("Ordinary Unicode 雪\n")
        resource_rows = subprocess.run([binary, "--cwd", resource_workspace, "--approve-project-resources", "resources"], env=env, check=True, capture_output=True).stdout.decode()
        expected_path = str((resource_prompts / "plain.md").resolve()).replace(controls, "       ")
        assert resource_rows == f"prompt\tplain\tOrdinary Unicode 雪\t{expected_path}\n", repr(resource_rows)
        command = "COMMAND" + controls + "雪"
        argument = "ARG" + controls + "雪"
        subprocess.run([binary, "mcp", "add", "text-smoke", command, argument], env=env, check=True, capture_output=True)
        mcp_config = (work / "ion/mcp.json").read_text()
        assert json.loads(mcp_config)["servers"]["text-smoke"] == {"command": command, "args": [argument]}, mcp_config
        mcp_rows = subprocess.run([binary, "mcp", "list"], env=env, check=True, capture_output=True).stdout.decode()
        assert mcp_rows == "text-smoke\tdirect\tCOMMAND       雪 ARG       雪\n", repr(mcp_rows)
        subprocess.run([binary, "mcp", "remove", "text-smoke"], env=env, check=True, capture_output=True)
        child = subprocess.Popen([binary, "--cwd", workspace, "--approve-project-resources", "rpc"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        ready = read(child)
        assert ready["type"] == "ready" and ready["cwd"] == str(workspace.resolve()), ready
        session = ready["session"]
        initial = json.loads(subprocess.check_output([binary, "--session", session, "inspect"], env=env))
        assert [entry["kind"] for entry in initial["entries"]] == ["model_selected"], initial

        child.stdin.write(b"{bad}\n")
        child.stdin.flush()
        assert read_response(child)["command"] == "parse"
        send(child, {"id": "resources", "type": "list_resources"})
        resources = read_response(child)
        assert resources["id"] == "resources" and resources["success"]
        assert resources["data"]["prompts"][0]["name"] == "check"

        send(child, {"id": "obsolete-images", "type": "prompt", "message": "Never silently drop", "images": ["private.png"]})
        obsolete = read_response(child)
        assert obsolete["id"] == "obsolete-images" and not obsolete["success"] and "unknown field" in obsolete["error"], obsolete

        send(child, {"id": "missing-image", "type": "prompt", "message": "Look", "attachments": [{"type": "image_file", "path": "missing.png"}]})
        rejected = read_response(child)
        assert rejected["id"] == "missing-image" and rejected["success"] is False
        returned = read(child)
        assert returned["type"] == "uncommitted_prompt" and returned["id"] == "missing-image", returned
        returned_prompt(returned, "Look", [{"ImageFile": "missing.png"}])
        send(child, {"id": "empty-state", "type": "get_state"})
        assert read_response(child)["data"]["entries"] == len(initial["entries"])
        assert json.loads(subprocess.check_output([binary, "--session", session, "inspect"], env=env)) == initial

        before_shell = len(requests)
        for command in ({"command": "  "}, {"command": "touch forbidden", "exclude_from_context": "false"}):
            send(child, {"id": "invalid-shell", "type": "shell", **command})
            refused = read_response(child)
            assert refused["id"] == "invalid-shell" and not refused["success"], refused
        for identity, excluded in (("RPC_SHELL_SHARED", False), ("RPC_SHELL_PRIVATE", True)):
            send(child, {"id": identity, "type": "shell", "command": f"printf '{identity}\\n'", "exclude_from_context": excluded})
            ack = read_response(child)
            assert ack["id"] == identity and ack["success"] and ack["data"]["disposition"] == "started", ack
            ended = until(child, lambda r: r["type"] == "shell_end")[-1]
            assert ended["id"] == identity and ended["status"] == "completed", ended
            assert ended["outcome"]["kind"] == "observed" and not ended["outcome"]["output"]["is_error"], ended
            assert ended["outcome"]["output"]["value"]["stdout"] == identity + "\n", ended
        send(child, {"id": "exit-error", "type": "shell", "command": "printf failure >&2; exit 7", "exclude_from_context": True})
        assert read_response(child)["success"]
        ended = until(child, lambda r: r["type"] == "shell_end")[-1]
        assert ended["id"] == "exit-error" and ended["status"] == "failed" and ended["outcome"]["output"]["is_error"], ended
        assert ended["outcome"]["output"]["value"]["exit_code"] == 7 and ended["outcome"]["output"]["value"]["stderr"] == "failure", ended
        assert len(requests) == before_shell, "direct shell requested model generation"

        send(child, {"id": "reasoning-high", "type": "set_reasoning", "effort": "high"})
        chosen = read_response(child)
        assert chosen["success"] and chosen["data"]["reasoning"] == "high", chosen
        send(child, {"id": "reasoning-unsupported", "type": "set_reasoning", "effort": "budget:128"})
        assert not read_response(child)["success"]
        send(child, {"id": "reasoning-state", "type": "get_state"})
        assert read_response(child)["data"]["reasoning"] == "high"
        assert len(requests) == before_shell, "reasoning selection requested generation"
        send(child, {"id": "first", "type": "prompt", "message": "/check RPC"})
        records = until(child, lambda r: r["type"] == "turn_end")
        accepted = [r for r in records if r.get("id") == "first"]
        assert len(accepted) == 1 and accepted[0]["success"]
        assert records[-1]["status"] == "completed"
        assert records[-1]["text"] == "RPC_OK", records[-1]
        if records[-1]["progress_complete"]:
            assert any(r["type"] == "final" and r["text"] == "RPC_OK" for r in records)
            committed = [r for r in records if r["type"] == "assistant_committed"]
            assert len(committed) == 1 and committed[0]["turn"] == accepted[0]["data"]["turn"], records
            assert "RPC_OK" in str(committed[0]["content"]), committed
            assert records.index(committed[0]) < next(i for i, r in enumerate(records) if r["type"] == "final"), records
        else:
            assert any(r["type"] == "publication_gap" for r in records), records
            send(child, {"id": "first-resync", "type": "inspect"})
            view = until(child, lambda r: r.get("id") == "first-resync")[-1]["data"]
            committed = [entry for entry in view["entries"] if entry["kind"] == "assistant" and entry["data"]["turn"] == accepted[0]["data"]["turn"]]
            assert len(committed) == 1 and "RPC_OK" in str(committed[0]), committed
        assert requests[0]["reasoning_effort"] == "high", requests[0]
        assert requests[0]["max_completion_tokens"] == 512, requests[0]
        assert "Check RPC." in str(requests[0]["messages"])
        assert "RPC_SHELL_SHARED" in str(requests[0]["messages"]), requests[0]["messages"]
        assert "RPC_SHELL_PRIVATE" not in str(requests[0]["messages"]), requests[0]["messages"]

        send(child, {"id": "metadata-name", "type": "set_name", "name": "RPC_METADATA"})
        assert read_response(child)["success"]
        send(child, {"id": "metadata-before", "type": "inspect"})
        metadata_before = read_response(child)["data"]
        for field in (42, False, [], {}):
            send(child, {"id": "invalid-name", "type": "set_name", "name": field})
            refused = read_response(child)
            assert not refused["success"], refused
        first_turn = accepted[0]["data"]["turn"]
        for field in ("true", 1, None, [], {}):
            send(child, {"id": "invalid-fork", "type": "fork", "turn": first_turn, "after": field})
            refused = read_response(child)
            assert not refused["success"], refused
        send(child, {"id": "metadata-after", "type": "inspect"})
        metadata_after = read_response(child)["data"]
        assert metadata_after["name"] == "RPC_METADATA"
        assert metadata_after["entries"] == metadata_before["entries"], (metadata_before, metadata_after)
        send(child, {"id": "metadata-state", "type": "get_state"})
        assert read_response(child)["data"]["session"] == session, "malformed fork switched Session"
        for clear in ({"name": None}, {}):
            send(child, {"id": "clear-name", "type": "set_name", **clear})
            cleared = read_response(child)
            assert cleared["success"] and cleared["data"]["name"] is None, cleared

        send(child, {"id": "fragment-parent", "type": "prompt", "message": "SLOW"})
        until(child, lambda r: r.get("id") == "fragment-parent")
        fragmented = json.dumps({"id": "fragment-state", "type": "get_state"}).encode()
        child.stdin.write(fragmented[:-2])
        child.stdin.flush()
        # Progress and completion must not discard an unfinished command frame.
        records = until(child, lambda r: r["type"] == "turn_end")
        assert records[-1]["status"] == "completed", records
        child.stdin.write(fragmented[-2:] + b"\n")
        child.stdin.flush()
        state = read_response(child)
        assert state.get("id") == "fragment-state" and state["success"], state
        assert state["data"]["busy"] is False, state

        # Shrinking needs more than one eligible settled prefix; a refusal at
        # the smallest cut must remain an error rather than repeat that input.
        for index in range(4):
            send(child, {"id": f"capacity-seed-{index}", "type": "prompt", "message": f"CAPACITY_SEED_{index} " * 64})
            seeded = until(child, lambda record: record["type"] == "turn_end")[-1]
            assert seeded["status"] == "completed", seeded
        focus = 'Keep "雪" API decisions, @paths and /commands\nwithout new work'
        calls_before_compact = len(requests)
        for invalid in [None, 1, False, []]:
            send(child, {"id": "bad-compact", "type": "compact", "instructions": invalid})
            rejected = read_response(child)
            assert rejected["id"] == "bad-compact" and not rejected["success"], rejected
        assert len(requests) == calls_before_compact, "invalid focus reached the model"
        send(child, {"id": "compact", "type": "compact", "instructions": focus})
        compact_ack = read_response(child)
        assert compact_ack["id"] == "compact" and compact_ack["success"]
        assert compact_ack["data"]["disposition"] == "started", compact_ack
        compact_records = until(child, lambda r: r["type"] == "compact_end")
        assert compact_records[-1]["id"] == "compact"
        assert compact_records[-1]["status"] == "completed", compact_records
        reductions = [record for record in compact_records if record["type"] == "context_compaction_retry"]
        assert len(reductions) == 1 and reductions[0]["next_through_entry"] < reductions[0]["through_entry"], compact_records
        assert len(summary_requests) >= 2, "wrapped rejection did not reach summary recovery"
        assert len(json.dumps(summary_requests[1]["messages"])) < len(json.dumps(summary_requests[0]["messages"])), "summary input did not shrink"
        assert all(request["model"] == summary_requests[0]["model"] and not request.get("tools")
                   and any(focus in str(message["content"]) for message in request["messages"] if message["role"] == "user")
                   for request in summary_requests), summary_requests
        assert requests[-1]["reasoning_effort"] == "high" and not requests[-1].get("tools"), requests[-1]

        inline = {"type": "image", "mime_type": "image/png", "data": base64.b64encode(tiny_png()).decode()}
        send(child, {"id": "bad-inline", "type": "prompt", "message": "Look", "attachments": [{**inline, "mime_type": "image/jpeg"}]})
        rejected = read_response(child)
        assert rejected["id"] == "bad-inline" and rejected["success"] is False
        send(child, {"id": "inline", "type": "prompt", "message": "", "attachments": [inline]})
        records = until(child, lambda r: r["type"] == "turn_end")
        assert records[-1]["status"] == "completed", records
        latest = [message for message in requests[-1]["messages"] if message["role"] == "user"][-1]["content"]
        assert len(latest) == 1 and latest[0]["type"] == "image_url", latest
        assert latest[0]["image_url"]["url"].startswith("data:image/png;base64,"), latest
        send(child, {"id": "inline-inspect", "type": "inspect"})
        inspected = read_response(child)
        assert inspected["success"] and "base64 image data omitted" in str(inspected["data"])

        send(child, {"id": "follow-parent", "type": "prompt", "message": "SLOW"})
        until(child, lambda r: r.get("id") == "follow-parent")
        send(child, {"id": "follow-child", "type": "follow_up", "message": "AFTER", "attachments": [inline]})
        queued = until(child, lambda r: r.get("id") == "follow-child")[-1]
        assert queued["success"] and queued["data"]["disposition"] == "queued", queued
        parent_records = until(child, lambda r: r["type"] == "turn_end")
        assert parent_records[-1]["status"] == "completed"
        follow_records = until(child, lambda r: r["type"] == "turn_end")
        started = [r for r in follow_records if r["type"] == "follow_up_started"]
        assert len(started) == 1 and started[0]["id"] == "follow-child", follow_records
        assert follow_records[-1]["status"] == "completed"
        latest = [message for message in requests[-1]["messages"] if message["role"] == "user"][-1]["content"]
        assert latest[0] == {"type": "text", "text": "AFTER"} and latest[1]["type"] == "image_url", latest

        # Failure returns unattempted follow-ups, not fictitious stop requests.
        before_failure = len(requests)
        send(child, {"id": "failed-parent", "type": "prompt", "message": "FAIL_QUEUED"})
        until(child, lambda r: r.get("id") == "failed-parent")
        send(child, {"id": "after-failure", "type": "follow_up", "message": "  NEVER_ATTEMPTED 雪\n"})
        assert until(child, lambda r: r.get("id") == "after-failure")[-1]["success"]
        queue_failure_release.set()
        records = until_all(child, lambda r: r["type"] == "turn_end", lambda r: r["type"] == "uncommitted_follow_up")
        ended = next(r for r in records if r["type"] == "turn_end")
        assert ended["status"] == "failed" and not ended["stop_requested"], ended
        returned = next(r for r in records if r["type"] == "uncommitted_follow_up")
        assert returned["id"] == "after-failure" and returned["reason"] == "predecessor_failed", returned
        returned_prompt(returned, "  NEVER_ATTEMPTED 雪\n")
        assert len(requests) == before_failure + 1, "failure dispatched queued input"
        send(child, {"id": "failure-history", "type": "inspect"})
        inspected = read_response(child)
        assert "NEVER_ATTEMPTED" not in str(inspected["data"]), inspected

        failed_workspace = work / "headless-failed-queue"
        failed_workspace.mkdir()
        before_failure = len(requests)
        failed = subprocess.run([binary, "--cwd", failed_workspace, "run", "FAIL_QUEUED", "NEVER_ATTEMPTED"], env=env, capture_output=True, timeout=8)
        assert failed.returncode != 0, failed
        assert b"preceding work failed" in failed.stderr and b"turn was cancelled" not in failed.stderr, failed.stderr
        assert len(requests) == before_failure + 1, "headless failure dispatched queued input"
        retained = json.loads(subprocess.run([binary, "--cwd", failed_workspace, "--continue", "inspect"], env=env, check=True, capture_output=True).stdout)
        assert "NEVER_ATTEMPTED" not in str(retained), retained

        before_parent = len(requests)
        send(child, {"id": "cancel-parent", "type": "prompt", "message": "SLOW"})
        until(child, lambda r: r.get("id") == "cancel-parent")
        deadline = time.monotonic() + 8
        while len(requests) == before_parent:
            assert time.monotonic() < deadline, "cancel-parent request did not reach the fixture"
            time.sleep(0.01)
        assert len(requests) == before_parent + 1
        before_abort = len(requests)
        send(child, {"id": "after-abort", "type": "follow_up", "message": "AFTER_ABORT", "attachments": [inline]})
        assert until(child, lambda r: r.get("id") == "after-abort")[-1]["success"]
        send(child, {"id": "cancel-parent-now", "type": "abort"})
        parent_records = until_all(child, lambda r: r["type"] == "turn_end", lambda r: r["type"] == "uncommitted_follow_up")
        assert any(r.get("id") == "cancel-parent-now" and r.get("success") for r in parent_records)
        assert next(r for r in parent_records if r["type"] == "turn_end")["status"] == "cancelled", parent_records
        returned = next(r for r in parent_records if r["type"] == "uncommitted_follow_up")
        assert returned["id"] == "after-abort", returned
        returned_prompt(returned, "AFTER_ABORT", [{"ImageBytes": {"bytes": inline["data"], "mime_type": inline["mime_type"]}}])
        send(child, {"id": "after-abort-state", "type": "get_state"})
        state_records = until(child, lambda r: r.get("id") == "after-abort-state")
        assert not any(r["type"] == "follow_up_started" for r in state_records), state_records
        assert not state_records[-1]["data"]["busy"] and state_records[-1]["data"]["follow_ups"] == 0, state_records
        assert len(requests) == before_abort, "abort dispatched returned input"
        send(child, {"id": "resubmit-after-abort", "type": "prompt", "message": "AFTER_ABORT", "attachments": [inline]})
        assert until(child, lambda r: r["type"] == "turn_end")[-1]["status"] == "completed"
        assert len(requests) == before_abort + 1, "explicit resubmission did not dispatch exactly once"

        send(child, {"id": "vision-turn", "type": "prompt", "message": "SLOW"})
        until(child, lambda r: r.get("id") == "vision-turn")
        send(child, {"id": "vision-steer", "type": "steer", "message": "Inspect the image", "attachments": [{"type": "image_file", "path": "pixel.png"}]})
        steered = until(child, lambda r: r.get("id") == "vision-steer")[-1]
        assert steered["success"], steered
        records = until(child, lambda r: r["type"] == "turn_end")
        assert records[-1]["status"] == "completed", records[-1]
        if records[-1]["progress_complete"]:
            commits = [r for r in records if r["type"] in {"assistant_committed", "steering_committed"}]
            assert [r["type"] for r in commits] == ["assistant_committed", "steering_committed", "assistant_committed"], records
            assert "Inspect the image" in str(commits[1]["input"]["content"]), commits
        else:
            assert any(r["type"] == "publication_gap" for r in records), records
            send(child, {"id": "steering-resync", "type": "inspect"})
            view = until(child, lambda r: r.get("id") == "steering-resync")[-1]["data"]
            commits = [entry for entry in view["entries"] if entry["kind"] in {"assistant", "steering"} and entry["data"]["turn"] == records[-1]["turn"]]
            assert [entry["kind"] for entry in commits] == ["assistant", "steering", "assistant"], commits
            assert "Inspect the image" in str(commits[1]), commits
        latest = [message for message in requests[-1]["messages"] if message["role"] == "user"][-1]["content"]
        assert latest[0] == {"type": "text", "text": "Inspect the image"}, latest
        pictures = [part for part in latest if part["type"] == "image_url"]
        assert len(pictures) == 1 and pictures[0]["image_url"]["url"] == "data:image/png;base64," + inline["data"], latest
        assert {"type": "text", "text": "Attached image file: " + json.dumps(str(workspace.resolve() / "pixel.png"))} in latest, latest
        send(child, {"id": "vision-inspect", "type": "inspect"})
        inspected = read_response(child)
        assert inspected["success"] and "base64 image data omitted" in str(inspected["data"])

        send(child, {"id": "state", "type": "get_state"})
        state = read_response(child)
        assert state["id"] == "state" and state["data"]["busy"] is False
        send(child, {"id": "slow", "type": "prompt", "message": "SLOW"})
        until(child, lambda r: r.get("id") == "slow")
        send(child, {"id": "blocked", "type": "new_session"})
        blocked = until(child, lambda r: r.get("id") == "blocked")[-1]
        assert blocked["success"] is False  # A running Turn owns its Session.
        send(child, {"id": "busy-reasoning", "type": "set_reasoning", "effort": "low"})
        assert not until(child, lambda r: r.get("id") == "busy-reasoning")[-1]["success"]
        send(child, {"id": "clear-me", "type": "follow_up", "message": "NEVER"})
        assert until(child, lambda r: r.get("id") == "clear-me")[-1]["success"]
        send(child, {"id": "clear", "type": "clear_queue"})
        cleared = until(child, lambda r: r.get("id") == "clear")[-1]
        assert cleared["success"] and cleared["data"]["recovery"] == "input_return_events", cleared
        returned = until(child, lambda r: r["type"] == "uncommitted_follow_up")[-1]
        assert returned["id"] == "clear-me" and returned["reason"] == "cleared", returned
        returned_prompt(returned, "NEVER")
        send(child, {"id": "abort", "type": "abort"})
        records = until(child, lambda r: r["type"] == "turn_end")
        assert any(r.get("id") == "abort" and r["success"] for r in records)
        assert records[-1]["status"] == "cancelled", records

        send(child, {"id": "model-alt", "type": "set_model", "provider": "rpc-alt", "model": "alt-model"})
        changed = read_response(child)
        assert changed["success"] and changed["data"]["model"]["provider"] == "rpc-alt", changed
        send(child, {"id": "model-inspect", "type": "inspect"})
        inspected = read_response(child)
        assert inspected["success"] and inspected["data"]["last_model"]["provider"] == "rpc-alt", inspected
        source_before_clone = inspected["data"]
        def logical_id(path):
            with sqlite3.connect(path) as connection:
                return json.loads(connection.execute("SELECT header FROM session WHERE id=1").fetchone()[0])["id"]
        database = next(path for path in (work / "ion").rglob("*.sqlite") if logical_id(path) == session)
        # Adding a route normally changes the global default. Restore it before
        # other tests create Sessions; the active route is unchanged throughout.
        subprocess.run([binary, "use", "rpc-plain", "plain", "--endpoint", endpoint,
                        "--wire", "llama-cpp-no-thinking"], env=env, check=True, capture_output=True)
        subprocess.run([binary, "use", "rpc-smoke", "rpc-model"], env=env, check=True, capture_output=True)
        with sqlite3.connect(database) as connection:
            connection.execute("CREATE TRIGGER refuse_model BEFORE INSERT ON entries "
                               "WHEN json_extract(CAST(NEW.body AS TEXT), '$.kind') = 'reasoning_selected' "
                               "BEGIN SELECT RAISE(ABORT, 'injected effort publication failure'); END")
        try:
            send(child, {"id": "model-write-failed", "type": "set_model", "provider": "rpc-plain", "model": "plain"})
            refused = read_response(child)
            assert not refused["success"] and "injected effort publication failure" in refused["error"], refused
            send(child, {"id": "model-after-write-fault", "type": "get_state"})
            retained = read_response(child)["data"]
            assert retained["model"]["provider"] == "rpc-alt" and retained["reasoning"] == "high", retained
            send(child, {"id": "facts-after-write-fault", "type": "inspect"})
            assert read_response(child)["data"]["entries"] == source_before_clone["entries"]
        finally:
            with sqlite3.connect(database) as connection:
                connection.execute("DROP TRIGGER refuse_model")

        send(child, {"id": "clone", "type": "clone_session"})
        cloned = read_response(child)
        assert cloned["success"] and cloned["data"]["session"] != session, cloned
        assert cloned["data"]["model"]["provider"] == "rpc-alt", cloned
        send(child, {"id": "clone-inspect", "type": "inspect"})
        clone_view = read_response(child)
        assert clone_view["success"], clone_view
        assert clone_view["data"]["entries"] == source_before_clone["entries"], clone_view
        assert clone_view["data"]["cwd"] == source_before_clone["cwd"], clone_view
        assert clone_view["data"]["last_model"]["provider"] == "rpc-alt", clone_view
        assert clone_view["data"]["reasoning"] == "High", clone_view
        before_switch = len(requests)
        send(child, {"id": "model-adjusted", "type": "set_model", "provider": "rpc-plain", "model": "plain"})
        adjusted = read_response(child)
        assert adjusted["success"] and adjusted["data"] == {
            "model": {"provider": "rpc-plain", "model": "plain"}, "adjusted_reasoning": "off",
        }, adjusted
        send(child, {"id": "adjusted-state", "type": "get_state"})
        assert read_response(child)["data"]["reasoning"] == "off" and len(requests) == before_switch
        send(child, {"id": "clone-source", "type": "switch_session", "session": session})
        source_again = read_response(child)
        assert source_again["success"] and source_again["data"]["session"] == session, source_again
        assert source_again["data"]["model"]["provider"] == "rpc-alt", source_again

        settings = work / "ion/models.json"
        original_settings = settings.read_bytes()
        stale = json.loads(original_settings)
        missing = {"provider": "rpc-smoke", "model": "rpc-model"}
        assert stale["default"] == missing
        stale["custom"] = [route for route in stale["custom"] if route["provider"] != "rpc-smoke"]
        settings.write_text(json.dumps(stale))
        unchanged = settings.read_bytes()
        send(child, {"id": "new-current", "type": "new_session"})
        current = read_response(child)
        assert current["success"] and current["data"]["session"] != session, current
        assert current["data"]["model"] == source_again["data"]["model"], current
        assert current["data"]["unavailable_default"] == missing, current
        assert len(requests) == before_switch and settings.read_bytes() == unchanged
        stale["custom"] = [route for route in stale["custom"] if route["provider"] != "rpc-alt"]
        settings.write_text(json.dumps(stale))
        databases = set((work / "ion").rglob("*.sqlite"))
        send(child, {"id": "new-no-current", "type": "new_session"})
        failed = read_response(child)
        assert not failed["success"] and "no configured route for rpc-alt/alt-model" in failed["error"], failed
        send(child, {"id": "unchanged-after-refusal", "type": "get_state"})
        assert read_response(child)["data"]["session"] == current["data"]["session"]
        assert len(requests) == before_switch and set((work / "ion").rglob("*.sqlite")) == databases
        settings.write_bytes(original_settings)

        (prompts / "late.md").write_text("A later prompt.\n")
        send(child, {"id": "new", "type": "new_session"})
        fresh = read_response(child)
        assert fresh["success"] and fresh["data"]["session"] != session, fresh
        assert fresh["data"]["model"]["provider"] == "rpc-smoke", fresh
        send(child, {"id": "new-resources", "type": "list_resources"})
        updated = read_response(child)
        assert updated["success"] and {prompt["name"] for prompt in updated["data"]["prompts"]} == {"check", "late"}, updated
        send(child, {"id": "fresh-prompt", "type": "prompt", "message": "Fresh session"})
        assert until(child, lambda r: r["type"] == "turn_end")[-1]["status"] == "completed"
        assert requests[-1]["model"] == "rpc-model", requests[-1]
        assert "reasoning_effort" not in requests[-1], "new Session inherited effort"
        moved = work / "workspace-moved"
        workspace.rename(moved)
        try:
            send(child, {"id": "switch-unavailable", "type": "switch_session", "session": session})
            failed = read_response(child)
            assert failed["id"] == "switch-unavailable" and failed["success"] is False, failed
            send(child, {"id": "state-after-failed-switch", "type": "get_state"})
            unchanged = read_response(child)
            assert unchanged["success"] and unchanged["data"]["session"] == fresh["data"]["session"], unchanged
            assert unchanged["data"]["model"]["provider"] == "rpc-smoke", unchanged
        finally:
            moved.rename(workspace)
        send(child, {"id": "switch", "type": "switch_session", "session": session})
        switched = read_response(child)
        assert switched["success"] and switched["data"]["session"] == session, switched
        assert switched["data"]["model"]["provider"] == "rpc-alt", switched
        send(child, {"id": "switch-same", "type": "switch_session", "session": session})
        same = read_response(child)
        assert same["success"] and same["data"]["session"] == session, same
        send(child, {"id": "switched-prompt", "type": "prompt", "message": "Switched session"})
        assert until(child, lambda r: r["type"] == "turn_end")[-1]["status"] == "completed"
        assert requests[-1]["model"] == "alt-model", requests[-1]
        assert requests[-1]["max_completion_tokens"] == 1024, requests[-1]

        # The RPC process stays live while the workspace, model, resource
        # grant and attachment scope change together. No work is replayed.
        sibling = work / "second workspace"
        sibling.mkdir()
        (sibling / "AGENTS.md").write_text("SAVED_SECOND_WORKSPACE\n")
        (sibling / "scoped-note.md").write_text("SECOND_WORKSPACE_ATTACHMENT\n")
        subprocess.run([binary, "--cwd", sibling, "run", "SEED_SECOND_WORKSPACE"], env=env, check=True, capture_output=True)
        listed = subprocess.run([binary, "--cwd", sibling, "sessions"], env=env, check=True, capture_output=True, text=True)
        target = listed.stdout.strip().split("\t", 1)[0]
        count = len(requests)
        (sibling / ".ion/prompts").mkdir(parents=True)
        (sibling / ".ion/prompts/alien.md").write_text("UNAPPROVED_DESTINATION_TEMPLATE")
        send(child, {"id": "other-workspace", "type": "switch_session", "session": target})
        other = read_response(child)
        assert other["success"] and other["data"]["session"] == target, other
        assert other["data"]["model"]["provider"] == "rpc-smoke" and len(requests) == count, other
        send(child, {"id": "other-workspace-prompt", "type": "prompt", "message": "/alien", "attachments": [{"type": "file", "path": "scoped-note.md"}]})
        assert until(child, lambda r: r["type"] == "turn_end")[-1]["status"] == "completed"
        model_messages = json.dumps(requests[-1]["messages"])
        assert all(text in model_messages for text in ("SAVED_SECOND_WORKSPACE", "SECOND_WORKSPACE_ATTACHMENT", "SEED_SECOND_WORKSPACE", "/alien")), model_messages
        assert "UNAPPROVED_DESTINATION_TEMPLATE" not in model_messages and "Switched session" not in model_messages, model_messages
        send(child, {"id": "original-workspace", "type": "switch_session", "session": session})
        original = read_response(child)
        assert original["success"] and original["data"]["session"] == session, original
        assert original["data"]["model"]["provider"] == "rpc-alt" and len(requests) == count + 1, original
        child.stdin.close()
        assert child.wait(timeout=8) == 0, child.stderr.read()
        reopened = subprocess.Popen([binary, "--cwd", workspace, "--session", session, "rpc"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        assert read(reopened)["type"] == "ready"
        send(reopened, {"id": "reopened-model", "type": "get_state"})
        selected = read_response(reopened)
        assert selected["success"] and selected["data"]["model"]["provider"] == "rpc-alt", selected
        assert selected["data"]["reasoning"] == "high", selected

        # Context selection is the same shared-control operation as the terminal
        # picker. Verify actual next-request context, not just a reported cursor.
        send(reopened, {"id": "navigation-source", "type": "inspect"})
        navigation_source = read_response(reopened)["data"]
        send(reopened, {"id": "context-source", "type": "get_context"})
        source_context = read_response(reopened)["data"]
        source_position = source_context["position"]
        first_point = next(point for point in source_context["points"] if point["restore_input"])
        marker = workspace / "navigation-state.txt"
        marker.write_text("current files are not historical context\n")
        calls_before_navigation = len(requests)
        send(reopened, {"id": "navigate-before", "type": "navigate_context", "expected": source_position, "head_entry": first_point["head_entry"]})
        navigation = read_response(reopened)
        assert navigation["success"] and navigation["data"]["position"]["session"] == session, navigation
        send(reopened, {"id": "navigate-stale", "type": "navigate_context", "expected": source_position, "head_entry": source_position["head_entry"]})
        assert not read_response(reopened)["success"], "stale preview changed context"
        assert len(requests) == calls_before_navigation, "navigation requested a summary/generation"
        send(reopened, {"id": "alternate", "type": "prompt", "message": "NAVIGATION_ALTERNATE"})
        assert until(reopened, lambda r: r["type"] == "turn_end")[-1]["status"] == "completed"
        actual_messages = json.dumps(requests[-1]["messages"])
        assert "NAVIGATION_ALTERNATE" in actual_messages and "Switched session" not in actual_messages, actual_messages
        send(reopened, {"id": "context-alternate", "type": "get_context"})
        alternate_context = read_response(reopened)["data"]
        assert any(not point["selected_path"] for point in alternate_context["points"]), alternate_context
        send(reopened, {"id": "navigate-return", "type": "navigate_context", "expected": alternate_context["position"], "head_entry": source_position["head_entry"]})
        returned_position = read_response(reopened)["data"]["position"]
        assert marker.read_text() == "current files are not historical context\n"
        send(reopened, {"id": "returned-context", "type": "inspect"})
        returned_view = read_response(reopened)["data"]
        assert returned_view["entries"][:len(navigation_source["entries"])] == navigation_source["entries"]
        assert "NAVIGATION_ALTERNATE" in str(returned_view["entries"])
        assert "NAVIGATION_ALTERNATE" not in str(returned_view["messages"])
        calls_before_reopen = len(requests)
        reopened.stdin.close()
        assert reopened.wait(timeout=8) == 0, reopened.stderr.read()
        reopened = subprocess.Popen([binary, "--cwd", workspace, "--session", session, "rpc"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        assert read(reopened)["type"] == "ready"
        send(reopened, {"id": "durable-context", "type": "get_context"})
        assert read_response(reopened)["data"]["position"] == returned_position, "selection without another prompt was lost on reopen"
        assert len(requests) == calls_before_reopen
        reopened.stdin.close()
        assert reopened.wait(timeout=8) == 0, reopened.stderr.read()
        closing = subprocess.Popen([binary, "--cwd", workspace, "rpc"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        assert read(closing)["type"] == "ready"
        send(closing, {"id": "closing", "type": "prompt", "message": "SLOW"})
        until(closing, lambda r: r.get("id") == "closing")
        send(closing, {"id": "uncommitted", "type": "follow_up", "message": "LATER"})
        assert until(closing, lambda r: r.get("id") == "uncommitted")[-1]["success"]
        closing.stdin.close()
        closed_records = until_all(closing, lambda r: r["type"] == "turn_end", lambda r: r["type"] == "uncommitted_follow_up")
        settled = next(r for r in closed_records if r["type"] == "turn_end")
        assert settled["status"] == "cancelled", settled
        returned = next(r for r in closed_records if r["type"] == "uncommitted_follow_up")
        assert returned["id"] == "uncommitted", returned
        returned_prompt(returned, "LATER")
        assert closing.wait(timeout=8) == 0, closing.stderr.read()
        incomplete = subprocess.run(
            [binary, "--cwd", workspace, "rpc"],
            env=env,
            input=b'{"type":"get_state"}',
            capture_output=True,
            timeout=8,
            check=True,
        )
        records = [json.loads(line) for line in incomplete.stdout.splitlines()]
        assert [record["type"] for record in records] == ["ready", "response"], records
        assert records[1]["command"] == "parse" and "final newline" in records[1]["error"], records
        # Reset only stdin's TCP stream, leaving stdout healthy. Unlike PTY
        # hangup (which can be EOF), this produces an actual OS read error.
        fault_workspace = work / "input-fault"
        fault_workspace.mkdir()
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        feeder = socket.create_connection(listener.getsockname())
        reader, _ = listener.accept()
        listener.close()
        input_fault = None
        native_pid = None
        try:
            input_fault = subprocess.Popen([binary, "--cwd", fault_workspace, "rpc"], env=env, stdin=reader, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
            reader.close()
            fault_session = read(input_fault)["session"]
            before = len(requests)

            def stream_send(command):
                feeder.sendall(json.dumps(command).encode() + b"\n")

            stream_send({"id": "fault-parent", "type": "prompt", "message": "IO_SETTLEMENT"})
            until(input_fault, lambda record: record["type"] == "tool_started")
            deadline = time.monotonic() + 8
            while not (fault_workspace / "io.ready").exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            assert (fault_workspace / "io.ready").exists(), "input-fault native call did not start"
            native_pid = int((fault_workspace / "io.pid").read_text())
            for kind, message in (("steer", "RETAIN_STEERING"), ("follow_up", "RETAIN_FOLLOW_UP")):
                stream_send({"id": kind, "type": kind, "message": message, "attachments": [inline]})
                assert until(input_fault, lambda record: record.get("id") == kind)[-1]["success"]
            feeder.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            feeder.close()
            records = until_all(input_fault, lambda record: record["type"] == "turn_end", lambda record: record["type"] == "uncommitted_steering", lambda record: record["type"] == "uncommitted_follow_up")
            assert input_fault.wait(timeout=8) != 0, "stdin read failure was reported as success"
            assert b"Connection reset" in input_fault.stderr.read()
            terminal = [record for record in records if record["type"] == "turn_end"]
            steering = [record for record in records if record["type"] == "uncommitted_steering"]
            assert len(terminal) == 1 and terminal[0]["status"] == "cancelled", records
            assert len(steering) == 1, records
            returned = next(record for record in records if record["type"] == "uncommitted_follow_up")
            assert returned["id"] == "follow_up", returned
            for record, message in ((steering[0], "RETAIN_STEERING"), (returned, "RETAIN_FOLLOW_UP")):
                returned_prompt(record, message, [{"ImageBytes": {"bytes": inline["data"], "mime_type": inline["mime_type"]}}])
            assert len(requests) == before + 1, "input failure admitted queued work"
            view = json.loads(subprocess.run([binary, "--cwd", fault_workspace, "--session", fault_session, "inspect"], env=env, capture_output=True, check=True).stdout)
            outcomes = {entry["data"]["result"]["call_id"]: entry["data"]["result"]["outcome"] for entry in view["entries"] if entry["kind"] == "tool_result"}
            assert outcomes["io-call"]["state"] == "observed" and outcomes["io-call"]["output"]["value"]["cancelled"] is True, outcomes
            assert outcomes["unused-io"]["state"] == "not_dispatched" and not (fault_workspace / "io.unused").exists(), outcomes
            assert view["unfinished"] is None, view
            try:
                os.kill(native_pid, 0)
            except ProcessLookupError:
                native_pid = None
            else:
                raise AssertionError("native call survived input-fault settlement")
        finally:
            feeder.close()
            reader.close()
            if input_fault is not None and input_fault.poll() is None:
                input_fault.kill()
                input_fault.wait()
            if native_pid is not None:
                try:
                    os.kill(native_pid, 9)
                except ProcessLookupError:
                    pass

        # Expansion must stop at the Host's caller-derived request cap before
        # encoded admission/queue acknowledgement, without poisoning the Turn.
        (prompts / "oversize.md").write_text("$1 $1\n")
        disconnected = subprocess.Popen([binary, "--cwd", workspace, "--approve-project-resources", "rpc"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        pid = None
        try:
            disconnected_session = read(disconnected)["session"]
            before = len(requests)
            send(disconnected, {"type": "prompt", "message": "IO_SETTLEMENT"})
            until(disconnected, lambda record: record["type"] == "tool_started")
            deadline = time.monotonic() + 8
            while not (workspace / "io.ready").exists() and time.monotonic() < deadline:
                time.sleep(0.01)
            assert (workspace / "io.ready").exists(), "native command did not become ready"
            pid = int((workspace / "io.pid").read_text())
            too_large = "/oversize " + "z" * (4 * 1024 * 1024 + 1)
            for kind in ("steer", "follow_up"):
                send(disconnected, {"id": "oversized-" + kind, "type": kind, "message": too_large})
                refused = until(disconnected, lambda record: record.get("id") == "oversized-" + kind)[-1]
                assert refused["success"] is False and "expanded prompt exceeds the 8388608 byte limit" in refused["error"], refused
            send(disconnected, {"id": "valid-steer", "type": "steer", "message": "KEPT_AFTER_REJECTION"})
            assert until(disconnected, lambda record: record.get("id") == "valid-steer")[-1]["success"]
            send(disconnected, {"id": "valid-follow", "type": "follow_up", "message": "KEPT_FOLLOW_UP"})
            assert until(disconnected, lambda record: record.get("id") == "valid-follow")[-1]["success"]
            send(disconnected, {"id": "release-inputs", "type": "clear_queue"})
            cleared = until(disconnected, lambda record: record.get("id") == "release-inputs")[-1]
            assert cleared["success"] and cleared["data"]["recovery"] == "input_return_events", cleared
            recovered = until_all(disconnected, lambda record: record["type"] == "uncommitted_steering", lambda record: record["type"] == "uncommitted_follow_up")
            steering_return = next(record for record in recovered if record["type"] == "uncommitted_steering")
            follow_return = next(record for record in recovered if record["type"] == "uncommitted_follow_up")
            returned_prompt(steering_return, "KEPT_AFTER_REJECTION")
            assert follow_return["id"] == "valid-follow", follow_return
            returned_prompt(follow_return, "KEPT_FOLLOW_UP")
            # Raw originals, prepared messages and metadata now share Host's
            # retained-input allowance. Fill it without assuming the old client's
            # single-copy accounting or an exact number of accepted messages.
            for index in range(8):
                identity = f"budget-follow-{index}"
                send(disconnected, {"id": identity, "type": "follow_up", "message": "q" * (6 * 1024 * 1024)})
                admitted = until(disconnected, lambda record: record.get("id") == identity)[-1]
                if not admitted["success"]:
                    assert "queue is full" in admitted["error"], admitted
                    break
            else:
                raise AssertionError("Host retained-input budget did not fill")
            send(disconnected, {"id": "combined-full", "type": "steer", "message": "s" * (6 * 1024 * 1024)})
            refused = until(disconnected, lambda record: record.get("id") == "combined-full")[-1]
            assert refused["success"] is False and "queue is full" in refused["error"], "steering bypassed the shared pending-input bound"
            disconnected.stdout.close()
            send(disconnected, {"type": "get_state"})
            assert disconnected.wait(timeout=8) != 0, "broken output was reported as success"
            assert b"Broken pipe" in disconnected.stderr.read()
            view = json.loads(subprocess.run([binary, "--cwd", workspace, "--session", disconnected_session, "inspect"], env=env, capture_output=True, check=True).stdout)
            results = [entry["data"]["result"] for entry in view["entries"] if entry["kind"] == "tool_result"]
            assert len(results) == 2, ("native and unused outcomes were not committed on output failure", [entry["kind"] for entry in view["entries"]], view["unfinished"])
            by_call = {result["call_id"]: result["outcome"] for result in results}
            assert by_call["io-call"]["state"] == "observed", results
            assert by_call["unused-io"]["state"] == "not_dispatched" and "output" not in by_call["unused-io"], results
            assert not (workspace / "io.unused").exists(), "disconnect dispatched the unused call"
            output = by_call["io-call"]["output"]["value"]
            assert output["stdout"] == "OBSERVED_BEFORE_DISCONNECT\n" and output["cancelled"] is True, output
            assert output["signal"] is not None and output["wait_error"] is None, output
            assert view["unfinished"] is None and view["entries"][-1]["data"]["reason"] == "cancelled", view
            assert len(requests) == before + 1, "disconnect dispatched another model request"
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                pid = None
            else:
                raise AssertionError("direct native command still exists after RPC exit")
        finally:
            if disconnected.poll() is None:
                disconnected.kill()
                disconnected.wait()
            if pid is not None:
                try:
                    os.kill(pid, 9)
                except ProcessLookupError:
                    pass
            disconnected.stdin.close()
        # Fill physical stdout with a large state response, then request abort
        # or EOF without reading it. Cancellation must settle the native process
        # before publication resumes; later output must remain valid JSONL.
        for stop_mode in ("eof", "abort", "terminate", "hangup"):
            abort = stop_mode == "abort"
            stop_signal = {"terminate":signal.SIGTERM, "hangup":signal.SIGHUP}.get(stop_mode)
            pressure_workspace = work / ("pressure-" + stop_mode)
            pressure_workspace.mkdir()
            pressure = subprocess.Popen([binary, "--cwd", pressure_workspace, "rpc"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
            pressure_pid = None
            try:
                pressure_session = read(pressure)["session"]
                seed = "PRESSURE_HISTORY_" + "x" * 200000
                send(pressure, {"id": "seed", "type": "prompt", "message": seed})
                assert until(pressure, lambda record: record["type"] == "turn_end")[-1]["status"] == "completed"
                send(pressure, {"id": "shell", "type": "shell", "command": "printf '%s\\n' $$ > pressure.pid; touch pressure.ready; exec sleep 30"})
                assert read_response(pressure)["success"]
                deadline = time.monotonic() + 8
                while not (pressure_workspace / "pressure.ready").exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
                assert (pressure_workspace / "pressure.ready").exists(), "backpressure native call did not start"
                pressure_pid = int((pressure_workspace / "pressure.pid").read_text())
                send(pressure, {"id": "blocked-state", "type": "inspect"})
                unread = array.array("i", [0])
                deadline = time.monotonic() + 3
                while time.monotonic() < deadline:
                    fcntl.ioctl(pressure.stdout, termios.FIONREAD, unread, True)
                    if unread[0] >= 4096:
                        break
                    time.sleep(0.01)
                assert unread[0] >= 4096, "stdout did not acquire the large response"
                # No reads here. The response is larger than the pipe capacity.
                if stop_signal is not None:
                    pressure.send_signal(stop_signal)
                elif abort:
                    # Exhaust normal reply admission without consuming stdout.
                    # Refusals must not grow a deferred reply queue, and the
                    # dedicated control lane must still convey abort.
                    for index in range(40):
                        send(pressure, {"id": f"pressure-state-{index}", "type": "get_state"})
                    send(pressure, {"id": "second-inspect", "type": "inspect"})
                    send(pressure, {"id": "pressure-abort", "type": "abort"})
                else:
                    pressure.stdin.close()
                    pressure.stdin = None
                deadline = time.monotonic() + 3
                while time.monotonic() < deadline:
                    try:
                        os.kill(pressure_pid, 0)
                    except ProcessLookupError:
                        pressure_pid = None
                        break
                    time.sleep(0.01)
                assert pressure_pid is None, "stdout backpressure prevented native cancellation/settlement"
                if stop_signal is not None:
                    # Like external SIGINT, termination skips recovery publication;
                    # it must exit without waiting for this unread peer to drain.
                    assert pressure.wait(timeout=5) == 1
                    view = json.loads(subprocess.run([binary, "--cwd", pressure_workspace, "--session", pressure_session, "inspect"], env=env, check=True, capture_output=True).stdout)
                    assert view["unfinished"] is None, view
                    shell = next(entry["data"]["outcome"] for entry in view["entries"] if entry["kind"] == "user_shell_settled")
                    assert shell["kind"] == "observed" and shell["output"]["value"]["cancelled"], shell
                    continue
                if pressure.stdin is not None:
                    pressure.stdin.close()
                    pressure.stdin = None
                output, errors = pressure.communicate(timeout=8)
                assert pressure.returncode == 0, errors
                records = [json.loads(line) for line in output.splitlines()]
                states = [record for record in records if record.get("id") == "blocked-state"]
                assert len(states) == 1, "partial JSON frame was duplicated"
                inputs = [entry["data"]["input"]["content"][0]["Text"] for entry in states[0]["data"]["entries"] if entry["kind"] == "turn_started"]
                assert inputs == [seed], "partial JSON frame was corrupted"
                endings = [record for record in records if record["type"] == "shell_end"]
                assert len(endings) == 1 and endings[0]["status"] == "cancelled", records
                assert endings[0]["outcome"]["output"]["value"]["cancelled"] is True, endings
                if abort:
                    acknowledgements = [record for record in records if record.get("id") == "pressure-abort"]
                    assert len(acknowledgements) == 1 and acknowledgements[0]["success"], records
                    assert not any(record.get("id") == "second-inspect" for record in records), "multiple full views were admitted behind stalled output"
                    states = [record for record in records if str(record.get("id", "")).startswith("pressure-state-")]
                    assert len(states) <= 32, "normal reply admission was unbounded"
                    gaps = [record for record in records if record["type"] == "publication_gap"]
                    assert sum(record["commands_not_admitted"] for record in gaps) >= 9, gaps
                view = json.loads(subprocess.run([binary, "--cwd", pressure_workspace, "--session", pressure_session, "inspect"], env=env, check=True, capture_output=True).stdout)
                assert view["unfinished"] is None, view
            finally:
                if pressure.stdout is not None:
                    pressure.stdout.close()
                if pressure.stdin is not None:
                    pressure.stdin.close()
                if pressure.poll() is None:
                    try:
                        pressure.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        pressure.kill()
                        pressure.wait()
                if pressure_pid is not None:
                    try:
                        os.kill(pressure_pid, 9)
                    except ProcessLookupError:
                        pass
        print("Ion RPC acceptance, compaction, inline images, steering, follow-ups, settlement, backpressure, abort and session clone/control: OK")
    finally:
        if child and child.poll() is None:
            child.kill()
            child.wait()
        if "reopened" in locals() and reopened.poll() is None:
            reopened.kill()
            reopened.wait()
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
