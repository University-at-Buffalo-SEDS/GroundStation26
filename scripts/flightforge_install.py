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

1. Fetches University-at-Buffalo-SEDS/SEDS-FlightForge (private) at its newest
   release of the major version this station supports (`FLIGHTFORGE_MAJOR`,
   read from the backend's station API version: the newest `v1.x.y` tag in
   semver order, pre-releases only with `GS26_FLIGHTFORGE_PRERELEASE=1`;
   `resolve_release`), or at `GS26_FLIGHTFORGE_REF` (a tag, commit or branch,
   for testing), over SSH with the machine's own SSH setup (key, agent,
   ~/.ssh/config): no credential is in this repository or this script. With
   no such release, or when the tags cannot be listed, it stops with one plain
   reason and an installed FlightForge stays as it is; it never takes a branch
   instead. The checkout lives outside the repository
   (`~/.cache/gs26-flightforge`), or `GS26_FLIGHTFORGE_CHECKOUT_DIR` names an
   existing checkout, used as it is. A clone of FlightForge already on the
   machine (`local_clones`) comes first: the program is built from a detached
   `git worktree` of it (`~/.cache/gs26-flightforge/worktree`, no copy of its
   objects); the clone fetches the release with its own remote and settings
   (its core.sshCommand, e.g. a deploy key) only when it lacks it, and nothing
   is fetched or checked out when the worktree is at it already. The clone's
   branches and working tree are never touched. Without a clone, the release
   is fetched into the installer's own cache (`~/.cache/gs26-flightforge/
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

import hashlib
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
# The backend's station API version: the FlightForge major version this station supports, declared there once.
BACKEND_API_SOURCE = Path(__file__).resolve().parents[1] / "backend" / "src" / "motor_provider" / "flightforge.rs"
REPO_ENV = "GS26_FLIGHTFORGE_REPO"
REF_ENV = "GS26_FLIGHTFORGE_REF"  # a tag, commit or branch instead of the newest release (testing)
PRERELEASE_ENV = "GS26_FLIGHTFORGE_PRERELEASE"  # 1: a vX.Y.Z-rc.N tag counts as a release too
# A release tag: vMAJOR.MINOR.PATCH with an optional -PRERELEASE (semver 2.0, no build metadata).
RELEASE_TAG = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$")
CHECKOUT_ENV = "GS26_FLIGHTFORGE_CHECKOUT_DIR"
INSTALL_DIR_ENV = "GS26_FLIGHTFORGE_INSTALL_DIR"
SWITCH_ENV = "GS26_FLIGHTFORGE"  # "off": skip; "required": the build fails when it is not installed
PI_TARGET = "aarch64-unknown-linux-gnu"
MANIFEST = "INSTALLED.json"
# The last attempt's result, installed or not (state, reason, commit, time): no private data.
STATUS = "INSTALL_STATUS.json"
CLONE_NAME = "SEDS-FlightForge"
# The origin of a clone that may give the release.
CLONE_ORIGIN = re.compile(r"[/:]University-at-Buffalo-SEDS/SEDS-FlightForge(?:\.git)?/?$", re.IGNORECASE)
# Where a motor's bare CEA table name is looked for in the checkout.
CEA_DIRS = ("data/cea-private", "data/cea", "original/cache/cea")
# The station image's base (Dockerfile: debian:stable-slim, trixie) has glibc 2.41.
CONTAINER_GLIBC = (2, 41)
# A commit (7-40 hex digits) or a plain ref name; never an option.
SAFE_REF = re.compile(r"^(?:[0-9a-f]{7,40}|[A-Za-z0-9][A-Za-z0-9._/-]{0,199})$")


def declared_major(source: Path = BACKEND_API_SOURCE) -> int:
    """The FlightForge major version this station supports: the backend's `API_VERSION`, the station API
    major it speaks and refuses any other of. 0 when it cannot be read (then nothing is installed)."""
    try:
        text = source.read_text(encoding="utf-8")
    except OSError:
        return 0
    found = re.search(r"^pub const API_VERSION: u64 = ([1-9][0-9]*);$", text, re.M)
    return int(found.group(1)) if found else 0


FLIGHTFORGE_MAJOR = declared_major()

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

    `short` is the reason in a few words, for the build's progress view; `fix` what to do, in a line;
    `detail` the build's first error line, for the view and the end of the build only (never recorded)."""

    def __init__(self, message: str, short: str = "", fix: str = "", detail: str = ""):
        super().__init__(message)
        self.short = short or _short_reason(message)
        self.fix = fix
        self.detail = detail


def _short_reason(message: str) -> str:
    text = message.removeprefix("FlightForge was not installed: ").removeprefix("FlightForge: ")
    return text.split(". ")[0].rstrip(".")[:120]


