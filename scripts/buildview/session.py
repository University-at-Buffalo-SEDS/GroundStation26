"""Open a view for a run of builds, send their output to log files, and close it."""
from __future__ import annotations

import json
import os
import re
import select
import signal
import subprocess
import sys
import time
from contextlib import contextmanager
from dataclasses import asdict, dataclass
from multiprocessing import connection
from pathlib import Path
from typing import Callable, Optional

from . import events, model
from .layout import summary

KEEP_RUNS = 10
RUN_NAME = re.compile(r"\d{8}-\d{6}-\d+")
ENVIRONMENT = (events.DIR_ENV, events.BUILD_ENV, events.SCREEN_ENV, events.SECRETS_ENV, "PYTHONUNBUFFERED",
               "GIT_TERMINAL_PROMPT")


@dataclass
class Step:
    key: str
    label: str
    where: str = ""


@dataclass
class Build:
    name: str
    title: str
    steps: list[Step]
    # Builds with the same key are alike: same host, same kind of build.
    history_key: str = ""
    # An optional build that fails does not fail the run.
    optional: bool = False


class Session:
    """Without a view: every build runs as if this class were not there."""

    @contextmanager
    def output(self, name: str):
        """This process's output, and that of what it starts, belongs to `name`."""
        yield

    @contextmanager
    def build(self, name: str):
        """Run the whole of one build inside this process."""
        yield

    def task(self, name: str, function: Callable) -> Callable:
        """`function`, to be run in a multiprocessing.Process as the build `name`."""
        return function

    def wait(self, **processes) -> None:
        for process in processes.values():
            process.join()

    def __enter__(self) -> "Session":
        return self

    def __exit__(self, kind, error, trace) -> None:
        pass


class Task:
    """A picklable target for a build process; its output goes to the build's pipe."""

    def __init__(self, environment: dict[str, str], pipe: Path, function: Callable):
        self.environment, self.pipe, self.function = environment, pipe, function

    def __call__(self, *args, **kwargs):
        os.environ.update(self.environment)
        _redirect(self.pipe)
        return self.function(*args, **kwargs)


def _redirect(pipe: Path) -> None:
    sys.stdout.flush()
    sys.stderr.flush()
    fd = os.open(pipe, os.O_WRONLY)
    os.dup2(fd, 1)
    os.dup2(fd, 2)
    os.close(fd)
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(line_buffering=True)


def exit_code(error: Optional[BaseException]) -> int:
    if error is None:
        return 0
    if isinstance(error, SystemExit):
        return error.code if isinstance(error.code, int) else 0 if error.code is None else 1
    if isinstance(error, FileNotFoundError):
        return 127
    return getattr(error, "returncode", None) or 1


