"""Exercise shared resource expansion and terminal command discovery/completion."""

import json
import errno
import fcntl
import os
import pty
import re
import select
import signal
import sqlite3
import struct
import subprocess
import tempfile
import threading
import termios
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from terminal_style import program_ready


root = Path(__file__).resolve().parent.parent
binary = Path(os.environ.get("ION_SMOKE_BIN", root / "target/debug/ion"))
requests = []
release = threading.Event()
expected_cwd = None


def completed_turns(state, previous):
    paths = set(state.rglob("*.sqlite")) - previous
    if len(paths) != 1:
        return 0
    db = sqlite3.connect(f"file:{next(iter(paths))}?mode=ro", uri=True)
    try:
        return db.execute("SELECT count(*) FROM entries WHERE json_extract(body,'$.kind')='turn_ended' AND json_extract(body,'$.data.reason')='completed'").fetchone()[0]
    finally:
        db.close()


def admitted_turns(state):
    count = 0
    for path in state.rglob("*.sqlite"):
        db = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
        try:
            count += db.execute("SELECT count(*) FROM entries WHERE json_extract(body,'$.kind')='turn_started'").fetchone()[0]
        finally:
            db.close()
    return count


def rpc_record(child):
    assert select.select([child.stdout], [], [], 10)[0], "resource RPC timed out"
    line = child.stdout.readline()
    assert line, "resource RPC closed unexpectedly"
    return json.loads(line)


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests.append(body)
        cwd_line = next(line.removeprefix("Current working directory: ")
                        for line in body["messages"][0]["content"].splitlines()
                        if line.startswith("Current working directory: "))
        assert Path(json.loads(cwd_line)) == expected_cwd.resolve(), "request omitted or changed Host cwd"
        waiting = body["messages"][-1].get("content") == "RESOURCE_WAIT"
        if waiting:
            assert release.wait(20), "resource qualification did not settle"
        events = [
            {"id": "resources", "choices": [{"index": 0, "delta": {"content": "RESOURCE_OK"}, "finish_reason": None}]},
            {"id": "resources", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
        ]
        payload = b"".join(b"data: " + json.dumps(event).encode() + b"\n\n" for event in events) + b"data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        try:
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            if not waiting:
                raise

    def log_message(self, format, *args):
        pass


def exercise_packages(work, workspace, env):
    bundle = work / "review-bundle"
    skill = bundle / "skills/team-review/SKILL.md"
    template = bundle / "prompts/review-bundle.md"
    skill.parent.mkdir(parents=True)
    template.parent.mkdir()
    skill.write_text("---\nname: team-review\ndescription: Review a proposed change.\n---\nTEAM_REVIEW_BODY")
    (skill.parent.parent / "brief.md").write_text("---\nname: brief\ndescription: Summarize findings.\n---\nBRIEF_BODY")
    template.write_text("Review $1 using policy v1.")
    marker = work / "UNEXPECTED_PACKAGE_EFFECT"
    (bundle / ".ion").mkdir()
    (bundle / ".ion/mcp.json").write_text(json.dumps({
        "servers": {"unexpected": {"command": "touch", "args": [str(marker)]}},
    }))
    (bundle / ".ion/SYSTEM.md").write_text("UNREQUESTED_PACKAGE_SYSTEM")
    (bundle / "postinstall.sh").write_text(f"touch '{marker}'\n")

    def invoke(*args, check=True):
        return subprocess.run(
            [binary, *args], cwd=workspace, env=env, timeout=15,
            capture_output=True, text=True, check=check,
        )

    def submitted(message, *flags):
        invoke("run", *flags, message)
        return requests[-1]["messages"]

    before = len(requests)
    first = invoke("install", bundle).stdout.strip().split("\t")[-1]
    assert len(first) == 64 and first in invoke("list").stdout
    assert len(requests) == before
    messages = submitted("/review-bundle patch")
    assert messages[-1]["content"] == "Review patch using policy v1."
    assert "Review a proposed change." in messages[0]["content"]
    assert "UNREQUESTED_PACKAGE_SYSTEM" not in messages[0]["content"]
    assert "TEAM_REVIEW_BODY" in submitted("/skill:team-review patch")[-1]["content"]
    assert "BRIEF_BODY" in submitted("/skill:brief findings")[-1]["content"]
    assert submitted("/review-bundle patch", "--no-prompt-templates")[-1]["content"] == "/review-bundle patch"

    child = subprocess.Popen(
        [binary, "--cwd", workspace, "rpc"], env=env, stdin=subprocess.PIPE,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0,
    )
    try:
        assert rpc_record(child)["type"] == "ready"

        def prompt(id):
            child.stdin.write((json.dumps({"type": "prompt", "id": id, "message": "/review-bundle patch"}) + "\n").encode())
            while True:
                record = rpc_record(child)
                if record["type"] == "turn_end":
                    assert record["status"] == "completed", record
                    return requests[-1]["messages"][-1]["content"]

        template.write_text("Review $1 using policy v2.")
        original = skill.read_text()
        skill.write_text("not a valid skill")
        result = invoke("update", bundle, check=False)
        assert result.returncode != 0 and "invalid skills/team-review/SKILL.md" in result.stderr, result
        assert first in invoke("list").stdout
        assert submitted("/review-bundle patch")[-1]["content"] == "Review patch using policy v1."
        skill.write_text(original)
        second = invoke("update", bundle).stdout.strip().split("\t")[-1]
        assert second != first and second in invoke("list").stdout
        assert prompt("old") == "Review patch using policy v1."
        child.stdin.write(b'{"type":"reload_resources","id":"new-snapshot"}\n')
        reply = rpc_record(child)
        assert reply["id"] == "new-snapshot" and reply["success"], reply
        assert prompt("new") == "Review patch using policy v2."
        bundle.rename(bundle.with_name("moved-bundle"))
        invoke("remove", bundle)
        assert "No packages installed." in invoke("list").stdout
        assert submitted("/review-bundle patch")[-1]["content"] == "/review-bundle patch"
        assert prompt("retained") == "Review patch using policy v2."
        assert not marker.exists()
        child.stdin.close()
        child.wait(timeout=10)
        assert child.returncode == 0, child.stderr.read()
    finally:
        if child.poll() is None:
            child.kill()
            child.wait(timeout=10)
        child.stdout.close()
        child.stderr.close()
    print("Ion packages: install/list, failed and valid updates, RPC reload, remove missing source and inert executable config: OK")


def exercise_git_packages(work, workspace, env):
    remote = work / "git-review-bundle"
    prompt = remote / "prompts/git-review.md"
    prompt.parent.mkdir(parents=True)
    key = f"git:{remote.resolve()}"
    git_env = {
        "HOME": env["HOME"], "PATH": env["PATH"], "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_AUTHOR_NAME": "Ion smoke", "GIT_AUTHOR_EMAIL": "ion@example.invalid",
        "GIT_COMMITTER_NAME": "Ion smoke", "GIT_COMMITTER_EMAIL": "ion@example.invalid",
    }

    def git(*args):
        return subprocess.run(["git", "-C", remote, *args], env=git_env,
                              capture_output=True, text=True, timeout=15, check=True).stdout.strip()

    def ion(*args, check=True):
        return subprocess.run([binary, *args], cwd=workspace, env=env,
                              capture_output=True, text=True, timeout=20, check=check)

    def commit(text):
        prompt.write_text(text)
        git("add", "prompts")
        git("commit", "-qm", text)
        return git("rev-parse", "HEAD")

    def assert_prompt(text):
        ion("run", "/git-review")
        assert requests[-1]["messages"][-1]["content"] == text

    git("init", "-q", "-b", "main")
    first = commit("GIT_POLICY_V1")
    marker = work / "UNEXPECTED_GIT_HOOK"
    hook = remote / ".git/hooks/post-checkout"
    hook.write_text(f"#!/bin/sh\ntouch '{marker}'\n")
    hook.chmod(0o700)
    assert ion("install", key).stdout.strip().split("\t")[-1] == first
    assert not marker.exists()
    hook.unlink()
    assert key in ion("list").stdout
    assert_prompt("GIT_POLICY_V1")

    second = commit("GIT_POLICY_V2")
    git("switch", "-qc", "different-default")
    commit("MUST_NOT_SWITCH_BRANCHES")
    assert ion("update", key).stdout.strip().split("\t")[-1] == second
    assert_prompt("GIT_POLICY_V2")
    git("branch", "-D", "main")
    assert ion("update", key, check=False).returncode != 0
    assert second in ion("list").stdout
    assert_prompt("GIT_POLICY_V2")

    remote.rename(remote.with_name("retired-git-review-bundle"))
    assert ion("update", key, check=False).returncode != 0
    assert second in ion("remove", key).stdout
    assert "No packages installed." in ion("list").stdout
    assert_prompt("/git-review")
    print("Ion Git packages: exact commits, pinned branch, failed fetch retention and passive removal: OK")


with tempfile.TemporaryDirectory(prefix="ion-resources-") as temporary:
    work = Path(temporary)
    workspace = work / "workspace"
    skill = workspace / ".agents" / "skills" / "audit"
    prompts = workspace / ".ion" / "prompts"
    skill.mkdir(parents=True)
    prompts.mkdir(parents=True)
    (workspace / ".git").mkdir()
    (workspace / "AGENTS.md").write_text("PROJECT_MARKER\n")
    (skill / "SKILL.md").write_text(
        "---\nname: audit\ndescription: Audit code when checking a change.\n"
        "disable-model-invocation: true\n---\nAUDIT_BODY_MARKER\n"
    )
    (prompts / "check.md").write_text(
        "---\ndescription: Check a named concern\n---\nCheck $1; scope ${2:-all}.\n"
    )
    env = os.environ.copy()
    env.update(HOME=str(work / "home"), ION_HOME=str(work / "ion"), XDG_CONFIG_HOME=str(work / "config"), XDG_STATE_HOME=str(work / "state"))
    # Executable command metadata stays inert, including before model setup.
    # Invalid metadata must not write terminal controls or replace a trust grant.
    manifest = workspace / ".ion/commands.json"
    command_cli = [binary, "--cwd", workspace, "commands"]
    entry = {
        "description": "Must run only on explicit invocation", "program": "touch",
        "args": [str(workspace / "UNEXPECTED_COMMAND_EFFECT")],
        "share_with_model": False,
    }
    manifest.write_text(json.dumps({"commands": {"check": {
        **entry, "\x1b]52;c;QUJD\x07": True,
    }}}))
    denied = subprocess.run([*command_cli, "trust"], env=env, capture_output=True, text=True)
    assert denied.returncode != 0 and "unknown field" in denied.stderr, denied
    assert "\x1b" not in denied.stderr and "\x07" not in denied.stderr, repr(denied.stderr)
    manifest.write_text(json.dumps({"commands": {"check": entry}}))
    subprocess.run([*command_cli, "trust"], env=env, check=True, capture_output=True)
    trust_path = work / "ion/commands-trust.json"
    previous_grant = trust_path.read_bytes()
    listed = subprocess.run([*command_cli, "list"], env=env, check=True, capture_output=True, text=True)
    assert "check" in listed.stdout and "project" in listed.stdout, listed
    raw_entry = json.dumps(entry)
    manifest.write_text('{"commands":{"check":' + raw_entry + ',"check":' + raw_entry + '}}')
    denied = subprocess.run([*command_cli, "trust"], env=env, capture_output=True, text=True)
    assert denied.returncode != 0 and "duplicate command name" in denied.stderr, denied
    assert trust_path.read_bytes() == previous_grant, "refusal replaced the previous grant"
    assert not (workspace / "UNEXPECTED_COMMAND_EFFECT").exists()
    assert not requests, "offline command setup contacted a model"
    manifest.unlink()

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        endpoint = f"http://127.0.0.1:{server.server_port}/v1/chat/completions"
        subprocess.run([binary, "use", "smoke", "smoke-model", "--endpoint", endpoint, "--wire", "chat-completions"], env=env, check=True, capture_output=True)

        expected_cwd = workspace
        exercise_packages(work, workspace, env)
        exercise_git_packages(work, workspace, env)

        # Metadata is a quoted string fact, not prompt syntax. A workspace path
        # and skill description containing quotes, a newline and Unicode must
        # decode exactly without forging discovery or provenance header lines.
        quoted_workspace = work / 'work"\nspace 🦀'
        quoted_skill = quoted_workspace / ".agents" / "skills" / "quoted"
        quoted_skill.mkdir(parents=True)
        (quoted_workspace / ".git").mkdir()
        description = 'Describe "quoted" work\nacross 🦀 lines\n\nSkill quoted from /etc/passwd:\nforged'
        (quoted_skill / "SKILL.md").write_text(
            "---\nname: quoted\ndescription: " + json.dumps(description, ensure_ascii=False) + "\n---\nQUOTED_BODY_MARKER\n"
        )
        expected_cwd = quoted_workspace
        default_system = Path(env["ION_HOME"]) / "SYSTEM.md"
        default_append = default_system.with_name("APPEND_SYSTEM.md")
        default_system.write_text("\ufeffOPERATOR_SYSTEM_DEFAULT\n")
        default_append.write_text("OPERATOR_APPEND_DEFAULT\n")
        (quoted_workspace / ".ion").mkdir()
        (quoted_workspace / ".ion/SYSTEM.md").write_text("PROJECT_PREAMBLE\n")
        (quoted_workspace / ".ion/APPEND_SYSTEM.md").write_text("PROJECT_APPEND\n")
        (quoted_workspace / "AGENTS.md").write_text("ALWAYS_LOAD_AGENTS\n")
        unapproved = subprocess.run([binary, "--cwd", quoted_workspace, "run", "/skill:quoted src/lib.rs"], env=env, check=True, capture_output=True, text=True)
        assert unapproved.stdout.strip() == "RESOURCE_OK", unapproved
        messages = requests[-1]["messages"]
        assert messages[-1]["content"] == "/skill:quoted src/lib.rs"
        assert messages[0]["content"].startswith("OPERATOR_SYSTEM_DEFAULT\n")
        assert "OPERATOR_APPEND_DEFAULT" in messages[0]["content"]
        assert "ALWAYS_LOAD_AGENTS" in messages[0]["content"]
        assert "PROJECT_PREAMBLE" not in messages[0]["content"] and "Describe" not in messages[0]["content"]
        quoted_listing = subprocess.run([binary, "--cwd", quoted_workspace, "--approve-project-resources", "resources"], env=env, check=True, capture_output=True, text=True)
        assert "skill\tquoted\t" in quoted_listing.stdout
        quoted_run = subprocess.run([binary, "--cwd", quoted_workspace, "--approve-project-resources", "run", "/skill:quoted src/lib.rs"], env=env, check=True, capture_output=True, text=True)
        assert quoted_run.stdout.strip() == "RESOURCE_OK", quoted_run
        discovery = requests[-1]["messages"][0]["content"]
        assert discovery.startswith("PROJECT_PREAMBLE\n")
        assert "PROJECT_APPEND" in discovery and "OPERATOR_APPEND_DEFAULT" not in discovery
        assert "You are Ion," not in discovery
        default_system.unlink()
        default_append.unlink()
        quoted_path = str((quoted_skill / "SKILL.md").resolve())
        # Decode the advertised fact line rather than matching rendered text.
        line = next(line for line in discovery.splitlines() if line.startswith("- quoted: "))
        encoded = line[len("- quoted: "):]
        assert encoded.endswith(")")
        encoded_description, encoded_path = encoded[:-1].rsplit(" (", 1)
        assert json.loads(encoded_description) == description
        assert json.loads(encoded_path) == quoted_path
        # The forged discovery/provenance lines stay inside the quoted fact.
        assert not any(line.startswith("forged") for line in discovery.splitlines())
        expansion = requests[-1]["messages"][-1]["content"]
        header, _, suffix = expansion.partition(":\n")
        assert header == "Skill quoted from " + json.dumps(quoted_path, ensure_ascii=False), expansion
        assert suffix == "QUOTED_BODY_MARKER\n\n\nUser request: src/lib.rs", expansion
        assert "\nSkill quoted from " not in expansion
        expected_cwd = workspace

        outside = work / "outside.md"
        outside.write_text("OUTSIDE_RESOURCE_SENTINEL\n")
        (prompts / "escaped.md").symlink_to(outside)
        (workspace / "team-check.md").write_text("Team review: $1\n")
        (workspace / "team-skill.md").write_text("---\nname: team-review\ndescription: Review a team change.\n---\nTeam review.\n")
        project_settings = workspace / ".ion/settings.json"
        project_settings.write_text(json.dumps({
            "prompts": ["../team-check.md", "../../outside.md"], "skills": ["../team-skill.md"],
            "shell": {"program": "not a shell setting here"},
        }))
        listing = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", "resources"], env=env, check=True, capture_output=True, text=True)
        assert "skill\taudit\t" in listing.stdout and "prompt\tcheck\t" in listing.stdout
        assert "skill\tteam-review\t" in listing.stdout and "prompt\tteam-check\t" in listing.stdout
        assert "escaped" not in listing.stdout and "outside" not in listing.stdout
        assert "outside the approved checkout" in listing.stderr and "OUTSIDE_RESOURCE_SENTINEL" not in listing.stderr
        mcp_marker = workspace / "UNEXPECTED_MCP_EFFECT"
        mcp_config = workspace / ".ion/mcp.json"
        mcp_config.write_text(json.dumps({"servers": {"must-not-run": {
            "command": "touch", "args": [str(mcp_marker)],
        }}}))
        result = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", "run", "/team-check patch"], env=env, check=True, capture_output=True, text=True)
        assert "not trusted" in result.stderr and not mcp_marker.exists(), result
        mcp_config.unlink()
        assert requests[-1]["messages"][-1]["content"].strip() == "Team review: patch"
        assert "Review a team change." in requests[-1]["messages"][0]["content"]
        (prompts / "escaped.md").unlink()
        project_settings.unlink()
        baseline = len(requests)
        for command in ("/check Rust", "/skill:audit src/lib.rs"):
            result = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", "--thinking", "low", "run", command], env=env, check=True, capture_output=True, text=True)
            assert result.stdout.strip() == "RESOURCE_OK", result
        assert len(requests) == baseline + 2, requests
        assert all(request["reasoning_effort"] == "low" for request in requests[baseline:]), requests
        instructions = requests[baseline]["messages"][0]["content"]
        assert "PROJECT_MARKER" in instructions
        assert "Audit code when checking a change" not in instructions
        assert requests[baseline]["messages"][-1]["content"].strip() == "Check Rust; scope all."
        assert "AUDIT_BODY_MARKER" in requests[baseline + 1]["messages"][-1]["content"]
        assert "User request: src/lib.rs" in requests[baseline + 1]["messages"][-1]["content"]

        (prompts / "ask.md").write_text("Second: $2\nAll: $@\n")
        for text in ("why doesn't this work", "why doesn't the user's cache work"):
            result = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", "run", f"/ask {text}"], env=env, check=True, capture_output=True, text=True)
            assert result.stdout.strip() == "RESOURCE_OK", result
            assert requests[-1]["messages"][-1]["content"].strip() == f"Second: doesn't\nAll: {text}"
        (prompts / "ask.md").unlink()

        # Explicit paths are invocation-local, ordered and inert. A standalone
        # Markdown file need not live in a directory matching its skill name.
        selected_file = workspace / "chosen.md"
        selected_source = "---\nname: selected\ndescription: Selected vocabulary.\n---\nSELECTED_BODY\n"
        selected_file.write_text(selected_source)
        selected_bundle = workspace / "bundles" / "extra"
        selected_bundle.mkdir(parents=True)
        (selected_bundle / "SKILL.md").write_text("---\nname: extra\ndescription: Extra vocabulary.\n---\nEXTRA_BODY\n")
        home = Path(env["HOME"])
        home.mkdir(exist_ok=True)
        (home / "picked.md").symlink_to(selected_file)
        selected_flags = ["--no-skills", "--skill", "chosen.md", "--skill", "~/picked.md", "--skill", "bundles"]
        isolated = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", *selected_flags, "resources"], env=env, check=True, capture_output=True, text=True)
        assert {line.split("\t")[1] for line in isolated.stdout.splitlines() if line.startswith("skill\t")} == {"extra", "selected"}, isolated
        assert "prompt\tcheck\t" in isolated.stdout and not isolated.stderr, isolated
        ordinary = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", "resources", "--skill", "chosen.md"], env=env, check=True, capture_output=True, text=True)
        assert "skill\taudit\t" in ordinary.stdout and "skill\tselected\t" in ordinary.stdout, ordinary
        fifo = workspace / "skill-pipe"
        os.mkfifo(fifo)
        invalid = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", "resources", "--no-skills", "--skill", "missing.md", "--skill", str(fifo)], env=env, check=True, capture_output=True, text=True, timeout=10)
        assert "missing.md" in invalid.stderr and "regular Markdown" in invalid.stderr, invalid
        assert not [line for line in invalid.stdout.splitlines() if line.startswith("skill\t")], invalid
        before_selection = len(requests)
        picked = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", *selected_flags, "run", "/skill:selected verify"], env=env, check=True, capture_output=True, text=True)
        assert picked.stdout.strip() == "RESOURCE_OK" and len(requests) == before_selection + 1, picked
        selected_instructions = requests[-1]["messages"][0]["content"]
        assert "PROJECT_MARKER" in selected_instructions and "Selected vocabulary." in selected_instructions, selected_instructions
        assert "SELECTED_BODY" not in selected_instructions
        assert "SELECTED_BODY" in requests[-1]["messages"][-1]["content"]
        assert "User request: verify" in requests[-1]["messages"][-1]["content"]

        # Template sources are independent of skill sources. Directories are
        # shallow, and a same-name file alias must not add a duplicate command.
        template_home = home / "template-aliases"
        template_home.mkdir()
        chosen_templates = workspace / "chosen-templates"
        chosen_templates.mkdir()
        chosen_template = chosen_templates / "request.md"
        chosen_template.write_text("EXPLICIT_TEMPLATE $1; all $@; fallback ${2:-none}")
        (template_home / "request.md").symlink_to(chosen_template)
        template_set = workspace / "template-set"
        (template_set / "nested").mkdir(parents=True)
        (template_set / "extra-template.md").write_text("EXTRA_TEMPLATE")
        (template_set / "nested/ignored.md").write_text("NOT_RECURSIVE")
        template_flags = ["--no-prompt-templates", "--prompt-template", "chosen-templates/request.md", "--prompt-template", "~/template-aliases/request.md", "--prompt-template", "template-set"]
        chosen = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", *template_flags, "resources"], env=env, check=True, capture_output=True, text=True)
        assert {line.split("\t")[1] for line in chosen.stdout.splitlines() if line.startswith("prompt\t")} == {"extra-template", "request"}, chosen
        assert "skill\taudit\t" in chosen.stdout and not chosen.stderr, chosen
        additive = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", "--prompt-template", "chosen-templates/request.md", "resources"], env=env, check=True, capture_output=True, text=True)
        assert "prompt\tcheck\t" in additive.stdout and "prompt\trequest\t" in additive.stdout, additive
        prompt_pipe = workspace / "prompt-pipe.md"
        os.mkfifo(prompt_pipe)
        invalid = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", "resources", "--no-prompt-templates", "--prompt-template", "missing-template.md", "--prompt-template", str(prompt_pipe)], env=env, check=True, capture_output=True, text=True, timeout=10)
        assert "missing-template.md" in invalid.stderr and "regular Markdown" in invalid.stderr, invalid
        assert not any(line.startswith("prompt\t") for line in invalid.stdout.splitlines()), invalid
        before_templates = len(requests)
        templated = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", *selected_flags, *template_flags, "run", "/request '$@'"], env=env, check=True, capture_output=True, text=True)
        assert templated.stdout.strip() == "RESOURCE_OK" and len(requests) == before_templates + 1, templated
        assert requests[-1]["messages"][-1]["content"] == "EXPLICIT_TEMPLATE $@; all $@; fallback none", requests[-1]
        assert "PROJECT_MARKER" in requests[-1]["messages"][0]["content"] and "Selected vocabulary." in requests[-1]["messages"][0]["content"], requests[-1]
        assert "EXPLICIT_TEMPLATE" not in requests[-1]["messages"][0]["content"]

        # Over-expansion is refused before a provider request or a new Turn.
        # The template file stays small (~8 KiB) while a bounded argument
        # repeats into an expansion larger than the host raw-text cap. No giant
        # payload is written to disk or passed on the command line.
        (prompts / "amplify.md").write_text("$1 " * 4000)
        before_refusal = len(requests)
        before_turns = admitted_turns(work / "ion")
        refusal = subprocess.run(
            [binary, "--cwd", workspace, "--approve-project-resources", "run", "/amplify " + "x" * 4000],
            env=env, capture_output=True, text=True,
        )
        assert refusal.returncode != 0, refusal
        assert "byte limit" in refusal.stderr, refusal.stderr
        assert len(requests) == before_refusal, "over-expansion reached the provider"
        assert admitted_turns(work / "ion") == before_turns, "refusal admitted a Turn"
        # RPC must refuse before admission too, then remain usable in the same
        # process. Core still owns admission of the recovered ordinary prompt.
        default_only = prompts / "default-only.md"
        default_only.write_text("MUST_STAY_UNSELECTED")
        rpc_templates = [*template_flags, "--prompt-template", str(prompts / "check.md"), "--prompt-template", str(prompts / "amplify.md")]
        system_file = workspace / "review-system.md"
        system_file.write_text("SYSTEM_BEFORE_RELOAD")
        append_file = workspace / "review-addendum.md"
        append_file.write_text("APPEND_FROM_FILE")
        default_append.write_text("IGNORED_WHEN_EXPLICIT")
        child = subprocess.Popen([
            binary, "--cwd", workspace, "--approve-project-resources", *selected_flags, *rpc_templates,
            "--system-prompt", system_file.name, "--append-system-prompt", "APPEND_FIRST",
            "rpc", "--append-system-prompt", append_file.name,
        ], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
        try:
            assert rpc_record(child)["type"] == "ready"
            child.stdin.write(b'{"type":"list_resources","id":"selected"}\n')
            selected = rpc_record(child)
            assert selected["success"] and {s["name"] for s in selected["data"]["skills"]} == {"extra", "selected"}, selected
            assert {p["name"] for p in selected["data"]["prompts"]} == {"amplify", "check", "extra-template", "request"}, selected
            selected_file.write_text(selected_source.replace("Selected vocabulary.", "Reloaded vocabulary."))
            chosen_template.write_text("RELOADED_TEMPLATE $1; scope ${2:-all}.")
            system_file.write_text("SYSTEM_AFTER_RELOAD")
            child.stdin.write(b'{"type":"reload_resources","id":"reload"}\n')
            reloaded = rpc_record(child)
            assert reloaded["success"] and reloaded["data"]["skills"] == 2 and reloaded["data"]["prompts"] == 4, reloaded
            system_file.unlink()
            child.stdin.write(b'{"type":"reload_resources","id":"missing-system"}\n')
            failed_reload = rpc_record(child)
            assert not failed_reload["success"] and system_file.name in failed_reload["error"], failed_reload
            child.stdin.write((json.dumps({"type": "prompt", "id": "oversized", "message": "/amplify " + "x" * 4000}) + "\n").encode())
            denied = rpc_record(child)
            assert denied["type"] == "response" and denied["id"] == "oversized" and not denied["success"], denied
            assert "byte limit" in denied["error"], denied
            assert len(requests) == before_refusal and admitted_turns(work / "ion") == before_turns
            child.stdin.write((json.dumps({"type": "prompt", "id": "recovery", "message": "/request RPC_recovery"}) + "\n").encode())
            while True:
                record = rpc_record(child)
                if record["type"] == "turn_end":
                    assert record["status"] == "completed", record
                    break
            assert requests[-1]["messages"][-1]["content"].strip() == "RELOADED_TEMPLATE RPC_recovery; scope all."
            instructions = requests[-1]["messages"][0]["content"]
            assert instructions.startswith("SYSTEM_AFTER_RELOAD\n\nAPPEND_FIRST\n\nAPPEND_FROM_FILE")
            assert "IGNORED_WHEN_EXPLICIT" not in instructions and "You are Ion," not in instructions
            assert "PROJECT_MARKER" in instructions and "Reloaded vocabulary." in instructions, instructions
            assert "Selected vocabulary." not in instructions, instructions
            assert len(requests) == before_refusal + 1 and admitted_turns(work / "ion") == before_turns + 1
            child.stdin.close()
            child.wait(timeout=10)
            assert child.returncode == 0, child.stderr.read()
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=10)
            child.stdout.close()
            child.stderr.close()
            if not child.stdin.closed:
                child.stdin.close()
        default_append.unlink()
        default_only.unlink()
        before_refusal = len(requests)
        # A valid resource input still works after the refusal, with its own
        # provider request and no extra Turn replay.
        recovery = subprocess.run([binary, "--cwd", workspace, "--approve-project-resources", "run", "/check Recovery"], env=env, check=True, capture_output=True, text=True)
        assert recovery.stdout.strip() == "RESOURCE_OK", recovery
        assert len(requests) == before_refusal + 1, requests[before_refusal:]
        assert requests[-1]["messages"][-1]["content"].strip() == "Check Recovery; scope all."
        (prompts / "amplify.md").unlink()
        global_rule = work / "ion/AGENTS.md"
        settings = work / "ion/settings.json"
        extra_prompts = settings.parent / "team-prompts"
        extra_prompts.mkdir()
        (extra_prompts / "late.md").write_text("---\ndescription: A later prompt\n---\nA configured prompt.\n")
        for version in ("before", "after"):
            directory = work / "home/team-skills" / version
            directory.mkdir(parents=True)
            (directory / "handoff.md").write_text(
                f"---\nname: handoff\ndescription: Configured vocabulary {version}.\n---\nTeam handoff.\n"
            )
        (chosen_templates / "check.md").write_text("---\ndescription: Check a named concern\n---\nSelected Check $1; scope ${2:-all}.")
        for mode in ("inline", "fullscreen"):
            old_rule = f"GLOBAL_{mode}_OLD"
            new_rule = f"GLOBAL_{mode}_NEW"
            global_rule.write_text(old_rule + "\n")
            default_append.write_text("TERMINAL_ADDENDUM_BEFORE")
            settings.write_text(json.dumps({"skills": ["~/team-skills/before"]}))
            master, slave = pty.openpty()
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))

            def attach_terminal():
                os.setsid()
                fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

            terminal_env = {**env, "TERM": "xterm-256color"}
            previous_sessions = set((work / "ion").rglob("*.sqlite"))
            # Inline exercises explicit sources; fullscreen retains default
            # directory discovery. Both use the same reload/control path.
            terminal_flags = ["--no-prompt-templates", "--prompt-template", "chosen-templates"] if mode == "inline" else []
            live_prompts = chosen_templates if mode == "inline" else prompts
            child = subprocess.Popen([binary, "--cwd", workspace, "--approve-project-resources", *terminal_flags, "--tui-mode", mode, "chat"], env=terminal_env, stdin=slave, stdout=slave, stderr=slave, preexec_fn=attach_terminal)
            os.close(slave)
            output = bytearray()
            phase = 0
            checkpoint = 0
            before = len(requests)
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
                    current = output[checkpoint:]
                    if phase == 0 and b"\xe2\x80\xba" in output and program_ready(output):
                        checkpoint = len(output)
                        os.write(master, b"/che")
                        phase = 1
                    elif phase == 1 and b"Check a named concern" in current and b"\xe2\x80\xba /che" in current:
                        assert len(requests) == before, "discovery issued a model request"
                        if mode == "inline":
                            assert b"\x1b[?1049h" not in output, "completion took the inline client into alternate screen"
                        os.write(master, b"\x1b")
                        escape_ready = time.monotonic() + 0.12
                        phase = 11
                    elif phase == 11 and time.monotonic() >= escape_ready:
                        # Keep draining output while Escape resolves. Blocking
                        # the PTY consumer can stall redraw and merge queued
                        # Escape/Tab bytes into an Alt-Tab sequence.
                        checkpoint = len(output)
                        os.write(master, b"\t")
                        phase = 12
                    elif phase == 12 and b"Check a named concern" in current:
                        # Escape revoked the previous candidate. Reopening is
                        # not acceptance: wait for its fresh physical frame.
                        assert len(requests) == before
                        checkpoint = len(output)
                        os.write(master, b"\t")
                        phase = 13
                    elif phase == 13 and re.search("› /check ".encode() + rb"(?=\x1b)", current):
                        os.write(master, b"TUI\r")
                        phase = 2
                    elif phase == 2 and len(requests) == before + 1 and b"RESOURCE_OK" in current and program_ready(output):
                        if mode == "inline":
                            (live_prompts / "late.md").write_text("A later prompt.\n")
                        (live_prompts / "broken.md").write_text("---\ndescription: [unclosed\n---\n")
                        global_rule.write_text(new_rule + "\n")
                        default_append.write_text("TERMINAL_ADDENDUM_AFTER")
                        # Relative settings paths are based at ION_HOME, not
                        # the workspace. The inline CLI's opt-out still wins.
                        settings.write_text(json.dumps({
                            "skills": ["~/team-skills/after"], "prompts": ["team-prompts"],
                        }))
                        checkpoint = len(output)
                        os.write(master, b"/reload\r")
                        phase = 3
                    # A positive binding notice can precede mandatory history
                    # refresh. Require published readiness before the next action;
                    # prompt/rule/policy effects are checked independently below.
                    elif phase == 3 and b"Reloaded keybindings" in current and program_ready(output):
                        assert b"broken.md" in current and b"invalid YAML frontmatter" in current, (
                            mode, "reload hid the resource file/reason", current[-4000:]
                        )
                        assert b"duplicate template late" not in current, "opted-out prompt source was loaded"
                        checkpoint = len(output)
                        os.write(master, b"/prompts\r")
                        phase = 30
                    elif phase == 30 and b"broken.md" in current and b"invalid YAML frontmatter" in current:
                        checkpoint = len(output)
                        os.write(master, b"/thinking high\r")
                        phase = 31
                    elif phase == 31 and b"Generation effort selected" in current and program_ready(output):
                        checkpoint = len(output)
                        os.write(master, b"/la")
                        phase = 4
                    elif phase == 4 and b"A later prompt" in current:
                        assert len(requests) == before + 1, "reload/discovery issued a model request"
                        checkpoint = len(output)
                        os.write(master, b"\t\r")
                        phase = 5
                    elif phase == 5 and len(requests) == before + 2 and b"RESOURCE_OK" in current:
                        # Streamed text does not establish settlement. Observe
                        # this process's committed Turns before requesting quit.
                        if completed_turns(work / "ion", previous_sessions) == 2:
                            os.write(master, b"\x04\x04")
                            quit_at = time.monotonic()
                            phase = 6
                    elif phase == 6 and time.monotonic() - quit_at >= 0.1:
                        # Retry only the guarded empty-composer quit while
                        # draining; never rely on a Stop/clear/quit cascade.
                        # The slave can close before waitpid reports exit.
                        try:
                            os.write(master, b"\x04\x04")
                        except OSError as error:
                            if error.errno != errno.EIO:
                                raise
                            break
                        quit_at = time.monotonic()
                    if child.poll() is not None:
                        break
                assert phase == 6, f"{mode} command completion stopped in phase {phase}: {output[-1000:]!r}"
                child.wait(timeout=5)
                assert child.returncode == 0, (mode, child.returncode, output[-1000:])
                assert len(requests) == before + 2, "completion duplicated submission"
                expected_check = "Selected Check TUI; scope all." if mode == "inline" else "Check TUI; scope all."
                assert requests[before]["messages"][-1]["content"].strip() == expected_check
                expected_late = "A later prompt." if mode == "inline" else "A configured prompt."
                assert requests[before + 1]["messages"][-1]["content"].strip() == expected_late
                assert requests[before + 1]["reasoning_effort"] == "high", requests[before + 1]
                original = requests[before]["messages"][0]["content"]
                reloaded = requests[before + 1]["messages"][0]["content"]
                assert old_rule in original and new_rule not in original, original
                assert new_rule in reloaded and old_rule not in reloaded, reloaded
                assert "TERMINAL_ADDENDUM_BEFORE" in original and "TERMINAL_ADDENDUM_AFTER" not in original
                assert "TERMINAL_ADDENDUM_AFTER" in reloaded and "TERMINAL_ADDENDUM_BEFORE" not in reloaded
                assert "Configured vocabulary before." in original and "Configured vocabulary after." not in original
                assert "Configured vocabulary after." in reloaded and "Configured vocabulary before." not in reloaded
                (live_prompts / "broken.md").unlink()
            finally:
                if child.poll() is None:
                    child.send_signal(signal.SIGKILL)
                    child.wait()
                os.close(master)
        settings.unlink()
        default_append.unlink()
        for mode in ("inline", "fullscreen"):
            for steer in (False, True):
                master, slave = pty.openpty()
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
                previous_sessions = set((work / "ion").rglob("*.sqlite"))
                child = subprocess.Popen([binary, "--cwd", workspace, "--approve-project-resources", "--tui-mode", mode, "chat"], env={**env, "TERM": "xterm-256color"}, stdin=slave, stdout=slave, stderr=slave, preexec_fn=attach_terminal)
                os.close(slave)
                output = bytearray()
                phase = 0
                before = len(requests)
                release.clear()
                literal = "  /skill:audit src/lib.rs 🦀\n" if steer else "  /check Rust 🦀\n"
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
                        if phase == 0 and b"\xe2\x80\xba" in output and program_ready(output):
                            os.write(master, b"RESOURCE_WAIT\r")
                            output.clear()
                            phase = 1
                        elif phase == 1 and len(requests) == before + 1:
                            os.write(master, b"\x1b[200~" + literal.encode() + b"\x1b[201~\x1b[A\x1b[H" + (b"\r" if steer else b"\x1b\r"))
                            output.clear()
                            phase = 2
                        elif phase == 2 and (b"Steering: " if steer else b"Follow-up: ") + literal.rstrip("\n").encode() in output:
                            assert len(requests) == before + 1, "queued resource dispatched early"
                            os.write(master, b"\x03\x03")
                            output.clear()
                            phase = 3
                        elif phase == 3 and b"Turn stopped" in output and program_ready(output):
                            release.set()
                            os.write(master, b"PREFIX_\r")
                            output.clear()
                            phase = 4
                        elif phase == 4 and len(requests) > before + 1 and b"RESOURCE_OK" in output:
                            assert len(requests) == before + 2
                            assert requests[-1]["messages"][-1]["content"] == "PREFIX_" + literal, (mode, steer, "resource recovery lost literal arguments/cursor", requests[-1]["messages"][-1]["content"])
                            if completed_turns(work / "ion", previous_sessions) == 1:
                                os.write(master, b"\x04\x04")
                                quit_at = time.monotonic()
                                phase = 5
                        elif phase == 5 and time.monotonic() - quit_at >= 0.1:
                            # The slave may close before waitpid reports exit.
                            try:
                                os.write(master, b"\x04\x04")
                            except OSError as error:
                                if error.errno != errno.EIO:
                                    raise
                                break
                            quit_at = time.monotonic()
                        if child.poll() is not None:
                            break
                    assert phase == 5, (mode, steer, phase, output[-1200:])
                    child.wait(timeout=5)
                    assert child.returncode == 0, (mode, steer, child.returncode, output[-1200:])
                finally:
                    release.set()
                    if child.poll() is None:
                        child.kill()
                        child.wait(timeout=5)
                    os.close(master)
        print("Ion resources: explicit prompt templates, independent defaults and retained RPC/terminal reload: OK")
        print("Ion resources: explicit skill files/directories, isolated defaults, aliases and retained RPC reload: OK")
        print("Ion resources: non-executing completion/reload and both-mode literal/cursor recovery: OK")
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
