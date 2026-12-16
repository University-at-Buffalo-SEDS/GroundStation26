"""Fetch, build and install the private FlightForge program for this station.

`build.py` calls `install()` after a station build (docs/motor-provider.md,
"Installing FlightForge"); `./build.py flightforge` runs it alone. It is
optional: when the private repository cannot be fetched or built, the build
says why and goes on, and the station uses its built-in model.

What it does:

1. Fetches University-at-Buffalo-SEDS/SEDS-FlightForge (private) at the pinned
   commit (`PIN` below, or `GS26_FLIGHTFORGE_REF`) over SSH with the
   machine's own SSH setup (key, agent, ~/.ssh/config): no credential is in
   this repository or this script. The checkout lives outside the repository
   (`~/.cache/gs26-flightforge`), or `GS26_FLIGHTFORGE_CHECKOUT_DIR` names an
   existing checkout, used as it is.
2. Builds `flightforge` for the station: with `--remote HOST` on HOST through
   FlightForge's own `build.py --remote` (Ubuntu 24.04 glibc, which the
   station's Debian container runs), for the Pi on an x86-64 computer with
   `build.py pi`, else natively.
3. Installs the program, every motor folder, and each print file and CEA table
   the motors name into the station's local data folder (`data/flightforge`,
   mounted at `/app/data/flightforge` in Docker), and nowhere else.

CEA tables and motor files are private. They are copied only from the private
checkout into the local data folder, which git and the Docker build ignore;
they never go into this repository, an image or anything public.
"""
from __future__ import annotations

import json
import os
import platform
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Callable, Optional

REPO_URL = "git@github.com:University-at-Buffalo-SEDS/SEDS-FlightForge.git"
# FlightForge dev with the station API and the computed CEA table.
PIN = "66a9a823ab8893c0202641d7aca8c3339139d5e7"
REPO_ENV = "GS26_FLIGHTFORGE_REPO"
REF_ENV = "GS26_FLIGHTFORGE_REF"
CHECKOUT_ENV = "GS26_FLIGHTFORGE_CHECKOUT_DIR"
INSTALL_DIR_ENV = "GS26_FLIGHTFORGE_INSTALL_DIR"
SWITCH_ENV = "GS26_FLIGHTFORGE"  # "off": skip
PI_TARGET = "aarch64-unknown-linux-gnu"
MANIFEST = "INSTALLED.json"
# Where a motor's bare CEA table name is looked for in the checkout.
CEA_DIRS = ("data/cea-private", "data/cea", "original/cache/cea")


class Skip(Exception):
    """FlightForge is not installed this time; the message says why and what to do."""


def default_cache() -> Path:
    base = os.environ.get("XDG_CACHE_HOME") or str(Path.home() / ".cache")
    return Path(base) / "gs26-flightforge" / "SEDS-FlightForge"


def _git_env() -> dict:
    env = dict(os.environ)
    env["GIT_TERMINAL_PROMPT"] = "0"
    # Never wait for a password prompt in a build; the machine's key or agent decides.
    env.setdefault("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=20")
    return env


def _run(cmd: list, cwd: Optional[Path] = None, env: Optional[dict] = None) -> subprocess.CompletedProcess:
    return subprocess.run([str(c) for c in cmd], cwd=cwd, env=env, capture_output=True, text=True)


def fetch(checkout: Path, url: str, ref: str, say: Callable[[str], None] = print) -> str:
    """The checkout at `ref`; returns its commit. Raises Skip when it cannot be fetched."""
    env = _git_env()
    if not (checkout / ".git").exists():
        checkout.parent.mkdir(parents=True, exist_ok=True)
        say(f"FlightForge: fetching the private repository ({url}) at {ref}")
        r = _run(["git", "clone", "--filter=blob:none", "--no-checkout", url, checkout], env=env)
        if r.returncode != 0:
            shutil.rmtree(checkout, ignore_errors=True)
            raise Skip(_fetch_hint(url, r.stderr))
    else:
        r = _run(["git", "-C", checkout, "remote", "set-url", "origin", url], env=env)
    r = _run(["git", "-C", checkout, "fetch", "--filter=blob:none", "origin", ref], env=env)
    if r.returncode != 0 and _run(["git", "-C", checkout, "cat-file", "-e", f"{ref}^{{commit}}"]).returncode != 0:
        raise Skip(_fetch_hint(url, r.stderr))
    target = ref if r.returncode != 0 else "FETCH_HEAD"
    r = _run(["git", "-C", checkout, "checkout", "--force", "--detach", target], env=env)
    if r.returncode != 0:
        raise Skip(f"FlightForge: checking out {ref} failed: {r.stderr.strip()[-300:]}")
    return _run(["git", "-C", checkout, "rev-parse", "HEAD"]).stdout.strip()


