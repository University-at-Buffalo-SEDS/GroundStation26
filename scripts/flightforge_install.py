"""Fetch, build and install the private FlightForge program for this station.

`build.py` calls `run()` beside a station build, as the "FlightForge" section of
its progress view (docs/motor-provider.md, "Installing FlightForge"): the fetch
starts at once, the build runs at a lower priority than the station's (nice,
ionice, half the cores; see `priority_command` and `REMOTE_LOW_PRIORITY`) and
the install waits for the station's own install. `./build.py flightforge` runs
it alone. It is
optional: when the private repository cannot be fetched or built, the build
says why and goes on, and the station uses its built-in model.

What it does:

1. Fetches University-at-Buffalo-SEDS/SEDS-FlightForge (private) at the pinned
   commit (`PIN` below, or `GS26_FLIGHTFORGE_REF`) over SSH with the
   machine's own SSH setup (key, agent, ~/.ssh/config): no credential is in
   this repository or this script. The checkout lives outside the repository
   (`~/.cache/gs26-flightforge`), or `GS26_FLIGHTFORGE_CHECKOUT_DIR` names an
   existing checkout, used as it is. A clone of FlightForge already on the
   machine (`local_clones`) comes first: the program is built from a detached
   `git worktree` of it (`~/.cache/gs26-flightforge/worktree`, no copy of its
   objects); the clone fetches the pin with its own remote and settings (its
   core.sshCommand, e.g. a deploy key) only when it lacks it, and nothing is
   fetched or checked out when the worktree is at the pin already. The clone's
   branches and working tree are never touched. Without a clone, the pin is
   fetched into the installer's own cache (`~/.cache/gs26-flightforge/
   SEDS-FlightForge`), which a later build from a worktree removes.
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
import shlex
import shutil
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Optional

REPO_URL = "git@github.com:University-at-Buffalo-SEDS/SEDS-FlightForge.git"
# FlightForge dev: station API 1 (minor 1) and the computed CEA table.
PIN = "0535db05797d8888def49ff7d1d2d368e16a0fe9"
REPO_ENV = "GS26_FLIGHTFORGE_REPO"
REF_ENV = "GS26_FLIGHTFORGE_REF"
CHECKOUT_ENV = "GS26_FLIGHTFORGE_CHECKOUT_DIR"
INSTALL_DIR_ENV = "GS26_FLIGHTFORGE_INSTALL_DIR"
SWITCH_ENV = "GS26_FLIGHTFORGE"  # "off": skip; "required": the build fails when it is not installed
PI_TARGET = "aarch64-unknown-linux-gnu"
MANIFEST = "INSTALLED.json"
# The last attempt's result, installed or not (state, reason, commit, time): no private data.
STATUS = "INSTALL_STATUS.json"
CLONE_NAME = "SEDS-FlightForge"
# The origin of a clone that may give the pinned commit.
CLONE_ORIGIN = re.compile(r"[/:]University-at-Buffalo-SEDS/SEDS-FlightForge(?:\.git)?/?$", re.IGNORECASE)
# Where a motor's bare CEA table name is looked for in the checkout.
CEA_DIRS = ("data/cea-private", "data/cea", "original/cache/cea")
# The station image's base (Dockerfile: debian:stable-slim, trixie) has glibc 2.41.
CONTAINER_GLIBC = (2, 41)
# A commit (7-40 hex digits) or a plain ref name; never an option.
SAFE_REF = re.compile(r"^(?:[0-9a-f]{7,40}|[A-Za-z0-9][A-Za-z0-9._/-]{0,199})$")

# Beside the station build, FlightForge's build gets less of the machine than the station's.
NICE = 10
# Docker's default is 1024: a busy station build container gets about four times the CPU.
CPU_SHARES = 256

# Put in front of FlightForge's remote build command (`ssh HOST COMMAND`, from its
# build.py --remote) and run by bash on HOST. The command and its `docker run` client
# run under nice and, where there is one, ionice's idle class. The compiler runs in
# the container, which dockerd starts outside that process tree, so `docker run`
# itself gets --cpu-shares and, unless the command gives one, CARGO_BUILD_JOBS of
# half of HOST's cores (at least 2). Every other docker command is unchanged.
REMOTE_LOW_PRIORITY = rf"""
docker() {{
  if [ "$1" = run ]; then
    shift
    ff_jobs=$(( $(nproc 2>/dev/null || echo 4) / 2 ))
    [ "$ff_jobs" -ge 2 ] || ff_jobs=2
    for ff_word in "$@"; do case $ff_word in CARGO_BUILD_JOBS=*) ff_jobs= ;; esac; done
    command docker run --cpu-shares={CPU_SHARES} ${{ff_jobs:+-e}} ${{ff_jobs:+CARGO_BUILD_JOBS=$ff_jobs}} "$@"
  else
    command docker "$@"
  fi
}}
export -f docker
ff_io=
if command -v ionice >/dev/null 2>&1; then ff_io="ionice -c3"; fi
exec nice -n {NICE} $ff_io """


class Skip(Exception):
    """FlightForge is not installed this time; the message says why and what to do.

    `short` is the reason in a few words, for the build's progress view; `fix` what to do, in a line."""

    def __init__(self, message: str, short: str = "", fix: str = ""):
        super().__init__(message)
        self.short = short or _short_reason(message)
        self.fix = fix


