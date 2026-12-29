"""Build the station on a faster remote host and copy the results back.

`build.py --remote HOST` sends the checkout (and the frontend checkout) to
HOST, compiles inside an Ubuntu 24.04 container there, and copies the finished
backend binary and web bundle back to where a local build would put them. The
release profile and every compiler flag are unchanged, so the binary is the
same as a local build; only the machine doing the work differs.

The container matches the Raspberry Pi station image (Ubuntu 24.04, glibc
2.39) and cross-compiles for aarch64 with Ubuntu's own arm64 libraries, so the
binary runs on the Pi whatever distribution the remote host uses. The remote
host needs SSH, rsync and Docker usable by the SSH user.

The copy on HOST matches the checkout: files that left the checkout are
deleted there too, so a build never finds an old file that a fresh clone would
not have. Build output (target/, dist/ and whatever git ignores) stays.

HOST is `user:password@host`, `user@host` or `host`. A password is handed to
ssh through SSH_ASKPASS from the environment, never on a command line. Prefer
an SSH key: the password stays in this process's environment while it runs.
"""
from __future__ import annotations

import atexit
import hashlib
import os
import platform
import re
import secrets
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
from pathlib import Path
from typing import Callable, Optional

from buildview import events, tools

ENV = "GS_REMOTE_BUILD"
PASSWORD_ENV = "GS_REMOTE_BUILD_PASSWORD"
# One id per build.py run, shared by its backend and frontend processes.
RUN_ID_ENV = "GS_REMOTE_BUILD_RUN"
# Set once the build's one login is made (connect()): every later ssh, in this process and every
# process it starts (the parallel builds, FlightForge's own build), reuses that connection or fails
# at once (BatchMode) instead of asking for a password in the middle of the build.
LOGGED_IN_ENV = "GS_REMOTE_BUILD_LOGGED_IN"
# Relative to the remote home directory, where ssh and rsync start; rsync no
# longer expands $HOME in remote paths. Docker needs it absolute.
REMOTE_ROOT = ".cache/gs-remote-build"
REMOTE_ROOT_ABS = "$HOME/" + REMOTE_ROOT
TARGET = "aarch64-unknown-linux-gnu"
IMAGE = "gs-station-builder"
# The Dioxus CLI the builder image installs, pinned like the app's CI
# (DIOXUS_CLI_VERSION in the frontend's scripts/ci/frontend.py). CLI-only
# patch releases leave the dioxus library crates (video_transcoder, the
# frontend) at 0.7.10. Not taken from the local dx, so every host builds alike.
DX_VERSION = "0.7.12"

DOCKERFILE = r"""
FROM ubuntu:24.04
ARG RUST_VERSION
ARG DX_VERSION
ARG WASM_BINDGEN_VERSION
ARG BINARYEN_VERSION
ARG ESBUILD_VERSION
ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/opt/rust/rustup \
    CARGO_HOME=/opt/rust/cargo \
    PATH=/opt/rust/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
RUN sed -i 's/^Types: deb$/Types: deb\nArchitectures: amd64/' /etc/apt/sources.list.d/ubuntu.sources \
 && printf 'Types: deb\nURIs: http://ports.ubuntu.com/ubuntu-ports\nSuites: noble noble-updates noble-security\nComponents: main universe\nArchitectures: arm64\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n' \
      > /etc/apt/sources.list.d/arm64.sources \
 && dpkg --add-architecture arm64 \
 && apt-get update \
 && apt-get install -y --no-install-recommends \
      build-essential gcc-aarch64-linux-gnu g++-aarch64-linux-gnu libc6-dev-arm64-cross \
      clang lld cmake nasm perl pkg-config python3 python3-venv curl ca-certificates git \
      libssl-dev libudev-dev:arm64 \
      gcc-i686-linux-gnu g++-i686-linux-gnu libc6-dev-i386-cross gcc-arm-none-eabi libnewlib-arm-none-eabi ninja-build binutils \
      gcc-arm-linux-gnueabihf libc6-dev-armhf-cross binutils-arm-linux-gnueabihf \
 && rm -rf /var/lib/apt/lists/*
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal \
      --default-toolchain "$RUST_VERSION" --target aarch64-unknown-linux-gnu --target wasm32-unknown-unknown \
      --target i686-unknown-linux-gnu --target armv7-unknown-linux-gnueabihf \
      --target thumbv7em-none-eabihf --target thumbv8m.main-none-eabihf
RUN curl -sSL "https://github.com/WebAssembly/binaryen/releases/download/version_${BINARYEN_VERSION}/binaryen-version_${BINARYEN_VERSION}-x86_64-linux.tar.gz" \
      | tar xz -C /opt \
 && ln -s "/opt/binaryen-version_${BINARYEN_VERSION}/bin/wasm-opt" /usr/local/bin/wasm-opt
RUN curl -sSL "https://registry.npmjs.org/@esbuild/linux-x64/-/linux-x64-${ESBUILD_VERSION}.tgz" \
      | tar xz -C /tmp \
 && install -m 0755 /tmp/package/bin/esbuild /usr/local/bin/esbuild \
 && rm -rf /tmp/package
RUN cargo install --locked dioxus-cli --version "$DX_VERSION" \
 && cargo install --locked wasm-bindgen-cli --version "$WASM_BINDGEN_VERSION" \
 && rm -rf /opt/rust/cargo/registry /opt/rust/cargo/git \
 && chmod -R a+rwX /opt/rust
"""

