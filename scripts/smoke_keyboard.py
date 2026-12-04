"""Qualify actual client surface transitions against independent Kitty stacks."""
import errno
import fcntl
import http.server
import json
import os
import pty
import re
import select
import signal
import struct
import subprocess
import tempfile
import termios
import threading
import time
from pathlib import Path

from terminal_style import program_ready

ROOT = Path(__file__).resolve().parent.parent
BINARY = Path(os.environ.get("ION_SMOKE_BIN", ROOT / "target/debug/ion"))
CSI = re.compile(rb"\x1b\[([0-?]*)([ -/]*)([@-~])")


class KeyboardTerminal:
    def __init__(self, master, supported, typeahead=False, grapheme_mode=2):
        self.master, self.supported = master, supported
        self.grapheme_mode = grapheme_mode
        self.grapheme_changes = []
        self.typeahead = typeahead
        self.keyboard_queries = self.cursor_queries = 0
        self.initial_keyboard_pending = False
        self.alternate = False
        self.cursor_reply = b"\x1b[2;1R"
        # The caller already owns entries on both independent surfaces.
        self.stacks = [[4], [8]]
        self.pending = b""

    def accept(self, data):
        self.pending += data
        while match := CSI.search(self.pending):
            parameters, intermediate, final = match.groups()
            self.pending = self.pending[match.end():]
            if final == b"p" and intermediate == b"$" and parameters == b"?2027":
                reply = f"\x1b[?2027;{self.grapheme_mode}$y"
                if self.initial_keyboard_pending:
                    self.initial_keyboard_pending = False
                    reply += f"\x1b[?{self.stacks[self.alternate][-1]}u"
                os.write(self.master, reply.encode())
            elif final in (b"h", b"l") and parameters == b"?2027":
                assert self.grapheme_mode in (1, 2), "changed an unchangeable terminal mode"
                self.grapheme_mode = 1 if final == b"h" else 2
                self.grapheme_changes.append(self.grapheme_mode)
            elif final == b"u":
                if parameters == b"?":
                    self.keyboard_queries += 1
                    if self.supported:
                        if self.typeahead and self.keyboard_queries == 1:
                            # Reply only after observing the visual query too.
                            # Sequential startup would exhaust keyboard detection.
                            self.initial_keyboard_pending = True
                            os.write(self.master, b"START_")
                        else:
                            os.write(self.master, f"\x1b[?{self.stacks[self.alternate][-1]}u".encode())
                elif parameters.startswith(b">"):
                    self.stacks[self.alternate].append(int(parameters[1:] or b"0"))
                elif parameters.startswith(b"<"):
                    count = int(parameters[1:] or b"1")
                    assert len(self.stacks[self.alternate]) > count, "popped caller's keyboard custody"
                    del self.stacks[self.alternate][-count:]
            elif final == b"h" and parameters == b"?1049":
                self.alternate = True
            elif final == b"l" and parameters == b"?1049":
                self.alternate = False
            elif final == b"n" and parameters == b"6":
                self.cursor_queries += 1
                if self.typeahead and self.cursor_queries == 2:
                    os.write(self.master, b"RESUME_")
                os.write(self.master, self.cursor_reply)
            elif final == b"c" and parameters in (b"", b"0") and not self.supported:
                os.write(self.master, b"\x1b[?1;2c")
        # Preserve an incomplete escape sequence, not arbitrary rendered text.
        start = self.pending.rfind(b"\x1b")
        self.pending = self.pending[start:] if start >= 0 else b""