def _short_reason(message: str) -> str:
    text = message.removeprefix("FlightForge was not installed: ").removeprefix("FlightForge: ")
    return text.split(". ")[0].rstrip(".")[:120]


# Steps of the build's progress view (station_view.flightforge_steps).
FETCH, BUILD, CHECK, INSTALL = "fetch", "build", "check", "install"
INSTALLED, CURRENT, SKIPPED, FAILED = "installed", "current", "skipped", "failed"

# What to do, in one line, after each kind of failure (shown at the end of the build).
FIX_ACCESS = ("give this machine read access to University-at-Buffalo-SEDS/SEDS-FlightForge: `ssh -T git@github.com` "
              "must greet you without a prompt (add its key on GitHub or a deploy key; `ssh-add` a key with a "
              f"passphrase), or keep a clone at ~/Documents/Git/{CLONE_NAME} that can `git fetch`")
FIX_RUN_ALONE = ("run `./build.py flightforge` (with the same --remote HOST) and read the FlightForge output; "
                 "`ls ~/.cache/groundstation26/builds/runs/*/flightforge.log` keeps the last runs")
FIX_PERMISSION = "sudo chown -R $USER data/flightforge, then `./build.py flightforge`"
FIX_SWITCH = f"unset {SWITCH_ENV} (or drop no_flightforge) and run `./build.py flightforge`"

@dataclass
class Outcome:
    """What the step did, in words without private data: a commit and counts at most."""
    state: str
    text: str
    commit: str = ""
    fix: str = ""

    @property
    def installed(self) -> bool:
        return self.state in (INSTALLED, CURRENT)


def build_kind(pi: bool, remote: Optional[str]) -> str:
    """Where the program is built: "remote", "pi" (cross build here) or "native"."""
    if remote:
        return "remote"
    return "pi" if pi and not _on_arm() else "native"


def _no_step(_key: str) -> None:
    pass


def default_cache() -> Path:
    """The installer's own full checkout, used only when no local clone gives the commit."""
    base = os.environ.get("XDG_CACHE_HOME") or str(Path.home() / ".cache")
    return Path(base) / "gs26-flightforge" / "SEDS-FlightForge"


def worktree_dir() -> Path:
    """The detached `git worktree` of a local clone that the program is built from."""
    return default_cache().parent / "worktree"


def _git_out(repo: Path, *args: str) -> str:
    r = _run(["git", "-C", repo, *args])
    return r.stdout.strip() if r.returncode == 0 else ""


