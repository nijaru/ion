#!/usr/bin/env python3
"""Drive read-only planning and an explicit handoff through both terminal modes."""
import json
import os
import sqlite3
import subprocess
import tempfile
import threading
from contextlib import closing
from http.server import ThreadingHTTPServer
from pathlib import Path

from smoke_coding import BINARY, Provider, tool_call
from smoke_input_files import FileTerminal

PLAN = "1. Update note.txt with the verified value α."
EDIT = " Use the title Beta."
EDITED_PLAN = PLAN + EDIT
DRAFT_PREFIX = "Implement this plan:\n\n"
BASELINE = "CODING_SESSION_BASELINE"


def facts(path):
    with closing(sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True)) as db:
        return [json.loads(body) for (body,) in db.execute("SELECT body FROM entries ORDER BY seq")]


class PlannerFixture(Provider):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(body)
        try:
            names = {tool["function"]["name"] for tool in body["tools"]}
            users = [m["content"] for m in body["messages"] if m["role"] == "user"]
            if users[-1] in ("Draft a plan", "Refine the old plan", "Draft a new plan"):
                assert names == {"read", "ls", "find", "grep"}, names
                assert "read-only planning mode" in json.dumps(body["messages"])
                assert BASELINE not in json.dumps(body["messages"]), body["messages"]
                if users[-1] == "Refine the old plan":
                    self.send_error(400, "PLANNING_FIXTURE_REFUSAL")
                    return
                assert users == [users[-1]], users
                results = {m["tool_call_id"]: json.loads(m["content"]) for m in body["messages"] if m["role"] == "tool"}
                if not results:
                    self.send_calls([
                        tool_call("inspect", "read", {"path": "note.txt"}),
                        tool_call("deny-write", "write", {"path": "denied.txt", "content": "wrong"}),
                        tool_call("deny-shell", "exec", {"command": "touch denied-shell"}),
                    ])
                else:
                    assert set(results) == {"inspect", "deny-write", "deny-shell"}, results
                    assert results["inspect"]["result"]["content"] == "original\n", results
                    assert results["deny-write"]["is_error"] and results["deny-shell"]["is_error"], results
                    self.send_final(PLAN if users[-1] == "Draft a new plan" else "OBSOLETE_PLAN")
                return
            assert {"read", "write", "exec", "subagent"} <= names, names
            assert "read-only planning mode" not in json.dumps(body["messages"])
            if users == ["Establish the coding context"]:
                self.send_final(BASELINE)
                return
            assert users == ["Establish the coding context", DRAFT_PREFIX + EDITED_PLAN], users
            assert any(m["role"] == "assistant" and m["content"] == BASELINE for m in body["messages"])
            assert "OBSOLETE_PLAN" not in json.dumps(body["messages"])
            if body["messages"][-1]["role"] == "tool":
                assert not json.loads(body["messages"][-1]["content"])["is_error"]
                self.send_final("IMPLEMENTED_PLAN")
            else:
                self.send_calls([tool_call("approved-write", "write", {"path": "applied.txt", "content": "confirmed α\n"})])
        except Exception as error:
            self.server.errors.append(repr(error))
            self.send_error(500, "planning fixture assertion failed")