# Ubuntu's arm64 toolchain and libraries for the cross build. The linker and
# its flags come from the checkout's .cargo/config.toml, as on the Pi.
CROSS_ENV = {
    "CC_aarch64_unknown_linux_gnu": "aarch64-linux-gnu-gcc",
    "CXX_aarch64_unknown_linux_gnu": "aarch64-linux-gnu-g++",
    "AR_aarch64_unknown_linux_gnu": "aarch64-linux-gnu-ar",
    "PKG_CONFIG_ALLOW_CROSS": "1",
    "PKG_CONFIG_LIBDIR_aarch64_unknown_linux_gnu": "/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig",
}

# Settings that change what is built, passed through as given.
PASSTHROUGH_ENV = ("MAPLIBRE_GL_VERSION", "MAPLIBRE_GL_BASE_URL", "CARGO_NET_OFFLINE")


# Runs one remote command so that it never outlives the local build. The
# command gets its own process group; a watcher reads the ssh channel's stdin,
# which the local side holds open and never writes. Ctrl-C, a kill or a lost
# connection closes it, and the watcher then stops the whole group and removes
# the named container. Background jobs read /dev/null unless redirected, hence
# the saved descriptor 3.
GUARD = r"""
exec 3<&0
cmd=$1; name=$2
setsid bash -c "$cmd" </dev/null &
job=$!
(
  while IFS= read -r _ <&3; do :; done
  kill -TERM -- "-$job" 2>/dev/null
  if [ -n "$name" ]; then docker rm -f "$name" >/dev/null 2>&1; fi
  sleep 10
  kill -KILL -- "-$job" 2>/dev/null
) &
watch=$!
wait "$job"; rc=$?
kill "$watch" 2>/dev/null
exit "$rc"
"""

# Directories of build output. Nothing inside one is ever deleted on HOST.
OUTPUT_DIRS = ("target", "dist", "node_modules", ".git")

# Both run on HOST under the workspace's sync lock, with the workspace ($1) and
# this run's key ($2). `$1.sent` holds the file list of the last copy,
# `$1.mirrored` the key of the run that last removed old files.
#
# Answers "same" when this run already did so: the other build may be compiling
# there by now, and what appeared since then is its work.
MIRROR_LIST = r"""
root=$1; key=$2
if [ -L "$root" ] || [ ! -d "$root" ]; then echo "$root is not a plain directory" >&2; exit 3; fi
if [ "$(cat "$root.mirrored" 2>/dev/null)" = "$key" ]; then printf 'same\0'; exit 0; fi
printf 'list\0'
cat "$root.sent" 2>/dev/null
printf '\0'
cd -P -- "$root" && { find . -mindepth 1 -type d \( OUTPUT \) -prune -o ! -type d -print0 || true; }
"""

# Reads NUL-ended names to delete, an empty name, then the new file list. Every
# name is checked again here: inside the workspace, after resolving links, and
# in no output directory.
MIRROR_DELETE = r"""
root=$1; key=$2; complete=
if [ -L "$root" ]; then echo "$root is a link" >&2; exit 3; fi
top=$(cd -P -- "$root" && pwd -P) || exit 3
while IFS= read -r -d '' name; do
  if [ -z "$name" ]; then complete=1; break; fi
  case "/$name/" in *//*|*/./*|*/../*|OUTPUT) echo "refusing to delete $name" >&2; exit 3;; esac
  folder=.; case "$name" in */*) folder=${name%/*};; esac
  here=$(cd -P -- "$top/$folder" 2>/dev/null && pwd -P) || continue
  case "$here/" in "$top/"*) ;; *) echo "refusing to delete $name: outside the workspace" >&2; exit 3;; esac
  file=$here/${name##*/}
  if [ -d "$file" ] && [ ! -L "$file" ]; then continue; fi
  rm -f -- "$file" || exit 4
  while [ "$here" != "$top" ] && rmdir -- "$here" 2>/dev/null; do here=${here%/*}; done
done
if [ -z "$complete" ]; then echo "the list of old files was cut off" >&2; exit 4; fi
cat > "$root.sent.new" && mv -f -- "$root.sent.new" "$root.sent" && printf %s "$key" > "$root.mirrored"
"""
MIRROR_LIST = MIRROR_LIST.replace("OUTPUT", " -o ".join(f"-name {name}" for name in OUTPUT_DIRS))
MIRROR_DELETE = MIRROR_DELETE.replace("OUTPUT", "|".join(f"*/{name}/*" for name in OUTPUT_DIRS))


# OpenSSH's default LoginGraceTime: the server drops a login still at the
# password prompt after this long.
LOGIN_GRACE_S = 120
# Logins offered in all when the server closes one at the password prompt.
LOGIN_ATTEMPTS = 3


def connect_timeout_s() -> int:
    """Seconds to wait for the remote host to answer (GS_REMOTE_CONNECT_TIMEOUT, default 10)."""
    try:
        return max(1, int(os.environ.get("GS_REMOTE_CONNECT_TIMEOUT", "10")))
    except ValueError:
        return 10


# Password logins hand ssh a small askpass script. ssh runs it whenever it needs the password, which
# can be well after it started (and again for the shared connection or a new one), so the script
# lives as long as the Remote that made it. It sits alone in a private 0700 directory named after
# this process, and is removed on close(), at exit, and on SIGINT/SIGTERM/SIGHUP before that
# signal's own behaviour runs. Only SIGKILL can leave one behind; the next run removes it.
ASKPASS_PREFIX = "gs-askpass-"
_askpass_dirs: dict[str, int] = {}  # directory -> pid of the process that made it
_signals_hooked = False


