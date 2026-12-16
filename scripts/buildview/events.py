"""What a build reports: one JSON object per line, appended to the run's events file.

The file's folder and the build's name come from the environment, so nested
processes report without any handle being passed down. Without a view every
call here does nothing.
"""
from __future__ import annotations

import json
import os
import re
import time
from pathlib import Path
from typing import Optional

DIR_ENV = "BUILDVIEW_DIR"
BUILD_ENV = "BUILDVIEW_BUILD"
# Set while the view owns the terminal: nothing else may ask questions on it.
SCREEN_ENV = "BUILDVIEW_SCREEN"
# Names of environment variables with secrets, comma separated. `NAME` is a
# secret as a whole; of `NAME@`, a user:password@host, only the password is.
SECRETS_ENV = "BUILDVIEW_SECRETS"
FILE = "events.jsonl"

HIDDEN = "***"
# Credentials in URLs and headers, whoever printed them.
PATTERNS = ((re.compile(r"(://[^/\s:@]*:)[^/\s@]+(@)"), rf"\1{HIDDEN}\2"),
            (re.compile(r"(?i)(authorization:\s*\w+\s+)\S+"), rf"\1{HIDDEN}"))


def login_password(login: str) -> str:
    credentials, at, _ = login.strip().rpartition("@")
    return credentials.partition(":")[2] if at else ""


def redactor(environment=os.environ):
    """A function that removes every known secret from a text."""
    secrets = set()
    for name in filter(None, environment.get(SECRETS_ENV, "").split(",")):
        value = environment.get(name.rstrip("@"), "")
        secrets.add(login_password(value) if name.endswith("@") else value)
    # A very short secret is only hidden as a word of its own: hiding it inside
    # other words would spell it out.
    parts = [re.escape(s) if len(s) > 3 else rf"(?<!\w){re.escape(s)}(?!\w)"
             for s in sorted(secrets, key=len, reverse=True) if s]
    known = re.compile("|".join(parts)) if parts else None

    def redact(text: str) -> str:
        if known is not None:
            text = known.sub(HIDDEN, text)
        for pattern, replacement in PATTERNS:
            text = pattern.sub(replacement, text)
        return text
    return redact


def active() -> bool:
    return DIR_ENV in os.environ


def screen_owned() -> bool:
    return SCREEN_ENV in os.environ


def emit(event: str, build: Optional[str] = None, **fields) -> None:
    folder = os.environ.get(DIR_ENV)
    if not folder:
        return
    redact = redactor()
    record = {"t": round(time.monotonic(), 3), "event": event, "build": build or os.environ.get(BUILD_ENV, "")}
    record.update({k: redact(v) if isinstance(v, str) else v for k, v in fields.items() if v is not None})
    try:
        # One write to a file opened for appending: lines of parallel
        # processes do not mix.
        fd = os.open(Path(folder) / FILE, os.O_WRONLY | os.O_APPEND)
        try:
            os.write(fd, json.dumps(record).encode() + b"\n")
        finally:
            os.close(fd)
    except OSError:
        pass  # reporting never stops a build


def step(key: str, note: Optional[str] = None) -> None:
    """The build now works on this step; the one before it is done."""
    emit("step", step=key, note=note)


def finish(note: Optional[str] = None) -> None:
    """The running step is done and no other one starts yet."""
    emit("finish", note=note)


def note(text: str) -> None:
    """What the running step is doing or waiting for; empty clears it."""
    emit("note", text=text)


def result(text: str) -> None:
    """What the build came to, in a few words, for its heading and the summary."""
    emit("result", text=text)


def version(name: str, value: str) -> None:
    emit("version", name=name, value=value)


def installed(what: str, path: Path) -> None:
    if not active():
        return
    files = [path] if path.is_file() else [p for p in path.rglob("*") if p.is_file()]
    emit("installed", what=what, path=str(path), size=sum(p.stat().st_size for p in files))
