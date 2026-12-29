"""A small station checkout, app checkout and build host for tests of build.py.

build.py, its helpers, git and rsync are the real ones. cargo, docker, ssh and
the app's build script are stand-ins that take the time, print the lines and
fail where `plan()` says. `Terminal` runs build.py in a pseudo-terminal and
keeps the screen, as a terminal would.
"""
import fcntl
import json
import os
import pty
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import termios
import time
from pathlib import Path

from remote_stand_in import StandIn

REPO = Path(__file__).resolve().parents[1]
CRATES = ["libc", "serde", "tokio", "axum", "rustls", "groundstation_backend"]

CARGO = r'''#!%(python)s -S
import json, os, sys, time
plan = json.load(open(%(root)r + "/plan.json"))
crates = plan.get("crates", %(crates)r)
def say(text):
    sys.stderr.write(text + "\n"); sys.stderr.flush()
def message(**fields):
    sys.stdout.write(json.dumps(fields) + "\n"); sys.stdout.flush()
word = sys.argv[1]
if word == "read-manifest":
    print(json.dumps({"name": "app", "version": "1.0.0", "targets": [{"name": "app", "kind": ["bin"], "crate_types": ["bin"]}]}))
elif word == "tree":
    if plan.get("no_tree"):
        sys.exit(101)
    for crate in crates:
        print(f"{crate} v1.0.0" + (" (/somewhere)" if crate == crates[-1] else ""))
elif word == "build":
    with open(%(root)r + "/cargo.log", "a") as log:
        log.write(" ".join(sys.argv[1:]) + "\n")
    structured = any(a.startswith("--message-format") for a in sys.argv)
    cached = plan.get("cached")
    for crate in crates:
        last = crate == crates[-1]
        if not cached:
            say(f"   Compiling {crate} v1.0.0")
            time.sleep(plan.get("last", 0) if last else plan.get("crate", 0))
        if last and plan.get("fail") == "compile":
            say("error[E0425]: cannot find value `pressure` in this scope\n  --> backend/src/main.rs:7:9")
            say("error: could not compile `groundstation_backend` (bin) due to 1 previous error")
            sys.exit(101)
        if last and plan.get("leak"):
            say("debug: login was " + plan["leak"])
        if structured:
            if last:
                message(reason="compiler-message", message={"level": "warning", "message": "unused variable"})
            message(reason="compiler-artifact", package_id=f"registry+https://example.invalid/index#{crate}@1.0.0",
                    target={"kind": ["bin" if last else "lib"]}, fresh=bool(cached), executable="x" if last else None)
    folder = "target"
    while not os.path.exists("Cargo.toml"):
        os.chdir("..")
    if "--target" in sys.argv:
        folder += "/" + sys.argv[sys.argv.index("--target") + 1]
    folder += "/release" if "--release" in sys.argv else "/debug"
    os.makedirs(folder, exist_ok=True)
    with open(folder + "/groundstation_backend", "wb") as out:
        out.write(os.urandom(plan.get("size", 300000)))
    say("    Finished `release` profile")
    if structured:
        message(reason="build-finished", success=True)
'''

# docker run: the command, in the host's copy of the folder it is mounted at.
DOCKER = r'''#!%(python)s -S
import os, signal, subprocess, sys
root, args = %(root)r, sys.argv[1:]
if args[0] == "rm":
    try:
        os.killpg(int(open(f"{root}/{args[-1]}.pid").read()), signal.SIGKILL)
    except (OSError, ValueError):
        pass
    open(root + "/removed.log", "a").write(args[-1] + "\n")
elif args[0] == "run":
    mounts = dict(reversed(args[i + 1].split(":")) for i, a in enumerate(args) if a == "-v")
    folder = args[args.index("-w") + 1]
    name = args[args.index("--name") + 1]
    there = next(folder.replace(inside, outside, 1) for inside, outside in mounts.items()
                 if folder == inside or folder.startswith(inside + "/"))
    given = dict(args[i + 1].split("=", 1) for i, a in enumerate(args) if a == "-e")
    given = {k: v for k, v in given.items() if k not in ("PATH", "HOME", "CARGO_HOME")}
    child = subprocess.Popen(args[args.index("bash"):], cwd=there, env={**os.environ, **given}, start_new_session=True)
    open(f"{root}/{name}.pid", "w").write(str(child.pid))
    sys.exit(child.wait() if child.wait() >= 0 else 137)
'''

