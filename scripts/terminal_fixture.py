"""Shared PTY protocol helpers for terminal smokes."""

import errno
import os
import re
import select
import time


class CursorReplies:
    """Track positioned CPR reference points, not a rendered screen/reflow model."""
    def __init__(self):
        self.position = (2, 1)  # The fixture's initial shell cursor, one-based.
        self.saved = self.position
        self.pending = b""
        self.keyboard_replied = False
        self.device_replied = False

    def resize(self, rows, columns):
        row, column = self.position
        self.position = (min(row, rows), min(column, columns))

    def feed(self, data):
        data = self.pending + data
        replies = []
        if b"\x1b[?u" in data and not self.keyboard_replied:
            # Answer the keyboard capability query so startup exercises a
            # supporting terminal instead of waiting for the 500 ms fallback.
            replies.append(b"\x1b[?0u")
            self.keyboard_replied = True
        if b"\x1b[c" in data and not self.device_replied:
            replies.append(b"\x1b[?1;2c")
            self.device_replied = True
        end = 0
        for token in re.finditer(rb"\x1b\[([0-9;?]*)([@-~])", data):
            parameters, final = token.groups()
            if final == b"H":
                coordinates = parameters.split(b";")
                self.position = (int(coordinates[0] or b"1"), int(coordinates[1] or b"1") if len(coordinates) > 1 else 1)
            elif parameters == b"?1049":
                if final == b"h":
                    self.saved = self.position
                    self.position = (1, 1)
                elif final == b"l":
                    self.position = self.saved
            elif final == b"n" and parameters == b"6":
                row, column = self.position
                replies.append(f"\x1b[{row};{column}R".encode())
            end = token.end()
        tail = data[end:]
        escape = tail.rfind(b"\x1b")
        self.pending = tail[escape:] if escape >= 0 else b""
        return replies


def drain_terminal(fd, output):
    """Collect queued restoration bytes after process exit, through PTY closure."""
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        readable, _, _ = select.select([fd], [], [], 0.05)
        if not readable:
            continue
        try:
            data = os.read(fd, 65536)
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            return
        if not data:
            return
        output.extend(data)
    raise AssertionError("terminal PTY stayed open after process exit")