def _at(repo: Path, sha: str) -> bool:
    """Whether the checkout is at this full commit with no tracked file changed."""
    return (bool(re.fullmatch(r"[0-9a-f]{40}", sha)) and _git_out(repo, "rev-parse", "HEAD") == sha
            and _run(["git", "-C", repo, "status", "--porcelain", "--untracked-files=no"]).stdout.strip() == "")


def _git_env(repo: Optional[Path] = None) -> dict:
    """git's environment: the user's ssh (core.sshCommand, ~/.ssh/config, agent), never a prompt."""
    env = dict(os.environ)
    env["GIT_TERMINAL_PROMPT"] = "0"
    if "GIT_SSH_COMMAND" not in env:
        where = ["-C", repo] if repo is not None else []
        configured = _run(["git", *where, "config", "--get", "core.sshCommand"]).stdout.strip()
        # Never wait for a password prompt in a build; the machine's key or agent decides.
        env["GIT_SSH_COMMAND"] = f"{configured or 'ssh'} -o BatchMode=yes -o ConnectTimeout=20"
    return env


def _run(cmd: list, cwd: Optional[Path] = None, env: Optional[dict] = None) -> subprocess.CompletedProcess:
    return subprocess.run([str(c) for c in cmd], cwd=cwd, env=env, capture_output=True, text=True)


