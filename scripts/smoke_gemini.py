"""Qualify the built Gemini adapter against a loopback-only SSE endpoint."""

import base64
import json
import os
import queue
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent
BINARY = Path(os.environ.get("ION_SMOKE_BIN", ROOT / "target/debug/ion"))
NEON = "gemini-4-neon"
ARGON = "gemini-4-argon"
LEGACY = "gemini-2.5-flash"
SIGNATURE = "c2lnbmVkLWNhbGw="
SIGNED = [
    {"text": "A signed thought", "thought": True, "thoughtSignature": "c2lnbmVkLXRob3VnaHQ="},
    {"functionCall": {"name": "write", "args": {"path": "one.txt", "content": "one\n"}, "id": "native_one"}, "thoughtSignature": SIGNATURE},
    {"functionCall": {"name": "write", "args": {"path": "two.txt", "content": "two\n"}}},
    {"text": "Waiting for both results."},
]
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="
MCP_TOOL = "mcp__6_schema__check"
CONST_SCHEMA = {
    "type": "object",
    "properties": {"mode": {"type": "string", "const": "accepted"}},
    "required": ["mode"],
    "additionalProperties": False,
}
COMPATIBILITY_ROUTES = {"/tool-compatibility": NEON, "/legacy-tool-compatibility": LEGACY}
COMPATIBILITY_CALLS = [
    {"functionCall": {"name": "read", "args": {"path": "picture.png"}, "id": "picture"},
     "thoughtSignature": SIGNATURE},
    {"functionCall": {"name": MCP_TOOL, "args": {"mode": "rejected"}, "id": "invalid"}},
    {"functionCall": {"name": MCP_TOOL, "args": {"mode": "accepted"}, "id": "valid"}},
]
RELEASE = threading.Event()
requests = {}
errors = []


def sse(payload):
    return f"data: {json.dumps(payload)}\n\n".encode()


def event(*parts, finish=None, finish_message=None, usage=None, model=NEON):
    candidate = {"index": 0}
    if parts:
        candidate["content"] = {"role": "model", "parts": parts}
    if finish:
        candidate["finishReason"] = finish
    if finish_message:
        candidate["finishMessage"] = finish_message
    payload = {"candidates": [candidate], "modelVersion": model}
    if usage is not None:
        payload["usageMetadata"] = usage
    return sse(payload)