# The real rsync; the host's side of a copy is slowed to `copy_rate` kB/s.
RSYNC = r'''#!%(python)s -S
import json, os, sys
args = sys.argv[1:]
rate = json.load(open(%(root)r + "/plan.json")).get("copy_rate")
if rate and args[0] == "--server":
    args.insert(1, f"--bwlimit={rate}")
os.execv(%(rsync)r, ["rsync", *args])
'''

APP_BUILD = r'''
import json, os, pathlib, sys, time
plan = json.load(open(%(root)r + "/plan.json"))
for number in range(1, 9):
    time.sleep(plan.get("app_crate", 0))
    print(f"  {number}.20s  INFO Compiled [{number:>3}/8]: app-crate-{number}")
    if number == 5 and plan.get("fail") == "app-compile":
        print("error: could not compile `app` (bin \"app\") due to 2 previous errors")
        sys.exit(1)
print("warning: field `x` is never read")
print("  9.00s  INFO Running wasm-bindgen...")
time.sleep(plan.get("bundle", 0))
if plan.get("fail") == "bundle":
    print("Error: wasm-bindgen failed: schema version mismatch")
    sys.exit(1)
public = pathlib.Path("dist/public")
public.mkdir(parents=True, exist_ok=True)
(public / "index.html").write_text("<html></html>")
(public / "app.wasm").write_bytes(os.urandom(200000))
'''

# The station binary is for aarch64 Linux; --remote refuses other machines.
SITE = "import platform\nplatform.machine = lambda: 'aarch64'\n"


