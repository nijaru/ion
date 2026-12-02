"""Verify a saved custom gateway at the executable's real HTTP boundary."""

import json
import os
import subprocess
import tempfile
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


BINARY = Path(os.environ.get("ION_SMOKE_BIN", "target/debug/ion")).resolve()
KEY = "fixture-endpoint-secret"
TENANT = "fixture-tenant-secret"
BUILTIN = "fixture-catalog-secret"


@contextmanager
def listener(respond):
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            requests.append((self.path, self.headers, json.loads(body or b"{}")))
            status, headers, payload = respond(self.path)
            self.send_response(status)
            for name, value in headers.items():
                self.send_header(name, value)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_GET = do_POST

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}", requests
        finally:
            server.shutdown()
            thread.join(timeout=5)


def smoke(root, source, requests, sink, unintended):
    env = {**os.environ, "HOME": str(root), "ION_HOME": str(root / "ion"),
           "OPENAI_API_KEY": BUILTIN, "ION_GATEWAY_TEST_KEY": KEY, "ION_GATEWAY_TEST_TENANT": TENANT}
    for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"):
        for spelling in (name, name.lower()):
            env.pop(spelling, None)

    def ion(*args, fail=None, environment=env):
        result = subprocess.run([BINARY, *args], cwd=root, env=environment,
                                capture_output=True, text=True, timeout=20)
        output = result.stdout + result.stderr
        assert not any(secret in output for secret in (KEY, TENANT, BUILTIN)), "credential in CLI output"
        if fail is None:
            assert result.returncode == 0, output
        else:
            assert result.returncode != 0 and fail in output, output
        return output

    def configure(path="/v1/chat/completions", *args):
        return ion("use", "gateway-fixture", "strict", "--wire", "chat-completions",
                   "--endpoint", source + path, *args)

    tenant_header = "X-Tenant=ION_GATEWAY_TEST_TENANT"
    common = ("--api-key-env", "ION_GATEWAY_TEST_KEY", "--header-env", tenant_header, "--max-output-tokens", "1234")
    model_run = ("--no-session", "--no-tools", "run", "A real gateway request")
    wire = ("--wire", "chat-completions", "--endpoint", source)
    for header in ("Authorization", "host", "transfer-encoding", "Proxy-Authorization", "x-goog-api-key"):
        ion("use", "gateway-fixture", "strict", *wire, "--header-env", f"{header}=ION_GATEWAY_TEST_TENANT",
            fail="is reserved")
    ion("use", "gateway-fixture", "strict", *wire, "--header-env", tenant_header,
        "--header-env", "x-tenant=ION_GATEWAY_TEST_TENANT", fail="duplicate gateway header")
    ion("use", "openai", "gpt-6.2-sol", *wire, "--header-env", tenant_header, fail="cannot be overridden")
    ion("use", "gateway-fixture", "strict", "--wire", "openai-responses", "--endpoint", source,
        "--chat-token-field", "max_tokens", fail="requires a custom Chat Completions wire")
    ion("use", "gateway-fixture", "strict", "--wire", "chat-completions",
        "--endpoint", "http://example.invalid", "--header-env", tenant_header, fail="require HTTPS or a loopback")
    assert not requests and not unintended

    for field, other in (("max_tokens", "max_completion_tokens"), ("max_completion_tokens", "max_tokens")):
        configure("/v1/chat/completions", *common, "--chat-token-field", field)
        # A separate executable invocation should load the saved route, and a forward
        # proxy must not receive plaintext loopback secrets even with NO_PROXY absent.
        proxy = {**env, "http_proxy": sink, "HTTP_PROXY": sink, "ALL_PROXY": sink}
        assert "GATEWAY_OK" in ion(*model_run, environment=proxy)
        path, headers, body = requests[-1]
        assert path == "/v1/chat/completions" and body["model"] == "strict"
        assert headers.get_all("X-Tenant") == [TENANT], "missing or duplicated gateway header"
        assert headers.get_all("Authorization") == [f"Bearer {KEY}"], "wrong credential source"
        assert body[field] == 1234 and other not in body
    assert len(requests) == 2 and not unintended

    for value in (None, "contains\r\ninvalid-header-bytes"):
        bad_env = env.copy()
        if value is None:
            del bad_env["ION_GATEWAY_TEST_TENANT"]
        else:
            bad_env["ION_GATEWAY_TEST_TENANT"] = value
        ion(*model_run, fail="gateway header x-tenant", environment=bad_env)
    assert len(requests) == 2 and not unintended

    configure("/redirect/chat/completions", *common)
    redirect = subprocess.run([BINARY, *model_run], cwd=root, env=env,
                              capture_output=True, text=True, timeout=20)
    assert redirect.returncode != 0
    assert not any(secret in redirect.stdout + redirect.stderr for secret in (KEY, TENANT, BUILTIN))
    assert [path for path, *_ in requests].count("/redirect/chat/completions") == 1
    assert not unintended, "redirect or proxy received a request"

    for kind, expected, category in (
        ("http", "HTTP 403", "Permission"),
        ("problem", "HTTP 403", "Permission"),
        ("json", "instead of a stream", "InvalidRequest"),
        ("sse", "provider stream failed", "Permission"),
        ("sse-eof", "provider stream failed", "Permission"),
    ):
        configure(f"/echo/{kind}/chat/completions", *common)
        output = ion("--json", "--no-tools", "run", "Reject this request", fail=expected)
        assert "gateway error details withheld" in output, output
        records = (json.loads(line) for line in output.splitlines() if line.startswith("{"))
        session = next(record["id"] for record in records if record["type"] == "session")
        inspected = json.loads(ion("--session", session, "inspect"))
        assert inspected["last_end"] == [1, {"failed": f"provider: {category}"}], inspected["last_end"]
        assert inspected["unfinished"] is None
    assert not unintended

    ion("use", "another-gateway", "same-host", *wire)
    assert "GATEWAY_OK" in ion(*model_run)
    _, headers, body = requests[-1]
    assert body["model"] == "same-host" and "max_completion_tokens" in body and "max_tokens" not in body
    assert "Authorization" not in headers and "X-Tenant" not in headers
    model_files = list((root / "ion").rglob("models.json"))
    assert len(model_files) == 1, model_files
    saved = model_files[0].read_text()
    assert "ION_GATEWAY_TEST_TENANT" in saved
    assert not any(secret in saved for secret in (KEY, TENANT, BUILTIN))


