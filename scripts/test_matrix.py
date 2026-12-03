#!/usr/bin/env python3
"""Run the backend test suite across every feature set and station mode.

One backend binary holds every station mode, but its tests read the process
mode from GS_TEST_STATION_MODE (unset reads as normal) and the Cargo features
change what is compiled: `firmware_sim` (simulator clocks, plus test modules
that only exist there) and `raspberry_pi` (Pi gates such as the all-buttons
-enable switch; the unit tests still use simulated pins, never /dev/gpiomem).
A failure that only one cell shows stays hidden by a plain `cargo test`.

Cells (feature set x mode):

  feature sets  default, firmware_sim, raspberry_pi, firmware_sim+raspberry_pi
                (the raspberry_pi sets need Linux; skipped elsewhere unless named)
  modes         normal, testing, test_fire, hitl, integrated_ground_test

Each feature set is built once (`--no-run`), then its five mode runs follow.
The other workspace crates do not read the mode or the backend features, so
they run once (`cargo test --workspace --exclude groundstation_backend`).

  python3 scripts/test_matrix.py                       # everything
  python3 scripts/test_matrix.py -f default -f raspberry_pi -m hitl
  python3 scripts/test_matrix.py --release             # the release profile (slow: fat LTO)
  python3 scripts/test_matrix.py --list                # print the cells and exit
  python3 scripts/test_matrix.py --python --fmt        # also Python tests and rustfmt

Each cell's full output goes to <log dir>/<features>__<mode>.log (default
target/test-matrix). The summary lists every failing test per cell; the exit
status is non-zero when any cell fails. Nothing here opens hardware or serial
ports: the suite is the same one `cargo test` runs.
"""
from __future__ import annotations

import argparse
import os
import platform
import re
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PACKAGE = "groundstation_backend"
FEATURE_SETS = {
    "default": [],
    "firmware_sim": ["firmware_sim"],
    "raspberry_pi": ["raspberry_pi"],
    "firmware_sim+raspberry_pi": ["firmware_sim", "raspberry_pi"],
}
LINUX_ONLY = {"raspberry_pi", "firmware_sim+raspberry_pi"}
# backend station_mode::Mode ids; "normal" leaves GS_TEST_STATION_MODE unset.
MODES = ("normal", "testing", "test_fire", "hitl", "integrated_ground_test")
FAILED_TEST = re.compile(r"^test (\S+) \.\.\. FAILED$")
RESULT = re.compile(r"^test result: \w+\. (\d+) passed; (\d+) failed")


def cargo_args(features: list[str], release: bool) -> list[str]:
    args = ["-p", PACKAGE]
    if features:
        args += ["--features", ",".join(features)]
    if release:
        args.append("--release")
    return args


def run(cmd: list[str], log: Path, env: dict[str, str]) -> tuple[int, str, float]:
    started = time.monotonic()
    log.parent.mkdir(parents=True, exist_ok=True)
    with log.open("w") as out:
        out.write("$ " + " ".join(cmd) + "\n")
        out.flush()
        proc = subprocess.run(cmd, cwd=ROOT, env=env, stdout=out, stderr=subprocess.STDOUT)
    return proc.returncode, log.read_text(errors="replace"), time.monotonic() - started


def summarize(text: str) -> tuple[int, int, list[str]]:
    passed = failed = 0
    for line in text.splitlines():
        if m := RESULT.match(line):
            passed += int(m[1])
            failed += int(m[2])
    names = sorted({m[1] for line in text.splitlines() if (m := FAILED_TEST.match(line))})
    return passed, failed, names


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("-f", "--features", action="append", choices=list(FEATURE_SETS),
                        help="feature set to run (repeatable; default: all available on this OS)")
    parser.add_argument("-m", "--mode", action="append", choices=MODES,
                        help="station mode to run (repeatable; default: all five)")
    parser.add_argument("--release", action="store_true", help="use the release profile")
    parser.add_argument("--skip-workspace", action="store_true",
                        help="skip the other workspace crates' tests")
    parser.add_argument("--python", action="store_true", help="also run the Python tests (tests/)")
    parser.add_argument("--fmt", action="store_true", help="also check cargo fmt --all --check")
    parser.add_argument("--log-dir", type=Path, default=ROOT / "target" / "test-matrix")
    parser.add_argument("--list", action="store_true", help="print the cells and exit")
    parser.add_argument("cargo_test_args", nargs="*",
                        help="extra arguments after `--` go to every cargo test (e.g. a test name filter)")
    args = parser.parse_args(argv)

    linux = platform.system() == "Linux"
    feature_sets = args.features or [f for f in FEATURE_SETS if linux or f not in LINUX_ONLY]
    modes = args.mode or list(MODES)
    cells = [(f, m) for f in feature_sets for m in modes]
    if args.list:
        for f, m in cells:
            print(f"{f:28} {m}")
        return 0

    base_env = {k: v for k, v in os.environ.items() if k != "GS_TEST_STATION_MODE"}
    results: list[tuple[str, bool, str]] = []

    def record(name: str, code: int, text: str, took: float) -> None:
        passed, failed, names = summarize(text)
        ok = code == 0
        detail = f"{passed} passed, {failed} failed, {took:.0f}s"
        if not ok and not names:
            detail += " (did not run to completion: see log)"
        if names:
            detail += "\n      " + "\n      ".join(names)
        results.append((name, ok, detail))
        print(f"{'ok  ' if ok else 'FAIL'} {name}: {detail}", flush=True)

    if args.fmt:
        code, text, took = run(["cargo", "fmt", "--all", "--check"], args.log_dir / "fmt.log", base_env)
        record("cargo fmt --all --check", code, text, took)

    if not args.skip_workspace:
        cmd = ["cargo", "test", "--workspace", "--exclude", PACKAGE]
        if args.release:
            cmd.append("--release")
        code, text, took = run(cmd + ["--", *args.cargo_test_args], args.log_dir / "workspace.log", base_env)
        record("workspace (other crates)", code, text, took)

    for features in feature_sets:
        cargo = cargo_args(FEATURE_SETS[features], args.release)
        code, text, took = run(["cargo", "test", *cargo, "--no-run"], args.log_dir / f"{features}__build.log", base_env)
        if code:
            record(f"{features} build", code, text, took)
            continue
        for mode in modes:
            env = dict(base_env)
            if mode != "normal":
                env["GS_TEST_STATION_MODE"] = mode
            log = args.log_dir / f"{features}__{mode}.log"
            code, text, took = run(["cargo", "test", *cargo, "--", *args.cargo_test_args], log, env)
            record(f"{features} / {mode}", code, text, took)

    if args.python:
        cmd = [sys.executable, "-m", "unittest", "discover", "-s", "tests"]
        code, text, took = run(cmd, args.log_dir / "python.log", base_env)
        ok = code == 0
        tail = [l for l in text.splitlines() if l.startswith(("Ran ", "OK", "FAILED"))]
        results.append(("python tests", ok, " / ".join(tail)))
        print(f"{'ok  ' if ok else 'FAIL'} python tests: {' / '.join(tail)}", flush=True)

    print("\nSummary")
    for name, ok, detail in results:
        print(f"  {'ok  ' if ok else 'FAIL'} {name}: {detail}")
    print(f"Logs: {args.log_dir}")
    return 0 if all(ok for _, ok, _ in results) else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