# Steps of the build's progress view (station_view.flightforge_steps): the same keys and rows as the
# station's own remote builds. TOOLCHAIN, SYNC and COPY are remote builds only; WAIT is the time the
# install waits for the station's own install (build.py), VERIFY runs the installed program.
FETCH, TOOLCHAIN, SYNC, COMPILE, COPY = "source", "toolchain", "sync", "compile", "copy"
CHECK, WAIT, INSTALL, VERIFY = "check", "wait", "install", "verify"
BUILD = COMPILE

# FlightForge's remote build (scripts/remote_build.py) names its compiler image on HOST after its
# Dockerfile, and prints this line (on stderr) only when it has to make the image.
REMOTE_IMAGE_PREFIX = "flightforge-builder:"
PREPARING_MARK = "Preparing the compiler on the remote computer"
# cargo's first lines in the container: the compiler is ready and the build itself runs.
CARGO_LINE = re.compile(r"^\s*(Updating|Locking|Downloading|Downloaded|Compiling|Fresh|Finished|Blocking)\b"
                        r"|^\s*(warning|error)(\[\w+\])?:")
# A FlightForge whose build prints progress lines (FFSTEP and cargo's JSON) when this is set.
PROGRESS_ENV = "FLIGHTFORGE_PROGRESS"
STEP_MARK = "FFSTEP "
PREPARING_NOTE = "preparing compiler (once), some minutes"
# The first line of the build's output worth naming when it fails (as buildview.model.ERROR).
ERROR_LINE = re.compile(r"^\s*(error(\[\w+\])?:|fatal:|Error:|\S+: error:|thread '.*' panicked|ssh: )"
                        r"|^error on the remote computer:|No space left on device|Permission denied")
NO_MARKERS_NOTE = ("this FlightForge prints no progress (an older version): sources, compile and copy "
                   "show as one step")
INSTALLED, CURRENT, SKIPPED, FAILED = "installed", "current", "skipped", "failed"
# Not updated, and an earlier install stays in use (it failed before the install step).
KEPT = "kept"

# What to do, in one line, after each kind of failure (shown at the end of the build).
FIX_ACCESS = ("give this machine read access to University-at-Buffalo-SEDS/SEDS-FlightForge: `ssh -T git@github.com` "
              "must greet you without a prompt (add its key on GitHub or a deploy key; `ssh-add` a key with a "
              f"passphrase), or keep a clone at ~/Documents/Git/{CLONE_NAME} that can `git fetch`")
FIX_RUN_ALONE = ("run `./build.py flightforge` (with the same --remote HOST) and read the FlightForge output; "
                 "`ls ~/.cache/groundstation26/builds/runs/*/flightforge.log` keeps the last runs")
FIX_NO_RELEASE = (f"publish a FlightForge release: a v{FLIGHTFORGE_MAJOR}.x.y tag on University-at-Buffalo-SEDS/"
                  f"SEDS-FlightForge, or test another one with {REF_ENV}=<tag, commit or branch>")
FIX_PERMISSION = "sudo chown -R $USER data/flightforge, then `./build.py flightforge`"
FIX_SWITCH = f"unset {SWITCH_ENV} (or drop no_flightforge) and run `./build.py flightforge`"

@dataclass
class Outcome:
    """What the step did, in words without private data: a commit and counts at most."""
    state: str
    text: str
    commit: str = ""
    fix: str = ""
    # The build's first error line: shown by the view and the not-installed block, never recorded.
    detail: str = ""
    # The release tag installed ("" for a commit or branch asked for in REF_ENV, or a given checkout).
    tag: str = ""
    # KEPT: the earlier install that stays in use, "TAG (COMMIT)" or "COMMIT".
    kept: str = ""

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


def _same_commit(ref: str, sha: str, fetched: str) -> None:
    """A release's commit (`ref`, 40 hex) fetched by its tag (`fetched`) must be the one the tag named."""
    if fetched != ref and re.fullmatch(r"[0-9a-f]{40}", ref) and sha != ref:
        raise Skip(f"FlightForge was not installed: {fetched} gave commit {sha[:12]}, but it named {ref[:12]} "
                   "a moment before.", f"{fetched.removeprefix('refs/tags/')} changed while it was fetched",
                   FIX_RUN_ALONE)


