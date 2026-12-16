"""The steps of a station build, for the generic view in buildview/."""
from __future__ import annotations

import os
import platform
import subprocess
from pathlib import Path
from typing import Optional

import remote_build
from buildview import Build, Session, Step, events, open_session

CACHE_ENV = "GS26_BUILD_CACHE_DIR"
RESTART = ("RESTART STILL NEEDED: the new backend program is installed, but a running station keeps the old one "
           "until it is restarted.")


def cache_dir() -> Path:
    """Logs and times of earlier builds."""
    chosen = os.environ.get(CACHE_ENV, "").strip()
    if chosen:
        return Path(chosen).expanduser().resolve()
    if platform.system() == "Darwin":
        return Path.home() / "Library/Caches/GroundStation26/builds"
    return Path.home() / ".cache/groundstation26/builds"


LOCAL = "local"
REMOTE = "remote"


def frontend_steps(host: Optional[str], existing: bool) -> list[Step]:
    # Where a step runs: this computer or the remote build machine. Its address
    # stays off the screen.
    remote = bool(host) and not existing
    steps = [Step("source", "Fetch source", LOCAL), Step("prepare", "Check caches", LOCAL)]
    if remote:
        steps += [Step("toolchain", "Container/toolchain", REMOTE), Step("sync", "Sync source", f"{LOCAL} to {REMOTE}")]
    if not existing:
        steps += [Step("compile", "Compile", REMOTE if remote else LOCAL),
                  Step("bundle", "Bundle and assets", REMOTE if remote else LOCAL)]
    if remote:
        steps.append(Step("copy", "Copy back", f"{REMOTE} to {LOCAL}"))
    return [*steps, Step("install", "Install in place", LOCAL), Step("verify", "Verify", LOCAL)]


def backend_steps(host: Optional[str]) -> list[Step]:
    steps = [Step("source", "Fetch source", LOCAL)]
    if not host:
        # cargo writes the program where the station starts it.
        return [*steps, Step("compile", "Compile", LOCAL)]
    return [*steps, Step("toolchain", "Container/toolchain", REMOTE), Step("sync", "Sync source", f"{LOCAL} to {REMOTE}"),
            Step("compile", "Compile", REMOTE), Step("copy", "Copy back", f"{REMOTE} to {LOCAL}"),
            Step("install", "Install in place", LOCAL)]


def flightforge_steps(kind: str) -> list[Step]:
    """The optional FlightForge install (flightforge_install.run); `kind` is its build_kind().

    The same rows as the station's own builds: a remote build has Container/toolchain (with
    FlightForge's one-time compiler image), Sync source and Copy back; Wait for station build is the
    time its install waits for the station's own install."""
    steps = [Step("source", "Fetch source", LOCAL)]
    if kind == "remote":
        steps += [Step("toolchain", "Container/toolchain", REMOTE), Step("sync", "Sync source", f"{LOCAL} to {REMOTE}"),
                  Step("compile", "Compile", REMOTE), Step("copy", "Copy back", f"{REMOTE} to {LOCAL}")]
    else:
        steps.append(Step("compile", f"Compile ({kind})", LOCAL))
    return [*steps, Step("check", "Check commit", LOCAL), Step("wait", "Wait for station build", LOCAL),
            Step("install", "Install motors and CEA data", LOCAL), Step("verify", "Verify", LOCAL)]


def commit(checkout: Path) -> str:
    """The short commit of a checkout, marked when tracked files differ from it."""
    def git(*args: str) -> str:
        return subprocess.run(["git", "-C", str(checkout), *args], capture_output=True, text=True).stdout.strip()
    try:
        short = git("rev-parse", "--short=8", "HEAD")
        return short + ("+changes" if short and git("status", "--porcelain", "--untracked-files=no") else "")
    except OSError:
        return ""


def report_version(name: str, checkout: Path) -> None:
    if events.active() and (value := commit(checkout)):
        events.version(name, value)


def open_view(repo_root: Path, names: list[str], *, plain: bool, debug: bool, max_size: bool,
              existing: bool, flightforge: str = "native") -> Session:
    """`flightforge` is where FlightForge is built, for its section's steps."""
    spec = remote_build.requested()
    if spec and remote_build.RUN_ID_ENV not in os.environ and not plain:
        # The host came from the environment, without a login so far. ssh
        # cannot ask for a password once the view is open.
        remote_build.connect()
    # Without user and password: this is shown and saved.
    host = spec.strip().rsplit("@", 1)[-1] if spec else None
    kind = f"{host or 'here'}/{'debug' if debug else 'release'}"
    builds = {"frontend": Build("frontend", "Frontend", frontend_steps(host, existing),
                                f"{kind}/frontend" + "/max_size" * max_size + "/existing" * existing),
              "backend": Build("backend", "Backend", backend_steps(host), f"{kind}/backend"),
              # Optional: a FlightForge that is not installed never fails the station build.
              "flightforge": Build("flightforge", "FlightForge", flightforge_steps(flightforge),
                                   f"{host or 'here'}/flightforge/{flightforge}", optional=True)}
    session = open_session("GroundStation26 build", [builds[name] for name in names], cache=cache_dir(), plain=plain,
                           secrets=[f"{remote_build.ENV}@", remote_build.PASSWORD_ENV], closing={"backend": RESTART})
    report_version("station", repo_root)
    return session
