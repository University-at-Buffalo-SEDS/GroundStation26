"""The process that shows a run: a live screen, or plain lines for a pipe or log.

It only reads the run's files, so a build never waits for it and goes on if it
dies. On the screen it also takes the keys. Stopping the build sends SIGINT to
the terminal's process group, which is what Ctrl+C does without a view.
"""
from __future__ import annotations

import os
import select
import signal
import sys
import time
from pathlib import Path

from . import layout
from .events import emit
from .model import RUNNING, WAITING, Feed, load, parse_events, tail
from .tools import ANSI

FRAME_S = 0.2
PLAIN_FRAME_S = 0.1
PLAIN_HEARTBEAT_S = 30
ENTER, LEAVE = "\x1b[?1049h\x1b[?25l\x1b[?7l", "\x1b[?7h\x1b[?25h\x1b[0m\x1b[?1049l"
COLORS = {"good": "32", "bad": "1;31", "warn": "33", "busy": "36", "bold": "1", "dim": "2"}
CTRL_C = "\x03"


def restore_terminal(fd: int, attributes) -> None:
    import termios
    # Text first: it must still reach a terminal in the mode it was made for.
    try:
        os.write(fd, LEAVE.encode())
    except OSError:
        pass
    try:
        termios.tcsetattr(fd, termios.TCSAFLUSH, attributes)
    except (OSError, termios.error):
        pass


def printable(line: str) -> str:
    line = ANSI.sub("", line).expandtabs(4)
    return "".join(c if c.isprintable() else " " for c in line)


def use_unicode() -> bool:
    value = os.environ.get("LC_ALL") or os.environ.get("LC_CTYPE") or os.environ.get("LANG") or ""
    return "utf" in value.lower()


class Stopped(Exception):
    """This process was asked to end."""


def _on_signal(number: int, _frame) -> None:
    raise Stopped("The terminal was closed." if number == signal.SIGHUP else
                  "The progress view was closed. The build goes on.")


def _paint(lines: list[layout.Line], before: list[str], fd: int) -> list[str]:
    """Write the lines that changed; return what is on the screen now."""
    rows = ["".join(f"\x1b[{COLORS[style]}m{text}\x1b[0m" if style in COLORS else text for style, text in line)
            for line in lines]
    out = ["\x1b[2J"] if len(before) != len(rows) else []
    for number, row in enumerate(rows):
        if len(before) != len(rows) or before[number] != row:
            # Cleared first: after a full row it would take the last column away.
            out.append(f"\x1b[{number + 1};1H\x1b[K{row}")
    data = "".join(out).encode("utf-8", "replace")
    while data:
        data = data[os.write(fd, data):]
    return rows


def run_screen(folder: Path) -> str:
    """Show the run until it ends. Returns a closing remark, if any."""
    import termios
    model, feed = load(folder)
    screen = layout.Screen(model, use_unicode())
    parent = os.getppid()
    fd = 0
    attributes = termios.tcgetattr(fd)
    wake_read, wake_write = os.pipe()
    os.set_blocking(wake_write, False)
    signal.set_wakeup_fd(wake_write, warn_on_full_buffer=False)
    signal.signal(signal.SIGWINCH, lambda *_: None)
    for number in (signal.SIGTERM, signal.SIGHUP, signal.SIGQUIT):
        signal.signal(number, _on_signal)
    shown: list[str] = []
    size = None
    remark = ""
    try:
        raw = termios.tcgetattr(fd)
        # Keys one by one, without echo, and Ctrl+C as a key: it asks first.
        raw[3] &= ~(termios.ICANON | termios.ECHO | termios.ISIG | termios.IEXTEN)
        raw[6][termios.VMIN], raw[6][termios.VTIME] = 1, 0
        termios.tcsetattr(fd, termios.TCSAFLUSH, raw)
        os.write(fd, ENTER.encode())
        while True:
            for event in parse_events(feed.lines()):
                model.apply(event)
            if model.ended is not None:
                break
            if os.getppid() != parent:
                remark = f"The build script was stopped from outside. Builds it started may still run. Logs: {folder}"
                break
            if screen.verbose or screen.log:
                screen.tails = {b.name: [printable(line) for line in tail(model.log(b), 200, 64 * 1024)]
                                for b in model.builds.values()}
            columns, rows = os.get_terminal_size(fd)
            if (columns, rows) != size:
                size, shown = (columns, rows), []
            if columns > 0 and rows > 0:
                shown = _paint(screen.render(time.monotonic(), columns, rows), shown, fd)
            ready, _, _ = select.select([fd, wake_read], [], [], FRAME_S)
            if wake_read in ready:
                os.read(wake_read, 512)
            if fd not in ready:
                continue
            keys = os.read(fd, 64).decode("ascii", "ignore")
            if not keys:
                remark = f"The terminal went away. Logs: {folder}"
                break
            for key in ANSI.sub("", keys):  # without arrow and function keys
                if screen.confirm and key in ("y", "Y", CTRL_C):
                    emit("cancel")
                    return "Stopping the build..."
                if screen.confirm:
                    screen.confirm = False
                elif key in ("q", "Q", CTRL_C):
                    screen.confirm = True
                elif key in "lL":
                    screen.next_log()
                elif key in "vV":
                    screen.verbose = not screen.verbose
    except Stopped as why:
        remark = f"{why} Logs: {folder}"
    finally:
        restore_terminal(fd, attributes)
    return remark


def run_plain(folder: Path) -> None:
    """Print the builds' output as it comes, with a line per step and a heartbeat."""
    model, feed = load(folder)
    logs = {b.name: Feed(model.log(b)) for b in model.builds.values()}
    states = {(b.name, s.key): s.state for b in model.builds.values() for s in b.steps}
    parent = os.getppid()
    beat = time.monotonic()
    silent = dict.fromkeys(model.builds, False)

    def say(line: str) -> None:
        sys.stdout.write(line + "\n")

    while True:
        # Read first, print after: at the end both files are complete.
        found = parse_events(feed.lines())
        for name in logs:
            for line in logs[name].lines():
                say(line)
        for event in found:
            model.apply(event)
            for build in model.builds.values():
                for step in build.steps:
                    if states.get((build.name, step.key), WAITING) != step.state:
                        if step.state not in (WAITING, "skipped"):
                            say(layout.step_line(build, step))
                        states[build.name, step.key] = step.state
        now = time.monotonic()
        for build in model.builds.values():
            quiet = bool(build.lost) or build.silent(now) is not None
            if quiet != silent[build.name]:
                silent[build.name] = quiet
                if build.ended is None:
                    say(f"[{build.name}] {layout.link_text(build, now)[1]}")
        if now - beat >= PLAIN_HEARTBEAT_S:
            beat = now
            for build in model.builds.values():
                if build.state == RUNNING:
                    say(layout.status_line(build, now))
        sys.stdout.flush()
        if model.ended is not None or os.getppid() != parent:
            return
        time.sleep(PLAIN_FRAME_S)


def main(mode: str, folder: str, alive: int) -> None:
    """`alive` is a pipe to the keeper; a byte on it says the terminal is in order."""
    remark = ""
    try:
        if mode == "screen":
            remark = run_screen(Path(folder))
        else:
            sys.stdout.reconfigure(errors="replace")
            run_plain(Path(folder))
    finally:
        os.write(alive, b"k")
    if remark:
        print(remark, flush=True)
    if remark.startswith("Stopping"):
        os.killpg(os.getpgrp(), signal.SIGINT)
