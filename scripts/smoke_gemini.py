"""Qualify the built Gemini adapter against a loopback-only SSE endpoint."""

import json
import os
import queue
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent
BINARY = Path(os.environ.get("ION_SMOKE_BIN", ROOT / "target/debug/ion"))
NEON = "gemini-4-neon"
ARGON = "gemini-4-argon"
SIGNATURE = "c2lnbmVkLWNhbGw="
SIGNED = [
    {"text": "A signed thought", "thought": True, "thoughtSignature": "c2lnbmVkLXRob3VnaHQ="},
    {"functionCall": {"name": "write", "args": {"path": "one.txt", "content": "one\n"}, "id": "native_one"}, "thoughtSignature": SIGNATURE},
    {"functionCall": {"name": "write", "args": {"path": "two.txt", "content": "two\n"}}},
    {"text": "Waiting for both results."},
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
            model = ARGON if route == "/high" else NEON
            assert endpoint == f"models/{model}:streamGenerateContent?alt=sse", self.path
            assert self.headers["x-goog-api-key"] == "fixture-key"
            assert "Authorization" not in self.headers and "key=" not in self.path
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert body["store"] is False
            assert "model" not in body and "previous_interaction_id" not in body
            assert body["generationConfig"]["candidateCount"] == 1
            assert body["toolConfig"]["functionCallingConfig"] == {"mode": "AUTO"}
            assert [tool["name"] for tool in body["tools"][0]["functionDeclarations"]] == ["write"]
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
            if route == "/ok" and len(history) == 1:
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

    def use(route, model=NEON):
        subprocess.run([BINARY, "use", "gemini-fixture", model, "--wire", "gemini-generate-content",
                        "--endpoint", base + route, "--api-key-env", "GEMINI_FIXTURE_KEY"],
                       env=env, check=True, capture_output=True, timeout=15)

    def command(db, *args):
        return [BINARY, "--json", "--cwd", workspace, "--session", work / f"{db}.sqlite",
                "--tools", "write", *args]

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