def fetch(checkout: Path, url: str, ref: str, say: Callable[[str], None] = print, fetch_ref: str = "") -> str:
    """The checkout at `ref`; returns its commit. Raises Skip when it cannot be fetched.

    `fetch_ref` (a release's `refs/tags/TAG`) is what is fetched when `ref` (its commit) is not here yet."""
    check_source(url, ref)
    fetched = fetch_ref or ref
    check_source(url, fetched)
    if (checkout / ".git").exists() and _at(checkout, ref):
        say(f"FlightForge: {ref[:12]} is already checked out in {checkout}; nothing fetched")
        return ref
    env = _git_env()
    if not (checkout / ".git").exists():
        checkout.parent.mkdir(parents=True, exist_ok=True)
        say(f"FlightForge: fetching the private repository ({url}) at {fetched}")
        r = _run(["git", "clone", "--filter=blob:none", "--no-checkout", "--", url, checkout], env=env)
        if r.returncode != 0:
            shutil.rmtree(checkout, ignore_errors=True)
            raise _fetch_hint(url, r.stderr)
    else:
        _run(["git", "-C", checkout, "remote", "set-url", "--", "origin", url], env=env)
    r = _run(["git", "-C", checkout, "fetch", "--filter=blob:none", "--", "origin", fetched], env=env)
    if r.returncode != 0 and _run(["git", "-C", checkout, "cat-file", "-e", f"{ref}^{{commit}}"]).returncode != 0:
        raise _fetch_hint(url, r.stderr)
    target = ref if r.returncode != 0 else "FETCH_HEAD"
    commit = _run(["git", "-C", checkout, "rev-parse", "--verify", "--end-of-options", f"{target}^{{commit}}"])
    if commit.returncode != 0:
        raise Skip(f"FlightForge: {ref} is not a commit of the repository.", "the commit is not in the repository")
    sha = commit.stdout.strip()
    _same_commit(ref, sha, fetched)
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


def worktree_from_clone(clone: Path, url: str, ref: str, say: Callable[[str], None] = print,
                        fetch_ref: str = "") -> tuple[Path, str]:
    """A detached worktree of a local FlightForge clone at `ref` (worktree_dir()); returns it and the commit.

    The clone shares its objects, so nothing is copied. Nothing is fetched when the clone has the
    full commit already, and nothing is checked out when the worktree is at it. Otherwise the clone
    fetches `ref` from its own origin with its own settings (its core.sshCommand, e.g. a deploy key;
    an https credential helper) and normal negotiation; that changes only its FETCH_HEAD and objects.
    The clone's branches and working tree are never touched. Raises Skip when it cannot give the commit.
    `fetch_ref` (a release's `refs/tags/TAG`) is what is fetched when the clone lacks `ref` (its commit)."""
    check_source(url, ref)
    fetched = fetch_ref or ref
    check_source(url, fetched)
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
        say(f"FlightForge: fetching {fetched} into the local clone {clone} with its own remote")
        r = _run(["git", "-C", clone, "fetch", "--no-tags", "--", "origin", fetched], env=_git_env(clone))
        if r.returncode != 0:
            last = (r.stderr or "").strip().splitlines()[-1:] or [""]
            raise Skip(f"FlightForge: the local clone {clone} could not fetch {fetched} ({last[0][:200]}).",
                       "the local clone could not fetch it", FIX_ACCESS)
        target = "FETCH_HEAD"
    found = _run(["git", "-C", clone, "rev-parse", "--verify", "--end-of-options", f"{target}^{{commit}}"])
    if found.returncode != 0:
        raise Skip(f"FlightForge: {ref} is not a commit of the local clone {clone}.", "the commit is not in the clone")
    sha = found.stdout.strip()
    _same_commit(ref, sha, fetched)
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


def fetch_any(repo_root: Path, url: str, ref: str, say: Callable[[str], None] = print,
              fetch_ref: str = "") -> tuple[Path, str]:
    """The checkout to build and its commit: a worktree of a local clone (its own credentials, no
    copy), else the installer's own cache fetched from `url`. The cache's failure is raised."""
    for clone in local_clones(repo_root):
        try:
            return worktree_from_clone(clone, url, ref, say, fetch_ref)
        except Skip as why:
            say(str(why))
    return default_cache(), fetch(default_cache(), url, ref, say, fetch_ref)


def release_key(tag: str, major: int, prerelease: bool = False) -> Optional[tuple]:
    """A release tag's place in semver order (larger is newer); None for any other tag, a tag of
    another major, or a pre-release unless `prerelease`. Numbers compare as numbers (v1.10.0 is newer
    than v1.9.0), a release is newer than its pre-releases, and pre-release parts compare by semver's
    rules (numeric parts as numbers and before text parts, a longer list after its prefix)."""
    found = RELEASE_TAG.fullmatch(tag)
    if not found or int(found.group(1)) != major:
        return None
    pre = found.group(4)
    if pre is not None and not prerelease:
        return None
    parts = tuple((0, int(p), "") if p.isdigit() else (1, 0, p) for p in pre.split(".")) if pre else ()
    return int(found.group(2)), int(found.group(3)), pre is None, parts


def newest_release(tags, major: int, prerelease: bool = False) -> Optional[str]:
    """The newest release tag of `major` among `tags` (release_key), None when there is none."""
    keyed = [(release_key(t, major, prerelease), t) for t in tags]
    keyed = [(k, t) for k, t in keyed if k is not None]
    return max(keyed)[1] if keyed else None