def _fetch_hint(url: str, stderr: str) -> str:
    last = (stderr or "").strip().splitlines()[-1:] or [""]
    return (
        "FlightForge was not installed: the private repository could not be fetched "
        f"({last[0][:200]}). The station uses its built-in model. This machine needs SSH read "
        f"access to {url} (a read-only deploy key or a team member's key, see docs/motor-provider.md); "
        f"another URL can be given in {REPO_ENV}, an existing checkout in {CHECKOUT_ENV}."
    )


def build_program(checkout: Path, pi: bool, remote: Optional[str], say: Callable[[str], None] = print) -> Path:
    """Builds flightforge for the station and returns the program file."""
    on_arm = platform.system() == "Linux" and platform.machine() in ("aarch64", "arm64")
    args: list
    if remote:
        # FlightForge refuses a password in the host; ssh asks for it instead.
        host = re.sub(r"^([^@:]*):[^@]*@", r"\1@", remote)
        args = ["--remote", host]
        out = "target/release" if on_arm else f"target/{PI_TARGET}/release"
    elif pi and not on_arm:
        args = ["pi"]
        out = f"target/{PI_TARGET}/release"
    else:
        args = []
        out = "target/release"
    say(f"FlightForge: building ./build.py {' '.join(args) or '(release)'}")
    r = subprocess.run([sys.executable, "build.py", *args], cwd=checkout)
    program = checkout / out / "flightforge"
    if r.returncode != 0 or not program.is_file():
        raise Skip(f"FlightForge was not installed: its build failed (exit {r.returncode}); see the output above. "
                   "The station uses its built-in model.")
    return program


def _inside(path: Path, root: Path) -> bool:
    try:
        path.resolve().relative_to(root.resolve())
        return True
    except ValueError:
        return False


def _motor_options(motor_json: Path) -> list[dict]:
    spec = json.loads(motor_json.read_text(encoding="utf-8"))
    sets = [spec.get("options") or {}]
    grains = spec.get("grains")
    if isinstance(grains, dict):
        sets += [g for g in grains.values() if isinstance(g, dict)]
    return [s for s in sets if isinstance(s, dict)]


def find_cea(checkout: Path, motor_dir: Path, surface: str) -> Optional[Path]:
    """The CEA table a motor names: its path from the motor folder, else by name in the checkout."""
    if "/" in surface or "\\" in surface:
        candidate = motor_dir / surface
        if candidate.is_file() and _inside(candidate, checkout):
            return candidate
    name = Path(surface).name
    for folder in CEA_DIRS:
        candidate = checkout / folder / name
        if candidate.is_file():
            return candidate
    return None


def plan(checkout: Path) -> tuple[list[Path], dict[Path, Path], list[str]]:
    """Motor folders, files to copy (source -> path under the data folder) and problems."""
    motors_root = checkout / "motors"
    motors = sorted(p for p in motors_root.iterdir() if (p / "motor.json").is_file()) if motors_root.is_dir() else []
    files: dict[Path, Path] = {}
    problems: list[str] = []
    for motor in motors:
        try:
            option_sets = _motor_options(motor / "motor.json")
        except (OSError, ValueError) as e:
            problems.append(f"{motor.name}: motor.json unreadable ({e.__class__.__name__})")
            continue
        for options in option_sets:
            surface = options.get("surface")
            if isinstance(surface, str) and surface:
                found = find_cea(checkout, motor, surface)
                if found is None:
                    problems.append(f"{motor.name}: CEA table {Path(surface).name} not in the checkout")
                else:
                    files[found] = Path("cea") / found.name
            printed = options.get("print-file")
            if isinstance(printed, str) and printed:
                source = motor / printed
                if not _inside(source, checkout):
                    problems.append(f"{motor.name}: print file outside the checkout, not copied")
                elif not source.is_file():
                    problems.append(f"{motor.name}: print file {Path(printed).name} not in the checkout")
                else:
                    # The motor reaches it by the same relative path from DIR/motors/NAME.
                    files[source] = source.resolve().relative_to(checkout.resolve())
    return motors, files, problems