def exercise(mode, root, env, provider):
    cwd = root / mode
    cwd.mkdir()
    (cwd / "note.txt").write_text("original\n")
    terminal = FileTerminal(BINARY, cwd, env, mode)
    before = len(provider.requests)
    home = Path(env["ION_HOME"])
    previous_plans = set(home.rglob("plans/*.sqlite"))
    try:
        def screen():
            return "\n".join(terminal.snapshot()[0])

        def wait_text(text):
            terminal.wait(lambda: text in screen())

        def start_plan():
            terminal.wait_ready()
            terminal.send("/plan\r")
            wait_text("Plan · read-only")
            terminal.wait_ready()

        def plan_path(exclude):
            added = set(home.rglob("plans/*.sqlite")) - exclude
            assert len(added) == 1, added
            return added.pop()

        terminal.wait_ready()
        terminal.send("Establish the coding context\r")
        terminal.wait_turn()
        original = facts(terminal.database)
        assert len(provider.requests) == before + 1

        start_plan()
        assert len(provider.requests) == before + 1
        first = plan_path(previous_plans)
        terminal.send("!touch human-shell\r")
        wait_text("direct shell is not enabled")
        terminal.send(b"\x03/new\r")
        wait_text("before changing Sessions")
        terminal.send(b"\x03Draft a plan\r")
        wait_text("OBSOLETE_PLAN")
        terminal.wait(lambda: any(e["kind"] == "turn_ended" for e in facts(first)) and "Working" not in screen())
        terminal.send("Refine the old plan\r")
        wait_text("provider returned HTTP 400")
        terminal.wait(lambda: sum(e["kind"] == "turn_ended" for e in facts(first)) == 2 and "Working" not in screen())
        terminal.send("/plan accept\r")
        wait_text("latest planning turn has no completed text")
        terminal.wait(lambda: terminal.editor_matches("/plan accept"))
        assert "Plan · read-only" in screen()
        terminal.send(b"\x03/plan cancel\r")
        wait_text("Returned without the plan")
        assert facts(terminal.database) == original
        assert len(provider.requests) == before + 4, provider.errors

        start_plan()
        second = plan_path(previous_plans | {first})
        terminal.send("Draft a new plan\r")
        wait_text(PLAN)
        terminal.wait(lambda: any(e["kind"] == "turn_ended" for e in facts(second)) and "Working" not in screen())
        terminal.resize(25, 44)
        wait_text("Plan · read-only")
        terminal.resize(30, 100)
        terminal.send("/plan accept\r")
        terminal.wait(lambda: "Plan is an unsent draft" in screen() and "› Implement this plan:" in screen() and PLAN in screen())
        assert "Plan · read-only" not in screen()
        assert facts(terminal.database) == original
        assert len(provider.requests) == before + 6, provider.errors
        assert set(p.name for p in cwd.iterdir()) == {"note.txt"}
        assert (cwd / "note.txt").read_bytes() == b"original\n"

        # Edit the draft rather than letting the original model answer go through.
        terminal.send(EDIT)
        wait_text(EDITED_PLAN)
        assert len(provider.requests) == before + 6
        terminal.send(b"\r")
        terminal.wait_turn()
        wait_text("IMPLEMENTED_PLAN")
        assert (cwd / "applied.txt").read_text() == "confirmed α\n"
        assert len(provider.requests) == before + 8 and not provider.errors, provider.errors
        terminal.finish()
        if mode == "inline":
            history = terminal.tmux("capture-pane", "-p", "-S", "-", "-t", "ion:0.0")
            assert history.count(BASELINE) == 1, history
        # Inspect planning evidence without reacquiring a coding runtime or replaying.
        inspected = subprocess.run([BINARY, "inspect", "--session", second], env=env, cwd=cwd,
                                   check=True, capture_output=True, text=True)
        assert "Draft a new plan" in inspected.stdout and "deny-write" in inspected.stdout
        assert len(provider.requests) == before + 8
    finally:
        terminal.close()
    print(f"Planning {mode}: isolated tools/history, failed revision refusal, draft-only handoff and explicit write: OK")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="ion-plan-smoke-") as directory, ThreadingHTTPServer(("127.0.0.1", 0), PlannerFixture) as provider:
        root = Path(directory).resolve()
        env = {key: value for key, value in os.environ.items() if key in ("PATH", "SHELL", "TMPDIR")}
        env.update(HOME=str(root / "home"), ION_HOME=str(root / "ion"), TERM="xterm-256color")
        provider.requests, provider.errors = [], []
        thread = threading.Thread(target=provider.serve_forever)
        thread.start()
        try:
            subprocess.run([BINARY, "use", "smoke", "planning", "--endpoint",
                            f"http://127.0.0.1:{provider.server_port}/v1/chat/completions",
                            "--wire", "chat-completions"], env=env, check=True, capture_output=True)
            for mode in ("inline", "fullscreen"):
                exercise(mode, root, env, provider)
        finally:
            provider.shutdown()
            thread.join()
