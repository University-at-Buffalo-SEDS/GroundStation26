"""The state of a run, added up from its events, and how long earlier runs took."""
from __future__ import annotations

import json
import os
import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import Optional

from . import events

WAITING, RUNNING, DONE, SKIPPED, FAILED, STOPPED = "waiting", "running", "done", "skipped", "failed", "stopped"
# Beats come every 3 s. Silence this long is reported.
SILENT_S = 10
PLAN = "plan.json"


def clock(seconds: float) -> str:
    seconds = max(0, int(seconds))
    hours, rest = divmod(seconds, 3600)
    return f"{hours}:{rest // 60:02}:{rest % 60:02}" if hours else f"{rest // 60}:{rest % 60:02}"


def size(count: float) -> str:
    for unit in ("B", "kB", "MB"):
        if count < 1000:
            return f"{count:.0f} {unit}" if unit == "B" or count >= 100 else f"{count:.1f} {unit}"
        count /= 1000
    return f"{count:.1f} GB"


@dataclass
class StepState:
    key: str
    label: str
    where: str = ""
    state: str = WAITING
    spent: float = 0.0  # in earlier stretches of this step
    since: float = 0.0
    note: str = ""
    crates: dict = field(default_factory=dict)
    crates_at: float = 0.0
    copy: dict = field(default_factory=dict)
    copy_since: float = 0.0
    copy_at: float = 0.0
    copied: int = 0  # by copies of this step that have ended

    def seconds(self, now: float) -> float:
        return self.spent + (now - self.since if self.state == RUNNING else 0)


@dataclass
class BuildState:
    name: str
    title: str
    steps: list[StepState]
    earlier: dict = field(default_factory=dict)
    state: str = WAITING
    started: Optional[float] = None
    ended: Optional[float] = None
    code: Optional[int] = None
    host: str = ""
    beat: Optional[float] = None  # None: no heartbeat is expected now
    load: str = ""
    lost: str = ""
    installed: list[dict] = field(default_factory=list)
    crate_times: dict[str, float] = field(default_factory=dict)
    optional: bool = False
    result: str = ""

    @property
    def running(self) -> Optional[StepState]:
        return next((s for s in self.steps if s.state == RUNNING), None)

    @property
    def failed(self) -> Optional[StepState]:
        return next((s for s in self.steps if s.state in (FAILED, STOPPED)), None)

    @property
    def warnings(self) -> int:
        return sum(s.crates.get("warnings", 0) for s in self.steps)

    def seconds(self, now: float) -> float:
        return 0 if self.started is None else (self.ended or now) - self.started

    def silent(self, now: float) -> Optional[float]:
        """Seconds without a sign from the host, once that is too long."""
        quiet = now - self.beat if self.beat is not None else 0
        return quiet if quiet >= SILENT_S else None

    def left(self, now: float) -> Optional[float]:
        """Estimated seconds left, from an earlier build; None without one."""
        if self.state != RUNNING or self.lost:
            return None
        total = 0.0
        for step in self.steps:
            if step.state in (WAITING, RUNNING):
                before = self.earlier.get("steps", {}).get(step.key)
                if before is None:
                    return None
                if step.state == RUNNING and step.seconds(now) > before:
                    return None  # longer than last time: nothing to go by
                total += before - (step.seconds(now) if step.state == RUNNING else 0)
        return total


class Model:
    def __init__(self, plan: dict):
        self.title: str = plan["title"]
        self.started: float = plan["t"]
        self.folder = Path(plan["folder"])
        self.closing: dict[str, str] = plan.get("closing", {})
        self.builds = {b["name"]: BuildState(b["name"], b["title"], [StepState(**s) for s in b["steps"]],
                                             b.get("earlier") or {}, optional=bool(b.get("optional")))
                       for b in plan["builds"]}
        self.versions: dict[str, str] = {}
        self.ended: Optional[float] = None
        self.cancelled = False

    def log(self, build: BuildState) -> Path:
        return self.folder / f"{build.name}.log"

    def apply(self, event: dict) -> None:
        now, kind = event["t"], event["event"]
        if kind == "version":
            self.versions[event["name"]] = event["value"]
        elif kind == "cancel":
            self.cancelled = True
        elif kind == "end":
            self.ended = now
            for build in self.builds.values():
                if build.ended is None and build.started is not None:
                    self._end(build, now, event.get("code", 1))
        build = self.builds.get(event["build"])
        if build is None or build.ended is not None:
            return
        step = build.running
        if kind in ("build", "step") and build.started is None:
            build.started, build.state = now, RUNNING
        if kind == "step":
            if step is not None and step.key != event["step"]:
                self._stop(build, step, now, DONE)
            step = next((s for s in build.steps if s.key == event["step"]), None)
            if step is None:
                step = StepState(event["step"], event["step"])
                build.steps.append(step)
            if step.state != RUNNING:
                step.state, step.since = RUNNING, now
            # Steps run in order: one passed over was not needed.
            for before in build.steps[:build.steps.index(step)]:
                if before.state == WAITING:
                    before.state = SKIPPED
            step.note = event.get("note", "")
        elif kind == "build_end":
            self._end(build, now, event["code"])
        elif kind == "beat":
            build.host, build.beat, build.load, build.lost = event["host"], now, event.get("load", ""), ""
        elif kind == "beat_end":
            build.beat = None
            if event.get("lost"):
                build.lost = event["host"]
        elif kind == "link_lost":
            build.beat, build.lost = None, event["host"]
        elif kind == "installed":
            build.installed.append(event)
        elif kind == "result":
            build.result = event["text"]
        elif step is not None:
            if kind == "finish":
                step.note = event.get("note", step.note)
                self._stop(build, step, now, DONE)
            elif kind == "note":
                step.note = event["text"]
            elif kind == "crates":
                self._crates(build, step, event)
            elif kind == "copy":
                if not step.copy or step.copy.get("ended"):
                    step.copy_since = step.copy_at = now
                if event["done"] != step.copy.get("done"):
                    step.copy_at = now
                step.copy = event
                if event.get("ended"):
                    step.copied += event["done"]

    @staticmethod
    def _crates(build: BuildState, step: StepState, event: dict) -> None:
        before = step.crates
        # How long the last crate took, for the next build's "last time".
        if before.get("last") and before.get("since") and before.get("crate") != event.get("crate"):
            build.crate_times[before["crate"]] = event["t"] - before["since"]
        if event["done"] != before.get("done") or event.get("crate") != before.get("crate"):
            step.crates_at = event["t"]
            step.note = ""
        step.crates = event

    def _stop(self, build: BuildState, step: StepState, now: float, state: str) -> None:
        step.spent = step.seconds(now)
        step.state = state

    def _end(self, build: BuildState, now: float, code: int) -> None:
        step = build.running
        good = code == 0
        build.ended, build.code, build.beat = now, code, None
        build.state = DONE if good else STOPPED if self.cancelled else FAILED
        if step is not None:
            self._stop(build, step, now, build.state)
        for step in build.steps:
            if good and step.state == WAITING:
                step.state = SKIPPED


