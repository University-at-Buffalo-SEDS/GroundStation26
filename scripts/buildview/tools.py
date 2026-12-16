"""Progress of cargo, dx and rsync, and a heartbeat from a remote host, as events."""
from __future__ import annotations

import json
import re
import shlex
import subprocess
import threading
import time
from typing import Callable, Optional

from . import events

ANSI = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])")
# Progress events at most this often.
INTERVAL_S = 0.2
BEAT_S = 3
CARGO_JSON = "--message-format=json-render-diagnostics"


def show(line: str) -> None:
    print(line, flush=True)


def follow(proc: subprocess.Popen, on_stdout: Callable[[str], None], on_stderr: Callable[[str], None] = show) -> int:
    """Hand every output line of `proc` on and return its exit code.

    An exception (Ctrl+C) leaves `proc` to the caller, as Popen.wait() does."""
    def read(stream, handle) -> None:
        with stream:
            for line in stream:
                handle(line.decode("utf-8", "replace").rstrip("\r\n"))

    threads = [threading.Thread(target=read, args=pair, daemon=True)
               for pair in ((proc.stdout, on_stdout), (proc.stderr, on_stderr)) if pair[0] is not None]
    for thread in threads:
        thread.start()
    code = proc.wait()
    limit = time.monotonic() + 2  # a process left behind may still hold a pipe
    for thread in threads:
        thread.join(timeout=max(0, limit - time.monotonic()))
    return code


class _Throttled:
    """Sends the newest state at most every INTERVAL_S, and always the last one."""

    def __init__(self) -> None:
        self._sent = 0.0
        self._held: Optional[tuple[str, dict]] = None
        self._lock = threading.Lock()

    def send(self, force: bool, event: str, **fields) -> None:
        with self._lock:
            wait = self._sent + INTERVAL_S - time.monotonic()
            if force or wait <= 0:
                self._emit(event, fields)
                return
            if self._held is None:
                timer = threading.Timer(wait, self._late)
                timer.daemon = True
                timer.start()
            self._held = event, fields

    def _late(self) -> None:
        self.flush()

    def flush(self) -> None:
        """Sends a held state now, so none is sent later (into another step)."""
        with self._lock:
            if self._held is not None:
                self._emit(*self._held)

    def _emit(self, event: str, fields: dict) -> None:
        self._sent, self._held = time.monotonic(), None
        events.emit(event, **fields)


def _crate(package_id: str) -> str:
    """name@version of a cargo package id, in the current and the older form."""
    if " " in package_id:
        name, number = package_id.split(" ")[:2]
        return f"{name}@{number}"
    source, _, fragment = package_id.rpartition("#")
    if "@" in fragment:
        return fragment
    return f"{source.split('?')[0].rstrip('/').rsplit('/', 1)[-1].removesuffix('.git')}@{fragment}"


def cargo_packages_script(tree: list[str]) -> str:
    """Shell code that prints, as one JSON line, the packages a cargo build needs.

    `tree` is a `cargo tree` command for the same package, target and features."""
    command = " ".join(shlex.quote(part) for part in
                       [*tree, "--edges", "normal,build", "--prefix", "none", "--format", "{p}"])
    return ("printf '{\"reason\":\"packages\",\"names\":\"%s\"}\\n' "
            f"\"$({command} | awk 'NF {{print $1 \"@\" substr($2, 2)}}' | sort -u | tr '\\n' ' ')\"")