def _remove_askpass_dir(directory: str) -> None:
    if _askpass_dirs.get(directory) == os.getpid():
        shutil.rmtree(directory, ignore_errors=True)
    _askpass_dirs.pop(directory, None)


def _remove_all_askpass() -> None:
    for directory in list(_askpass_dirs):
        _remove_askpass_dir(directory)


def _on_signal(previous: Callable | int | None) -> Callable:
    def handler(signum, frame):
        _remove_all_askpass()
        if callable(previous):
            return previous(signum, frame)
        signal.signal(signum, signal.SIG_DFL)
        os.kill(os.getpid(), signum)
    return handler


def _hook_signals() -> None:
    """Clean up on the usual stop signals, then do what the signal did before (exit, KeyboardInterrupt,
    the progress view's own handler). Ignored signals stay ignored. Only the main thread can do this."""
    global _signals_hooked
    if _signals_hooked:
        return
    if threading.current_thread() is not threading.main_thread():
        return
    _signals_hooked = True
    for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        previous = signal.getsignal(number)
        if previous is not signal.SIG_IGN:
            signal.signal(number, _on_signal(previous))


def _remove_stale_askpass(root: Path) -> None:
    """Remove askpass directories of this user's processes that are gone (killed with SIGKILL)."""
    try:
        entries = list(root.glob(ASKPASS_PREFIX + "*"))
    except OSError:
        return
    for entry in entries:
        pid = entry.name[len(ASKPASS_PREFIX):].split("-", 1)[0]
        try:
            if not pid.isdigit() or entry.lstat().st_uid != os.getuid() or not entry.is_dir():
                continue
            os.kill(int(pid), 0)
        except ProcessLookupError:
            shutil.rmtree(entry, ignore_errors=True)
        except OSError:
            continue


def _make_askpass() -> Path:
    root = Path(tempfile.gettempdir())
    _remove_stale_askpass(root)
    _hook_signals()
    directory = tempfile.mkdtemp(prefix=f"{ASKPASS_PREFIX}{os.getpid()}-")  # mode 0700
    _askpass_dirs[directory] = os.getpid()
    script = Path(directory) / "askpass.sh"
    fd = os.open(script, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o700)
    with os.fdopen(fd, "w") as handle:
        handle.write(f'#!/bin/sh\nprintf "%s\\n" "${PASSWORD_ENV}"\n')
    os.chmod(script, 0o700)
    return script


atexit.register(_remove_all_askpass)


