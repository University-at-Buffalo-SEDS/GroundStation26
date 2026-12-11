#!/usr/bin/env python3
import subprocess
import os
import sys
from pathlib import Path
from typing import Optional

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from buildview import events, tools  # noqa: E402

LOG_FILE: Optional[Path] = None
INTERRUPTED_EXIT_CODE = 130


def _append_log(line: str) -> None:
    if LOG_FILE is None:
        return
    with LOG_FILE.open("a", encoding="utf-8") as f:
        f.write(line)


def _cmd_to_str(cmd: object) -> str:
    if isinstance(cmd, (list, tuple)):
        return " ".join(str(x) for x in cmd)
    return str(cmd)


def _print_command_failure(context: str, err: subprocess.CalledProcessError, cwd: Path) -> None:
    print(f"\nError: {context} failed.", file=sys.stderr)
    print(f"  Command : {_cmd_to_str(err.cmd)}", file=sys.stderr)
    print(f"  CWD     : {cwd}", file=sys.stderr)
    print(f"  Exit    : {err.returncode}", file=sys.stderr)
    if LOG_FILE is not None:
        print(f"  Log file: {LOG_FILE}", file=sys.stderr)


def _print_missing_tool(context: str, err: FileNotFoundError, cwd: Path) -> None:
    missing = err.filename or "<unknown>"
    print(f"\nError: {context} could not start because a required tool is missing.", file=sys.stderr)
    print(f"  Missing : {missing}", file=sys.stderr)
    print(f"  CWD     : {cwd}", file=sys.stderr)
    if LOG_FILE is not None:
        print(f"  Log file: {LOG_FILE}", file=sys.stderr)


def run(cmd: list[str], cwd: Path) -> None:
    cmd = [str(part) for part in cmd]
    cmd_line = f"Running: {' '.join(cmd)} (cwd={cwd})"
    print(cmd_line)
    _append_log(cmd_line + "\n")
    if LOG_FILE is None:
        try:
            subprocess.run(cmd, cwd=cwd, check=True)
        except KeyboardInterrupt:
            raise
        return
    proc = subprocess.Popen(
        cmd,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
    )
    assert proc.stdout is not None
    try:
        for line in proc.stdout:
            print(line, end="")
            _append_log(line)
        rc = proc.wait()
    except KeyboardInterrupt:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        raise
    if rc != 0:
        raise subprocess.CalledProcessError(rc, cmd)


def _run_cargo(cmd: list[str], features: list[str], cwd: Path) -> None:
    """Run the cargo build; with a progress view, report its crates too."""
    if not events.active():
        run(cmd, cwd=cwd)
        return

    def show(line: str) -> None:
        print(line, flush=True)
        _append_log(line + "\n")

    show(f"Running: {' '.join(cmd)} (cwd={cwd})")
    tree = ["cargo", "tree", "-p", "groundstation_backend", *(p for f in features for p in ("--features", f))]
    code = tools.CargoProgress("groundstation_backend", show).run(cmd, tree, cwd)
    if code != 0:
        raise subprocess.CalledProcessError(code, cmd)
    target = Path(os.environ.get("CARGO_TARGET_DIR") or cwd.parent / "target")
    program = cwd / target / ("release" if "--release" in cmd else "debug") / "groundstation_backend"
    if program.is_file():
        events.installed("Backend program", program)


def is_raspberry_pi() -> bool:
    import platform

    if platform.system() != "Linux":
        return False
    for path in (
            Path("/sys/firmware/devicetree/base/model"),
            Path("/proc/device-tree/model"),
    ):
        try:
            txt = path.read_text(errors="ignore").lower()
            if "raspberry pi" in txt:
                return True
        except FileNotFoundError:
            continue
    return False


def _configure_log_file(repo_root: Path, log_file_arg: Optional[str]) -> None:
    global LOG_FILE
    if not log_file_arg:
        return
    log_path = Path(log_file_arg)
    if not log_path.is_absolute():
        log_path = repo_root / log_path
    log_path.parent.mkdir(parents=True, exist_ok=True)
    log_path.write_text("", encoding="utf-8")
    LOG_FILE = log_path
    print(f"Logging command output to: {LOG_FILE}")


def refresh_sedsnet_dependency(repo_root: Path) -> None:
    """Refresh the configured source while respecting the manifest's constraints."""
    if os.environ.get("CARGO_NET_OFFLINE", "").lower() in {"1", "true"}:
        print("Offline build: keeping the cached SEDSnet resolution.")
        return
    print("Checking the configured SEDSnet source...")
    try:
        result = subprocess.run(["cargo", "update", "--package", "SEDSnet"],
            cwd=repo_root, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            text=True, timeout=60)
    except subprocess.TimeoutExpired:
        print("SEDSnet refresh timed out; keeping the existing local resolution.")
        return
    if result.returncode != 0:
        print("SEDSnet refresh unavailable; keeping the existing local resolution.")
    elif result.stdout:
        print(result.stdout, end="")


def _remote_build():
    import remote_build
    return remote_build