def build_jobs() -> int:
    """CARGO_BUILD_JOBS for a build beside the station's: half of this computer's cores, at least 2."""
    return max(2, (os.cpu_count() or 4) // 2)


def priority_command(command: list) -> list:
    """`command` under nice and, where there is one, ionice's idle class."""
    prefix = []
    if shutil.which("nice"):
        prefix += ["nice", "-n", str(NICE)]
    if shutil.which("ionice"):
        prefix += ["ionice", "-c3"]
    return [*prefix, *command]


def low_priority_ssh_args(args: list) -> list:
    """ssh's arguments with the remote command of `ssh [OPTIONS] -- HOST COMMAND` run at low priority.

    That is the form FlightForge's build.py --remote uses; any other call is left as it is."""
    args = list(args)
    if "--" in args and len(args) == args.index("--") + 3:
        args[-1] = "bash -c " + shlex.quote(REMOTE_LOW_PRIORITY + args[-1])
    return args


def exec_ssh(argv: list) -> None:
    """The `ssh` build.py puts first on FlightForge's PATH: REAL LOW COUNT OPTION... ARG...

    Adds the remote build's OPTIONs (its shared login) and, when LOW is 1, the low priority."""
    real, low, count = argv[0], argv[1] == "1", int(argv[2])
    options, args = argv[3:3 + count], argv[3 + count:]
    os.execv(real, [real, *options, *(low_priority_ssh_args(args) if low else args)])


def check_source(url: str, ref: str) -> None:
    """Refuses a URL or ref that git could read as an option, and a ref that is no plain name."""
    if not url or url.startswith("-") or any(c in url for c in "\n\r\0"):
        raise Skip(f"FlightForge was not installed: {REPO_ENV} is not a repository URL.",
                   f"{REPO_ENV} is not a repository URL")
    if ref.startswith("-") or ".." in ref or ref.endswith((".lock", "/")) or not SAFE_REF.fullmatch(ref):
        raise Skip(f"FlightForge was not installed: {REF_ENV} must be a commit (hex) or a plain ref name.",
                   f"{REF_ENV} is no commit or plain ref name")


def fetch(checkout: Path, url: str, ref: str, say: Callable[[str], None] = print) -> str:
    """The checkout at `ref`; returns its commit. Raises Skip when it cannot be fetched."""
    check_source(url, ref)
    if (checkout / ".git").exists() and _at(checkout, ref):
        say(f"FlightForge: {ref[:12]} is already checked out in {checkout}; nothing fetched")
        return ref
    env = _git_env()
    if not (checkout / ".git").exists():
        checkout.parent.mkdir(parents=True, exist_ok=True)
        say(f"FlightForge: fetching the private repository ({url}) at {ref}")
        r = _run(["git", "clone", "--filter=blob:none", "--no-checkout", "--", url, checkout], env=env)
        if r.returncode != 0:
            shutil.rmtree(checkout, ignore_errors=True)
            raise _fetch_hint(url, r.stderr)
    else:
        _run(["git", "-C", checkout, "remote", "set-url", "--", "origin", url], env=env)
    r = _run(["git", "-C", checkout, "fetch", "--filter=blob:none", "--", "origin", ref], env=env)
    if r.returncode != 0 and _run(["git", "-C", checkout, "cat-file", "-e", f"{ref}^{{commit}}"]).returncode != 0:
        raise _fetch_hint(url, r.stderr)
    target = ref if r.returncode != 0 else "FETCH_HEAD"
    commit = _run(["git", "-C", checkout, "rev-parse", "--verify", "--end-of-options", f"{target}^{{commit}}"])
    if commit.returncode != 0:
        raise Skip(f"FlightForge: {ref} is not a commit of the repository.", "the commit is not in the repository")
    sha = commit.stdout.strip()
    r = _run(["git", "-C", checkout, "checkout", "--force", "--detach", sha, "--"], env=env)
    if r.returncode != 0:
        raise Skip(f"FlightForge: checking out {ref} failed: {r.stderr.strip()[-300:]}", "checking out the commit failed")
    return sha


def _fetch_hint(url: str, stderr: str) -> Skip:
    last = (stderr or "").strip().splitlines()[-1:] or [""]
    return Skip(
        "FlightForge was not installed: the private repository could not be fetched "
        f"({last[0][:200]}). The station uses its built-in model. This machine needs SSH read "
        f"access to {url} (a read-only deploy key or a team member's key, see docs/motor-provider.md); "
        f"another URL can be given in {REPO_ENV}, an existing checkout in {CHECKOUT_ENV}.",
        "the private repository could not be fetched (no SSH access?)", FIX_ACCESS)


def local_clones(repo_root: Path) -> list[Path]:
    """Clones of FlightForge that may already be on this machine: beside the station checkout,
    ~/Documents/Git/SEDS-FlightForge and ~/SEDS-FlightForge (the cache itself excluded)."""
    found: list[Path] = []
    for place in (Path(repo_root).resolve().parent / CLONE_NAME, Path.home() / "Documents" / "Git" / CLONE_NAME,
                  Path.home() / CLONE_NAME):
        try:
            if not (place / ".git").exists():
                continue
            real = place.resolve()
        except OSError:
            continue
        if real not in (default_cache().resolve(), worktree_dir().resolve()) and real not in found:
            found.append(real)
    return found


def _common_dir(repo: Path) -> Optional[Path]:
    found = _git_out(repo, "rev-parse", "--path-format=absolute", "--git-common-dir")
    return Path(found).resolve() if found else None


def _our_worktree(worktree: Path, clone: Path) -> bool:
    """Whether `worktree` is a worktree of `clone` (and not some other checkout)."""
    if not (worktree / ".git").is_file():
        return False
    mine = _common_dir(worktree)
    return mine is not None and mine == _common_dir(clone)


def worktree_from_clone(clone: Path, url: str, ref: str, say: Callable[[str], None] = print) -> tuple[Path, str]:
    """A detached worktree of a local FlightForge clone at `ref` (worktree_dir()); returns it and the commit.

    The clone shares its objects, so nothing is copied. Nothing is fetched when the clone has the
    full commit already, and nothing is checked out when the worktree is at it. Otherwise the clone
    fetches `ref` from its own origin with its own settings (its core.sshCommand, e.g. a deploy key;
    an https credential helper) and normal negotiation; that changes only its FETCH_HEAD and objects.
    The clone's branches and working tree are never touched. Raises Skip when it cannot give the commit."""
    check_source(url, ref)
    origin = _run(["git", "-C", clone, "remote", "get-url", "origin"])
    if origin.returncode != 0 or not CLONE_ORIGIN.search(origin.stdout.strip()):
        raise Skip(f"FlightForge: {clone} is no clone of {CLONE_NAME}.", "no FlightForge clone")
    worktree = worktree_dir()
    ours = _our_worktree(worktree, clone)
    if ours and _at(worktree, ref):
        say(f"FlightForge: {ref[:12]} is already checked out in {worktree} (a worktree of {clone}); nothing fetched")
        return worktree, ref
    target = ref
    present = _run(["git", "-C", clone, "cat-file", "-e", f"{ref}^{{commit}}"]).returncode == 0
    if not (present and re.fullmatch(r"[0-9a-f]{40}", ref)):
        say(f"FlightForge: fetching {ref} into the local clone {clone} with its own remote")
        r = _run(["git", "-C", clone, "fetch", "--no-tags", "--", "origin", ref], env=_git_env(clone))
        if r.returncode != 0:
            last = (r.stderr or "").strip().splitlines()[-1:] or [""]
            raise Skip(f"FlightForge: the local clone {clone} could not fetch {ref} ({last[0][:200]}).",
                       "the local clone could not fetch it", FIX_ACCESS)
        target = "FETCH_HEAD"
    found = _run(["git", "-C", clone, "rev-parse", "--verify", "--end-of-options", f"{target}^{{commit}}"])
    if found.returncode != 0:
        raise Skip(f"FlightForge: {ref} is not a commit of the local clone {clone}.", "the commit is not in the clone")
    sha = found.stdout.strip()
    env = _git_env(clone)
    if not ours:
        if worktree.is_symlink() or worktree.is_file():
            worktree.unlink()
        elif worktree.exists():
            shutil.rmtree(worktree)  # the installer's own folder: a broken or foreign worktree
        worktree.parent.mkdir(parents=True, exist_ok=True)
        _run(["git", "-C", clone, "worktree", "prune"], env=env)
        r = _run(["git", "-C", clone, "worktree", "add", "--detach", "--force", "--", worktree, sha], env=env)
    elif not _at(worktree, sha):
        r = _run(["git", "-C", worktree, "checkout", "--force", "--detach", sha, "--"], env=env)
    else:
        r = subprocess.CompletedProcess([], 0, "", "")
    if r.returncode != 0:
        raise Skip(f"FlightForge: checking out {sha[:12]} from {clone} failed: {r.stderr.strip()[-300:]}",
                   "checking out the commit from the local clone failed")
    say(f"FlightForge: commit {sha[:12]} checked out in {worktree}, a worktree of {clone}")
    return worktree, sha


def fetch_any(repo_root: Path, url: str, ref: str, say: Callable[[str], None] = print) -> tuple[Path, str]:
    """The checkout to build and its commit: a worktree of a local clone (its own credentials, no
    copy), else the installer's own cache fetched from `url`. The cache's failure is raised."""
    for clone in local_clones(repo_root):
        try:
            return worktree_from_clone(clone, url, ref, say)
        except Skip as why:
            say(str(why))
    return default_cache(), fetch(default_cache(), url, ref, say)


def prune_old_cache(checkout: Path, say: Callable[[str], None] = print) -> None:
    """After a build from a clone's worktree: removes the installer's old full cache, only that folder."""
    old = default_cache()
    if checkout == old or not (old / ".git").is_dir() or old.is_symlink():
        return
    if old.name != CLONE_NAME or old.parent.name != "gs26-flightforge":
        return
    shutil.rmtree(old, ignore_errors=True)
    say(f"FlightForge: removed the old full cache {old}; the worktree of the local clone replaces it.")


def _on_arm() -> bool:
    return platform.system() == "Linux" and platform.machine() in ("aarch64", "arm64")


def build_plan(checkout: Path, pi: bool, remote: Optional[str], target_dir: Path) -> tuple[list, Path]:
    """FlightForge's build.py arguments and the program it makes under target_dir."""
    if remote:
        # FlightForge refuses a password in the host; ssh asks for it instead.
        host = re.sub(r"^([^@:]*):[^@]*@", r"\1@", remote)
        if host.startswith("-"):
            raise Skip("FlightForge was not installed: the --remote host is not a host name.",
                       "the --remote host is not a host name")
        return ["--remote", host], target_dir / ("release" if _on_arm() else f"{PI_TARGET}/release") / "flightforge"
    if pi and not _on_arm():
        return ["pi"], target_dir / PI_TARGET / "release" / "flightforge"
    return [], target_dir / "release" / "flightforge"


def built_commit_matches(program: Path, commit: str) -> bool:
    """Whether the program names this commit (FlightForge embeds its 12-character commit)."""
    try:
        data = program.read_bytes()
    except OSError:
        return False
    return commit[:12].encode() in data


def build_program(checkout: Path, pi: bool, remote: Optional[str], commit: str,
                  say: Callable[[str], None] = print, step: Callable[[str], None] = _no_step,
                  env: Optional[dict] = None, low_priority: bool = False) -> Path:
    """Builds flightforge for the station into a target folder of its own and returns the program.

    `env` is the build's environment (build.py lets ssh reuse the remote build's login).
    `low_priority`: beside the station build, under nice/ionice and, built here, with
    CARGO_BUILD_JOBS of half the cores unless it is set (a remote build gets HOST's
    half through REMOTE_LOW_PRIORITY)."""
    target_dir = checkout.parent / "target"
    args, program = build_plan(checkout, pi, remote, target_dir)
    step(BUILD)
    env = dict(os.environ if env is None else env)
    # Our own target folder: a shared CARGO_TARGET_DIR or an old checkout/target
    # binary can never be taken for this build.
    env["CARGO_TARGET_DIR"] = str(target_dir)
    command = [sys.executable, "build.py", *args]
    if low_priority:
        command = priority_command(command)
        if not remote and not env.get("CARGO_BUILD_JOBS", "").strip():
            env["CARGO_BUILD_JOBS"] = str(build_jobs())
    say(f"FlightForge: building ./build.py {' '.join(args) or '(release)'}"
        + (f" at low priority (nice {NICE})" if low_priority else ""))
    r = subprocess.run(command, cwd=checkout, env=env)
    if r.returncode != 0 or not program.is_file():
        raise Skip(f"FlightForge was not installed: its build failed (exit {r.returncode}); see the output above. "
                   "The station uses its built-in model.", f"its build failed (exit {r.returncode})", FIX_RUN_ALONE)
    # Only a program built from this very commit is installed and recorded.
    step(CHECK)
    if not built_commit_matches(program, commit):
        raise Skip(f"FlightForge was not installed: the built program does not name commit {commit[:12]}.",
                   f"the built program does not name commit {commit[:12]}", FIX_RUN_ALONE)
    return program


def check_container_glibc(docker: bool, pi: bool, remote: Optional[str]) -> None:
    """A Docker station runs FlightForge in debian:stable-slim; a native build must not need a newer glibc."""
    if not docker or remote or pi:
        return  # --remote and pi builds use Ubuntu 24.04's glibc 2.39
    name, version = platform.libc_ver()
    try:
        have = tuple(int(x) for x in version.split(".")[:2])
    except ValueError:
        return
    if name == "glibc" and have > CONTAINER_GLIBC:
        raise Skip(
            f"FlightForge was not installed: built here it would need glibc {version}, newer than the station "
            f"container's {CONTAINER_GLIBC[0]}.{CONTAINER_GLIBC[1]}. Build on an older system, or run the station "
            "without Docker. The station uses its built-in model.",
            f"built here it would need glibc {version}, newer than the station container's")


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


def read_manifest(data_dir: Path) -> dict:
    """The last install's record; anything but a JSON object counts as none."""
    try:
        value = json.loads((data_dir / MANIFEST).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return value if isinstance(value, dict) else {}


def _prune(data_dir: Path, previous: dict, motors: list, files: dict, say: Callable[[str], None]) -> None:
    """Removes what the last install recorded and this one no longer ships, only inside data_dir."""
    keep_motors = {m.name for m in motors}
    keep_files = {str(r) for r in files.values()}
    old_motors = previous.get("motors") if isinstance(previous.get("motors"), list) else []
    old_files = previous.get("files") if isinstance(previous.get("files"), list) else []
    for name in old_motors:
        if isinstance(name, str) and name not in keep_motors and name and "/" not in name and name not in (".", ".."):
            path = data_dir / "motors" / name
            if path.is_dir() and not path.is_symlink() and _inside(path, data_dir / "motors"):
                shutil.rmtree(path)
                say(f"FlightForge: removed motor {name}, no longer shipped.")
    for rel in old_files:
        if isinstance(rel, str) and rel not in keep_files and not Path(rel).is_absolute():
            path = data_dir / rel
            if path.is_file() and not path.is_symlink() and _inside(path, data_dir):
                path.unlink()


def install_data(checkout: Path, program: Optional[Path], data_dir: Path, commit: str,
                 target: str, say: Callable[[str], None] = print, counts: Optional[dict] = None) -> list[str]:
    """Copies the program, the motors and the files they name into data_dir.

    `counts`, when given, receives how many motors and data files were installed."""
    motors, files, problems = plan(checkout)
    data_dir.mkdir(parents=True, exist_ok=True)
    _prune(data_dir, read_manifest(data_dir), motors, files, say)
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
    if counts is not None:
        counts.update(motors=len(motors), files=len(files), problems=len(problems))
    say(f"FlightForge {commit[:12]} installed in {data_dir} ({len(motors)} motors, {len(files)} data files)")
    for problem in problems:
        say(f"FlightForge: {problem}; the station lists that motor with its problem.")
    return problems


def install(repo_root: Path, pi: bool = False, remote: Optional[str] = None,
            say: Callable[[str], None] = print, docker: bool = False) -> bool:
    """The whole step. Never raises for a missing repository, key or build: returns False with the reason."""
    return run(repo_root, pi=pi, remote=remote, say=say, docker=docker).installed


def _counted(counts: dict) -> str:
    text = f"{counts.get('motors', 0)} motors, {counts.get('files', 0)} data files"
    problems = counts.get("problems", 0)
    return text + (f", {problems} problem{'s' * (problems != 1)} (see log)" if problems else "")


def run(repo_root: Path, pi: bool = False, remote: Optional[str] = None, say: Callable[[str], None] = print,
        docker: bool = False, step: Callable[[str], None] = _no_step, env: Optional[dict] = None,
        low_priority: bool = False, before_install: Callable[[], None] = lambda: None) -> Outcome:
    """The whole step, reporting each step to `step`. Never raises for a missing repository, key or build.

    `before_install` returns once the install may write the data folder (build.py: once the
    station's own install is done); `low_priority` goes to build_program."""
    data_dir = Path(os.environ.get(INSTALL_DIR_ENV) or repo_root / "data" / "flightforge")
    if switched_off():
        # Asked for: no status written (an earlier install's record stays true).
        say(f"FlightForge: skipped ({SWITCH_ENV}={os.environ[SWITCH_ENV]}).")
        return Outcome(SKIPPED, f"skipped: {SWITCH_ENV}={os.environ[SWITCH_ENV].strip()}", fix=FIX_SWITCH)
    return write_status(data_dir, _attempt(repo_root, data_dir, pi, remote, say, docker, step, env, low_priority,
                                           before_install))


def switched_off() -> bool:
    return os.environ.get(SWITCH_ENV, "").strip().lower() in {"off", "0", "false", "no"}


def required() -> bool:
    """GS26_FLIGHTFORGE=required: the build fails when FlightForge is not installed."""
    return os.environ.get(SWITCH_ENV, "").strip().lower() == "required"


def write_status(data_dir: Path, outcome: Outcome) -> Outcome:
    """Records the outcome in data_dir/INSTALL_STATUS.json, for a later check; never raises."""
    try:
        data_dir.mkdir(parents=True, exist_ok=True)
        staged = data_dir / (STATUS + ".new")
        staged.write_text(json.dumps({
            "state": outcome.state, "installed": outcome.installed, "reason": outcome.text,
            "commit": outcome.commit, "fix": outcome.fix, "time": int(time.time()),
            "time_text": time.strftime("%Y-%m-%d %H:%M:%S %z"),
        }, indent=1) + "\n", encoding="utf-8")
        os.replace(staged, data_dir / STATUS)
    except OSError:
        pass
    return outcome


def not_installed_block(outcome: Optional[Outcome], log: Optional[Path] = None, color: bool = False) -> str:
    """The lines printed at the very end of a build when FlightForge is not installed; "" when it is."""
    if outcome is not None and outcome.installed:
        return ""
    if outcome is None:
        outcome = Outcome(FAILED, "not installed: it ended without a result", fix=FIX_RUN_ALONE)
    reason = outcome.text.removeprefix("not installed: ")
    lines = [f"FlightForge NOT installed: {reason}.",
             f"  Fix: {outcome.fix or FIX_RUN_ALONE}.",
             "  The station uses its built-in model until FlightForge is installed."]
    if log is not None:
        lines.append(f"  Log: {log}")
    if outcome.state == SKIPPED:
        return lines[0]  # asked for (no_flightforge, GS26_FLIGHTFORGE=off): one line
    if color:
        lines = [f"\033[1;31m{lines[0]}\033[0m", *lines[1:]]
    return "\n".join(lines)


def _attempt(repo_root: Path, data_dir: Path, pi: bool, remote: Optional[str], say: Callable[[str], None],
             docker: bool, step: Callable[[str], None], env: Optional[dict], low_priority: bool,
             before_install: Callable[[], None]) -> Outcome:
    given = os.environ.get(CHECKOUT_ENV)
    commit = ""
    try:
        check_container_glibc(docker, pi, remote)
        step(FETCH)
        if given:
            checkout = Path(given).expanduser()
            if not (checkout / "build.py").is_file():
                raise Skip(f"FlightForge was not installed: {CHECKOUT_ENV} is not a FlightForge checkout.",
                           f"{CHECKOUT_ENV} is not a FlightForge checkout")
            commit = _run(["git", "-C", checkout, "rev-parse", "HEAD"]).stdout.strip() or "unknown"
        else:
            checkout, commit = fetch_any(repo_root, os.environ.get(REPO_ENV) or REPO_URL,
                                         os.environ.get(REF_ENV) or PIN, say)
        target = PI_TARGET if (pi or remote) else platform.machine()
        previous = read_manifest(data_dir)
        program = None
        installed = data_dir / "flightforge"
        current = (previous.get("commit") == commit and previous.get("target") == target
                   and installed.is_file() and built_commit_matches(installed, commit))
        if not current:
            program = build_program(checkout, pi, remote, commit, say, step, env, low_priority=low_priority)
        else:
            say(f"FlightForge {commit[:12]} for {target} is already installed; refreshing its data.")
        step(INSTALL)
        before_install()
        counts: dict = {}
        install_data(checkout, program, data_dir, commit, target, say, counts)
        if not given:
            prune_old_cache(checkout, say)
        if current:
            return Outcome(CURRENT, f"up to date (commit {commit[:12]}), data refreshed ({_counted(counts)})", commit)
        return Outcome(INSTALLED, f"installed commit {commit[:12]} ({_counted(counts)})", commit)
    except Skip as why:
        say(str(why))
        reason, fix = why.short, why.fix
    except PermissionError as e:
        say(f"FlightForge was not installed: no permission to write {e.filename} "
            f"(the data folder may belong to root after Docker created it: sudo chown -R $USER {data_dir}).")
        reason, fix = "no permission to write its data folder", FIX_PERMISSION
    except (OSError, ValueError, TypeError, AttributeError) as e:
        say(f"FlightForge was not installed: {e}. The station uses its built-in model.")
        reason, fix = str(e)[:100] or e.__class__.__name__, FIX_RUN_ALONE
    return Outcome(FAILED, f"not installed: {reason}", commit, fix or FIX_RUN_ALONE)