class Remote:
    def __init__(self, spec: str):
        spec = spec.strip()
        if not spec:
            raise SystemExit("--remote needs a host: user:password@host, user@host or host")
        user: Optional[str] = None
        password: Optional[str] = None
        host = spec
        if "@" in spec:
            credentials, host = spec.rsplit("@", 1)
            user, sep, secret = credentials.partition(":")
            password = secret if sep else None
            user = user or None
        if not host or any(c.isspace() for c in host):
            raise SystemExit(f"Invalid --remote host: {host!r}")
        self.destination = f"{user}@{host}" if user else host
        self.host = host
        self.password = password
        self._askpass: Optional[Path] = None
        self._heartbeat: Optional[tools.Heartbeat] = None
        # One shared connection per user and host: the backend and frontend
        # builds run in parallel and must not each prompt for a password on
        # the same terminal. Unix sockets cap paths near 104 bytes, so /tmp.
        control = Path("/tmp") / f"gsrb-{os.getuid()}"
        control.mkdir(mode=0o700, exist_ok=True)
        self._control = control / "%C"

    def env(self) -> dict[str, str]:
        environment = os.environ.copy()
        if self.password is not None:
            if self._askpass is None or not self._askpass.exists():
                self._askpass = _make_askpass()
            environment[PASSWORD_ENV] = self.password
            environment["SSH_ASKPASS"] = str(self._askpass)
            environment["SSH_ASKPASS_REQUIRE"] = "force"
            environment.setdefault("DISPLAY", ":0")
        return environment

    def ssh_options(self) -> list[str]:
        # One authenticated connection is reused for every step. ConnectTimeout
        # bounds the TCP connect and handshake, so an unreachable host fails in
        # seconds instead of after the OS timeout.
        # While the progress view owns the terminal, ssh must not ask for a
        # password on it: a lost login then fails instead of waiting unseen.
        # After the one login (LOGGED_IN_ENV) a lost shared connection fails the same way.
        logged_in = os.environ.get(LOGGED_IN_ENV) == "1"
        quiet = ["-o", "BatchMode=yes"] if (events.screen_owned() or logged_in) and self.password is None else []
        return [*quiet, "-o", "ControlMaster=auto", "-o", f"ControlPath={self._control}",
                "-o", "ControlPersist=900", "-o", "StrictHostKeyChecking=accept-new",
                "-o", f"ConnectTimeout={connect_timeout_s()}", "-o", "ConnectionAttempts=1",
                "-o", "ServerAliveInterval=30"]

    def check_reachable(self) -> None:
        """Fail before any login prompt when the host's SSH port does not answer.

        The host and port come from `ssh -G`, so ssh config aliases apply. A
        proxied host (ProxyJump/ProxyCommand) is left to ssh's ConnectTimeout."""
        timeout = connect_timeout_s()
        try:
            resolved = subprocess.run(["ssh", "-G", self.destination], capture_output=True, text=True,
                                      timeout=timeout).stdout
        except (OSError, subprocess.TimeoutExpired):
            return
        config: dict[str, str] = {}
        for line in resolved.splitlines():
            key, _, value = line.partition(" ")
            config.setdefault(key.lower(), value.strip())
        if config.get("proxyjump", "none") != "none" or config.get("proxycommand", "none") != "none":
            return
        host = config.get("hostname") or self.destination.rsplit("@", 1)[-1]
        port = int(config.get("port") or 22)
        try:
            socket.create_connection((host, port), timeout=timeout).close()
        except OSError as error:
            raise SystemExit(f"Remote build host {host}:{port} did not answer within {timeout} s ({error}); "
                             f"check the address and network (GS_REMOTE_CONNECT_TIMEOUT sets the wait).") from None

    def start_heartbeat(self) -> None:
        """Signs of life from HOST for the progress view, until close()."""
        if events.active():
            self._heartbeat = tools.Heartbeat(["ssh", *self.ssh_options(), self.destination], self.env(), self.host)

    def check_link(self, code: int) -> None:
        """Tell the progress view when a command failed because of the connection."""
        if events.active() and (code == 255 or code in tools.RSYNC_LINK_CODES and not self.master_up()):
            events.emit("link_lost", host=self.host)

    def ssh(self, command: str, capture: bool = False) -> str:
        cmd = ["ssh", *self.ssh_options(), self.destination, command]
        if capture:
            return self._checked(cmd, text=True, stdin=subprocess.DEVNULL).stdout
        self._stream(cmd)
        return ""

    def _checked(self, cmd: list[str], **options) -> subprocess.CompletedProcess:
        try:
            return subprocess.run(cmd, env=self.env(), check=True, stdout=subprocess.PIPE, **options)
        except subprocess.CalledProcessError as error:
            self.check_link(error.returncode)
            raise

    def _stream(self, cmd: list[str]) -> None:
        try:
            _stream(cmd, self.env())
        except subprocess.CalledProcessError as error:
            self.check_link(error.returncode)
            raise

    def run(self, command: str, label: str, container: str = "", progress=None) -> None:
        """Run a long remote command that stops when this build stops.

        `progress` reads the command's output for the progress view."""
        remote = "bash -c " + " ".join(shlex.quote(part) for part in (GUARD, "gs-remote-build", command, container))
        print(f"Running on {self.destination}: {label}", flush=True)
        _append_log(f"Running on {self.destination}: {command}\n")
        # The pipe is the guard's lifeline: held open, never written, closed
        # by any exit of this process (including a kill) or of ssh.
        output = subprocess.PIPE if progress else None
        proc = subprocess.Popen(["ssh", *self.ssh_options(), self.destination, remote],
                                env=self.env(), stdin=subprocess.PIPE, stdout=output, stderr=output)
        try:
            rc = tools.follow(proc, progress.stdout, progress.stderr) if progress else proc.wait()
        except BaseException:
            _stop(proc)
            raise
        finally:
            if proc.stdin is not None:
                proc.stdin.close()
        if rc != 0:
            self.check_link(rc)
            raise subprocess.CalledProcessError(rc, ["ssh", self.destination, label])

    def rsync(self, source: str, destination: str, filters: list[str], delete: bool, lock: Optional[str] = None,
              extra: Optional[list[str]] = None) -> None:
        shell = " ".join(shlex.quote(part) for part in ["ssh", *self.ssh_options()])
        cmd = ["rsync", "-az", "--human-readable", "--info=stats1", "-e", shell]
        if lock:
            # Concurrent backend and frontend steps share the frontend copy.
            cmd += ["--rsync-path", f"mkdir -p {_remote_dir(lock)} && flock {lock} rsync"]
        if delete:
            cmd.append("--delete")
        cmd += [f"--filter={rule}" for rule in filters]
        cmd += extra or []
        cmd += [source, destination]
        self._stream(cmd)

    def push(self, local: Path, remote: str) -> None:
        self.ssh(f"mkdir -p {remote}")
        # Exactly what git treats as the checkout (tracked files, including
        # force-added ones under ignore rules, plus untracked unignored files)
        # and the ignored lockfiles, so the remote resolves the same
        # dependencies. Remote build output (target/, dist/) is never touched.
        files = _checkout_files(local)
        _check_file_list(local, files)
        self.remove_old_files(local, remote, files)
        with tempfile.NamedTemporaryFile("wb", prefix="gs-remote-files-", delete=False) as listing:
            listing.write(b"\0".join(path.encode() for path in files))
        try:
            self.rsync(f"{local}/", f"{self.destination}:{remote}/",
                       [], delete=False, lock=f"{remote}.sync.lock",
                       extra=["--from0", f"--files-from={listing.name}"])
        finally:
            os.unlink(listing.name)

    def _locked(self, script: str, remote: str, key: str, data: bytes = b"") -> bytes:
        """Run a mirror script on HOST under the lock that the copies take."""
        command = " ".join(["flock", shlex.quote(f"{remote}.sync.lock"), "bash", "-c", shlex.quote(script),
                            "gs-remote-mirror", shlex.quote(remote), shlex.quote(key)])
        return self._checked(["ssh", *self.ssh_options(), self.destination, command], input=data).stdout

    def remove_old_files(self, local: Path, remote: str, files: list[str]) -> None:
        """Delete on HOST what is no longer in the checkout (see _old_files)."""
        if not re.fullmatch(re.escape(REMOTE_ROOT) + r"/ws/[A-Za-z0-9_-][A-Za-z0-9._-]*", remote):
            raise SystemExit(f"Refusing to clean {remote!r} on {self.destination}: not a build workspace.")
        wanted = b"".join(os.fsencode(name) + b"\0" for name in files)
        run = os.environ.get(RUN_ID_ENV) or secrets.token_hex(8)
        key = f"{run}-{hashlib.sha256(wanted).hexdigest()}"
        answer, _, rest = self._locked(MIRROR_LIST, remote, key).partition(b"\0")
        if answer == b"same":
            return
        if answer != b"list":
            raise SystemExit(f"Unexpected answer from {self.destination} while comparing the copied files.")
        sent: set[str] = set()
        while rest and not rest.startswith(b"\0"):
            name, _, rest = rest.partition(b"\0")
            sent.add(os.fsdecode(name))
        there = {os.fsdecode(name).removeprefix("./") for name in rest.split(b"\0") if name}
        # Listed again: a file that appeared meanwhile may already have been
        # copied by the parallel build.
        old = _old_files(local, there - set(files) - set(_checkout_files(local)), sent)
        self._locked(MIRROR_DELETE, remote, key,
                     b"".join(os.fsencode(name) + b"\0" for name in old) + b"\0" + wanted)
        if old:
            shown = ", ".join(old[:5]) + (f" and {len(old) - 5} more" if len(old) > 5 else "")
            print(f"Removed {len(old)} old file(s) on {self.destination} that are not in {local}: {shown}", flush=True)

    def pull(self, remote: str, local: Path, delete: bool = False) -> None:
        self.rsync(f"{self.destination}:{remote}", str(local), [], delete=delete)

    def master_up(self) -> bool:
        """True when the shared control connection is authenticated and running."""
        try:
            return subprocess.run(["ssh", *self.ssh_options(), "-O", "check", self.destination],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=self.env(),
                                  timeout=connect_timeout_s()).returncode == 0
        except (OSError, subprocess.TimeoutExpired):
            return False

    def connect(self) -> None:
        """Authenticate once; later ssh and rsync calls reuse this connection.

        The server drops a login left at the password prompt after its
        LoginGraceTime (OpenSSH default 120 s), and ssh only notices once the
        password is sent. That closed login (exit 255, no shared connection
        up) is offered again, up to LOGIN_ATTEMPTS in all, when ssh prompts on
        the terminal. Ctrl-C stops at once."""
        print(f"Connecting to {self.destination} for the remote build...", flush=True)
        os.environ.pop(LOGGED_IN_ENV, None)  # this is the login: it may ask
        self.check_reachable()
        interactive = self.password is None
        attempts = LOGIN_ATTEMPTS if interactive else 1
        for attempt in range(1, attempts + 1):
            if interactive and not self.master_up():
                print(f"If asked for {self.destination}'s password, enter it within about "
                      f"{LOGIN_GRACE_S // 60} minutes: the server closes a login left waiting longer.",
                      flush=True)
            result = subprocess.run(["ssh", *self.ssh_options(), self.destination, "true"], env=self.env())
            if result.returncode == 0:
                os.environ[LOGGED_IN_ENV] = "1"
                return
            if result.returncode != 255 or self.master_up():
                raise SystemExit(f"Remote build login to {self.destination} failed (ssh exit {result.returncode}).")
            if attempt < attempts:
                print(f"The server closed the login (likely its login timeout of about "
                      f"{LOGIN_GRACE_S // 60} minutes at the password prompt). "
                      f"Try again ({attempt + 1} of {attempts}); Ctrl-C stops.", flush=True)
        raise SystemExit(
            f"Remote build login to {self.destination} failed: the server closed the login before it "
            f"completed, most likely its login timeout (about {LOGIN_GRACE_S // 60} minutes at the password "
            f"prompt). Use SSH key auth so no password is needed: ssh-copy-id {self.destination}")

    def close(self) -> None:
        # The shared connection is left to ControlPersist: the other parallel
        # build may still be using it.
        if self._heartbeat is not None:
            self._heartbeat.stop()
        if self._askpass is not None:
            _remove_askpass_dir(str(self._askpass.parent))
            self._askpass = None

    def __enter__(self) -> "Remote":
        return self

    def __exit__(self, *_exc) -> None:
        self.close()