class CargoProgress:
    """Crates done, from cargo's JSON messages on stdout.

    A crate is a package that cargo needs, whether compiled now or found
    unchanged. The total is the number of packages `cargo tree` lists for the
    same build. Without it the count is shown alone. Cargo has no message for
    the start of a crate, so that comes from its "Compiling" lines. `program`
    names the package whose executable is wanted: its library alone does not
    complete it."""

    COMPILING = re.compile(r"^\s*Compiling (\S+) v(\S+)")

    def __init__(self, program: str = "", show: Callable[[str], None] = show) -> None:
        self.program = program
        self.show = show
        self.expected: set[str] = set()
        self.done: set[str] = set()
        self.started: dict[str, float] = {}
        self.compiled: set[str] = set()
        self.warnings = 0
        self._finished = False
        self._lock = threading.Lock()
        self._out = _Throttled()

    def expect(self, names: str) -> None:
        self.expected = set(names.split())
        self._send(True)

    def stdout(self, line: str) -> None:
        try:
            message = json.loads(line)
            reason = message["reason"]
        except (ValueError, KeyError, TypeError):
            self.show(line)  # not cargo's: a build script or the shell
            return
        if reason == "packages":
            self.expect(message["names"])
        elif reason == "compiler-artifact" and message["target"]["kind"] != ["custom-build"]:
            crate = _crate(message["package_id"])
            if not message.get("fresh"):
                self.compiled.add(crate)
            if crate.partition("@")[0] != self.program or message.get("executable"):
                self.done.add(crate)
            self._send(False)
        elif reason == "compiler-message":
            inner = message["message"]
            if inner.get("level") == "warning" and not re.match(r"\d+ warnings? emitted", inner.get("message", "")):
                self.warnings += 1
                self._send(False)
        elif reason == "build-finished":
            self._finished = True  # nothing may be sent late, into the next step
            self._send(True)

    def stderr(self, line: str) -> None:
        self.show(line)
        plain = ANSI.sub("", line)
        match = self.COMPILING.match(plain)
        if match:
            self.started[f"{match[1]}@{match[2]}"] = time.monotonic()
            self._send(False)
        elif "Blocking waiting for file lock" in plain:
            events.note("waiting for another cargo build to finish")

    def _send(self, force: bool) -> None:
        # The two output readers are threads of their own. Under one lock, an
        # older state can never be sent after a newer one.
        with self._lock:
            started, done = dict(self.started), set(self.done)
            # A list that lacks a crate cargo built is not the total.
            total = len(self.expected) if self.expected and done <= self.expected else None
            left = self.expected - done if total else set()
            running = [crate for crate in started if crate not in done]
            crate = next(iter(left)) if len(left) == 1 else running[-1] if running else None
            last = len(left) == 1
            self._out.send(force or last or self._finished, "crates", done=len(done), total=total,
                           compiled=len(self.compiled), crate=crate.partition("@")[0] if crate else None,
                           since=started.get(crate or ""), last=last, warnings=self.warnings)

    def flush(self) -> None:
        """Sends a held count now: none may arrive later, in another step."""
        self._out.flush()

    def run(self, cmd: list[str], tree: list[str], cwd) -> int:
        """Run `cmd`, a cargo build, here; `tree` as in cargo_packages_script."""
        listed = subprocess.run(["sh", "-c", cargo_packages_script(tree)], cwd=cwd, stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, text=True)
        for line in listed.stdout.splitlines():
            self.stdout(line)
        proc = subprocess.Popen([*cmd, CARGO_JSON], cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            return follow(proc, self.stdout, self.stderr)
        except BaseException:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            raise


class DxProgress:
    """Crates and stages of `dx bundle`, read from its log lines.

    dx counts compiled units itself. On a stable toolchain its total is a
    guess, so it is passed on as one. `bundle` is the step that follows the
    compile step."""

    COMPILED = re.compile(r"Compiled \[\s*(\d+)/(\d+)\]: (\S+)")
    BUNDLING = re.compile(r"Running wasm-bindgen|Copying asset|Bundling app|Manual wasm-opt")
    WARNING = re.compile(r"^\s*warning(\[\S+\])?: (?!.*generated \d+ warning)")

    def __init__(self, bundle: str = "bundle") -> None:
        self.bundle: Optional[str] = bundle
        self.warnings = 0
        self._last: dict = {"done": 0}
        self._lock = threading.Lock()  # two output readers, as with cargo
        self._out = _Throttled()

    def line(self, line: str) -> None:
        with self._lock:
            self._line(ANSI.sub("", line))

    def _line(self, plain: str) -> None:
        match = self.COMPILED.search(plain)
        if match:
            done, total = int(match[1]), int(match[2])
            self._last = {"done": done, "about": total if total >= done else None, "finished": match[3],
                          "compiled": done}
            self._out.send(False, "crates", warnings=self.warnings, **self._last)
        elif self.WARNING.match(plain):
            self.warnings += 1
            self._out.send(False, "crates", warnings=self.warnings, **self._last)
        elif self.bundle and self.BUNDLING.search(plain):
            self._out.send(True, "crates", warnings=self.warnings, **self._last)
            events.step(self.bundle)
            self.bundle = None

    def stdout(self, line: str) -> None:
        show(line)
        self.line(line)

    stderr = stdout


PROGRESS2 = re.compile(r"^\s*(\d+)B?\s+\d+%\s")
# rsync's exit codes when the connection, not the copy, failed.
RSYNC_LINK_CODES = {10, 12, 30, 35, 255}


def rsync(cmd: list[str], env: dict[str, str], stop: Callable[[subprocess.Popen], None]) -> int:
    """Run an rsync command and report bytes copied.

    rsync's own percentage is of all files, unchanged ones included. A dry run
    first gives the bytes that will really be copied; if that fails, size and
    speed are shown without a percentage."""
    plain = [*cmd[:-2], "--no-human-readable", "--no-inc-recursive"]
    measured = subprocess.run([*plain, "--dry-run", "--info=stats2", *cmd[-2:]], env=env, stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, errors="replace")
    match = re.search(r"Total transferred file size: (\d+)", measured.stdout)
    total = int(match[1]) if match and measured.returncode == 0 else None
    copied = _Throttled()
    copied.send(True, "copy", done=0, total=total)
    proc = subprocess.Popen([*plain, "--info=progress2", "--outbuf=N", *cmd[-2:]], env=env,
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, bufsize=0)
    assert proc.stdout is not None
    done = 0
    try:
        with proc.stdout:
            pending = b""
            while chunk := proc.stdout.read(65536):
                *lines, pending = re.split(rb"[\r\n]", pending + chunk)
                for raw in lines:
                    line = raw.decode("utf-8", "replace")
                    if progress := PROGRESS2.match(line):
                        done = int(progress[1])
                        copied.send(False, "copy", done=done, total=total)
                    elif line.strip():
                        show(line)
        code = proc.wait()
    except BaseException:
        stop(proc)
        raise
    copied.send(True, "copy", done=done, total=total, ended=True)
    return code


class Heartbeat:
    """Lines that a remote host sends every few seconds over the build's connection.

    `ssh` is the command up to and including the destination. The beat is
    made by the host: when none arrives, the link or the host is gone, however
    busy this side looks."""

    LOOP = f"while printf '%s\\n' \"$(cut -d' ' -f1 /proc/loadavg 2>/dev/null)\"; do sleep {BEAT_S}; done"

    def __init__(self, ssh: list[str], env: dict[str, str], host: str):
        self.host = host
        self.stopping = False
        self.proc = subprocess.Popen([*ssh, "bash -c " + shlex.quote(self.LOOP)], env=env, stdin=subprocess.DEVNULL,
                                     stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self) -> None:
        with self.proc.stdout:
            for line in self.proc.stdout:
                events.emit("beat", host=self.host, load=line.decode("ascii", "replace").strip())
        code = self.proc.wait()
        if not self.stopping:
            events.emit("beat_end", host=self.host, lost=code == 255)

    def stop(self) -> None:
        self.stopping = True
        self.proc.terminate()
        try:
            self.proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        events.emit("beat_end", host=self.host, lost=False)