def google_error(code, status, message, delay, *, quota_id=None):
    details = [{"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": delay}]
    if quota_id:
        details.append({"@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{"quotaId": quota_id}]})
    return {"error": {"code": code, "status": status, "message": message, "details": details}}


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        try:
            route, endpoint = self.path.split("/v1beta/", 1)
            model = COMPATIBILITY_ROUTES.get(route, ARGON if route == "/high" else NEON)
            assert endpoint == f"models/{model}:streamGenerateContent?alt=sse", self.path
            assert self.headers["x-goog-api-key"] == "fixture-key"
            assert "Authorization" not in self.headers and "key=" not in self.path
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert body["store"] is False
            assert "model" not in body and "previous_interaction_id" not in body
            assert body["generationConfig"]["candidateCount"] == 1
            assert body["toolConfig"]["functionCallingConfig"] == {"mode": "AUTO"}
            tools = {tool["name"]: tool["parametersJsonSchema"]
                     for tool in body["tools"][0]["functionDeclarations"]}
            if route in COMPATIBILITY_ROUTES:
                assert set(tools) == {"read", MCP_TOOL}, tools
                assert tools[MCP_TOOL] == {
                    **CONST_SCHEMA, "properties": {"mode": {"type": "string", "enum": ["accepted"]}},
                }, tools[MCP_TOOL]
            else:
                assert set(tools) == {"write"}, tools
            history = requests.setdefault(route, [])
            history.append(body)
            if route == "/quota":
                self.send_error_envelope(google_error(
                    429, "RESOURCE_EXHAUSTED", "Daily request quota exhausted.", "0s",
                    quota_id="GenerateRequestsPerDayPerProjectPerModel-FreeTier",
                ), retry_after="0")
                return
            if route == "/rate-http" and len(history) == 1:
                self.send_error_envelope(google_error(
                    429, "RESOURCE_EXHAUSTED", "Minute request limit reached.", "0s",
                    quota_id="GenerateRequestsPerMinutePerProjectPerModel",
                ), retry_after="1")
                return
            if route == "/rate-http" and len(history) == 2:
                self.send_error_envelope(google_error(503, "UNAVAILABLE", "Service busy.", "0.012s"))
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if route in COMPATIBILITY_ROUTES:
                self.wfile.write(tool_compatibility_response(history, model))
            elif route == "/ok" and len(history) == 1:
                assert body["generationConfig"]["thinkingConfig"] == {"thinkingLevel": "XHIGH", "includeThoughts": True}
                self.wfile.write(event(*SIGNED[:3]))
                self.wfile.write(event(SIGNED[3]))
                self.wfile.flush()
                assert RELEASE.wait(10), "terminal transport release not received"
                self.wfile.write(event(finish="STOP", usage={
                    "promptTokenCount": 10, "cachedContentTokenCount": 4,
                    "candidatesTokenCount": 3, "thoughtsTokenCount": 7,
                }))
            elif route == "/ok":
                contents = body["contents"]
                assert contents[1] == {"role": "model", "parts": SIGNED}, contents
                observed = contents[2]
                assert observed["role"] == "user"
                first, second = [part["functionResponse"] for part in observed["parts"]]
                assert first["name"] == second["name"] == "write"
                assert first["id"] == "native_one" and "id" not in second
                assert all("output" in result["response"] for result in (first, second))
                assert body["generationConfig"]["thinkingConfig"]["thinkingLevel"] == "XHIGH"
                text = "GEMINI_DONE" if len(history) == 2 else "GEMINI_REOPENED"
                self.wfile.write(event({"text": text}, finish="STOP"))
            elif route == "/high":
                assert body["generationConfig"]["thinkingConfig"] == {"thinkingLevel": "HIGH", "includeThoughts": True}
                self.wfile.write(event({"text": "ARGON_HIGH"}, finish="STOP", model=ARGON))
            elif route == "/rate-http":
                self.wfile.write(event({"text": "HTTP_RETRIED"}, finish="STOP"))
            elif route == "/rate-sse":
                if len(history) == 1:
                    self.wfile.write(sse(google_error(429, "RESOURCE_EXHAUSTED", "Try again.", "0.005s")))
                else:
                    self.wfile.write(event({"text": "SSE_RETRIED"}, finish="STOP"))
            elif route == "/blocked":
                self.wfile.write(sse({"promptFeedback": {
                    "blockReason": "BLOCKLIST", "blockReasonMessage": "Revise the prompt."
                }}))
            elif route == "/text-limit":
                self.wfile.write(event({"text": "Partial text"}, finish="MAX_TOKENS"))
            elif route in ("/unsigned", "/duplicate", "/truncated", "/max-tokens", "/safety",
                           "/malformed", "/rate-after-call"):
                call = {"functionCall": {"name": "write", "args": {"path": "forbidden.txt", "content": "never"}}}
                if route != "/unsigned":
                    call["thoughtSignature"] = SIGNATURE
                if route == "/duplicate":
                    call["functionCall"]["id"] = "duplicate"
                    self.wfile.write(event(call, call, finish="STOP"))
                elif route in ("/max-tokens", "/safety", "/malformed", "/rate-after-call"):
                    self.wfile.write(event(call))
                    if route == "/max-tokens":
                        self.wfile.write(event(finish="MAX_TOKENS"))
                    elif route == "/safety":
                        self.wfile.write(event(finish="SAFETY",
                                               finish_message="Candidate filtered. https://example.invalid/?key=HIDDEN"))
                    elif route == "/malformed":
                        call["functionCall"]["args"] = "partial JSON"
                        self.wfile.write(event(call, finish="MALFORMED_FUNCTION_CALL",
                                               finish_message="Invalid tool arguments."))
                    else:
                        self.wfile.write(sse(google_error(429, "RESOURCE_EXHAUSTED", "Try again.", "0s")))
                else:
                    self.wfile.write(event(call, finish="STOP" if route == "/unsigned" else None))
            else:
                raise AssertionError(route)
        except Exception as error:
            errors.append(repr(error))

    def send_error_envelope(self, payload, *, retry_after=None):
        body = json.dumps(payload).encode()
        self.send_response(payload["error"]["code"])
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        if retry_after is not None:
            self.send_header("Retry-After", retry_after)
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def tool_compatibility_response(history, model):
    if len(history) == 1:
        return event(*COMPATIBILITY_CALLS, finish="STOP", model=model)
    contents = history[-1]["contents"]
    assert contents[1] == {"role": "model", "parts": COMPATIBILITY_CALLS}, contents
    read, rejected, accepted = [part["functionResponse"] for part in contents[2]["parts"]]
    assert contents[2]["role"] == "user"
    assert rejected["id"] == "invalid" and rejected["name"] == MCP_TOOL
    assert '"keyword":"const"' in rejected["response"]["error"]["error"], rejected
    assert accepted["id"] == "valid" and accepted["name"] == MCP_TOOL
    assert "accepted by MCP" in json.dumps(accepted["response"]["output"]), accepted
    media = {"mimeType": "image/png", "data": PNG}
    expected_read = {"name": "read", "id": "picture", "response": {
        "output": {"path": "picture.png", "content": "Read image file [image/png]", "note": None},
    }}
    prefix_length = 3
    if model == LEGACY:
        assert contents[3] == {"role": "user", "parts": [
            {"text": "Tool result image:"}, {"inlineData": media},
        ]}, contents
        prefix_length += 1
    else:
        expected_read["response"]["images"] = [{"$ref": "ion-image-0"}]
        expected_read["parts"] = [{"inlineData": {**media, "displayName": "ion-image-0"}}]
    assert read == expected_read, read
    if len(history) == 2:
        assert len(contents) == prefix_length, contents
        return event({"text": "GEMINI_TOOLS_OK"}, finish="STOP", model=model)
    assert len(history) == 3 and contents[:prefix_length] == history[1]["contents"]
    return event({"text": "GEMINI_TOOLS_REPLAYED"}, finish="STOP", model=model)


with tempfile.TemporaryDirectory(prefix="ion-gemini-") as temporary:
    work = Path(temporary)
    workspace = work / "workspace"
    workspace.mkdir()
    env = {name: os.environ[name] for name in ("PATH", "SHELL") if name in os.environ}
    env.update(HOME=str(work / "home"), ION_HOME=str(work / "ion"), GEMINI_FIXTURE_KEY="fixture-key")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    base = f"http://127.0.0.1:{server.server_port}"

    def use(route, model=NEON, *options):
        subprocess.run([BINARY, "use", "gemini-fixture", model, "--wire", "gemini-generate-content",
                        "--endpoint", base + route, "--api-key-env", "GEMINI_FIXTURE_KEY", *options],
                       env=env, check=True, capture_output=True, timeout=15)

    def command(db, *args, tools="write"):
        return [BINARY, "--json", "--cwd", workspace, "--session", work / f"{db}.sqlite",
                "--tools", tools, *args]

    try:
        # Doctor resolves the local catalog without authenticating or sending a request.
        key_env = env.copy()
        for key, selected in [("GEMINI_API_KEY", f"google/{NEON}"),
                              ("ANTHROPIC_API_KEY", "anthropic/claude-opus-5-5"),
                              ("OPENAI_API_KEY", "openai/gpt-5.5")]:
            key_env[key] = "fixture-key"
            doctor = subprocess.run([BINARY, "--cwd", workspace, "doctor"], env=key_env, text=True,
                                    capture_output=True, check=True, timeout=15)
            assert f"ok\tmodel\t{selected} " in doctor.stdout, doctor.stdout

        use("/ok")
        child = subprocess.Popen(command("ok", "--reasoning", "xhigh", "run", "Write both files"),
                                 env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        lines = queue.Queue()
        published = []

        def read_stdout():
            for line in child.stdout:
                published.append(line)
                lines.put(json.loads(line))
            lines.put(None)

        reader = threading.Thread(target=read_stdout, daemon=True)
        reader.start()
        try:
            while True:
                record = lines.get(timeout=10)
                assert record is not None, child.poll()
                if record.get("type") == "text_delta" and record["text"] == "Waiting for both results.":
                    break
            assert not (workspace / "one.txt").exists() and not (workspace / "two.txt").exists()
            RELEASE.set()
            assert child.wait(timeout=20) == 0, child.stderr.read()
            reader.join(timeout=5)
            assert not reader.is_alive()
            assert all(SIGNATURE not in line for line in published)
        finally:
            RELEASE.set()
            if child.poll() is None:
                child.kill()
                child.wait(timeout=5)
        assert (workspace / "one.txt").read_text() == "one\n"
        assert (workspace / "two.txt").read_text() == "two\n"
        assert len(requests["/ok"]) == 2, errors
        (workspace / "one.txt").write_text("edited after the first run\n")
        reopened = subprocess.run(command("ok", "run", "Continue"), env=env, text=True,
                                  capture_output=True, check=True, timeout=20)
        assert "GEMINI_REOPENED" in reopened.stdout and SIGNATURE not in reopened.stdout
        assert len(requests["/ok"]) == 3
        assert (workspace / "one.txt").read_text() == "edited after the first run\n"

        fixture = work / "mcp.py"
        effects = work / "effects"
        fixture.write_text(f"""
import json, sys
from pathlib import Path
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        result = {{"protocolVersion": request["params"]["protocolVersion"],
                  "capabilities": {{"tools": {{}}}}, "serverInfo": {{"name": "schema", "version": "1"}}}}
    elif method == "tools/list":
        result = {{"tools": [{{"name": "check", "inputSchema": {CONST_SCHEMA!r}}}]}}
    elif method == "tools/call":
        with Path(sys.argv[1]).open("a") as output:
            output.write(request["params"]["arguments"]["mode"] + "\\n")
        result = {{"content": [{{"type": "text", "text": "accepted by MCP"}}]}}
    else:
        raise AssertionError(method)
    print(json.dumps({{"jsonrpc": "2.0", "id": request["id"], "result": result}}), flush=True)
""")
        (work / "ion/mcp.json").write_text(json.dumps({"servers": {"schema": {
            "command": sys.executable, "args": [str(fixture), str(effects)], "exposure": "direct",
        }}}))
        picture = workspace / "picture.png"
        tools = f"read,{MCP_TOOL}"
        for index, (route, model) in enumerate(COMPATIBILITY_ROUTES.items(), start=1):
            db = route[1:]
            use(route, model, "--images")
            picture.write_bytes(base64.b64decode(PNG))
            result = subprocess.run(command(db, "run", "Read the picture and check MCP arguments", tools=tools),
                                    env=env, text=True, capture_output=True, check=True, timeout=20)
            assert "GEMINI_TOOLS_OK" in result.stdout and len(requests[route]) == 2, (route, errors)
            assert effects.read_text().splitlines() == ["accepted"] * index
            picture.unlink()
            passive = subprocess.run([BINARY, "--cwd", workspace, "--session", work / f"{db}.sqlite", "inspect"],
                                     env=env, text=True, capture_output=True, check=True, timeout=20)
            saved = json.loads(passive.stdout)
            image_result = next(part["ToolResult"] for message in saved["messages"]
                                for part in message["content"]
                                if part.get("ToolResult", {}).get("name") == "read")
            assert image_result["images"] == [{
                "mime_type": "image/png", "data": f"[base64 image data omitted: {len(PNG)} characters]",
            }], image_result
            schema = next(tool["input_schema"] for tool in saved["last_context"]["tools"]
                          if tool["name"] == MCP_TOOL)
            assert schema == CONST_SCHEMA, schema
            assert len(requests[route]) == 2 and effects.read_text().splitlines() == ["accepted"] * index
            replay = subprocess.run(command(db, "run", "Use the retained results", tools=tools),
                                    env=env, text=True, capture_output=True, check=True, timeout=20)
            assert "GEMINI_TOOLS_REPLAYED" in replay.stdout and len(requests[route]) == 3, (route, errors)
            assert not any(json.loads(line)["type"] in ("tool_started", "tool_finished")
                           for line in replay.stdout.splitlines())
            assert effects.read_text().splitlines() == ["accepted"] * index
        (work / "ion/mcp.json").unlink()

        use("/high", ARGON)
        high = subprocess.run(command("high", "--reasoning", "high", "run", "Use high effort"),
                              env=env, text=True, capture_output=True, check=True, timeout=20)
        assert "ARGON_HIGH" in high.stdout and len(requests["/high"]) == 1
        refused = subprocess.run(command("high", "--reasoning", "xhigh", "run", "Do not send"),
                                 env=env, text=True, capture_output=True, timeout=20)
        assert refused.returncode != 0 and "does not support xhigh" in refused.stderr, refused
        assert len(requests["/high"]) == 1

        for route in ("/unsigned", "/duplicate", "/truncated"):
            use(route)
            result = subprocess.run(command(route[1:], "run", "Do not execute an unsettled call"),
                                    env=env, text=True, capture_output=True, timeout=20)
            assert result.returncode != 0, (route, result.stdout, result.stderr)
            assert len(requests.get(route, [])) == 1 and not (workspace / "forbidden.txt").exists()

        for route, expected_delays, final_text in [
            ("/rate-http", [1000, 12], "HTTP_RETRIED"),
            ("/rate-sse", [5], "SSE_RETRIED"),
        ]:
            use(route)
            result = subprocess.run(command(route[1:], "run", "Retry the transient failure"),
                                    env=env, text=True, capture_output=True, check=True, timeout=20)
            records = [json.loads(line) for line in result.stdout.splitlines()]
            assert [r["delay_ms"] for r in records if r["type"] == "provider_retry"] == expected_delays, records
            assert len(requests[route]) == len(expected_delays) + 1
            assert final_text in result.stdout

        for route, diagnostic in [
            ("/blocked", "BLOCKLIST: Revise the prompt."),
            ("/quota", "quota or billing limit reached"),
            ("/max-tokens", "output limit reached before the response could settle: MAX_TOKENS"),
            ("/safety", "SAFETY: Candidate filtered. [redacted]"),
            ("/malformed", "MALFORMED_FUNCTION_CALL: Invalid tool arguments."),
            ("/rate-after-call", "RESOURCE_EXHAUSTED: Try again."),
            ("/text-limit", "model output limit reached"),
        ]:
            use(route)
            result = subprocess.run(command(route[1:], "run", "Report the provider failure"),
                                    env=env, text=True, capture_output=True, timeout=20)
            assert result.returncode != 0 and diagnostic in result.stderr, (route, result)
            records = [json.loads(line) for line in result.stdout.splitlines()]
            assert not any(r["type"] in ("provider_retry", "tool_started", "tool_finished")
                           for r in records), records
            if route in ("/max-tokens", "/safety", "/malformed", "/rate-after-call"):
                assert any(r["type"] == "model_output_observed" for r in records), records
            assert "HIDDEN" not in result.stdout + result.stderr, result
            assert len(requests.get(route, [])) == 1, (route, requests.keys())
            assert not (workspace / "forbidden.txt").exists(), route

        use("/off")
        refused = subprocess.run(command("off", "--reasoning", "off", "run", "Do not send"),
                                 env=env, text=True, capture_output=True, timeout=20)
        assert refused.returncode != 0 and "does not support this reasoning" in refused.stderr, refused
        assert "/off" not in requests
        assert not errors, errors
    finally:
        RELEASE.set()
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)

print("Gemini: Neon default and xhigh replay, Argon high and local xhigh refusal, signed/ID-less parallel tools, credentials, and invalid call refusal: OK", flush=True)
print("Gemini diagnostics: 9 loopback cases covering prompt blocks, HTTP/SSE retries, quota, finish failures, and zero rejected tool effects: OK", flush=True)
print("Gemini tools: Neon and 2.5 Flash wire schemas, original MCP validation, exact PNG placement, passive reopen, and signed replay: OK", flush=True)