def git(folder: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(folder), "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                    "-c", "commit.gpgsign=false", *args], check=True, capture_output=True)


class FakeStation:
    PASSWORD = "Pa55word"

    def __init__(self, root: Path):
        self.root = root.resolve()
        self.host = StandIn(self.root)
        values = {"python": sys.executable, "root": str(self.root), "crates": CRATES, "rsync": shutil.which("rsync")}
        self.host.tool("cargo", CARGO % values)
        self.host.tool("docker", DOCKER % values)
        self.host.tool("rsync", RSYNC % values)
        site = self.root / "site"
        site.mkdir()
        # The builds' own temporary files (a killed build leaves its askpass
        # script) go with the test's folder, not into /tmp.
        self.tmp = self.root / "tmp"
        self.tmp.mkdir()
        (site / "sitecustomize.py").write_text(SITE)
        self.station = self.root / "station"
        for name in ("build.py", "backend/build.py"):
            (self.station / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(REPO / name, self.station / name)
        shutil.copytree(REPO / "scripts", self.station / "scripts", ignore=shutil.ignore_patterns("__pycache__"))
        (self.station / "Cargo.toml").write_text("[workspace]\n")
        (self.station / ".gitignore").write_text("/target\n/frontend/\n__pycache__/\n")
        # Moved below to where build.py keeps a fetched revision.
        self.app = self.root / "app"
        (self.app / "station_ui").mkdir(parents=True)
        (self.app / "station_ui/page.html").write_text("page")
        (self.app / "station_ui/manifest.json").write_text(json.dumps(
            {"version": 1, "exports": [{"name": "PAGE", "path": "station_ui/page.html", "kind": "text"}]}))
        (self.app / "Cargo.toml").write_text('[package]\nname = "app"\nversion = "1.0.0"\n')
        (self.app / ".gitignore").write_text("/target\n/dist/\n")
        (self.app / "build.py").write_text(APP_BUILD % values)
        for folder in (self.station, self.app):
            git(folder, "init", "-q")
            git(folder, "add", "-A")
            git(folder, "commit", "-qm", "state")
        revision = subprocess.check_output(["git", "-C", str(self.app), "rev-parse", "HEAD"], text=True).strip()
        revisions = self.root / "app-revisions"
        (revisions / "target").mkdir(parents=True)
        self.app = self.app.rename(revisions / revision)
        self.cache = self.root / "cache"
        self.plan()

    def plan(self, **values) -> None:
        """Seconds per crate (`crate`, `last`, `app_crate`, `bundle`), the program's `size`, `fail`, `cached`..."""
        (self.root / "plan.json").write_text(json.dumps(values))

    def refuse(self, command: str) -> None:
        (self.root / "refuse").write_text(command)

    def cut_link(self) -> None:
        (self.root / "link-down").touch()

    def environment(self, **extra: str) -> dict[str, str]:
        kept = {k: v for k, v in os.environ.items()
                if not k.startswith(("GS_", "GS26_", "BUILDVIEW_", "CARGO_")) and k != "NO_COLOR"}
        return {**kept, **self.host.env(), "PYTHONPATH": str(self.root / "site"), "TERM": "xterm-256color",
                "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8", "PYTHONDONTWRITEBYTECODE": "1",
                "GS_FRONTEND_SOURCE_DIR": str(self.app), "GS26_BUILD_CACHE_DIR": str(self.cache),
                # Never the real private FlightForge repository: its section only says "skipped".
                "GS26_FLIGHTFORGE": "off",
                # The end never waits for Enter unless a test asks for it (GS26_BUILD_NO_WAIT="").
                "GS26_BUILD_NO_WAIT": "1", "TMPDIR": str(self.tmp), **extra}

    def command(self, *args: str, remote: bool = True) -> list[str]:
        host = ["--remote", f"rylan:{self.PASSWORD}@buildhost"] if remote else []
        return [sys.executable, str(self.station / "build.py"), *host, *args]

    def run(self, *args: str, remote: bool = True, timeout: float = 60, **extra: str) -> subprocess.CompletedProcess:
        """build.py without a terminal."""
        return subprocess.run(self.command(*args, remote=remote), cwd=self.station, env=self.environment(**extra),
                              stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                              timeout=timeout, start_new_session=True)

    def last_run(self) -> Path:
        return sorted((self.cache / "runs").iterdir())[-1]

    def everything_written(self) -> str:
        """All logs, events, times and remote command lines of every run."""
        files = [p for p in self.cache.rglob("*") if p.is_file()]
        return self.host.commands() + "".join(p.read_text(errors="replace") for p in files)

    def processes(self, words: str = "") -> dict[int, str]:
        """Running processes of this fixture whose command contains `words`."""
        found = {}
        for entry in Path("/proc").iterdir():
            try:
                if entry.name.isdigit() and int(entry.name) != os.getpid():
                    line = (entry / "cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace")
                    # The remote guard waits 10 s before its last kill, as it always did.
                    if str(self.root) in line and words in line and "watch=$!" not in line:
                        found[int(entry.name)] = line
            except OSError:
                continue
        return found

    def left_over(self, timeout: float = 15) -> dict[int, str]:
        """Processes that do not end by themselves after a build."""
        end = time.monotonic() + timeout
        while (found := self.processes()) and time.monotonic() < end:
            time.sleep(0.1)
        return found


class Terminal:
    """build.py on a pseudo-terminal of a given size."""

    def __init__(self, station: FakeStation, *args: str, columns: int = 80, rows: int = 24, remote: bool = True,
                 command=None, **extra: str):
        self.columns, self.rows = columns, rows
        self.raw = b""
        self.strict = True  # only the view writes on its screen, and within it
        self.pending = ""
        self.main: list[str] = []  # what was printed outside the live view
        self.live = False
        self._clear()
        self.master, self.slave = pty.openpty()
        self._set_size()
        self.before = termios.tcgetattr(self.slave)
        slave = self.slave

        def own_terminal() -> None:
            os.setsid()
            fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

        self.proc = subprocess.Popen(command or station.command(*args, remote=remote), cwd=station.station,
                                     env=station.environment(**extra), stdin=slave, stdout=slave, stderr=slave,
                                     preexec_fn=own_terminal)

    def _set_size(self) -> None:
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", self.rows, self.columns, 0, 0))

    def _clear(self) -> None:
        self.lines = [[" "] * self.columns for _ in range(self.rows)]
        self.x = self.y = 0

    def resize(self, columns: int, rows: int) -> None:
        self.columns, self.rows = columns, rows
        self._clear()
        self._set_size()

    def screen(self) -> str:
        return "\n".join("".join(line).rstrip() for line in self.lines)

    def printed(self) -> str:
        return "".join(self.main).replace("\r\n", "\n")

    def keys(self, text: str) -> None:
        os.write(self.master, text.encode())

    def read(self, seconds: float = 0.05) -> bool:
        ready, _, _ = select.select([self.master], [], [], seconds)
        if not ready:
            return False
        data = os.read(self.master, 65536)
        self.raw += data
        self._feed(data.decode("utf-8", "replace"))
        return True

    def _feed(self, text: str) -> None:
        text = self.pending + text
        self.pending = ""
        while text:
            match = re.match(r"\x1b\[(\??)([0-9;]*)([A-Za-z])", text)
            if match:
                self._sequence(*match.groups())
                text = text[match.end():]
            elif text[0] == "\x1b" and len(text) < 16:
                self.pending = text
                return
            else:
                char, text = text[0], text[1:]
                if not self.live:
                    self.main.append(char)
                elif char >= " ":
                    if self.x >= self.columns and not self.strict:
                        continue
                    assert self.x < self.columns, f"text past the right edge: {self.screen()}"
                    self.lines[self.y][self.x] = char
                    self.x += 1

    def _sequence(self, private: str, number: str, kind: str) -> None:
        if private and number == "1049":
            self.live = kind == "h"
            self._clear()
        elif kind == "H":
            row, column = (int(n) for n in number.split(";"))
            assert row <= self.rows, "row past the bottom"
            self.y, self.x = row - 1, column - 1
        elif kind == "J":
            self._clear()
        elif kind == "K":
            # After a full row the cursor still stands on its last column.
            x = min(self.x, self.columns - 1)
            self.lines[self.y][x:] = [" "] * (self.columns - x)

    def until(self, text: str, timeout: float = 20) -> str:
        """Wait for a text on the live screen (a regular expression)."""
        end = time.monotonic() + timeout
        while not (self.live and re.search(text, self.screen())):
            if time.monotonic() > end or self.proc.poll() is not None and not self.read():
                raise AssertionError(f"{text!r} never shown; screen:\n{self.screen()}\nprinted:\n{self.printed()}")
            self.read()
        # The rest of the same frame.
        while self.read(0.02):
            pass
        return self.screen()

    def finish(self, timeout: float = 30) -> int:
        end = time.monotonic() + timeout
        while self.proc.poll() is None:
            if time.monotonic() > end:
                raise AssertionError(f"still running; screen:\n{self.screen()}\nprinted:\n{self.printed()}")
            self.read()
        while self.read(0.1):
            pass
        return self.proc.returncode

    def restored(self) -> bool:
        """The terminal is as before: modes, cursor, line wrap, no second screen."""
        text = self.raw.decode("utf-8", "replace")
        shown = all(text.rfind(f"\x1b[?{mode}{on}") >= text.rfind(f"\x1b[?{mode}{off}")
                    for mode, on, off in (("1049", "l", "h"), ("25", "h", "l"), ("7", "h", "l")))
        return shown and termios.tcgetattr(self.slave) == self.before

    def close(self) -> None:
        if self.proc.poll() is None:
            try:
                os.killpg(self.proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        self.proc.wait()
        os.close(self.master)
        os.close(self.slave)