def parse_tag_list(text: str) -> dict[str, str]:
    """`git ls-remote --tags` lines: tag name -> the commit it names (an annotated tag's `^{}` line wins)."""
    tags: dict[str, str] = {}
    for line in text.splitlines():
        sha, _, ref = line.strip().replace("\t", " ").partition(" ")
        ref = ref.strip()
        if not ref.startswith("refs/tags/") or not re.fullmatch(r"[0-9a-f]{40}", sha):
            continue
        name = ref[len("refs/tags/"):]
        if name.endswith("^{}"):
            tags[name[:-3]] = sha
        else:
            tags.setdefault(name, sha)
    return tags


def prerelease_wanted() -> bool:
    return os.environ.get(PRERELEASE_ENV, "").strip().lower() in {"1", "true", "yes"}


def _no_release(where: str, major: int, prerelease: bool) -> Skip:
    kinds = "release or pre-release" if prerelease else "release"
    return Skip(f"FlightForge was not installed: {where} has no FlightForge {major} {kinds} (no v{major}.x.y tag). "
                "No branch is installed instead.",
                f"no FlightForge {major} release (no v{major}.x.y tag)", FIX_NO_RELEASE)


def list_release_tags(repo_root: Path, url: str, major: int,
                      say: Callable[[str], None] = print) -> dict[str, str]:
    """The repository's v`major`.* tags (tag -> commit), asked with `git ls-remote`: through each local
    clone's own origin and settings first, then `url` with the machine's SSH setup. Raises Skip
    (one plain reason) when none of them answers."""
    check_source(url, "HEAD")
    pattern = f"refs/tags/v{major}.*"
    for clone in local_clones(repo_root):
        origin = _run(["git", "-C", clone, "remote", "get-url", "origin"])
        if origin.returncode != 0 or not CLONE_ORIGIN.search(origin.stdout.strip()):
            continue
        r = _run(["git", "-C", clone, "ls-remote", "--tags", "--", "origin", pattern], env=_git_env(clone))
        if r.returncode == 0:
            say(f"FlightForge: listed the release tags through the local clone {clone}")
            return parse_tag_list(r.stdout)
        last = ((r.stderr or "").strip().splitlines()[-1:] or [""])[0][:200]
        say(f"FlightForge: the local clone {clone} could not list the release tags ({last}).")
    r = _run(["git", "ls-remote", "--tags", "--", url, pattern], env=_git_env())
    if r.returncode != 0:
        last = ((r.stderr or "").strip().splitlines()[-1:] or [""])[0][:200]
        raise Skip(f"FlightForge was not installed: its release tags could not be fetched ({last}). The station "
                   f"uses its built-in model. This machine needs SSH read access to {url} (see "
                   "docs/motor-provider.md); no branch is installed instead.",
                   "its release tags could not be fetched (no SSH access?)", FIX_ACCESS)
    return parse_tag_list(r.stdout)


def resolve_release(repo_root: Path, url: str, say: Callable[[str], None] = print,
                    major: Optional[int] = None) -> tuple[str, str]:
    """What to install: (ref, tag). Without REF_ENV the newest v`major`.x.y release (its commit and
    tag); with it that tag, commit or branch (the tag is "" unless it is a release tag). Raises Skip
    with one plain reason when there is no such release or the tags cannot be listed: never a branch."""
    major = FLIGHTFORGE_MAJOR if major is None else major
    override = os.environ.get(REF_ENV, "").strip()
    if override:
        check_source(url, override)
        say(f"FlightForge: {override} asked for in {REF_ENV} (not the newest release)")
        return override, override if RELEASE_TAG.fullmatch(override) else ""
    if major < 1:
        raise Skip(f"FlightForge was not installed: the station's FlightForge major version (API_VERSION in "
                   f"{BACKEND_API_SOURCE.name}) could not be read.", "the supported FlightForge version is unknown",
                   FIX_RUN_ALONE)
    prerelease = prerelease_wanted()
    tags = list_release_tags(repo_root, url, major, say)
    tag = newest_release(tags, major, prerelease)
    if tag is None:
        raise _no_release("the FlightForge repository", major, prerelease)
    say(f"FlightForge: newest {major}.x release {tag} (commit {tags[tag][:12]})")
    return tags[tag], tag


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