if __name__ == "__main__":
    with listener(lambda _: (500, {}, b"unexpected target")) as (sink, unintended):
        def respond(path):
            if path.startswith("/redirect/"):
                return 307, {"Location": sink + "/should-not-receive"}, b"redirect refused"
            if path.startswith("/echo/"):
                message = f"denied tenant {TENANT}; authorization {KEY}"
                envelope = json.dumps({"error": {"code": 403, "message": message}}).encode()
                kind = path.split("/")[2]
                if kind in ("sse", "sse-eof"):
                    suffix = b"\n\n" if kind == "sse" else b""
                    return 200, {"Content-Type": "text/event-stream"}, b"data: " + envelope + suffix
                if kind == "problem":
                    return 403, {"Content-Type": "application/problem+json"}, json.dumps({"detail": message}).encode()
                return 403 if kind == "http" else 200, {"Content-Type": "application/json"}, envelope
            payload = (b'data: {"choices":[{"index":0,"delta":{"content":"GATEWAY_OK"},"finish_reason":"stop"}]}\n\n'
                       b'data: [DONE]\n\n')
            return 200, {"Content-Type": "text/event-stream"}, payload

        with listener(respond) as (source, requests), tempfile.TemporaryDirectory(prefix="ion-gateway-") as tmp:
            smoke(Path(tmp).resolve(), source, requests, sink, unintended)
    print("Custom gateway: saved header references, exact token fields, route isolation, and secret-free failure output: OK")