class LiveSession(Session):
    def __init__(self, title: str, builds: list[Build], screen: bool, cache: Path, secrets: list[str],
                 closing: dict[str, str]):
        self.screen = screen
        self.history = cache / "times.json"
        self.keys = {b.name: b.history_key or b.name for b in builds}
        runs = cache / "runs"
        runs.mkdir(parents=True, exist_ok=True)
        _remove_old_runs(runs)
        self.folder = runs / f"{time.strftime('%Y%m%d-%H%M%S')}-{os.getpid()}"
        self.folder.mkdir(mode=0o700)
        (self.folder / model.PLAN).write_text(json.dumps({
            "title": title, "t": time.monotonic(), "folder": str(self.folder), "closing": closing,
            "builds": [{"name": b.name, "title": b.title, "steps": [asdict(s) for s in b.steps],
                        "earlier": model.earlier(self.history, self.keys[b.name]), "optional": b.optional}
                       for b in builds]}))
        (self.folder / events.FILE).touch(mode=0o600)
        self.before = {name: os.environ.get(name) for name in ENVIRONMENT}
        self.writers: list[int] = []
        self.display: Optional[subprocess.Popen] = None
        os.environ[events.DIR_ENV] = str(self.folder)
        os.environ[events.SECRETS_ENV] = ",".join(secrets)
        os.environ["PYTHONUNBUFFERED"] = "1"
        if screen:
            os.environ[events.SCREEN_ENV] = "1"
            # git would ask for a login on the screen that the view uses.
            os.environ["GIT_TERMINAL_PROMPT"] = "0"
        try:
            self._start([b.name for b in builds])
        except BaseException:
            for fd in self.writers:
                os.close(fd)
            self._restore_environment()
            raise

    def _pipe(self, name: str) -> Path:
        return self.folder / f"{name}.pipe"

    def _start(self, names: list[str]) -> None:
        readers = []
        for name in names:
            (self.folder / f"{name}.log").touch(mode=0o600)
            os.mkfifo(self._pipe(name), 0o600)
            # Opened for reading first, so that no open for writing waits.
            # The writing end stays open here until the session ends.
            reader = os.open(self._pipe(name), os.O_RDONLY | os.O_NONBLOCK)
            self.writers.append(os.open(self._pipe(name), os.O_WRONLY))
            os.set_blocking(reader, True)
            readers.append(reader)
        alive_read, alive_write = os.pipe()
        mode = "screen" if self.screen else "plain"
        base = [sys.executable, "-I", "-B", str(Path(__file__).resolve().parent)]
        # Ctrl+C reaches the whole process group; these two end in order later.
        previous = signal.signal(signal.SIGINT, signal.SIG_IGN)
        try:
            self.keeper = subprocess.Popen(
                [*base, "keeper", str(self.folder), str(alive_read), mode,
                 *(f"{name}={fd}" for name, fd in zip(names, readers))],
                pass_fds=[alive_read, *readers], stdin=None if self.screen else subprocess.DEVNULL,
                stdout=subprocess.PIPE, cwd="/")
            if self._heard(10) != b"ready\n":
                raise OSError("the log writer did not start")
            self.display = subprocess.Popen([*base, mode, str(self.folder), str(alive_write)], pass_fds=[alive_write],
                                            stdin=None if self.screen else subprocess.DEVNULL, cwd="/")
        finally:
            signal.signal(signal.SIGINT, previous)
            for fd in (alive_read, alive_write, *readers):
                os.close(fd)

    def _heard(self, timeout: float) -> bytes:
        ready, _, _ = select.select([self.keeper.stdout], [], [], timeout)
        return self.keeper.stdout.readline() if ready else b""

    @contextmanager
    def output(self, name: str):
        sys.stdout.flush()
        sys.stderr.flush()
        saved = os.dup(1), os.dup(2)
        build = os.environ.get(events.BUILD_ENV)
        os.environ[events.BUILD_ENV] = name
        try:
            _redirect(self._pipe(name))
            yield
        finally:
            sys.stdout.flush()
            sys.stderr.flush()
            for fd, target in zip(saved, (1, 2)):
                os.dup2(fd, target)
                os.close(fd)
            _set_environment(events.BUILD_ENV, build)

    @contextmanager
    def build(self, name: str):
        events.emit("build", name)
        error: Optional[BaseException] = None
        try:
            with self.output(name):
                yield
        except BaseException as caught:
            error = caught
            raise
        finally:
            # An interrupted build is ended by the session, which knows why.
            if not isinstance(error, KeyboardInterrupt):
                events.emit("build_end", name, code=exit_code(error))

    def task(self, name: str, function: Callable) -> Callable:
        events.emit("build", name)
        environment = {key: os.environ[key] for key in ENVIRONMENT if key in os.environ}
        return Task({**environment, events.BUILD_ENV: name}, self._pipe(name), function)

    def wait(self, **processes) -> None:
        pending = dict(processes)
        while pending:
            ended = connection.wait([process.sentinel for process in pending.values()])
            for name, process in list(pending.items()):
                if process.sentinel in ended:
                    process.join()
                    events.emit("build_end", name, code=process.exitcode)
                    del pending[name]

    def __exit__(self, kind, error, trace) -> None:
        for fd in self.writers:
            os.close(fd)
        if isinstance(error, KeyboardInterrupt):
            events.emit("cancel")
        # All output is in the logs once every build process is gone. One that
        # was left behind must not hold up the end.
        self._heard(3)
        events.emit("end", code=exit_code(error))
        for act in (lambda: None, self.display.terminate, self.display.kill):
            act()
            try:
                self.display.wait(timeout=3)
                break
            except subprocess.TimeoutExpired:
                continue
        try:
            # Afterwards the terminal is in order, whatever happened to the display.
            self.keeper.wait(timeout=1)
        except subprocess.TimeoutExpired:
            pass
        self.keeper.stdout.close()
        self._restore_environment()
        for name in self.keys:
            self._pipe(name).unlink(missing_ok=True)
        state, feed = model.load(self.folder)
        for event in model.parse_events(feed.lines()):
            state.apply(event)
        try:
            model.remember(self.history, self.keys, state)
        except OSError:
            pass
        print("\n".join(summary(state)), flush=True)

    def _restore_environment(self) -> None:
        for name, value in self.before.items():
            _set_environment(name, value)


def _set_environment(name: str, value: Optional[str]) -> None:
    if value is None:
        os.environ.pop(name, None)
    else:
        os.environ[name] = value


def _remove_old_runs(runs: Path) -> None:
    """Keep the newest runs. Only files that a run makes are deleted."""
    old = sorted(p for p in runs.iterdir() if RUN_NAME.fullmatch(p.name) and p.is_dir() and not p.is_symlink())
    for folder in old[:max(0, len(old) - KEEP_RUNS + 1)]:
        try:
            for path in folder.iterdir():
                if path.suffix in (".log", ".pipe") or path.name in (model.PLAN, events.FILE):
                    path.unlink()
            folder.rmdir()
        except OSError:
            continue


def screen_possible() -> bool:
    """Whether a live view fits: a capable terminal that this process may use."""
    if os.environ.get("NO_COLOR") or os.environ.get("TERM", "dumb") in ("", "dumb"):
        return False
    try:
        return os.isatty(0) and os.isatty(1) and os.tcgetpgrp(0) == os.getpgrp()
    except OSError:
        return False


def open_session(title: str, builds: list[Build], *, cache: Path, plain: bool = False,
                 secrets: Optional[list[str]] = None, closing: Optional[dict[str, str]] = None) -> Session:
    """A view of `builds`, live or as plain lines; none if it cannot run here.

    `cache` keeps the logs and times of earlier runs. `secrets` names
    environment variables (see events.SECRETS_ENV). `closing` maps a build to
    what must be said once everything has succeeded."""
    if os.name == "nt" or events.active():
        return Session()
    try:
        return LiveSession(title, builds, not plain and screen_possible(), cache, secrets or [], closing or {})
    except OSError as error:
        print(f"Building without the progress view: {error}", file=sys.stderr)
        return Session()