def build_backend(
        backend_dir: Path,
        force_pi: bool,
        force_no_pi: bool,
        testing_mode: bool,
        hitl_mode: bool,
        test_fire_mode: bool,
        debug_mode: bool = False,
) -> None:
    cmd = ["cargo", "build", "-p", "groundstation_backend"]
    if not debug_mode:
        cmd.insert(2, "--release")

    if force_pi and force_no_pi:
        print("Error: Both pi_build and no_pi were requested. Choose one.", file=sys.stderr)
        sys.exit(1)

    if force_pi:
        print("pi_build argument supplied → forcing `raspberry_pi` feature.")
        cmd.extend(["--features", "raspberry_pi"])
    elif force_no_pi:
        print("no_pi argument supplied → forcing build WITHOUT `raspberry_pi` feature, even on a Pi.")
    else:
        if is_raspberry_pi():
            print("Detected Raspberry Pi → enabling `raspberry_pi` feature.")
            cmd.extend(["--features", "raspberry_pi"])
        else:
            print("Not running on Raspberry Pi → building without `raspberry_pi` feature.")

    if testing_mode or hitl_mode or test_fire_mode:
        # One binary holds every station mode; the mode is chosen at run time.
        print("Note: station modes are chosen at run time (GS_STATION_MODE=testing|hitl|test_fire, "
              "run_groundstation.py, or the UI); building the one backend binary.")

    try:
        events.step("source")
        refresh_sedsnet_dependency(backend_dir.parent)
        remote = _remote_build()
        features = [cmd[i + 1] for i, part in enumerate(cmd) if part == "--features"]
        if remote.requested():
            remote.build_backend(backend_dir.parent, features, debug_mode)
            return
        events.step("compile")
        _run_cargo(cmd, features, backend_dir)
    except FileNotFoundError as e:
        _print_missing_tool("Backend build", e, backend_dir)
        sys.exit(127)
    except subprocess.CalledProcessError as e:
        _print_command_failure("Backend build", e, backend_dir)
        sys.exit(e.returncode)


def print_usage(exit_code: int = 1) -> None:
    print("Backend build script")
    print("")
    print("Usage:")
    print("  ./backend/build.py [pi_build|no_pi] [testing|hitl-mode|test-fire-mode] [debug] [log=<path>] [--remote HOST]")
    print("")
    print("What this script owns:")
    print("  - backend cargo builds")
    print("  - Raspberry Pi feature selection")
    print("  - (station modes are chosen at run time, not at build time)")
    print("")
    print("Options:")
    print("  pi_build                          # force raspberry_pi feature on")
    print("  no_pi                             # force raspberry_pi feature off")
    print("  testing|hitl-mode|test-fire-mode  # accepted; same binary (set GS_STATION_MODE at run time)")
    print("  debug                             # build without --release")
    print("  log=<path>                        # tee command output into a log file")
    print("  --remote HOST                     # compile on HOST (user:password@host, user@host or host) and copy the binary back")
    sys.exit(exit_code)


def main() -> None:
    raw_args = [a.strip() for a in sys.argv[1:]]
    if any(a in {"-h", "--help", "help"} for a in raw_args):
        print_usage(0)
    raw_args, remote = _remote_build().take_argument(raw_args)
    if remote:
        os.environ[_remote_build().ENV] = remote
        _remote_build().connect()

    force_pi = False
    force_no_pi = False
    testing_mode = False
    hitl_mode = False
    test_fire_mode = False
    debug_mode = False
    log_file_arg: Optional[str] = None

    for raw_arg in raw_args:
        arg = raw_arg.lower()
        if arg == "pi_build":
            force_pi = True
        elif arg == "no_pi":
            force_no_pi = True
        elif arg == "testing":
            testing_mode = True
        elif arg == "hitl-mode":
            hitl_mode = True
        elif arg == "test-fire-mode":
            test_fire_mode = True
        elif arg == "debug":
            debug_mode = True
        elif arg.startswith("log="):
            value = raw_arg.split("=", 1)[1].strip()
            if not value:
                print("Error: log= requires a filepath.", file=sys.stderr)
                print_usage()
            log_file_arg = value
        else:
            print(f"Error: Invalid argument '{arg}'.", file=sys.stderr)
            print_usage()

    if force_pi and force_no_pi:
        print("Error: Cannot specify both 'pi_build' and 'no_pi'.", file=sys.stderr)
        sys.exit(1)
    selected_modes = sum([testing_mode, hitl_mode, test_fire_mode])
    if selected_modes > 1:
        print("Error: testing, hitl-mode, and test-fire-mode are mutually exclusive.", file=sys.stderr)
        sys.exit(1)

    repo_root = Path(__file__).resolve().parents[1]
    backend_dir = repo_root / "backend"
    _configure_log_file(repo_root, log_file_arg)
    build_backend(
        backend_dir,
        force_pi,
        force_no_pi,
        testing_mode,
        hitl_mode,
        test_fire_mode,
        debug_mode,
    )


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        print("\nBackend build interrupted.", file=sys.stderr)
        sys.exit(INTERRUPTED_EXIT_CODE)
    except FileNotFoundError as e:
        missing = e.filename or "<unknown>"
        print("\nError: backend build failed because a required tool/file is missing.", file=sys.stderr)
        print(f"  Missing: {missing}", file=sys.stderr)
        sys.exit(127)
    except subprocess.CalledProcessError as e:
        print("\nError: backend build command failed.", file=sys.stderr)
        print(f"  Command : {' '.join(str(x) for x in e.cmd)}", file=sys.stderr)
        print(f"  Exit    : {e.returncode}", file=sys.stderr)
        sys.exit(e.returncode)