def remote_image(checkout: Path) -> Optional[str]:
    """The compiler image FlightForge's `build.py --remote` uses on HOST; None when it is not known.

    Its name is the Dockerfile's hash (scripts/remote_build.py); the checkout's file is read, never
    run, so that a FlightForge that names it otherwise only means "not known"."""
    try:
        text = (checkout / "scripts" / "remote_build.py").read_text(encoding="utf-8")
    except OSError:
        return None
    found = re.search(r'^DOCKERFILE = f"""(.*?)"""$', text, re.S | re.M)
    version = re.search(r'^RUST_VERSION = "([0-9.]+)"$', text, re.M)
    target = re.search(r'^TARGET = "([\w-]+)"$', text, re.M)
    if not (found and version and target) or "hashlib.sha256(dockerfile.encode()).hexdigest()[:16]" not in text:
        return None
    body = found.group(1)
    if re.search(r"\{(?!RUST_VERSION\}|TARGET\})[^{}]*\}", body):
        return None  # more than the two known values: not known
    # The f-string as Python reads it: {NAME} filled in, a doubled backslash one backslash.
    dockerfile = (body.replace("{RUST_VERSION}", version.group(1)).replace("{TARGET}", target.group(1))
                  .replace("\\\\", "\\"))
    return REMOTE_IMAGE_PREFIX + hashlib.sha256(dockerfile.encode()).hexdigest()[:16]


def remote_image_ready(host: str, image: str, env: Optional[dict] = None, timeout: float = 30) -> Optional[bool]:
    """Whether HOST already has the compiler image; None when that could not be found out.

    One short `ssh HOST docker image inspect` over the build's shared login (`env`), never a prompt."""
    env = dict(os.environ if env is None else env)
    ssh = shutil.which("ssh", path=env.get("PATH"))
    if not ssh or not re.fullmatch(r"[\w.-]+:[0-9a-f]{16}", image) or host.startswith("-"):
        return None
    probe = (f"docker image inspect --format . {shlex.quote(image)} >/dev/null 2>&1 "
             "&& echo GS26-IMAGE-PRESENT || echo GS26-IMAGE-MISSING")
    try:
        # No `--` before HOST: the low priority wrapper (exec_ssh) leaves this call as it is.
        r = subprocess.run([ssh, "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host, probe],
                           env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout)
    except (OSError, subprocess.TimeoutExpired):
        return None
    words = r.stdout.split()
    if "GS26-IMAGE-PRESENT" in words:
        return True
    if "GS26-IMAGE-MISSING" in words:
        return False
    return None


def prints_progress(checkout: Path) -> bool:
    """Whether this FlightForge's build prints progress lines (FFSTEP) when PROGRESS_ENV is 1."""
    for name in ("scripts/remote_build.py", "build.py"):
        try:
            if "FFSTEP" in (checkout / name).read_text(encoding="utf-8"):
                return True
        except OSError:
            continue
    return False


def _step_with_note(step: Callable[..., None], key: str, note: Optional[str] = None) -> None:
    try:
        step(key, note)
    except TypeError:  # a step function that takes the key only
        step(key)


def _emit(event: str, **fields) -> None:
    from buildview import events  # build.py's progress view; nothing without one
    events.emit(event, **fields)


class BuildProgress:
    """FlightForge's build output, followed line by line into the progress view's steps.

    With a FlightForge that prints progress (`markers`): its FFSTEP lines start Sync source, Container/
    toolchain (the compiler image, once), Compile and Copy back, with sizes and copy progress, and
    cargo's JSON messages give the crate count (buildview.tools.CargoProgress, as for the backend).
    Without: Preparing compiler from FlightForge's own line about it, else Compile from cargo's first
    line; sources and copy are part of Compile, and its note says so. `ready` is what
    remote_image_ready found for a remote build (True: the compiler is there)."""

    def __init__(self, step: Callable[..., None], remote: bool, markers: bool, ready: Optional[bool] = None):
        from buildview import tools
        self.step, self.remote, self.markers = step, remote, markers
        self.cargo = tools.CargoProgress("flightforge", show=self._show)
        self.current = ""
        self.first_error = ""
        if not remote:
            self._go(COMPILE)
            return
        self._go(TOOLCHAIN, "compiler image ready" if ready else PREPARING_NOTE if ready is False else
                 "checks the compiler on the remote computer")
        if ready and not markers:
            self._go(COMPILE, NO_MARKERS_NOTE)

    @staticmethod
    def _show(line: str) -> None:
        print(line, flush=True)

    def close(self) -> None:
        """Sends a held crate count now: none may arrive later, in another step."""
        self.cargo.flush()

    def _go(self, key: str, note: Optional[str] = None) -> None:
        if key != self.current or note:
            self.cargo.flush()
            self.current = key
            _step_with_note(self.step, key, note)

    def line(self, text: str) -> None:
        text = text.rstrip("\r\n")
        if text.startswith(STEP_MARK):
            self._marker(text[len(STEP_MARK):])
            return
        if text.lstrip().startswith("{") and self.markers:
            self.cargo.stdout(text)  # cargo's JSON (and its "packages" line)
            return
        if PREPARING_MARK in text:
            self._show(text)
            if not self.markers:
                self._go(TOOLCHAIN, PREPARING_NOTE)
            return
        if not self.markers and self.current in ("", TOOLCHAIN) and CARGO_LINE.search(text):
            self._go(COMPILE, NO_MARKERS_NOTE)
        if not self.first_error and ERROR_LINE.search(text):
            self.first_error = text.strip()[:200]
        self.cargo.stderr(text)  # shown; "Compiling" lines name the running crate

    def _marker(self, text: str) -> None:
        try:
            event = json.loads(text)
        except ValueError:
            return
        if not isinstance(event, dict):
            return
        key = {"sync": SYNC, "toolchain": TOOLCHAIN, "compile": COMPILE, "copy": COPY}.get(event.get("step"))
        if key:
            note = event.get("note") if isinstance(event.get("note"), str) else None
            self._go(key, note and note[:120])
        copy = event.get("copy")
        if isinstance(copy, dict) and isinstance(copy.get("done"), int):
            total = copy.get("total") if isinstance(copy.get("total"), int) else None
            _emit("copy", done=copy["done"], total=total, ended=True if copy.get("ended") else None)


def _run_following(command: list, cwd: Path, env: dict, follow: Callable[[str], None]) -> int:
    """Runs `command` with its output (both streams, in order) read line by line by `follow`."""
    process = subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT)
    try:
        for raw in process.stdout:
            follow(raw.decode("utf-8", "replace"))
    finally:
        process.stdout.close()
    return process.wait()


