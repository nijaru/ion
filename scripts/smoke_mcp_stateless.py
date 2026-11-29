"""Exercise pinned MCP 2026-07-28 discovery and a read-only call via the built CLI."""

import json
import os
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

BINARY = Path(os.environ.get("ION_SMOKE_BIN", Path(__file__).resolve().parent.parent / "target/debug/ion")).resolve()
VERSION = "2026-07-28"
TOOL = "mcp__6_modern__lookup"
RECORD = "fixture-guide"
VALUE = "MCP_STATELESS_GUIDE"


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, status, mime, payload):
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def do_POST(self):
        try:
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            if self.path == "/v1/chat/completions":
                self.provider(body)
            else:
                self.mcp(body)
        except Exception as error:
            self.server.failures.append(repr(error))
            self.send_error(500, str(error))

    def do_GET(self):
        self.server.methods.append(self.command)
        self.send_error(405)

    do_DELETE = do_GET

    def mcp(self, body):
        method = body["method"]
        self.server.methods.append(method)
        if method == "initialize":
            # A server that only speaks this revision rejects the legacy bootstrap.
            self.reply(400, "text/plain", b"fixture rejects initialize")
            return

        assert self.headers.get_all("Mcp-Protocol-Version") == [VERSION], self.headers
        assert self.headers.get_all("Mcp-Method") == [method], self.headers
        assert self.headers.get_all("Mcp-Session-Id") is None, self.headers
        assert self.headers.get_all("X-Tenant") == ["fixture"], self.headers
        params = body["params"]
        meta = params["_meta"]
        assert meta["io.modelcontextprotocol/protocolVersion"] == VERSION, meta
        assert isinstance(meta["io.modelcontextprotocol/clientCapabilities"], dict), meta
        assert meta["io.modelcontextprotocol/clientInfo"]["name"], meta

        response = {"jsonrpc": "2.0", "id": body["id"]}
        status = 200
        if self.path == "/reject":
            assert method == "server/discover", body
            # Even a contradictory version rejection must not repeat the POST.
            response["error"] = {"code": -32022, "message": "unsupported version", "data": {"supported": [VERSION]}}
            status = 400
        elif method == "server/discover":
            response["result"] = {"resultType": "complete", "supportedVersions": [VERSION],
                                  "capabilities": {"tools": {}}, "ttlMs": 0, "cacheScope": "private"}
        elif method == "tools/list":
            response["result"] = {"resultType": "complete", "tools": [{
                "name": "lookup", "description": "Look up a fixture record", "annotations": {"readOnlyHint": True},
                "inputSchema": {"type": "object", "required": ["record"],
                                "properties": {"record": {"type": "string", "x-mcp-header": "Record"}}},
            }]}
        else:
            assert method == "tools/call", body
            assert self.headers.get_all("Mcp-Name") == ["lookup"], self.headers
            assert self.headers.get_all("Mcp-Param-Record") == [RECORD], self.headers
            assert params["name"] == "lookup" and params["arguments"] == {"record": RECORD}, params
            response["result"] = {"resultType": "complete", "content": [{"type": "text", "text": VALUE}]}
        self.reply(status, "application/json", json.dumps(response).encode())

    def provider(self, body):
        self.server.model_requests += 1
        tools = {tool["function"]["name"] for tool in body.get("tools", [])}
        last = body["messages"][-1]
        reason = "stop"
        if TOOL not in tools:
            delta = {"content": "MCP_UNAVAILABLE"}
        elif last["role"] == "tool":
            output = json.loads(last["content"])
            assert output["is_error"] is False and output["result"]["content"] == VALUE, output
            delta = {"content": "MCP_STATELESS_OK"}
        else:
            delta = {"tool_calls": [{"index": 0, "id": "lookup", "type": "function",
                                     "function": {"name": TOOL, "arguments": json.dumps({"record": RECORD})}}]}
            reason = "tool_calls"
        event = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
        self.reply(200, "text/event-stream", b"data: " + json.dumps(event).encode() + b"\n\ndata: [DONE]\n\n")


def main():
    with tempfile.TemporaryDirectory(prefix="ion-mcp-stateless-") as temporary, \
            ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        root = Path(temporary)
        env = {key: os.environ[key] for key in ("PATH", "SHELL", "TERM") if key in os.environ}
        env.update(HOME=str(root / "home"), ION_HOME=str(root / "ion"), TMPDIR=str(root / "tmp"))
        for key in ("HOME", "ION_HOME", "TMPDIR"):
            Path(env[key]).mkdir()
        origin = f"http://127.0.0.1:{server.server_port}"
        manifest = Path(env["ION_HOME"]) / "mcp.json"

        def run(*args):
            result = subprocess.run([BINARY, *args], cwd=root, env=env, capture_output=True, text=True, timeout=25)
            assert result.returncode == 0, result
            return result

        run("use", "fixture", "stateless", "--endpoint", origin + "/v1/chat/completions", "--wire", "chat-completions")
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            for path, pinned, methods, requests, answer, diagnostic in [
                ("/mcp", False, ["initialize"], 1, "MCP_UNAVAILABLE", "fixture rejects initialize"),
                ("/mcp", True, ["server/discover", "tools/list", "tools/call"], 2, "MCP_STATELESS_OK", None),
                ("/reject", True, ["server/discover"], 1, "MCP_UNAVAILABLE", "pinned MCP discovery was rejected"),
            ]:
                server.methods, server.failures, server.model_requests = [], [], 0
                configured = {"url": origin + path, "headers": {"X-Tenant": "fixture"}}
                if pinned:
                    configured["protocol_version"] = VERSION
                manifest.write_text(json.dumps({"servers": {"modern": configured}}))
                response = run("run", "Read the fixture guide.")
                assert not server.failures, server.failures
                assert server.methods == methods, (server.methods, response)
                assert server.model_requests == requests and response.stdout.strip() == answer, response
                if diagnostic:
                    assert diagnostic in response.stderr, response
                else:
                    assert "[mcp:" not in response.stderr, response
                    inspected = run("--continue", "inspect")
                    assert VALUE in inspected.stdout and answer in inspected.stdout, inspected
                    assert server.methods == methods and server.model_requests == requests, server.methods
        finally:
            server.shutdown()
            thread.join()
    print("MCP stateless HTTP: legacy rejection, pinned discovery, routing headers, request metadata, one read-only call and no discovery retry: OK")


if __name__ == "__main__":
    main()