class Feed:
    """Reads the lines that were added to a file since the last call."""

    def __init__(self, path: Path):
        self.path, self.offset, self.rest = path, 0, b""

    def lines(self) -> list[str]:
        try:
            with self.path.open("rb") as stream:
                stream.seek(self.offset)
                data = stream.read()
        except OSError:
            return []
        self.offset += len(data)
        *lines, self.rest = (self.rest + data).split(b"\n")
        return [line.decode("utf-8", "replace") for line in lines]


def parse_events(lines: list[str]) -> list[dict]:
    found = []
    for line in lines:
        try:
            found.append(json.loads(line))
        except ValueError:
            continue
    return found


def load(folder: Path) -> tuple[Model, Feed]:
    return Model(json.loads((folder / PLAN).read_text())), Feed(folder / events.FILE)


# Earlier times ------------------------------------------------------------

def read_history(path: Path) -> dict:
    try:
        value = json.loads(path.read_text())
        return value if value.get("version") == 1 and isinstance(value.get("builds"), dict) else {}
    except (OSError, ValueError, AttributeError):
        return {}


def earlier(path: Path, key: str) -> dict:
    found = read_history(path).get("builds", {}).get(key)
    return found if isinstance(found, dict) else {}


def remember(path: Path, keys: dict[str, str], model: Model) -> None:
    """Save the times of every build that succeeded, per host and kind of build."""
    history = read_history(path) or {"version": 1, "builds": {}}
    for build in model.builds.values():
        if build.state != DONE:
            continue
        entry = dict(history["builds"].get(keys[build.name]) or {})
        steps, crates = dict(entry.get("steps", {})), dict(entry.get("crates", {}))
        for step in build.steps:
            # A compile step that found everything unchanged says nothing
            # about how long compiling takes.
            if step.state == DONE and not (step.crates and not step.crates.get("compiled")):
                steps[step.key] = round(step.spent, 1)
            elif step.state == SKIPPED:
                # An optional build skips a step when it has nothing to do
                # this time, which says nothing about how long the step takes.
                if build.optional:
                    steps.setdefault(step.key, 0)
                else:
                    steps[step.key] = 0
        crates.update({name: round(took, 1) for name, took in build.crate_times.items()})
        history["builds"][keys[build.name]] = {"steps": steps, "crates": crates}
    temporary = path.with_name(f".{path.name}.{os.getpid()}")
    temporary.write_text(json.dumps(history, indent=1) + "\n")
    temporary.replace(path)


# Output worth showing -----------------------------------------------------

ERROR = re.compile(r"^\s*(error(\[\w+\])?:|fatal:|Error:|\S+: error:|Traceback |thread '.*' panicked|ssh: |rsync( error)?:)"
                   r"|No space left on device|Permission denied")

PASSED_ON = re.compile(r"Process \S+:$|Traceback ")


def relevant(lines: list[str], limit: int = 24) -> list[str]:
    """The first error near the end and what follows it, or else the last lines."""
    lines = [line.rstrip() for line in lines if line.strip()][-300:]
    first = next((i for i, line in enumerate(lines) if ERROR.search(line)), None)
    if first is None:
        return lines[-limit // 2:]
    if lines[first].lstrip().startswith("Traceback "):
        # What went wrong stands below the calls that led there.
        first = next((i for i in range(first + 1, len(lines)) if not lines[i].startswith(" ")), first)
    # A traceback below the error is only the way it was passed on.
    end = next((i for i in range(first + 1, len(lines)) if PASSED_ON.match(lines[i])), len(lines))
    return lines[first:min(end, first + limit)]


def tail(path: Path, count: int = 400, limit: int = 256 * 1024) -> list[str]:
    try:
        with path.open("rb") as stream:
            stream.seek(0, os.SEEK_END)
            stream.seek(max(0, stream.tell() - limit))
            return stream.read().decode("utf-8", "replace").splitlines()[-count:]
    except OSError:
        return []
