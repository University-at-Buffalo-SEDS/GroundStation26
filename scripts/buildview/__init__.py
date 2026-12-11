"""A live terminal view for builds that run in other processes.

A build script opens a `Session` with the steps of each build. Code anywhere
below it, in this or another process, reports what it does through `events`.
The view knows steps, copies, crates and logs, and nothing about the project
that is built. Standard library only, Python 3.10 or newer.

    events.py   what a build reports: JSON lines in one file
    tools.py    cargo, dx and rsync output and a remote heartbeat, as events
    model.py    the state that the events add up to, and earlier build times
    layout.py   that state as lines of text
    display.py  the process that draws them, or prints plain lines
    session.py  log files, output redirection, start and end
"""
from .session import Build, Session, Step, open_session

__all__ = ["Build", "Session", "Step", "open_session"]