def build_program(checkout: Path, pi: bool, remote: Optional[str], commit: str,
                  say: Callable[[str], None] = print, step: Callable[[str], None] = _no_step,
                  env: Optional[dict] = None, low_priority: bool = False) -> Path:
    """Builds flightforge for the station into a target folder of its own and returns the program.

    `env` is the build's environment (build.py lets ssh reuse the remote build's login).
    `low_priority`: beside the station build, under nice/ionice and, built here, with
    CARGO_BUILD_JOBS of half the cores unless it is set (a remote build gets HOST's
    half through REMOTE_LOW_PRIORITY). The steps follow the build's output (BuildProgress)."""
    target_dir = checkout.parent / "target"
    args, program = build_plan(checkout, pi, remote, target_dir)
    env = dict(os.environ if env is None else env)
    markers = prints_progress(checkout)
    if markers:
        env[PROGRESS_ENV] = "1"
    else:
        say(f"FlightForge: {NO_MARKERS_NOTE}.")
    ready = None
    if remote:
        image = remote_image(checkout)
        ready = remote_image_ready(args[1], image, env) if image else None
        say("FlightForge: " + {True: "the compiler image is ready on the remote computer",
                               False: "the remote computer makes the compiler image first (once, some minutes)",
                               None: "could not check the compiler image on the remote computer"}[ready])
    follow = BuildProgress(step, bool(remote), markers, ready)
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
    try:
        code = _run_following(command, checkout, env, follow.line)
    finally:
        follow.close()
    if code != 0 or not program.is_file():
        raise Skip(f"FlightForge was not installed: its build failed (exit {code}); see the output above. "
                   "The station uses its built-in model.", f"its build failed (exit {code})", FIX_RUN_ALONE,
                   detail=follow.first_error)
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
                 target: str, say: Callable[[str], None] = print, counts: Optional[dict] = None,
                 tag: str = "") -> list[str]:
    """Copies the program, the motors and the files they name into data_dir.

    `counts`, when given, receives how many motors and data files were installed; `tag` is the release
    tag installed (recorded with the commit; "" for a commit or branch asked for)."""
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
        "commit": commit, "tag": tag or None, "target": target, "installed_at": int(time.time()),
        "motors": [m.name for m in motors], "files": sorted(str(r) for r in files.values()),
    }, indent=1) + "\n", encoding="utf-8")
    if counts is not None:
        counts.update(motors=len(motors), files=len(files), problems=len(problems))
    say(f"FlightForge {named(tag, commit)} installed in {data_dir} ({len(motors)} motors, {len(files)} data files)")
    for problem in problems:
        say(f"FlightForge: {problem}; the station lists that motor with its problem.")
    return problems


def installed_parts(data_dir: Path, counts: dict) -> list[tuple[str, Path]]:
    """What the install put where, for the progress view's summary (names and sizes, never contents)."""
    parts = [("FlightForge program", data_dir / "flightforge")]
    if (data_dir / "motors").is_dir():
        parts.append((f"FlightForge motors ({counts.get('motors', 0)})", data_dir / "motors"))
    if (data_dir / "cea").is_dir():
        parts.append(("FlightForge CEA data", data_dir / "cea"))
    return [(what, path) for what, path in parts if path.exists()]


def _size(path: Path) -> int:
    files = [path] if path.is_file() else [p for p in path.rglob("*") if p.is_file()]
    return sum(p.stat().st_size for p in files)