def install_data(checkout: Path, program: Optional[Path], data_dir: Path, commit: str,
                 target: str, say: Callable[[str], None] = print) -> list[str]:
    """Copies the program, the motors and the files they name into data_dir."""
    motors, files, problems = plan(checkout)
    data_dir.mkdir(parents=True, exist_ok=True)
    if program is not None:
        staged = data_dir / "flightforge.new"
        shutil.copyfile(program, staged)
        staged.chmod(0o755)
        os.replace(staged, data_dir / "flightforge")
    (data_dir / "motors").mkdir(exist_ok=True)
    for motor in motors:
        dest = data_dir / "motors" / motor.name
        staged = dest.with_name(dest.name + ".new")
        shutil.rmtree(staged, ignore_errors=True)
        shutil.copytree(motor, staged)
        shutil.rmtree(dest, ignore_errors=True)
        os.replace(staged, dest)
    for source, rel in sorted(files.items(), key=lambda kv: str(kv[1])):
        dest = data_dir / rel
        if not _inside(dest, data_dir):
            continue
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, dest)
    (data_dir / MANIFEST).write_text(json.dumps({
        "commit": commit, "target": target, "installed_at": int(time.time()),
        "motors": [m.name for m in motors], "files": sorted(str(r) for r in files.values()),
    }, indent=1) + "\n", encoding="utf-8")
    say(f"FlightForge {commit[:12]} installed in {data_dir} ({len(motors)} motors, {len(files)} data files)")
    for problem in problems:
        say(f"FlightForge: {problem}; the station lists that motor with its problem.")
    return problems


def install(repo_root: Path, pi: bool = False, remote: Optional[str] = None,
            say: Callable[[str], None] = print) -> bool:
    """The whole step. Never raises for a missing repository, key or build: returns False with the reason."""
    if os.environ.get(SWITCH_ENV, "").strip().lower() in {"off", "0", "false", "no"}:
        say(f"FlightForge: skipped ({SWITCH_ENV}={os.environ[SWITCH_ENV]}).")
        return False
    data_dir = Path(os.environ.get(INSTALL_DIR_ENV) or repo_root / "data" / "flightforge")
    given = os.environ.get(CHECKOUT_ENV)
    try:
        if given:
            checkout = Path(given).expanduser()
            if not (checkout / "build.py").is_file():
                raise Skip(f"FlightForge was not installed: {CHECKOUT_ENV} is not a FlightForge checkout.")
            commit = _run(["git", "-C", checkout, "rev-parse", "HEAD"]).stdout.strip() or "unknown"
        else:
            checkout = default_cache()
            commit = fetch(checkout, os.environ.get(REPO_ENV) or REPO_URL,
                           os.environ.get(REF_ENV) or PIN, say)
        target = PI_TARGET if (pi or remote) else platform.machine()
        previous = {}
        try:
            previous = json.loads((data_dir / MANIFEST).read_text(encoding="utf-8"))
        except (OSError, ValueError):
            pass
        program = None
        if not (previous.get("commit") == commit and previous.get("target") == target
                and (data_dir / "flightforge").is_file()):
            program = build_program(checkout, pi, remote, say)
        else:
            say(f"FlightForge {commit[:12]} for {target} is already installed; refreshing its data.")
        install_data(checkout, program, data_dir, commit, target, say)
        return True
    except Skip as why:
        say(str(why))
    except PermissionError as e:
        say(f"FlightForge was not installed: no permission to write {e.filename} "
            f"(the data folder may belong to root after Docker created it: sudo chown -R $USER {data_dir}).")
    except OSError as e:
        say(f"FlightForge was not installed: {e}. The station uses its built-in model.")
    return False