def _checkout_files(local: Path) -> list[str]:
    listed = subprocess.run(["git", "-C", str(local), "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
                            check=True, stdout=subprocess.PIPE).stdout
    files = [name.decode() for name in listed.split(b"\0") if name]
    present = [name for name in files if (local / name).is_file()]
    for manifest in [name for name in present if name == "Cargo.toml" or name.endswith("/Cargo.toml")]:
        lock = str(Path(manifest).with_name("Cargo.lock"))
        if (local / lock).is_file() and lock not in present:
            present.append(lock)
    return present


def _check_file_list(local: Path, files: list[str]) -> None:
    """Stop before files are deleted on HOST for a list that cannot be right."""
    problem = None
    if not files:
        problem = "it is empty"
    elif any(name.startswith("/") or {"", ".", ".."} & set(name.split("/")) for name in files):
        problem = "it names files outside the checkout"
    else:
        tracked = subprocess.run(["git", "-C", str(local), "ls-files", "-z", "--cached"],
                                 check=True, stdout=subprocess.PIPE).stdout
        names = {os.fsdecode(name) for name in tracked.split(b"\0") if name}
        missing = len(names - set(files))
        if missing * 2 > len(names):
            problem = f"{missing} of {len(names)} tracked files are missing"
    if problem:
        raise SystemExit(f"Refusing the remote build: the file list of {local} looks wrong ({problem}). "
                         f"Nothing was copied or deleted. Check it with: git -C {local} status")


def _old_files(local: Path, extra: set[str], sent: set[str]) -> list[str]:
    """Which of the files found only on HOST are old sources, not build output.

    A file that the checkout's .gitignore files do not name is source. One they
    name is output of the builds there (downloaded assets, lockfiles, logs),
    unless an earlier copy sent it or, before there was a record of that, git
    once tracked it. Personal excludes (.git/info/exclude, core.excludesFile)
    do not count: they hide files that a fresh clone would not have."""
    extra = {name for name in extra if not set(name.split("/")) & set(OUTPUT_DIRS)}
    if not extra:
        return []
    # git refuses paths behind a link; a link in the checkout has none.
    asked = sorted(name for name in extra
                   if not any((local / parent).is_symlink() for parent in Path(name).parents if parent != Path(".")))
    with tempfile.TemporaryDirectory(prefix="gs-remote-ignore-") as empty:
        subprocess.run(["git", "init", "-q", "--bare", "--template=", empty], check=True)
        check = ["git", "-c", f"core.excludesFile={os.devnull}", f"--git-dir={empty}", f"--work-tree={local}",
                 "check-ignore", "-z", "--stdin", "--no-index"]
        result = subprocess.run(check, cwd=local, stdout=subprocess.PIPE,
                                input=b"".join(b"./" + os.fsencode(name) + b"\0" for name in asked))
    if result.returncode not in (0, 1):  # 1: none is ignored
        raise subprocess.CalledProcessError(result.returncode, check)
    ignored = {os.fsdecode(name).removeprefix("./") for name in result.stdout.split(b"\0") if name}
    old = (extra - ignored) | (ignored & sent)
    unknown = sorted(name for name in ignored - sent if Path(name).name != "Cargo.lock") if not sent else []
    for start in range(0, len(unknown), 500):
        tracked = subprocess.run(["git", "--literal-pathspecs", "-C", str(local), "log", "--all", "--format=",
                                  "--name-only", "--relative", "-z", "--", *unknown[start:start + 500]],
                                 check=True, stdout=subprocess.PIPE).stdout
        old |= {os.fsdecode(name) for name in tracked.split(b"\0") if name} & ignored
    return sorted(old)


def _stop(proc: subprocess.Popen) -> None:
    if proc.stdin is not None:
        proc.stdin.close()
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()


def _append_log(line: str) -> None:
    log = os.environ.get("GS_BUILD_LOG")
    if log:
        with open(log, "a", encoding="utf-8") as output:
            output.write(line)


def _remote_dir(path: str) -> str:
    return path.rsplit("/", 1)[0]


def _stream(cmd: list[str], env: dict[str, str]) -> None:
    printable = " ".join(shlex.quote(str(part)) for part in cmd)
    print(f"Running: {printable[:300]}{'...' if len(printable) > 300 else ''}", flush=True)
    if events.active() and cmd[0] == "rsync":
        rc = tools.rsync(cmd, env, _stop)
    else:
        proc = subprocess.Popen(cmd, env=env, stdin=subprocess.DEVNULL)
        try:
            rc = proc.wait()
        except BaseException:
            _stop(proc)
            raise
    if rc != 0:
        raise subprocess.CalledProcessError(rc, cmd)


def _version(command: list[str], pattern: str, default: str) -> str:
    try:
        output = subprocess.run(command, capture_output=True, text=True).stdout
    except FileNotFoundError:
        return default
    match = re.search(pattern, output)
    return match.group(1) if match else default


def _dx_esbuild_version() -> str:
    tools = Path.home() / ".local/share/.dx/tools"
    found = sorted(tools.glob("esbuild-*")) if tools.is_dir() else []
    if found:
        return found[-1].name.removeprefix("esbuild-")
    return _version(["esbuild", "--version"], r"(\d+\.\d+\.\d+)", "0.27.3")


def _image(remote: Remote) -> str:
    """The builder image tag, building it on the remote the first time."""
    rust = _version(["rustc", "--version"], r"rustc (\S+)", "stable")
    args = {
        "RUST_VERSION": rust,
        "DX_VERSION": DX_VERSION,
        "WASM_BINDGEN_VERSION": _version(["wasm-bindgen", "--version"], r"wasm-bindgen (\S+)", "0.2.130"),
        "BINARYEN_VERSION": _version(["wasm-opt", "--version"], r"version[ _](\d+)", "126"),
        # dx bundles with esbuild; in a container the frontend build forbids
        # dx downloads, so the image carries the version dx fetches locally.
        "ESBUILD_VERSION": _dx_esbuild_version(),
    }
    key = hashlib.sha256((DOCKERFILE + repr(sorted(args.items()))).encode()).hexdigest()[:16]
    tag = f"{IMAGE}:{key}"
    present = remote.ssh(f"docker image inspect {tag} >/dev/null 2>&1 && echo yes || true", capture=True)
    if present.strip() != "yes":
        print(f"Building the remote builder image {tag} (first use only; several minutes)...", flush=True)
        events.note("building the builder image, first use only")
        build_args = " ".join(f"--build-arg {k}={shlex.quote(v)}" for k, v in args.items())
        dockerfile = shlex.quote(DOCKERFILE)
        remote.run(f"mkdir -p {REMOTE_ROOT} && flock {REMOTE_ROOT}/image.lock sh -c "
                   + shlex.quote(f"docker image inspect {tag} >/dev/null 2>&1 || "
                                 f"printf %s {dockerfile} | docker build --progress=plain {build_args} -t {tag} -"),
                   f"build the builder image {tag}")
    return tag


def _workspace(local: Path) -> str:
    """Per-client remote copy of one local checkout."""
    name = re.sub(r"[^A-Za-z0-9._-]", "_", f"{socket.gethostname()}-{local.resolve().name}")
    return f"ws/{name}"


def _container(remote: Remote, tag: str, mounts: dict[str, Path], workdir: Path, command: str,
               env: dict[str, str], progress=None, before: str = "") -> None:
    """Run `command` with each remote workspace mounted at its local path.

    With a progress view, the shell code `before` runs first and `progress`
    reads the output.

    The station resolves config, layout, users and calibration through
    env!("CARGO_MANIFEST_DIR"), so the binary must be compiled at the same
    absolute path it runs from on the station, as a local build would be."""
    variables = {
        "HOME": "/build/home",
        "CARGO_HOME": "/build/cargo-home",
        "PATH": "/build/cargo-home/bin:/opt/rust/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        **{name: os.environ[name] for name in PASSTHROUGH_ENV if name in os.environ},
        **env,
    }
    if progress:
        variables["PYTHONUNBUFFERED"] = "1"
    flags = " ".join(f"-e {shlex.quote(f'{k}={v}')}" for k, v in variables.items())
    volumes = " ".join(f"-v \"{REMOTE_ROOT_ABS}/{workspace}\":{shlex.quote(str(local))}"
                       for workspace, local in mounts.items())
    name = f"gsrb-{secrets.token_hex(6)}"
    remote.run(f"mkdir -p {REMOTE_ROOT}/home {REMOTE_ROOT}/cargo-home && "
               f"docker run --rm --init --name {name} --user \"$(id -u):$(id -g)\" {flags} "
               f"-v \"{REMOTE_ROOT_ABS}\":/build {volumes} -w {shlex.quote(str(workdir))} {tag} "
               f"bash -c {shlex.quote(before + command)}",
               command, container=name, progress=progress)


def _check_local_target() -> None:
    machine = platform.machine().lower()
    if platform.system() != "Linux" or machine not in {"aarch64", "arm64"}:
        raise SystemExit(f"--remote builds the aarch64 Linux station binary; this host is {platform.system()} {machine}. "
                         "Run it on the Raspberry Pi station.")


def requested() -> Optional[str]:
    return os.environ.get(ENV) or None


def connect() -> None:
    """Open the shared connection before the parallel builds start."""
    os.environ[RUN_ID_ENV] = secrets.token_hex(8)
    remote = Remote(requested() or "")
    try:
        remote.connect()
    finally:
        remote.close()


def build_backend(repo_root: Path, features: list[str], debug: bool) -> None:
    """Cross-compile groundstation_backend remotely and install it locally."""
    _check_local_target()
    remote = Remote(requested() or "")
    try:
        remote.start_heartbeat()
        events.step("toolchain")
        tag = _image(remote)
        repo_root = repo_root.resolve()
        events.step("sync")
        workspace = _workspace(repo_root)
        remote.push(repo_root, f"{REMOTE_ROOT}/{workspace}")
        env = dict(CROSS_ENV)
        mounts = {workspace: repo_root}
        frontend = os.environ.get("GS_FRONTEND_SOURCE_DIR")
        if frontend:
            frontend_path = Path(frontend).resolve()
            frontend_workspace = _workspace(frontend_path)
            remote.push(frontend_path, f"{REMOTE_ROOT}/{frontend_workspace}")
            mounts[frontend_workspace] = frontend_path
            env["GS_FRONTEND_SOURCE_DIR"] = str(frontend_path)
        cargo = ["cargo", "build", "-p", "groundstation_backend", "--target", TARGET]
        if not debug:
            cargo.insert(2, "--release")
        for feature in features:
            cargo += ["--features", feature]
        events.step("compile")
        progress, before = None, ""
        if events.active():
            tree = ["cargo", "tree", *(part for part in cargo[2:] if part != "--release")]
            before = tools.cargo_packages_script(tree) + "; "
            progress = tools.CargoProgress("groundstation_backend")
            cargo.append(tools.CARGO_JSON)
        _container(remote, tag, mounts, repo_root / "backend", " ".join(shlex.quote(p) for p in cargo), env,
                   progress, before)
        profile = "debug" if debug else "release"
        target_dir = Path(os.environ.get("CARGO_TARGET_DIR") or repo_root / "target")
        local = target_dir / profile / "groundstation_backend"
        local.parent.mkdir(parents=True, exist_ok=True)
        # Copy beside the running binary, then replace it in one rename.
        staged = local.with_name(".groundstation_backend.remote")
        events.step("copy")
        remote.pull(f"{REMOTE_ROOT}/{workspace}/target/{TARGET}/{profile}/groundstation_backend", staged)
        events.step("install")
        staged.chmod(0o755)
        staged.replace(local)
        events.installed("Backend program", local)
        print(f"Remote backend build installed: {local}", flush=True)
    finally:
        remote.close()


SIM_BUNDLE = "firmware-sim-bundle.tar.gz"


def build_sim_bundle(repo_root: Path, stage_args: list[str] | None = None, install: bool = True, abi: str | None = None) -> Path:
    """Build the firmware-simulation bundle (docs/firmware-sim.md) on the remote host.

    The board, FirmwareSimulator, SEDSnet, SEDSLaunchCore and FileX sources are staged locally at their resolved
    refs as plain trees (`tools/firmware_sim.py stage`: no git history, no credentials, a fresh copy per build since
    SEDSnet's prepare step rewrites its tree), sent with the station checkout, built inside the station builder
    image into a cache on the remote (kept between runs, so unchanged boards are not rebuilt), packed as a bundle
    with its manifest of revisions, copied back and, unless `install` is off, installed into the local cache.
    `abi` "i686" (x86_64 stations and dev machines) or "armhf" (statically linked board executables and an aarch64
    coordinator for a 64-bit Raspberry Pi with 32-bit compat); by default the local machine's."""
    if abi is None:
        abi = "armhf" if platform.machine().lower() in {"aarch64", "arm64"} else "i686"
    remote = Remote(requested() or "")
    repo_root = repo_root.resolve()
    staging = Path(tempfile.mkdtemp(prefix="gs-sim-sources-"))
    try:
        subprocess.run([sys.executable, str(repo_root / "tools" / "firmware_sim.py"), "stage", "--out", str(staging),
                        *(stage_args or [])], check=True)
        tag = _image(remote)
        workspace = _workspace(repo_root)
        remote.push(repo_root, f"{REMOTE_ROOT}/{workspace}")
        sources = f"{workspace}-sim-sources"
        remote.rsync(f"{staging}/", f"{remote.destination}:{REMOTE_ROOT}/{sources}/", [], delete=True)
        command = " && ".join([
            f"python3 tools/firmware_sim.py --cache /build/sim-cache build --sources /build/{sources} "
            f"--fs-dir /build/{sources}/FirmwareSimulator --jobs $(nproc)",
            f"python3 tools/firmware_sim.py --cache /build/sim-cache bundle --out /build/{SIM_BUNDLE}",
        ])
        env = {"FIRMWARE_SIM_HOST": abi}
        if abi == "armhf":
            env.update(CROSS_ENV, FIRMWARE_SIM_COORDINATOR_TARGET=TARGET)
        command = command.replace("/build/sim-cache", f"/build/sim-cache-{abi}")
        _container(remote, tag, {workspace: repo_root}, repo_root, command, env)
        local = repo_root / "target" / SIM_BUNDLE
        local.parent.mkdir(parents=True, exist_ok=True)
        remote.pull(f"{REMOTE_ROOT}/{SIM_BUNDLE}", local)
        print(f"Remote firmware-sim bundle: {local}", flush=True)
        if install:
            subprocess.run([sys.executable, str(repo_root / "tools" / "firmware_sim.py"), "install", str(local)], check=True)
        return local
    finally:
        shutil.rmtree(staging, ignore_errors=True)
        remote.close()


def build_frontend(checkout: Path, script: Path, args: list[str]) -> None:
    """Run the frontend web build remotely and bring its dist/ back."""
    remote = Remote(requested() or "")
    try:
        remote.start_heartbeat()
        events.step("toolchain")
        tag = _image(remote)
        checkout = checkout.resolve()
        events.step("sync")
        workspace = _workspace(checkout)
        remote.push(checkout, f"{REMOTE_ROOT}/{workspace}")
        relative = script.resolve().parent.relative_to(checkout)
        workdir = f"{workspace}/{relative}" if str(relative) != "." else workspace
        remote_args = [arg for arg in args if not arg.startswith("log=")]
        command = " ".join(shlex.quote(p) for p in ["python3", script.name, *remote_args])
        events.step("compile")
        _container(remote, tag, {workspace: checkout}, script.resolve().parent, command, {},
                   tools.DxProgress() if events.active() else None)
        # Only the published output: the local wrapper keeps its own state in
        # dist/ (the prior output it set aside), which a mirror of the remote
        # dist/ would delete.
        public = script.resolve().parent / "dist" / "public"
        public.mkdir(parents=True, exist_ok=True)
        events.step("copy")
        remote.pull(f"{REMOTE_ROOT}/{workdir}/dist/public/", public, delete=True)
        print(f"Remote frontend build copied to {public}", flush=True)
    finally:
        remote.close()


def take_argument(args: list[str]) -> tuple[list[str], Optional[str]]:
    """Remove `--remote HOST`, `--remote=HOST` or `remote=HOST` from args."""
    rest: list[str] = []
    spec: Optional[str] = None
    items = iter(args)
    for arg in items:
        if arg in {"--remote", "remote"}:
            spec = next(items, None)
            if spec is None:
                raise SystemExit("--remote needs a host: user:password@host, user@host or host")
        elif arg.startswith(("--remote=", "remote=")):
            spec = arg.split("=", 1)[1]
        else:
            rest.append(arg)
    return rest, spec


if __name__ == "__main__":
    sys.exit("Use build.py --remote HOST")