def install_note(parts: list[tuple[str, Path]], data_dir: Path, repo_root: Path) -> str:
    """The Install row's note: what went in, its size and the folder (the summary gives each full path)."""
    from buildview import model
    short = {"FlightForge program": "program", "FlightForge CEA data": "CEA data"}
    what = " · ".join(f"{short.get(name, name.removeprefix('FlightForge '))} {model.size(_size(path))}"
                      for name, path in parts)
    try:
        where = data_dir.resolve().relative_to(repo_root.resolve())
    except ValueError:
        where = data_dir
    return f"{what} in {where}"


def _emit_installed(what: str, path: Path) -> None:
    from buildview import events
    events.installed(what, path)


# The station API request the backend sends first (backend/src/motor_provider/flightforge.rs).
DESCRIBE = {"api": "flightforge.station", "version": FLIGHTFORGE_MAJOR, "op": "describe"}
VERIFY_TIMEOUT_S = 20


def runs_here(target: str) -> bool:
    """Whether a program built for `target` runs on this computer."""
    machine = platform.machine()
    if target == PI_TARGET:
        return platform.system() == "Linux" and machine in ("aarch64", "arm64")
    return target == machine


def verify(data_dir: Path, commit: str, target: str, say: Callable[[str], None] = print) -> str:
    """Runs the installed program as the station does (describe) and checks it names the commit.

    Returns what it answered for the result line (", FlightForge V, station API N"), "" when it cannot
    run on this computer. Raises Skip when it does not answer as the station needs."""
    program = data_dir / "flightforge"
    if not built_commit_matches(program, commit):
        raise Skip(f"FlightForge was not installed: the installed program does not name commit {commit[:12]}.",
                   f"the installed program does not name commit {commit[:12]}", FIX_RUN_ALONE)
    if not runs_here(target):
        say(f"FlightForge: verified commit {commit[:12]}; the program is built for {target} and not run here.")
        _note("commit ok · built for the station, not run here")
        return ""
    try:
        r = subprocess.run([str(program), "station", "--data", str(data_dir)], input=json.dumps(DESCRIBE),
                           capture_output=True, text=True, timeout=VERIFY_TIMEOUT_S)
        answer = json.loads(r.stdout or "null")
    except (OSError, subprocess.TimeoutExpired, ValueError) as e:
        raise Skip(f"FlightForge was not installed: the installed program does not answer the station ({e}).",
                   "the installed program does not answer the station", FIX_RUN_ALONE) from None
    if not isinstance(answer, dict) or answer.get("api") != DESCRIBE["api"] or answer.get("ok") is not True:
        raise Skip("FlightForge was not installed: the installed program does not answer the station's describe.",
                   "the installed program does not answer the station", FIX_RUN_ALONE)
    major = str(answer.get("version", "")).split(".")[0]
    if major != str(DESCRIBE["version"]):
        raise Skip(f"FlightForge was not installed: it speaks station API {answer.get('version')}, this station "
                   f"needs {DESCRIBE['version']}.", f"it speaks station API {answer.get('version')}", FIX_RUN_ALONE)
    program_info = answer.get("program") if isinstance(answer.get("program"), dict) else {}
    version = str(program_info.get("version") or "unknown")[:40]
    api = f"{answer.get('version')}" + (f".{answer['minor']}" if isinstance(answer.get("minor"), int) else "")
    say(f"FlightForge: verified: FlightForge {version}, station API {api}, commit {commit[:12]}")
    _note(f"FlightForge {version} · API {api} · commit ok")
    return f" · FlightForge {version} · API {api}"


def _note(text: str) -> None:
    from buildview import events
    events.note(text)


def sync_motor_model(repo_root: Path, data_dir: Path, target: str, say: Callable[[str], None] = print) -> None:
    """The built-in model's motor values come from the motor file (docs/motor-data.md, "From the motor file"):
    tools/flight_profile/motor_spec.py asks the installed program for them. A program built for another machine
    cannot run here; the station checks with that tool itself."""
    if not runs_here(target):
        say("Motor model: FlightForge was built for another machine; on the station run "
            "python3 tools/flight_profile/motor_spec.py to check the built-in model against the motor file.")
        return
    tools = str(repo_root / "tools" / "flight_profile")
    if tools not in sys.path:
        sys.path.insert(0, tools)
    try:
        import motor_spec
    except ImportError as e:
        say(f"Motor model: not checked against the motor file ({e}).")
        return
    motor_spec.after_install(data_dir, say)


def install(repo_root: Path, pi: bool = False, remote: Optional[str] = None,
            say: Callable[[str], None] = print, docker: bool = False) -> bool:
    """The whole step. Never raises for a missing repository, key or build: returns False with the reason."""
    return run(repo_root, pi=pi, remote=remote, say=say, docker=docker).installed


