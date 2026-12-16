"""The end of a build.py run: after a failure or a note worth reading, wait for Enter.

The progress view's summary (which part failed, its first error, the log paths, what was installed,
RESTART STILL NEEDED, FlightForge NOT installed) stays on the screen until the user presses Enter;
then build.py exits with its code. Without a terminal on both stdin and stdout, with --yes /
--non-interactive, or in CI (CI set to anything but false/0), it never waits: automation gets the same
summary and the exit code at once. A clean, successful build exits as before.
"""
from __future__ import annotations

import os
import sys
from typing import Optional

NO_WAIT_ARGS = frozenset({"--yes", "-y", "yes", "--non-interactive", "non-interactive", "--non_interactive"})
NO_WAIT_ENV = "GS26_BUILD_NO_WAIT"  # anything but false/0: never wait (like --yes)

# Set while build.py runs; read at its end.
_state = {"started": False, "notes": [], "no_wait": False}


def started() -> None:
    """A build began (a progress view or a FlightForge step): its end may be worth reading."""
    _state["started"] = True


def note(text: str) -> None:
    """Something at the end is worth reading, even when the build succeeded."""
    if text not in _state["notes"]:
        _state["notes"].append(text)


def notes() -> list[str]:
    return list(_state["notes"])


def take_arguments(args: list[str]) -> list[str]:
    """build.py's arguments without --yes / --non-interactive, which it remembers."""
    kept = [a for a in args if a.strip().lower() not in NO_WAIT_ARGS]
    if len(kept) != len(args):
        _state["no_wait"] = True
    return kept


def _set(name: str) -> bool:
    return os.environ.get(name, "").strip().lower() not in ("", "0", "false", "no")


def interactive() -> bool:
    """Whether a person is at a terminal that may be asked to press Enter."""
    if _state["no_wait"] or _set("CI") or _set(NO_WAIT_ENV):
        return False
    try:
        return sys.stdin.isatty() and sys.stdout.isatty()
    except (AttributeError, ValueError):
        return False


def reason(code: int) -> Optional[str]:
    """Why the end waits: a failure or the notes; None for a clean success or before any build."""
    if not _state["started"]:
        return None
    if code != 0:
        return f"The build failed (exit code {code})"
    if _state["notes"]:
        return "The build finished with something to read: " + "; ".join(_state["notes"])
    return None


def finish(code: int, read=input) -> int:
    """Waits for Enter when that is worth it and a person is there; returns `code` unchanged."""
    why = reason(code)
    if why is None or not interactive():
        return code
    sys.stdout.flush()
    sys.stderr.flush()
    try:
        read(f"\n{why}. Read the summary above, then press Enter to close. ")
    except (EOFError, KeyboardInterrupt):
        print()
    return code
