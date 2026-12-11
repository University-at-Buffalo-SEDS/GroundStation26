"""The process that writes the log files and looks after the terminal.

It takes the output of each build from a pipe, removes secrets and appends it
to the build's log. It also holds one end of a pipe to the display: when the
display is gone without having put the terminal in order (a kill, a crash), it
does that itself, so the shell is usable again.
"""
from __future__ import annotations

import os
import selectors
import signal
import sys
import termios
from pathlib import Path

from .display import restore_terminal
from .events import redactor

# A line longer than this is written in parts.
LONGEST = 1024 * 1024


class Log:
    def __init__(self, path: Path, redact):
        self.fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
        self.rest = b""
        self.redact = redact

    def add(self, data: bytes) -> None:
        # Whole lines only: a secret must not slip through in two halves.
        lines, newline, self.rest = (self.rest + data.replace(b"\r\n", b"\n").replace(b"\r", b"\n")).rpartition(b"\n")
        if newline:
            self.write(lines + b"\n")
        if len(self.rest) > LONGEST:
            self.end()

    def end(self) -> None:
        if self.rest:
            self.write(self.rest + b"\n")
            self.rest = b""

    def write(self, data: bytes) -> None:
        try:
            os.write(self.fd, self.redact(data.decode("utf-8", "replace")).encode())
        except OSError:
            pass  # a full disk: keep reading, or the build would stall


def main(folder: str, alive: int, screen: bool, pipes: list[str]) -> None:
    """`pipes` are NAME=FD. Writes a line when ready and one when all logs are complete."""
    for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGQUIT, signal.SIGTTOU, signal.SIGTTIN):
        signal.signal(number, signal.SIG_IGN)
    attributes = termios.tcgetattr(0) if screen else None
    redact = redactor()
    selector = selectors.DefaultSelector()
    for pipe in pipes:
        name, _, fd = pipe.partition("=")
        selector.register(int(fd), selectors.EVENT_READ, Log(Path(folder) / f"{name}.log", redact))
    selector.register(alive, selectors.EVENT_READ, None)

    def tell(word: str) -> None:
        try:
            os.write(1, word.encode() + b"\n")
        except OSError:
            pass

    open_logs, in_order = len(pipes), False
    tell("ready")
    while selector.get_map():
        for key, _ in selector.select():
            data = os.read(key.fd, 65536)
            if key.data is not None:
                if data:
                    key.data.add(data)
                    continue
                key.data.end()
                open_logs -= 1
                if not open_logs:
                    tell("complete")
            elif data:
                in_order = True
                continue
            elif screen and not in_order:
                restore_terminal(0, attributes)
                os.write(2, f"The progress view ended unexpectedly. The build goes on. Logs: {folder}\n".encode())
            selector.unregister(key.fd)
            os.close(key.fd)
    sys.exit(0)