def exercise(mode, supported=True, panic=False, editor_fault=None, grapheme_mode=2, ambiguous_resize=False):
    with tempfile.TemporaryDirectory(prefix="ion-keyboard-") as temporary:
        work = Path(temporary)
        requests = []
        release_completion = threading.Event()
        release_question = threading.Event()

        class Provider(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
                head = b'data: {"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":null}]}\n\n'
                tail = b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n'
                if requests[-1]["messages"][-1].get("content") == "QUESTION_COLLAPSE":
                    assert release_question.wait(8), "question response was not released"
                    questions = [
                        {"question": "Which features?", "multi_select": True, "options": [{"label": "Read"}, {"label": "Write"}]},
                        {"question": "Custom answer?", "options": [{"label": "One"}, {"label": "Two"}]},
                    ]
                    delta = {"tool_calls": [{"index": 0, "id": "question-collapse", "type": "function", "function": {"name": "ask_user_question", "arguments": json.dumps({"questions": questions})}}]}
                    head = b"data: " + json.dumps({"choices": [{"index": 0, "delta": delta, "finish_reason": None}]}).encode() + b"\n\n"
                    tail = b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}\n\ndata: [DONE]\n\n'
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(head) + len(tail)))
                self.end_headers()
                self.wfile.write(head)
                self.wfile.flush()
                if len(requests) == 1:
                    # Make answer visibility observably precede settlement;
                    # external-editor admission requires the latter.
                    assert release_completion.wait(8), "response completion was not released"
                self.wfile.write(tail)

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        env = {key: os.environ[key] for key in ("PATH", "LANG", "LC_ALL", "TMPDIR") if key in os.environ}
        env.update(HOME=str(work / "home"), ION_HOME=str(work / "ion"), XDG_CONFIG_HOME=str(work / "config"), XDG_STATE_HOME=str(work / "state"), TERM="xterm-256color")
        marker = work / "editor-flags"
        grapheme_marker = work / "editor-graphemes"
        question_edits = work / "question-edits.jsonl"
        editor = work / "editor"
        editor.write_text(
            "#!/usr/bin/env python3\n"
            "import os,re,termios,tty\n"
            "old=termios.tcgetattr(0)\n"
            "try:\n"
            " tty.setraw(0); os.write(1,b'\\x1b[?u\\x1b[?2027$p'); data=b''\n"
            " while not (re.search(rb'\\x1b\\[\\?(\\d+)u',data) and re.search(rb'\\x1b\\[\\?2027;([0-4])\\$y',data)): data+=os.read(0,128)\n"
            f" open({str(marker)!r},'w').write(re.search(rb'\\x1b\\[\\?(\\d+)u',data)[1].decode())\n"
            f" open({str(grapheme_marker)!r},'w').write(re.search(rb'\\x1b\\[\\?2027;([0-4])\\$y',data)[1].decode())\n"
            "finally: termios.tcsetattr(0,termios.TCSANOW,old)\n"
            "import json,sys\nfrom pathlib import Path\n"
            "path=Path(sys.argv[-1]); seed=path.read_text()\n"
            "if seed.startswith('café'):\n"
            f" log=Path({str(question_edits)!r}); first=not log.exists()\n"
            f" with log.open('a') as out: out.write(json.dumps(dict(seed=seed,path=str(path),flags=Path({str(marker)!r}).read_text()))+'\\n')\n"
            " if first: sys.exit(7)\n"
            " path.write_text('\\ufeffcafé 🦀\\n')\n"
        )
        if editor_fault:
            with editor.open("a") as script:
                script.write(
                    "import sys\n"
                    "path=sys.argv[-1]; os.unlink(path)\n"
                    f"pipe=path+'.pipe' if {editor_fault!r} == 'symlink-fifo' else path\n"
                    "os.mkfifo(pipe)\n"
                    "if pipe != path: os.symlink(pipe,path)\n"
                )
        editor.chmod(0o755)
        env.update(EDITOR=str(editor), VISUAL=str(editor), TMPDIR=str(work))
        if panic:
            env["ION_SMOKE_PANIC_AFTER_FIRST_DRAW"] = "1"
        master, slave = pty.openpty()
        columns = 100 if panic else 40
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, columns, 0, 0))

        def controlling_terminal():
            os.setsid()
            fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

        child = None
        try:
            subprocess.run([BINARY, "use", "smoke", "fixture", "--endpoint", f"http://127.0.0.1:{server.server_port}/v1", "--wire", "chat-completions"], env=env, capture_output=True, check=True)
            args = [BINARY, "--cwd", work, "--tools", "read,write,edit,bash,ask_user_question",
                    "chat", "--tui-mode", mode]
            if ambiguous_resize:
                args.append("--dedicated-pane")
            child = subprocess.Popen(args, env=env, stdin=slave, stdout=slave, stderr=slave, preexec_fn=controlling_terminal)
            os.close(slave)
            slave = None
            terminal = KeyboardTerminal(master, supported, supported and not panic, grapheme_mode)
            output = bytearray()

            def drain(seconds=0.1):
                end = time.monotonic() + seconds
                while True:
                    remaining = end - time.monotonic()
                    if remaining <= 0:
                        return
                    if select.select([master], [], [], min(0.02, remaining))[0]:
                        try:
                            data = os.read(master, 65536)
                        except OSError as error:
                            if error.errno != errno.EIO:
                                raise
                            return
                        if not data:
                            return
                        output.extend(data)
                        terminal.accept(data)

            def until(predicate):
                deadline = time.monotonic() + 8
                while not predicate():
                    assert time.monotonic() < deadline, output[-2000:]
                    drain()

            if panic:
                until(lambda: child.poll() is not None)
                drain()
                assert child.wait() != 0
                assert b"ION smoke panic" in output
            elif ambiguous_resize:
                # The first painted composer can precede the initial history
                # refresh. Keep probing typeahead, but submit only once ready.
                until(lambda: "›".encode() in output and program_ready(output))
                terminal.typeahead = False
                os.write(master, b"ACTIVE_TURN\r")
                until(lambda: len(requests) == 1 and b"done" in output)
                os.write(master, b"UNSENT_RESIZE_DRAFT")
                until(lambda: b"UNSENT_RESIZE_DRAFT" in output)
                # A dedicated pane must rebuild without asking where the
                # terminal moved the old composer.
                terminal.cursor_reply = b"\x1b[2;80R"
                checkpoint = len(output)
                fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 65, 0, 0))
                reset = b"\x1b[2J\x1b[H\x1b[3J"
                until(lambda: reset in output[checkpoint:]
                      and b"UNSENT_RESIZE_DRAFT" in output[checkpoint:])
                recovered = bytes(output[checkpoint:])
                assert recovered.count(reset) == 1
                assert b"\x1b[6n" not in recovered
                assert b"\x1b[?1049h" not in recovered
                assert b"ACTIVE_TURN" in recovered, recovered
                assert not terminal.alternate
                os.write(master, b"\x1b[DX")
                until(lambda: b"UNSENT_RESIZE_DRAFXT" in output[checkpoint:])
                release_completion.set()
                until(lambda: b"\x1b]7501;state=done:app=ion\x1b\\" in output)
                assert len(requests) == 1 and child.poll() is None
                os.write(master, b"\x05\x15/quit\r")
                until(lambda: child.poll() is not None)
                assert child.wait() == 0
                drain()
                assert b"\x1b[?1049h" not in output[checkpoint:]
            else:
                until(lambda: "›".encode() in output and program_ready(output))
                expected = 3 if supported else (8 if mode == "fullscreen" else 4)
                assert terminal.stacks[terminal.alternate][-1] == expected, "composer lacks its own keyboard mode"
                assert terminal.grapheme_mode == (1 if grapheme_mode == 2 else grapheme_mode), "grapheme mode was not negotiated before painting"
                if supported:
                    # Reversible composer custody: kills, yanks, legacy/CSI-u
                    # undo/redo and an atomic paste stay local until Enter.
                    os.write(master, b"ab")
                    os.write(master, b"\x17\x19")  # Ctrl-W, Ctrl-Y
                    os.write(master, b"\x1f\x1b\x1f")  # legacy undo, ESC legacy redo
                    os.write(master, b"\x1b[95;6u\x1b[95;8u")  # Ctrl-Shift-_, Alt-Ctrl-Shift-_
                    os.write(master, b"\x1b[200~P\x1b[201~")
                    os.write(master, b"\x1f\x1b[95;8u")  # undo/redo the paste atomically
                    os.write(master, b"\x7f\x7f\x7f")  # remove P and ab
                    drain(0.25)
                    assert not requests, "composer recovery admitted before Enter"
                    # CSI-u Backspace must edit, not insert a control byte.
                    os.write(master, b"firstX\x1b[127u\x1b[13;2usecondX\x1b[8u")
                    # One Ctrl-C clears. Held repeats cannot turn that clear
                    # into an exit, and the release must not type into the draft.
                    # Ordinary held navigation/deletion still edit at the caret.
                    os.write(master, b"\x1b[99;5:1u\x1b[99;5:2u\x1b[99;5:2u\x1b[99;5:3u")
                    until(lambda: b"Draft cleared" in output)
                    assert child.poll() is None
                    os.write(master, b"\x1f")
                    os.write(master, b"\x1b[1;1:2DY\x1b[127;1:2u\x1b[1;1:2C")
                    drain(0.25)
                    assert not requests, "Shift-Enter admitted a Turn instead of a draft newline"
                    os.write(master, b"\r")
                    until(lambda: len(requests) == 1 and b"done" in output)
                    settled = b"\x1b]7501;state=done:app=ion\x1b\\"
                    assert settled not in output, "partial answer settled an unfinished response"
                    release_completion.set()
                    until(lambda: settled in output)
                    users = [message for message in requests[0]["messages"] if message["role"] == "user"]
                    assert users[-1]["content"] == "START_first\nsecond", users[-1]
                    # Handoff discarded the sent text; undo must not revive it.
                    os.write(master, b"ghost\x1f\x1f")
                    drain(0.25)
                    assert len(requests) == 1, "undo after handoff admitted sent input"
                    editor_checkpoint = len(output)
                    if editor_fault:
                        # Keep a multiline literal and mid-line cursor through
                        # editor rejection; resume type-ahead inserts at it.
                        os.write(master, b"  retained\x1b[13;2udraft\x1b[D\x07")
                    else:
                        os.write(master, b"/editor\r")
                    until(lambda: marker.exists() and terminal.stacks[terminal.alternate][-1] == 3)
                    assert marker.read_text() == "4", "editor inherited Ion's keyboard push"
                    assert grapheme_marker.read_text() == str(grapheme_mode), "editor inherited Ion's grapheme mode"
                    until(lambda: terminal.cursor_queries == 2)
                    if editor_fault:
                        def rejected_feedback_visible():
                            text = CSI.sub(b"", output[editor_checkpoint:]).replace(b"\r", b"").replace(b"\n", b"")
                            return all(cue in text for cue in (b"not a regular file", b"original draft retained"))
                        until(rejected_feedback_visible)
                        assert len(requests) == 1, "editor rejection admitted the retained draft"
                    checkpoint = len(output)
                    os.write(master, b"after\r")
                    until(lambda: len(requests) == 2 and b"done" in output[checkpoint:])
                    users = [message for message in requests[-1]["messages"] if message["role"] == "user"]
                    expected_input = "  retained\ndrafRESUME_aftert" if editor_fault else "RESUME_after"
                    assert users[-1]["content"] == expected_input, users[-1]
                    if not editor_fault:
                        until(lambda: settled in output[checkpoint:])
                        os.write(master, b"QUESTION_COLLAPSE\r")
                        until(lambda: len(requests) == 3)
                        os.write(master, b"retained composer")
                        drain()
                        release_question.set()
                        until(lambda: b"Which features?" in output and terminal.alternate == (mode == "fullscreen"))
                        checkpoint = len(output)
                        os.write(master, b"\x1b[93;5:2u")  # A held hide shortcut is not a new toggle.
                        drain(0.25)
                        assert b"Question hidden" not in output[checkpoint:], "a key repeat hid the question"
                        os.write(master, b"\x1b[13;1:2u")  # Nor may it check the selected option.
                        drain(0.15)
                        os.write(master, b"\x1b[B\x1b[B\x1b[B\r")  # Next confirms none.
                        until(lambda: b"Custom answer?" in output)
                        checkpoint = len(output)
                        os.write(master, b"\x1b[B\x1b[B\r")
                        until(lambda: b"Type a custom answer" in output[checkpoint:])
                        until(lambda: all(hint in output[checkpoint:] for hint in (
                            b"Enter answer", b"Shift-Enter newline", b"Ctrl-G editor",
                            b"Esc twice cancels", b"Ctrl-] hide", b"Ctrl-C stops Turn",
                        )))
                        assert len(requests) == 3, "showing editing hints answered the question"
                        os.write(master, "café 🦀".encode() + b"\x1b[D")
                        os.write(master, b"\x1b[103;5:2u")
                        drain(0.25)
                        assert not question_edits.exists(), "a repeated editor shortcut launched an editor"
                        for _ in range(3):
                            os.write(master, b"\x1b[13;1:2u")
                            drain(0.1)
                        assert len(requests) == 3, "a held Enter submitted custom answers"
                        checkpoint = len(output)
                        os.write(master, b"\x07")
                        until(lambda: b"original draft retained" in output[checkpoint:] and terminal.alternate == (mode == "fullscreen"))
                        assert len(requests) == 3, "editor failure answered the question"
                        edits = [json.loads(line) for line in question_edits.read_text().splitlines()]
                        assert [edit["seed"] for edit in edits] == ["café 🦀"]
                        # Failure retains the mid-grapheme cursor. The next
                        # editor must see the insertion before the crab.
                        checkpoint = len(output)
                        os.write(master, b"bad \x07")
                        until(lambda: b"Draft returned from editor" in output[checkpoint:] and terminal.alternate == (mode == "fullscreen"))
                        edits = [json.loads(line) for line in question_edits.read_text().splitlines()]
                        assert [edit["seed"] for edit in edits] == ["café 🦀", "café bad 🦀"]
                        assert all(edit["flags"] == "4" for edit in edits), edits
                        assert all(not Path(edit["path"]).parent.exists() for edit in edits), "editor leaked private draft files"
                        assert len(requests) == 3, "returning edited text submitted a question"
                        # Success replaces rather than inserts, and moves the
                        # caret to the end. Preserve collapse/cursor coverage.
                        os.write(master, b"\x1b[D\x1d")
                        checkpoint = len(output)
                        until(lambda: b"Question hidden" in output[checkpoint:] and terminal.alternate == (mode == "fullscreen"))
                        assert terminal.stacks[terminal.alternate][-1] == 3
                        os.write(master, b"ignored\r\t\x1b[200~hidden paste\x1b[201~")
                        drain(0.25)
                        assert len(requests) == 3, "hidden input submitted the question or composer"
                        os.write(master, b"\x1d")
                        until(lambda: terminal.alternate == (mode == "fullscreen") and b"caf" in output[checkpoint:])
                        checkpoint = len(output)
                        os.write(master, b"x\r")
                        until(lambda: b"Review" in output[checkpoint:])
                        for _ in range(3):
                            os.write(master, b"\x1b[13;1:2u")
                            drain(0.1)
                        assert len(requests) == 3, "a held Enter submitted the painted review"
                        os.write(master, b"\x1d")
                        checkpoint = len(output)
                        until(lambda: b"Question hidden" in output[checkpoint:])
                        os.write(master, b"\r")
                        drain(0.25)
                        assert len(requests) == 3, "collapsed review submitted answers"
                        os.write(master, b"\x1d")
                        checkpoint = len(output)
                        until(lambda: b"Submit answers" in output[checkpoint:])
                        os.write(master, b"\r")
                        until(lambda: len(requests) == 4 and settled in output[checkpoint:])
                        message = next(message for message in requests[-1]["messages"] if message.get("tool_call_id") == "question-collapse")
                        envelope = json.loads(message["content"])
                        assert envelope.get("result", envelope) == {"status": "answered", "answers": [
                            {"kind": "options", "question": 1, "options": []},
                            {"kind": "text", "question": 2, "text": "café x🦀"},
                        ]}, envelope
                        os.write(master, b"\r")  # The original composer, never the hidden keystrokes.
                        until(lambda: len(requests) == 5)
                        assert requests[-1]["messages"][-1]["content"] == "retained composer", requests[-1]["messages"][-1]
                if mode == "inline":
                    checkpoint = len(output)
                    os.write(master, b"/tool all\r" if editor_fault else b"\x1bo")
                    title = b"Conversation" if editor_fault else b"Tool 1:"
                    until(lambda: terminal.alternate and title in output[checkpoint:])
                    assert terminal.stacks[1][-1] == expected
                    checkpoint = len(output)
                    os.write(master, b"\x1bo")
                    until(lambda: b"Details closed" in output[checkpoint:])
                    assert terminal.stacks == [[4, expected], [8]], terminal.stacks
                    assert not terminal.alternate
                # Visible answer text can precede Host settlement. Explicit
                # quit joins either state; Ctrl-C could only request stop.
                os.write(master, b"\x04")
                until(lambda: child.poll() is not None)
                drain()
                assert child.wait() == 0, output[-2000:]
            assert not terminal.alternate
            assert terminal.stacks == [[4], [8]], terminal.stacks
            assert terminal.grapheme_mode == grapheme_mode, "did not restore the caller's grapheme mode"
            if grapheme_mode == 2:
                assert terminal.grapheme_changes and terminal.grapheme_changes == [1, 2] * (len(terminal.grapheme_changes) // 2)
            else:
                assert not terminal.grapheme_changes, "changed a mode Ion did not acquire"
            outcome = editor_fault or ('panic' if panic else 'draft/question-editor/modal/exit')
            print(f"Ion {mode} {'supported' if supported else 'unsupported'} keyboard custody {outcome}: OK")
        finally:
            release_completion.set()
            release_question.set()
            if child is not None and child.poll() is None:
                child.kill()
            if slave is not None:
                os.close(slave)
            os.close(master)
            if child is not None:
                child.wait(timeout=5)
            server.shutdown()
            server.server_close()
            thread.join()


exercise("inline")
exercise("inline", ambiguous_resize=True)
exercise("fullscreen", grapheme_mode=1)
exercise("fullscreen", panic=True)
exercise("fullscreen", supported=False, panic=True, grapheme_mode=0)
exercise("inline", editor_fault="fifo")
exercise("fullscreen", editor_fault="symlink-fifo")
