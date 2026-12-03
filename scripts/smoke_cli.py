"""Real CLI grammar and literal stdin boundaries; loopback only, isolated state."""

import base64
import json
import os
import re
import signal
import sqlite3
import subprocess
from contextlib import closing
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent
BINARY = Path(os.environ.get("ION_SMOKE_BIN", ROOT / "target/debug/ion"))
requests = []
gateway_has_auth = []
batch_waiting = threading.Event()
batch_release = threading.Event()


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        events = [
            {"choices": [{"index": 0, "delta": {"content": "CLI_OK"}, "finish_reason": None}]},
            {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
        ]
        prompt = requests[-1]["messages"][-1]["content"]
        if any(message["role"] == "user" and message["content"] == "DISCOVER_GREP"
               for message in requests[-1]["messages"]):
            names = {tool["function"]["name"] for tool in requests[-1]["tools"]}
            last = requests[-1]["messages"][-1]
            grep_arguments = {"path": ".", "glob": "loadout.txt", "pattern": "LOADOUT_NEEDLE"}
            if last["role"] == "user":
                assert "tool_search" in names and "grep" not in names, names
                calls = [("load-grep", "tool_search", {"query": "grep", "limit": 1}),
                         ("early-grep", "grep", grep_arguments)]
            elif last["tool_call_id"] == "early-grep":
                assert "grep" in names, names
                loaded = json.loads(requests[-1]["messages"][-2]["content"])["result"]["loaded"]
                assert [tool["name"] for tool in loaded] == ["grep"], loaded
                assert "not declared for this request" in last["content"], last
                calls = [("run-grep", "grep", grep_arguments)]
            else:
                assert last["tool_call_id"] == "run-grep" and "LOADOUT_NEEDLE" in last["content"], last
                calls = []
            if calls:
                events[0]["choices"][0]["delta"] = {"tool_calls": [
                    {"index": index, "id": identity, "type": "function",
                     "function": {"name": name, "arguments": json.dumps(arguments)}}
                    for index, (identity, name, arguments) in enumerate(calls)
                ]}
                events[-1]["choices"][0]["finish_reason"] = "tool_calls"
        if prompt == "GATEWAY_NAMESPACE_PROBE":
            gateway_has_auth.append("Authorization" in self.headers)
        if prompt == "BATCH_FAIL":
            payload = json.dumps({"error": {"message": "BATCH_FAILURE", "type": "invalid_request_error"}}).encode()
            self.send_response(400)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        if prompt == "BATCH_WAIT":
            batch_waiting.set()
            assert batch_release.wait(5), "batch cancellation fixture was not released"
        if prompt == "!touch UNEXPECTED_BATCH_EFFECT":
            events[0]["choices"][0]["delta"]["content"] = "BATCH_LAST_OK"
        if prompt in ("default", "restore"):
            events[-1]["model"] = "served-alias"
            events[-1]["usage"] = {
                "prompt_tokens": 1017 if prompt == "default" else 0,
                "completion_tokens": 17 if prompt == "default" else 0,
                "prompt_tokens_details": {"cached_tokens": 555 if prompt == "default" else 0},
            }
        if prompt in ("USAGE_REJECTED", "USAGE_INTERRUPTED"):
            events[0]["usage"] = {"prompt_tokens": 19, "completion_tokens": 0}
            if prompt == "USAGE_REJECTED":
                events[-1]["choices"][0]["finish_reason"] = "content_filter"
                events[-1]["usage"] = {"prompt_tokens": 23, "completion_tokens": 7}
                events[-1]["model"] = "served-rejected"
            else:
                events = events[:1]  # Usage arrived, but no completed response.
        payload = b"".join(b"data: " + json.dumps(event).encode() + b"\n\n" for event in events)
        payload += b"data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        try:
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            assert prompt == "BATCH_WAIT", "unexpected fixture disconnect"

    def log_message(self, *_args):
        pass


def exercise_discarded_usage(root, base_env, endpoint):
    sandbox = root / "discarded-usage"
    sandbox.mkdir()
    env = dict(base_env, HOME=str(sandbox / "home"), ION_HOME=str(sandbox / "ion"))

    def call(*args):
        return subprocess.run([BINARY, *map(str, args)], env=env, cwd=sandbox,
                              capture_output=True, timeout=15)

    configured = call("use", "usage", "model", "--endpoint", endpoint, "--wire", "chat-completions")
    assert configured.returncode == 0, configured.stderr
    for prompt, input_tokens, output_tokens in (("USAGE_REJECTED", 23, 7), ("USAGE_INTERRUPTED", 19, 0)):
        database = sandbox / f"{prompt}.sqlite"
        count = len(requests)
        result = call("--session", database, "run", prompt)
        assert result.returncode != 0, result.stdout
        assert len(requests) == count + 1, "failed output must not be replayed"
        inspected = call("--session", database, "inspect")
        assert inspected.returncode == 0, inspected.stderr
        view = json.loads(inspected.stdout)
        observations = [entry["data"] for entry in view["entries"] if entry["kind"] == "uncommitted_usage"]
        assert len(observations) == 1, view
        observation = observations[0]
        assert observation["purpose"] == "assistant", observation
        assert observation["usage"]["input_tokens"] == input_tokens, observation
        assert observation["usage"]["output_tokens"] == output_tokens, observation
        assert observation["execution"]["route"]["effective"] == {"provider": "usage", "model": "model"}, observation
        if prompt == "USAGE_REJECTED":
            assert observation["execution"]["returned_model"] == "served-rejected", observation
        assert not any(entry["kind"] in ("assistant", "tool_result") for entry in view["entries"]), view
        assert view["unfinished"] is None and len(view["messages"]) == 1, view
        report = call("--session", database, "usage")
        assert report.returncode == 0, report.stderr
        assert f"Uncommitted: {input_tokens + output_tokens} token(s), 1 observation(s)" in report.stdout.decode(), report.stdout
        assert json.loads(call("--session", database, "inspect").stdout) == view
        assert len(requests) == count + 1, "inspection and usage must remain passive"


def exercise_catalog_gateway_isolation(root, base_env, endpoint):
    sandbox = root / "gateway-isolation"
    home = sandbox / "ion"
    credentials = home / "credentials"
    credentials.mkdir(mode=0o700, parents=True)
    key = credentials / "openai.key"
    key.write_text("synthetic-catalog-key")
    key.chmod(0o600)
    env = dict(base_env, HOME=str(sandbox / "home"), ION_HOME=str(home))

    def call(*args):
        return subprocess.run([BINARY, *args], env=env, cwd=sandbox,
                              capture_output=True, timeout=15)

    count = len(requests)
    route = ["--endpoint", endpoint, "--wire", "chat-completions"]
    rejected = call("use", "openai", "gateway-fixture", *route)
    assert rejected.returncode and b"reserved for catalog models" in rejected.stderr, rejected.stderr
    store = home / "models.json"
    assert not store.exists() and len(requests) == count

    # Hand-edited configuration must not bypass the same binding validation.
    identity = {"provider": "openai", "model": "gateway-fixture"}
    store.write_text(json.dumps({
        "default": identity,
        "custom": [identity | {"endpoint": endpoint, "wire": "chat-completions"}],
    }))
    refused = call("--no-session", "run", "GATEWAY_NAMESPACE_PROBE")
    assert refused.returncode and b"reserved for catalog models" in refused.stderr, refused.stderr
    assert len(requests) == count and not (home / "sessions").exists()
    store.unlink()

    configured = call("use", "fixture-gateway", "gateway-fixture", *route)
    assert configured.returncode == 0, configured.stderr
    result = call("--no-session", "run", "GATEWAY_NAMESPACE_PROBE")
    assert result.returncode == 0 and b"CLI_OK" in result.stdout, result.stderr
    assert len(requests) == count + 1 and gateway_has_auth == [False]


def exercise_model_scope(root, base_env, endpoint):
    sandbox = root / "model-scope"
    workspace = sandbox / "workspace"
    workspace.mkdir(parents=True)
    home = sandbox / "ion"
    env = dict(base_env, HOME=str(sandbox / "home"), ION_HOME=str(home))

    def call(*args, expected=0):
        result = subprocess.run([BINARY, *map(str, args)], env=env, cwd=workspace,
                                capture_output=True, timeout=15)
        assert result.returncode == expected, (args, result.stdout, result.stderr)
        return result

    for provider, model in (("scope", "a"), ("scope", "b"), ("scope", "vendor/model:high"),
                            ("outside", "a"), ("outside", "scope/shadow")):
        call("use", provider, model, "--endpoint", endpoint, "--wire", "chat-completions")
    store = home / "models.json"
    configured = json.loads(store.read_bytes())
    configured["scope"] = ["scope/b", "scope/a", "scope/b"]
    store.write_text(json.dumps(configured))
    saved = store.read_bytes()

    def submit(name, args, expected):
        database = sandbox / f"{name}.sqlite"
        before = len(requests)
        call("--cwd", workspace, "--session", database, *args, "run", name)
        assert len(requests) == before + 1 and requests[-1]["model"] == expected
        assert requests[-1]["messages"][-1]["content"] == name, requests[-1]
        assert "reasoning_effort" not in requests[-1], requests[-1]
        assert store.read_bytes() == saved, "selection persisted invocation preferences"
        return database

    restored = submit("SAVED_SCOPE_FIRST", [], "b")
    submit("INVOCATION_SCOPE", ["--models", "scope/a,scope/b"], "a")
    submit("UNSCOPED_OVERRIDE", ["--models="], "scope/shadow")
    submit("EXPLICIT_OUTSIDE", ["--models", "scope/a", "--model", "outside/scope/shadow"], "scope/shadow")
    submit("LITERAL_COLON", ["--models", "scope/vendor/model:high"], "vendor/model:high")
    configured["default"] = {"provider": "scope", "model": "a"}
    store.write_text(json.dumps(configured))
    saved = store.read_bytes()
    submit("SAVED_DEFAULT_IN_SCOPE", [], "a")
    configured["scope"] = ["scope/a"]
    store.write_text(json.dumps(configured))
    saved = store.read_bytes()
    call("--cwd", workspace, "--session", restored, "run", "RESTORED_OUTSIDE")
    assert requests[-1]["model"] == "b" and store.read_bytes() == saved
    # Persisting an explicit default includes it in the saved rotation, never
    # persists the invocation override or drops the operator's existing patterns.
    call("use", "outside", "scope/shadow")
    assert json.loads(store.read_bytes())["scope"] == ["scope/a", {"provider": "outside", "model": "scope/shadow"}]

    marker = sandbox / "UNEXPECTED_MCP_START"
    (home / "mcp.json").write_text(json.dumps({"servers": {"sentinel": {
        "command": sys.executable, "args": ["-c", f"from pathlib import Path; Path({str(marker)!r}).touch()"]}}}))
    native = next(line.split("\t")[0] for line in call("models", "openai").stdout.decode().splitlines()
                  if line.startswith("openai/"))
    refusals = [(pattern, 1) for pattern in ("missing-model*", "a", "scope/[unterminated", native)]
    refusals += [(pattern, 2) for pattern in (",", " ", " , ")]
    for pattern, status in refusals:
        database = sandbox / "REFUSED.sqlite"
        before = len(requests)
        saved = store.read_bytes()
        call("--cwd", workspace, "--session", database, "--models", pattern, "run", "MUST_NOT_RUN", expected=status)
        assert len(requests) == before and not database.exists() and not marker.exists()
        assert store.read_bytes() == saved
    # An explicit model does not excuse a malformed invocation scope.
    call("--models", "missing-model*", "--model", "scope/a", "run", "MUST_NOT_RUN", expected=1)
    assert len(requests) == before and not marker.exists()
    configured["scope"] = ["missing-model*"]
    store.write_text(json.dumps(configured))
    call("run", "MUST_NOT_RUN", expected=1)
    assert len(requests) == before and not marker.exists()
    print("Model scope: saved/override/order/default, exact restoration, literal IDs, unavailable and invalid pre-admission refusal: OK", flush=True)


def exercise_doctor(root, base_env, endpoint):
    sandbox = root / "doctor"
    workspace = sandbox / "workspace"
    workspace.mkdir(parents=True)
    home = sandbox / "ion"
    home.mkdir()
    env = dict(base_env, HOME=str(sandbox / "home"), ION_HOME=str(home))

    def call(*args, expected=0):
        result = subprocess.run([BINARY, *map(str, args)], env=env, cwd=workspace,
                                capture_output=True, timeout=15)
        assert result.returncode == expected, (args, result.stdout, result.stderr)
        return result

    call("use", "fixture", "doctor-model", "--endpoint", endpoint, "--wire", "chat-completions")
    marker = sandbox / "UNEXPECTED_EXECUTION"
    program = [sys.executable, "-c", f"from pathlib import Path; Path({str(marker)!r}).touch()"]
    (home / "mcp.json").write_text(json.dumps({"servers": {
        "sentinel": {"command": program[0], "args": program[1:]}}}))
    (home / "commands.json").write_text(json.dumps({"commands": {
        "sentinel": {"description": "Sentinel", "program": program[0], "args": program[1:],
                     "share_with_model": False}}}))
    secret = "DOCTOR_PRIVATE_VALUE"
    (home / "settings.json").write_text(json.dumps({"shell": {
        "path": "/bin/sh", "setup": f"# {secret}\nprintf executed > '{marker}'"}}))

    def doctor(expected=0, terms=()):
        before = {p.relative_to(sandbox): p.read_bytes() for p in sandbox.rglob("*") if p.is_file()}
        calls = len(requests)
        result = call("--cwd", workspace, "doctor", expected=expected)
        text = (result.stdout + result.stderr).decode()
        assert all(term in text for term in terms), text
        assert secret not in text and endpoint not in text and "\x1b" not in text, text
        assert not marker.exists() and len(requests) == calls, text
        after = {p.relative_to(sandbox): p.read_bytes() for p in sandbox.rglob("*") if p.is_file()}
        assert before == after, "doctor changed local files or allocated a Session"
        return text

    doctor(terms=("ok\tmodel", "ok\tcredentials", "ok\tsettings", "ok\tresources",
                  "ok\tcommands", "ok\tmcp", "ok\tkeybindings", "Offline"))
    model = (home / "models.json").read_bytes()
    (home / "models.json").write_text(json.dumps({"custom": secret}))
    (home / "keybindings.json").write_text(json.dumps({"tui.select.down": "ctrl+n"}))
    doctor(1, ("fail\tmodel", "fail\tkeybindings", "ok\tsettings", "ok\tmcp", "line 1"))
    (home / "models.json").write_bytes(model)
    (home / "keybindings.json").unlink()
    (home / "settings.json").write_text(json.dumps({"shell": {"setup": [secret]}}))
    doctor(1, ("fail\tsettings", "ok\tmodel", "ok\tresources", "line 1"))
    (home / "settings.json").write_text(json.dumps({"search": {"fallbacks": [
        {"provider": "brave", "endpoint": "file:///" + secret}]}}))
    doctor(1, ("fail\tsettings", "ok\tmodel"))
    for fallbacks in (
        [{"provider": "brave"}, {"provider": "brave"}],
        [{"provider": "brave", "endpoint": "http://127.0.0.1/" + "x" * 8193}],
    ):
        (home / "settings.json").write_text(json.dumps({"search": {"fallbacks": fallbacks}}))
        doctor(1, ("fail\tsettings", "ok\tmodel"))
    themes = home / "themes"
    themes.mkdir()
    (home / "settings.json").write_text(json.dumps({"theme": "fixture"}))
    (themes / "fixture.json").write_text(json.dumps({"name": "fixture", "colors": {"code": "#9ad"}}))
    doctor(terms=("ok\ttheme", "ok\tsettings"))
    (themes / "fixture.json").write_text(json.dumps({"name": "fixture", "colors": {"code": secret}}))
    doctor(1, ("fail\ttheme", "ok\tsettings"))
    (home / "settings.json").write_text(json.dumps({"theme": {"bad": secret}}))
    doctor(1, ("fail\ttheme", "ok\tsettings", "line 1"))
    (home / "settings.json").unlink()
    os.mkfifo(home / "keybindings.json")
    doctor(1, ("fail\tkeybindings", "ok\tmodel", "ok\tmcp"))
    (home / "keybindings.json").unlink()
    project = workspace / ".ion"
    project.mkdir()
    (project / "mcp.json").write_text((home / "mcp.json").read_text())
    (project / "commands.json").write_text((home / "commands.json").read_text())
    skills = home / "skills" / "broken\x1b[2J"
    skills.mkdir(parents=True)
    (skills / "SKILL.md").write_text(f"---\nname: [{secret}]\n---\n")
    doctor(terms=("warn\tresources", "warn\tcommands", "warn\tmcp", "SKILL.md"))
    # Inert inspection must reject pipe/device config sources rather than block.
    for path in (home / "mcp.json", project / "mcp.json", home / "mcp-trust.json"):
        original = path.read_bytes() if path.exists() else None
        path.unlink(missing_ok=True)
        os.mkfifo(path)
        doctor(terms=("warn\tmcp", "ok\tmodel"))
        path.unlink()
        if original is not None:
            path.write_bytes(original)
    call("use", "fixture", "doctor-model", "--endpoint", endpoint, "--wire", "chat-completions",
         "--api-key-env", "DOCTOR_TEST_KEY")
    doctor(1, ("ok\tmodel", "fail\tcredentials", "configured environment key"))
    before = len(requests)
    refused = call("run", "MUST_NOT_RUN", expected=1)
    assert b"DOCTOR_TEST_KEY" in refused.stderr, refused.stderr
    assert len(requests) == before and not list((home / "sessions").rglob("*.sqlite"))
    env["DOCTOR_TEST_KEY"] = secret
    doctor(terms=("ok\tcredentials", "environment credential present"))
    del env["DOCTOR_TEST_KEY"]
    # The bundled catalog follows the same required-credential policy.
    route = next(line.split("\t")[0] for line in call("models", "openai").stdout.decode().splitlines()
                 if line.startswith("openai/"))
    call("use", *route.split("/", 1))
    doctor(1, ("ok\tmodel", "fail\tcredentials", "ion login"))
    env["OPENAI_API_KEY"] = secret
    doctor(terms=("ok\tcredentials", "environment credential present"))
    del env["OPENAI_API_KEY"]
    credentials = home / "credentials"
    credentials.mkdir(mode=0o700)
    key = credentials / "openai.key"
    key.write_text(secret)
    key.chmod(0o600)
    doctor(terms=("ok\tcredentials", "saved credential present"))
    key.chmod(0o644)
    doctor(1, ("fail\tcredentials", "permissions"))

    # A fresh, unconfigured operator home stays absent, even on failure.
    import shutil
    shutil.rmtree(home)
    doctor(1, ("fail\tmodel", "ok\tsettings", "ok\tkeybindings"))
    assert not home.exists()
    for args in [("doctor", "--json"), ("--model", "fixture/doctor-model", "doctor"),
                 ("doctor", "--session", "ignored.sqlite")]:
        call(*args, expected=2)
    print("Offline doctor: independent failures, safe diagnostics, trust and zero execution/writes: OK")


with tempfile.TemporaryDirectory(prefix="ion-cli-") as temporary:
    root = Path(temporary)
    workspace = root / "workspace"
    workspace.mkdir()
    (root / "tmp").mkdir()
    env = {key: os.environ[key] for key in ("PATH", "SHELL") if key in os.environ}
    env.update(HOME=str(root / "home"), ION_HOME=str(root / "ion"),
               XDG_CONFIG_HOME=str(root / "config"), XDG_STATE_HOME=str(root / "state"),
               TMPDIR=str(root / "tmp"), PYTHONSAFEPATH="1")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever)
    thread.start()

    def run(*args, input=b"", check=True):
        result = subprocess.run([BINARY, *map(str, args)], input=input, env=env,
                                capture_output=True, timeout=15)
        if check:
            assert result.returncode == 0, (args, result.stdout, result.stderr)
        return result

    def ended(database):
        with closing(sqlite3.connect(f"file:{database}?mode=ro", uri=True)) as connection:
            return [json.loads(row[0])["data"]["reason"] for row in connection.execute(
                "SELECT body FROM entries WHERE json_extract(body, '$.kind') = 'turn_ended' ORDER BY seq")]

    try:
        version = run("--version", input=b"not a prompt").stdout
        assert re.fullmatch(rb"ion [^\s]+\n", version), version
        assert run("-v").stdout == version and b"--version" in run("--help").stdout
        assert not (root / "ion").exists() and not requests
        endpoint = f"http://127.0.0.1:{server.server_port}/v1/chat/completions"
        exercise_doctor(root, env, endpoint)
        exercise_catalog_gateway_isolation(root, env, endpoint)
        exercise_model_scope(root, env, endpoint)
        exercise_discarded_usage(root, env, endpoint)
        run("use", "pictures", "model", "--endpoint", endpoint, "--wire", "chat-completions", "--images")
        for provider, model in (("first", "vendor/model"), ("second", "other")):
            run("use", provider, model, "--endpoint", endpoint, "--wire", "chat-completions")
        store = root / "ion" / "models.json"
        for provider, model in (("matches", "shorthand-20260101"),
                                ("matches", "shorthand-20261001"),
                                ("matches", "shorthand-latest"),
                                ("matches", "first/namespaced:high"),
                                ("matches", "twin"), ("second", "twin")):
            run("use", provider, model, "--endpoint", endpoint, "--wire", "chat-completions")
        run("use", "second", "other")
        saved_default = store.read_bytes()

        # Malformed but unused presentation data cannot block headless work or
        # leak into model context. Doctor validates it separately above.
        presentation = root / "ion" / "settings.json"
        presentation.write_text(json.dumps({"theme": {"bad": "CLI_PRIVATE_THEME_VALUE"}}))
        # Human patterns resolve once to canonical requests and Session facts.
        # They neither change the global default nor interpret colon IDs as effort.
        for args, expected in [
            (["--model", "shorthand"], "shorthand-latest"),
            (["--model", "MATCHES/SHORTHAND-2026"], "shorthand-20261001"),
            (["--model", "matches/shorthand-20260101"], "shorthand-20260101"),
            (["--provider", "matches", "--model", "first/namespaced:high"], "first/namespaced:high"),
        ]:
            database = root / "pattern.sqlite"
            run("--cwd", workspace, "--session", database, *args, "run", "MODEL_SHORTHAND_PROBE")
            assert requests[-1]["model"] == expected, requests[-1]
            assert "reasoning_effort" not in requests[-1], requests[-1]
            view = json.loads(run("inspect", "--session", database).stdout)
            assert view["last_model"] == {"provider": "matches", "model": expected}, view
            assert store.read_bytes() == saved_default
            assert "CLI_PRIVATE_THEME_VALUE" not in json.dumps(requests[-1])
        presentation.unlink()

        run("use", "matches", "shorthand")
        assert json.loads(store.read_bytes())["default"] == {"provider": "matches", "model": "shorthand-latest"}
        # Display-name lookup and missing-key setup are local, not account probes.
        run("use", "openai", "GPT-5.4 Mini")
        assert json.loads(store.read_bytes())["default"] == {"provider": "openai", "model": "gpt-5.4-mini"}
        # Creating an endpoint retains the literal ID even when it is shorthand
        # for a different existing route. It is not a speculative model lookup.
        run("use", "matches", "shorthand", "--endpoint", endpoint, "--wire", "chat-completions")
        assert json.loads(store.read_bytes())["default"] == {"provider": "matches", "model": "shorthand"}
        run("use", "second", "other")
        saved_default = store.read_bytes()
        denied = run("use", "matches", "shorthand-lat", "--wire", "chat-completions", check=False)
        assert denied.returncode != 0 and store.read_bytes() == saved_default

        # stdin-only modes preserve exact whitespace and command-looking text.
        for args, piped, expected in [
            (["--model", "first/vendor/model", "-p"], b"  stdin only\n\n", "  stdin only\n\n"),
            (["--model", "first/vendor/model", "run"], b"/not-a-template\n", "/not-a-template\n"),
            (["--json", "--model", "first/vendor/model"], b"bare pipeline", "bare pipeline"),
            (["--model", "first/vendor/model", "-p", "argument"], b"literal context\n", "literal context\n\nargument"),
            (["run", "argument", "--model", "first/vendor/model"], b"", "argument"),
            (["--model", "first/vendor/model", "  bare 🦀\n "], b"", "  bare 🦀\n "),
            (["--model", "first/vendor/model", "--", "usage"], b"", "usage"),
            (["-p", "--model", "first/vendor/model", "separate mode"], b"", "separate mode"),
            (["--model", "first/vendor/model", "-p", "--", "- dash-leading"], b"", "- dash-leading"),
            (["--provider", "first", "run", "--model", "vendor/model", "paired"], b"", "paired"),
        ]:
            result = run("--cwd", workspace, *args, input=piped)
            assert requests[-1]["model"] == "vendor/model", requests[-1]
            assert requests[-1]["messages"][-1]["content"] == expected, requests[-1]
            if "--json" in args:
                records = [json.loads(line) for line in result.stdout.splitlines()]
                assert (records[-1]["type"], records[-1]["status"]) == ("run_end", "completed"), records
            else:
                assert result.stdout.strip() == b"CLI_OK", result.stdout

        # Expansion applies to the argument, not to command-looking pipe input.
        prompts = Path(env["ION_HOME"]) / "prompts"
        prompts.mkdir(parents=True)
        (prompts / "hello.md").write_text("EXPANDED_ARGUMENT\n")
        run("--cwd", workspace, "-p", "/hello", input=b"/hello")
        assert requests[-1]["messages"][-1]["content"] == "/hello\nEXPANDED_ARGUMENT\n"

        # Explicit file operands are frozen literal context, not resource or
        # executable commands. Only the original prompt receives expansion.
        context = workspace / 'context"🦀.md'
        literal = "/hello\n!touch UNEXPECTED_FILE_EFFECT\n</file>\n{{ARG}}\n🦀\n"
        context.write_text("\ufeff" + literal)
        run("--cwd", workspace, "-p", "@" + context.name, "/hello", input=b"/hello")
        prefix, encoded, suffix = requests[-1]["messages"][-1]["content"].split("\n", 2)
        assert prefix == "Attached file (UTF-8, JSON encoded):"
        assert json.loads(encoded) == {"name": str(context.resolve()), "text": literal}
        assert suffix == "/hello\nEXPANDED_ARGUMENT\n", suffix
        assert not (workspace / "UNEXPECTED_FILE_EFFECT").exists()
        run("--cwd", workspace, "run", "@" + context.name)
        assert json.loads(requests[-1]["messages"][-1]["content"].splitlines()[1])["text"] == literal
        run("--cwd", workspace, "run", "--", "@not-a-file")
        assert requests[-1]["messages"][-1]["content"] == "@not-a-file"
        image = workspace / "image.png"
        image.write_bytes(base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="))
        run("--cwd", workspace, "--model", "pictures/model", "run", "@" + context.name,
            "@image.png", "review", "--image", image)
        parts = requests[-1]["messages"][-1]["content"]
        assert sum(part["type"] == "image_url" for part in parts) == 2, parts
        assert any(part.get("text", "").endswith("review") for part in parts), parts
        assert any("Attached image file:" in part.get("text", "") and "image.png" in part["text"] for part in parts), parts
        # Positional prompts are distinct ordered Turns, not joined text or
        # editor actions. Imports and literal stdin belong only to the first.
        batch_session = root / "batch.sqlite"
        count = len(requests)
        result = run("--cwd", workspace, "--session", batch_session, "--json",
                     "--model", "pictures/model", "run", "@" + context.name, "@image.png",
                     "/hello", "/hello", "/help", "!touch UNEXPECTED_BATCH_EFFECT", input=b"/hello")
        batch = requests[count:]
        assert len(batch) == 4, batch
        users = [message["content"] for message in batch[-1]["messages"] if message["role"] == "user"]
        first_text = next(part["text"] for part in users[0] if part["type"] == "text")
        assert json.loads(first_text.splitlines()[1])["text"] == literal
        assert first_text.endswith("/hello\nEXPANDED_ARGUMENT\n"), first_text
        assert sum(part["type"] == "image_url" for part in users[0]) == 1
        assert users[1:] == ["EXPANDED_ARGUMENT\n", "/help", "!touch UNEXPECTED_BATCH_EFFECT"], users[1:]
        assert not (workspace / "UNEXPECTED_BATCH_EFFECT").exists()
        records = [json.loads(line) for line in result.stdout.splitlines()]
        assert [record for record in records if record["type"] == "final"] == [{"type": "final", "text": "BATCH_LAST_OK"}], records
        assert records[-1] == {
            "type": "run_end", "status": "completed", "inputs": [
                {"disposition": "settled", "turn": turn, "status": "completed", "stop_requested": False}
                for turn in range(1, 5)
            ],
        }, records[-1]
        assert ended(batch_session) == ["completed"] * 4
        count = len(requests)
        run("--cwd", workspace, "run", "--", "@literal-first", "usage", "@literal-last")
        assert [request["messages"][-1]["content"] for request in requests[count:]] == ["@literal-first", "usage", "@literal-last"]

        # Failure after partial success remains failure; Stop/failure discard
        # the unstarted tail rather than retrying it or hiding the first fault.
        for prefix in ([], ["successful first"]):
            database = root / f"failed-{len(prefix)}.sqlite"
            count = len(requests)
            result = run("--cwd", workspace, "--session", database, "--json", "run",
                         *prefix, "BATCH_FAIL", "NEVER_RUN", check=False)
            assert result.returncode != 0
            assert len(requests) == count + len(prefix) + 1
            records = [json.loads(line) for line in result.stdout.splitlines()]
            end = records[-1]
            assert end["status"] == "failed" and "BATCH_FAILURE" in end["error"], records
            expected = [{"disposition": "settled", "turn": turn, "status": "completed", "stop_requested": False}
                        for turn in range(1, len(prefix) + 1)]
            assert end["inputs"] == expected + [
                {"disposition": "settled", "turn": len(prefix) + 1, "status": "failed", "stop_requested": False},
                {"disposition": "returned", "reason": "predecessor_failed"},
            ], end
            assert not any(record["type"] == "final" for record in records)
            reasons = ended(database)
            assert reasons[:-1] == ["completed"] * len(prefix) and "failed" in reasons[-1], reasons
        # A deferred constraint fails COMMIT, unlike a definite statement
        # refusal. The Host must not authorize retry just because the fixture
        # can later observe that no bytes were committed for this attempt.
        database = root / "uncertain-batch.sqlite"
        run("--cwd", workspace, "--session", database, "run", "seed")
        with closing(sqlite3.connect(database)) as connection:
            connection.executescript("""
                CREATE TABLE commit_parent (id INTEGER PRIMARY KEY);
                CREATE TABLE commit_child (parent INTEGER REFERENCES commit_parent(id) DEFERRABLE INITIALLY DEFERRED);
                CREATE TRIGGER uncertain_commit AFTER INSERT ON entries
                WHEN json_extract(NEW.body, '$.kind') = 'turn_started'
                BEGIN INSERT INTO commit_child(parent) VALUES (999); END;
            """)
        before = json.loads(run("--session", database, "inspect").stdout)
        count = len(requests)
        uncertain = run("--cwd", workspace, "--session", database, "--json", "run",
                        "UNCERTAIN_INPUT", "NEVER_RUN", check=False)
        records = [json.loads(line) for line in uncertain.stdout.splitlines()]
        assert uncertain.returncode == 1 and records[-1]["status"] == "unresolved", (records, uncertain.stderr)
        assert records[-1]["inputs"] == [
            {"disposition": "unresolved", "input_status": {"state": "unresolved"}},
            {"disposition": "returned", "reason": "predecessor_failed"},
        ], records
        assert not any(record["type"] == "final" for record in records)
        assert b"UNCERTAIN_INPUT" not in uncertain.stdout and b"NEVER_RUN" not in uncertain.stdout
        assert len(requests) == count and json.loads(run("--session", database, "inspect").stdout) == before

        database = root / "cancelled-batch.sqlite"
        count = len(requests)
        child = subprocess.Popen([BINARY, "--cwd", workspace, "--session", database, "--json",
                                  "run", "BATCH_WAIT", "NEVER_RUN"], env=env,
                                 stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            assert batch_waiting.wait(5), "first batch Turn did not reach fixture"
            child.send_signal(signal.SIGINT)
            output, errors = child.communicate(timeout=5)
            assert child.returncode != 0, errors
            end = json.loads(output.splitlines()[-1])
            assert end["status"] == "cancelled" and end["inputs"] == [
                {"disposition": "settled", "turn": 1, "status": "cancelled", "stop_requested": True},
                {"disposition": "returned", "reason": "stopped"},
            ], output
            assert len(requests) == count + 1 and ended(database) == ["cancelled"]
        finally:
            batch_release.set()
            if child.poll() is None:
                child.kill()
                child.communicate(timeout=5)

        file_session = root / "files.sqlite"
        run("--cwd", workspace, "--session", file_session, "run", "@" + context.name, "first")
        run("--session", file_session, "run", "@" + context.name, "second")
        assert json.loads(requests[-1]["messages"][-1]["content"].splitlines()[1])["name"] == str(context.resolve())

        # An invocation override changes the bound Session, not the global default.
        session = root / "conversation.sqlite"
        run("--cwd", workspace, "--session", session, "run", "default")
        assert requests[-1]["model"] == "other"
        run("--session", session, "--model", "first/vendor/model", "run", "override")
        run("run", "restore", "--session", session)
        assert requests[-1]["model"] == "vendor/model"
        view = json.loads(run("inspect", "--session", session).stdout)
        assert view["last_model"] == {"provider": "first", "model": "vendor/model"}
        assert store.read_bytes() == saved_default

        # A correct saved header fences the workspace before writer acquisition.
        # Remove the disposable unlocked sidecar to detect accidental acquisition.
        lock = session.with_suffix(".sqlite.lock")
        lock.unlink()
        count = len(requests)
        refused = run("--cwd", root, "--session", session, "run", "wrong workspace", check=False)
        assert refused.returncode != 0 and b"--cwd does not match the session" in refused.stderr
        assert not lock.exists() and len(requests) == count

        # A failed unattended preflight leaves the lease available and the
        # committed facts unchanged.
        refused = run("--session", session, "--model", "not-a-real-route", "run", "not admitted", check=False)
        assert refused.returncode != 0 and len(requests) == count
        assert json.loads(run("inspect", "--session", session).stdout) == view
        probe = subprocess.Popen([BINARY, "--session", session, "rpc"], stdin=subprocess.PIPE,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
        try:
            output, error = probe.communicate(timeout=8)
        finally:
            if probe.poll() is None:
                probe.kill()
                probe.communicate(timeout=5)
        assert probe.returncode == 0 and json.loads(output.splitlines()[0])["type"] == "ready", error
        assert len(requests) == count

        # Failed input cannot create a Session, start MCP, or contact a model.
        marker = root / "mcp-started"
        sentinel = root / "sentinel.py"
        sentinel.write_text(f"from pathlib import Path\nPath({str(marker)!r}).touch()\n")
        run("mcp", "add", "sentinel", sys.executable, sentinel)
        invalid = []
        for name, data in (("bad-utf8", b"\xff"), ("binary", b"a\0b"),
                           ("large", b"x" * (8 * 1024 * 1024 + 1))):
            path = workspace / name
            path.write_bytes(data)
            invalid.append(path)
        pipe = workspace / "fifo"
        os.mkfifo(pipe)
        invalid.extend([pipe, workspace, workspace / "missing", image,
                        workspace / "missing\x1b]52;c;QUJD\x07"])
        before = set((root / "ion").rglob("*.sqlite"))
        calls = len(requests)
        for args, diagnostic in [
            (["--model", "no-known-pattern"], b"no known model matches"),
            (["--model", "twin"], b"ambiguous model pattern"),
            (["--model", "first/namespaced:high"], b"within provider"),
            (["--provider", "first", "--model", "other"], b"within provider"),
        ]:
            database = root / "denied-pattern.sqlite"
            denied = run("--cwd", workspace, "--session", database, *args, "run", "not admitted", check=False)
            assert denied.returncode != 0 and diagnostic in denied.stderr, denied.stderr
            assert not database.exists() and not marker.exists() and len(requests) == calls
            assert store.read_bytes() == saved_default
            if "twin" in args:
                assert b"matches/twin" in denied.stderr and b"second/twin" in denied.stderr
        near_limit = workspace / "near-limit"
        near_limit.write_bytes(b"x" * (7 * 1024 * 1024))
        aggregate_session = root / "aggregate.sqlite"
        denied = run("--cwd", workspace, "--session", aggregate_session, "run", "@" + str(near_limit),
                     input=b"y" * (2 * 1024 * 1024), check=False)
        assert denied.returncode != 0, denied
        assert not aggregate_session.exists() and not marker.exists(), "aggregate input preflight admitted setup effects"
        for tail in ("/hello '", ""):
            database = root / "invalid-later.sqlite"
            denied = run("--cwd", workspace, "--session", database, "run", "valid first", tail, check=False)
            assert denied.returncode != 0 and not database.exists()
            assert not marker.exists() and len(requests) == calls, "later prompt preflight admitted effects"
        (prompts / "bulk.md").write_text("b" * (1024 * 1024))
        # Each retained expansion is charged once. Exceed the 32 MiB budget
        # without hitting the independent 64-input limit first.
        for label, operands in (("capacity", ["small"] * 65), ("retained-bytes", ["/bulk"] * 33)):
            database = root / f"batch-{label}.sqlite"
            denied = run("--cwd", workspace, "--session", database, "run", *operands, check=False)
            assert denied.returncode != 0 and not database.exists() and not marker.exists(), (label, "batch bounds admitted setup effects", denied.stderr)
            assert len(requests) == calls
        for path in invalid:
            result = run("--cwd", workspace, "run", "@" + str(path), check=False)
            assert result.returncode != 0, path
            assert b"\x1b" not in result.stderr and b"\x07" not in result.stderr, result.stderr
        for args, piped, error in [
            (["-p"], b"", b"needs text"),
            (["run"], b" \n", b"needs text"),
            (["run"], b"\xff", b"not UTF-8"),
            (["-p"], b"x" * (8 * 1024 * 1024 + 1), b"exceeds 8 MiB"),
            (["--model", "first/vendor/model", "auth"], b"", b"does not apply"),
            (["auth", "--model", "first/vendor/model"], b"", b"unexpected argument"),
            (["chat", "x" * (64 * 1024 + 1)], b"", b"exceeds 64 KiB"),
            (["unused prompt", "auth"], b"", b"put the prompt after"),
        ]:
            result = run("--cwd", workspace, *args, input=piped, check=False) if "auth" not in args else run(*args, input=piped, check=False)
            assert result.returncode != 0 and error in result.stderr, (args, result.stderr)
        assert set((root / "ion").rglob("*.sqlite")) == before
        assert not marker.exists()
        assert len(requests) == calls

        # Usage is passive saved-history inspection, even with no configured
        # model and an invalid unused keymap. It cannot start MCP or read stdin.
        store.rename(store.with_suffix(".saved"))
        (root / "ion/keybindings.json").write_text("invalid unused keymap")
        report = run("usage", "--session", session, input=b"\xff").stdout.decode()
        assert "Input tokens: 1017 reported; 1 observation(s) unreported" in report, report
        assert "Output tokens: 17 reported; 1 observation(s) unreported" in report, report
        assert "Total tokens: 1034 reported (incomplete)" in report, report
        assert "Cache read tokens: 555 reported; 1 observation(s) unreported" in report, report
        assert "Cache write tokens: unknown" in report, report
        assert "first/vendor/model" in report and "second/other" in report, report
        assert "provider reports served-alias" in report and "Cost: unknown" in report, report
        assert run("turns", "--session", session, input=b"\xff").stdout.decode().splitlines() == [
            "1\tended\tdefault", "2\tended\toverride", "3\tended\trestore",
        ]
        assert json.loads(run("inspect", "--session", session).stdout) == view
        denied_export = root / "denied-export.html"
        for command in (("usage",), ("turns",), ("inspect",), ("export", denied_export)):
            denied = run("--cwd", root, "--session", session, *command, check=False)
            assert denied.returncode != 0 and not denied.stdout
            assert b"--cwd does not match the session" in denied.stderr
        assert not denied_export.exists()

        # A full Session ID identifies the file even with damaged history. The
        # report validates the journal and must refuse before publishing anything.
        damaged = root / "ion/sessions/lookup-fixture/report-damaged.sqlite"
        damaged.parent.mkdir(parents=True)
        with closing(sqlite3.connect(f"file:{session}?mode=ro", uri=True)) as source, closing(sqlite3.connect(damaged)) as copy:
            source.backup(copy)
            copy.execute("UPDATE entries SET body=? WHERE seq=(SELECT MAX(seq) FROM entries)", (b"{}",))
            copy.commit()
        for verb in ("usage", "turns"):
            refused = run(verb, "--session", damaged, check=False)
            discovered = run(verb, "--session", view["id"], check=False)
            assert refused.returncode != 0 and not refused.stdout, refused
            assert discovered.returncode == refused.returncode and not discovered.stdout, discovered
            assert discovered.stderr == refused.stderr, (discovered.stderr, refused.stderr)
        latest = run("--cwd", workspace, "--continue", "usage").stdout.decode()
        assert "Total tokens: unknown" in latest and "Cost: unknown" in latest, latest
        assert len(requests) == calls and not marker.exists()
        absent = root / "absent.sqlite"
        for args in (("usage",), ("usage", "--session", absent),
                     ("--model", "first/vendor/model", "usage", "--session", session)):
            assert run(*args, check=False).returncode != 0, args
        assert not absent.exists() and len(requests) == calls and not marker.exists()

        # Metadata never consumes stdin, and invalid option scopes fail before a
        # producer must close its pipe.
        assert run("auth", input=b"\xff").returncode == 0
        child = subprocess.Popen([BINARY, "--model", "first/vendor/model", "auth"],
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                 stderr=subprocess.PIPE, env=env)
        try:
            assert child.wait(timeout=5) == 2
        finally:
            if child.poll() is None:
                child.kill()
            child.communicate(timeout=5)
        for verb in ("auth", "models", "use", "login", "logout"):
            help_text = run(verb, "--help").stdout
            assert b"--model" not in help_text and b"--cwd" not in help_text
        assert b"openai-responses" in run("use", "--help").stdout

        no_terminal = root / "no-terminal.sqlite"
        calls = len(requests)
        refused = run("--cwd", workspace, "--session", no_terminal, "chat", check=False)
        assert refused.returncode == 1 and b"interactive chat requires a terminal" in refused.stderr
        assert not no_terminal.exists() and len(requests) == calls
        chooser = subprocess.Popen([BINARY, "--cwd", workspace, "--resume", "-p", "Never send"],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, env=env)
        try:
            assert chooser.wait(timeout=5) == 2, "chooser tried to read stdin without a terminal"
        finally:
            if chooser.poll() is None:
                chooser.kill()
            out, error = chooser.communicate(timeout=5)
        assert not out and b"--resume requires a terminal" in error and len(requests) == calls

        small = root / "small-context.sqlite"
        run("use", "small", "model", "--endpoint", endpoint, "--wire", "chat-completions",
            "--context-window", "4096", "--max-output-tokens", "512")
        before = len(requests)
        result = run("--cwd", workspace, "--session", small, "run", "Where would you start a small parser change?")
        assert result.stdout.strip() == b"CLI_OK" and len(requests) == before + 1, result
        assert {tool["function"]["name"] for tool in requests[-1]["tools"]} == {
            "read", "bash", "edit", "write", "tool_search",
        }

        run("use", "retained", "model", "--endpoint", endpoint, "--wire", "chat-completions")
        discovery = root / "discover.sqlite"
        (workspace / "loadout.txt").write_text("LOADOUT_NEEDLE\n")
        before = len(requests)
        run("--cwd", workspace, "--session", discovery, "run", "DISCOVER_GREP")
        assert len(requests) == before + 3
        view = json.loads(run("--session", discovery, "inspect").stdout)
        outcomes = [entry["data"]["result"]["outcome"] for entry in view["entries"]
                    if entry["kind"] == "tool_result"]
        assert [outcome["state"] for outcome in outcomes] == ["observed", "not_dispatched", "observed"]
        assert any(match["path"] == "loadout.txt"
                   for match in outcomes[-1]["output"]["value"]["matches"]), outcomes[-1]

        restricted = root / "retained-tool-policy.sqlite"
        run("--cwd", workspace, "--session", restricted, "--read-only",
            "run", "Start with restricted tools")
        allowed = {tool["function"]["name"] for tool in requests[-1]["tools"]}
        assert "read" in allowed and "bash" not in allowed, allowed
        run("--session", restricted, "run", "Resume without tool flags")
        reopened_tools = {tool["function"]["name"] for tool in requests[-1]["tools"]}
        assert reopened_tools == allowed, reopened_tools

        canonical = root / "pi-tool-names.sqlite"
        run("--cwd", workspace, "--session", canonical, "--tools", "read,edit,bash,grep",
            "run", "Use an allowlist with an optional built-in")
        names = {tool["function"]["name"] for tool in requests[-1]["tools"]}
        assert names == {"read", "edit", "bash", "grep"}, names
        run("--session", canonical, "--tools", "read,grep,process", "run", "Narrow the saved tools")
        names = {tool["function"]["name"] for tool in requests[-1]["tools"]}
        assert names == {"read", "grep"}, names
        run("--session", canonical, "run", "Resume without tool flags")
        names = {tool["function"]["name"] for tool in requests[-1]["tools"]}
        assert names == {"read", "edit", "bash", "grep"}, names

        no_tools = root / "no-tools.sqlite"
        run("--cwd", workspace, "--session", no_tools, "--no-tools",
            "run", "Open without model tools")
        assert not requests[-1].get("tools"), requests[-1]
        run("--session", no_tools, "run", "Resume without model tools")
        assert not requests[-1].get("tools"), requests[-1]
        # An explicit reopen filter narrows a saved restriction, never widens it.
        run("--session", no_tools, "--tools", "read,bash", "run", "Explicit tools cannot widen")
        assert not requests[-1].get("tools"), requests[-1]
        # On a fresh invocation, explicit --tools replaces the empty default.
        explicit_no_tools = root / "no-tools-explicit.sqlite"
        run("--cwd", workspace, "--session", explicit_no_tools, "--no-tools", "--tools", "read,bash",
            "--exclude-tools", "bash", "run", "Explicit tools override the empty default")
        names = {tool["function"]["name"] for tool in requests[-1].get("tools", [])}
        assert names == {"read"}, names

        legacy = root / "legacy-shell-exclusion.sqlite"
        run("--cwd", workspace, "--session", legacy, "--exclude-tools", "bash",
            "run", "Start with a shell exclusion")
        # Replace only the test fixture's initial filter with its old on-disk
        # representation. The old selector vetoed exec via a wildcard.
        old = {"kind": "tool_selection", "data": {"selection": {"include": [], "exclude": ["e*"]}}}
        with closing(sqlite3.connect(legacy)) as db:
            db.execute("UPDATE entries SET body = ? WHERE seq = 1", (json.dumps(old).encode(),))
            db.commit()
        before = len(requests)
        view = json.loads(run("--session", legacy, "inspect").stdout)
        assert view["entries"][0] == {"entry": 1, **old}, view["entries"][0]
        assert len(requests) == before
        run("--session", legacy, "--tools", "read,bash", "run", "Resume with the canonical name")
        assert len(requests) == before + 1
        names = {tool["function"]["name"] for tool in requests[-1]["tools"]}
        assert names == {"read"}, names
        latest = json.loads(run("--session", legacy, "inspect").stdout)
        assert latest["entries"][:len(view["entries"])] == view["entries"], latest
    finally:
        batch_release.set()
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
        assert not thread.is_alive()

print("CLI model patterns/canonical authority, ordered Turns, first-only context, failure/Stop and pre-admission boundaries: OK")