def _counted(counts: dict) -> str:
    motors, files, problems = counts.get("motors", 0), counts.get("files", 0), counts.get("problems", 0)
    text = f"{motors} motor{'s' * (motors != 1)}, {files} data file{'s' * (files != 1)}"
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
            "commit": outcome.commit, "tag": outcome.tag or None, "kept": outcome.kept or None,
            "fix": outcome.fix, "time": int(time.time()),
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
    if outcome.state == KEPT:
        reason = outcome.text.removeprefix("not updated: ").removesuffix(f"; kept {outcome.kept}")
        head, after = f"FlightForge NOT updated: {reason}.", f"  The installed FlightForge {outcome.kept} stays in use."
    else:
        reason = outcome.text.removeprefix("not installed: ")
        head, after = (f"FlightForge NOT installed: {reason}.",
                       "  The station uses its built-in model until FlightForge is installed.")
    lines = [head, *([f"  First error: {outcome.detail}"] if outcome.detail else []),
             f"  Fix: {outcome.fix or FIX_RUN_ALONE}.", after]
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
    commit = tag = ""
    detail = ""
    installing = False
    try:
        check_container_glibc(docker, pi, remote)
        step(FETCH)
        if given:
            checkout = Path(given).expanduser()
            if not (checkout / "build.py").is_file():
                raise Skip(f"FlightForge was not installed: {CHECKOUT_ENV} is not a FlightForge checkout.",
                           f"{CHECKOUT_ENV} is not a FlightForge checkout")
            commit = _run(["git", "-C", checkout, "rev-parse", "HEAD"]).stdout.strip() or "unknown"
            tag = _run(["git", "-C", checkout, "describe", "--tags", "--exact-match", "HEAD"]).stdout.strip()
            tag = tag if RELEASE_TAG.fullmatch(tag) else ""
        else:
            url = os.environ.get(REPO_ENV) or REPO_URL
            ref, tag = resolve_release(repo_root, url, say)
            fetch_ref = f"refs/tags/{tag}" if tag and re.fullmatch(r"[0-9a-f]{40}", ref) else ""
            checkout, commit = fetch_any(repo_root, url, ref, say, fetch_ref)
        say(f"FlightForge: fetched {named(tag, commit)}")
        _emit("version", name="flightforge", value=f"{tag} {commit[:8]}" if tag else commit[:8])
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
        before_install()  # build.py shows the time it waits as the Wait for station build step
        step(INSTALL)
        counts: dict = {}
        installing = True
        install_data(checkout, program, data_dir, commit, target, say, counts, tag=tag)
        parts = installed_parts(data_dir, counts)
        for what, path in parts:
            _emit_installed(what, path)
        _note(install_note(parts, data_dir, repo_root))
        if not given:
            prune_old_cache(checkout, say)
        step(VERIFY)
        answered = verify(data_dir, commit, target, say)
        sync_motor_model(repo_root, data_dir, target, say)
        if current:
            return Outcome(CURRENT, f"up to date {named(tag, commit)}{answered} · data refreshed: {_counted(counts)}",
                           commit, tag=tag)
        return Outcome(INSTALLED, f"installed {named(tag, commit)}{answered} · {_counted(counts)}", commit, tag=tag)
    except Skip as why:
        say(str(why))
        reason, fix, detail = why.short, why.fix, why.detail
    except PermissionError as e:
        say(f"FlightForge was not installed: no permission to write {e.filename} "
            f"(the data folder may belong to root after Docker created it: sudo chown -R $USER {data_dir}).")
        reason, fix = "no permission to write its data folder", FIX_PERMISSION
    except (OSError, ValueError, TypeError, AttributeError) as e:
        say(f"FlightForge was not installed: {e}. The station uses its built-in model.")
        reason, fix = str(e)[:100] or e.__class__.__name__, FIX_RUN_ALONE
    kept = "" if installing else kept_install(data_dir)
    if kept:
        say(f"FlightForge: not updated; the installed FlightForge {kept} stays in use.")
        return Outcome(KEPT, f"not updated: {reason}; kept {kept}", commit, fix or FIX_RUN_ALONE, detail=detail,
                       tag=tag, kept=kept)
    return Outcome(FAILED, f"not installed: {reason}", commit, fix or FIX_RUN_ALONE, detail=detail, tag=tag)


def named(tag: str, commit: str) -> str:
    """A release as results name it: "v1.4.0 (0123456789ab)", or the commit alone without a tag."""
    return f"{tag} ({commit[:12]})" if tag else commit[:12]


def kept_install(data_dir: Path) -> str:
    """The earlier install that stays in use when this attempt fails before installing ("TAG (COMMIT)"),
    "" when there is none (no program, or no record of what it is)."""
    previous = read_manifest(data_dir)
    commit = previous.get("commit")
    if not (data_dir / "flightforge").is_file() or not isinstance(commit, str) or not commit:
        return ""
    tag = previous.get("tag") if isinstance(previous.get("tag"), str) else ""
    return named(tag if RELEASE_TAG.fullmatch(tag) else "", commit)
