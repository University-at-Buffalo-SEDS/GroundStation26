#!/usr/bin/env python3
"""Launch gate (to-do 297): the station's Launch behaviour must be the same in
every compared version.

The trace test backend/src/telemetry_task/tests/launch_gate.rs drives the
production Launch handlers with the safety supervisor running and prints
`LAUNCH_GATE|...` lines: the packets the station writes from the press on, its
notifications (acceptance and refusals), its state at fixed points (Launch and
Abort indicators, flight state, T-clock, which operator commands are allowed),
and what follows when the boards go silent and report errors after Launch.

This script copies THAT test file (from this checkout) into each version named
with --ref, runs it there in Normal and Test Fire, and compares the traces:

  python3 scripts/launch_gate.py --ref cfc98f99 --ref origin/dev --current

  --ref REF       a git revision of this repository (exported with git archive)
  --current       this checkout as it is (with uncommitted changes)
  --out DIR       where the traces and the summary go (default target/launch-gate)
  --tolerance-ms  allowed difference of a packet's or note's time (default 400)

The first version named is the reference; every other is compared with it.
Exit status 0: all traces equal and every case passed; 1: a difference or a
failed case (the summary lists them); 2: a version could not be built.

Equal means: the same packets in the same order with the same type, sender,
endpoints and payload; the same notifications in the same order; the same
state lines; the same presses; packet and note times within the tolerance
(the runs use real time, so a few tens of ms of scheduling jitter are normal).
Builds use CARGO_TARGET_DIR if it is set. Nothing here opens hardware, a
serial port or the network beyond what cargo itself needs.
"""
from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TEST_FILE = Path("backend/src/telemetry_task/tests/launch_gate.rs")
TESTS_RS = Path("backend/src/telemetry_task/tests.rs")
FILTER = "telemetry_task::tests::launch_gate"
MODES = ("normal", "test_fire")
TAG = "LAUNCH_GATE|"


def export(ref: str, into: Path) -> None:
    """The tree of `ref`, without git state."""
    archive = subprocess.run(
        ["git", "-C", str(ROOT), "archive", "--format=tar", ref],
        check=True,
        capture_output=True,
    ).stdout
    into.mkdir(parents=True)
    with tempfile.TemporaryFile() as handle:
        handle.write(archive)
        handle.seek(0)
        with tarfile.open(fileobj=handle) as tar:
            tar.extractall(into, filter="data")
    # git archive stamps every file with the commit time. Cargo decides by file
    # times, so with a shared CARGO_TARGET_DIR it could take a library built
    # from newer sources as current: every exported file is new now.
    for path in into.rglob("*"):
        if path.is_file():
            os.utime(path)


def install_test(tree: Path) -> None:
    """Put this checkout's trace test into `tree` and register it."""
    shutil.copyfile(ROOT / TEST_FILE, tree / TEST_FILE)
    tests = tree / TESTS_RS
    text = tests.read_text()
    if "mod launch_gate;" not in text:
        if "mod launch_core;\n" not in text:
            raise SystemExit(f"{tests}: no `mod launch_core;` to put the gate after")
        text = text.replace("mod launch_core;\n", "mod launch_core;\nmod launch_gate;\n", 1)
        tests.write_text(text)


def run(tree: Path, label: str, out: Path) -> tuple[list[str], list[str]]:
    """Trace lines and failed cases of one version."""
    lines: list[str] = []
    failed: list[str] = []
    log = out / f"{safe(label)}.log"
    with log.open("w") as handle:
        for mode in MODES:
            env = dict(os.environ)
            env.pop("GS_TEST_STATION_MODE", None)
            if mode != "normal":
                env["GS_TEST_STATION_MODE"] = mode
            result = subprocess.run(
                ["cargo", "test", "-p", "groundstation_backend", FILTER, "--",
                 "--test-threads=1", "--nocapture"],
                cwd=tree,
                env=env,
                capture_output=True,
                text=True,
            )
            handle.write(f"===== {mode} (exit {result.returncode})\n")
            handle.write(result.stdout)
            handle.write(result.stderr)
            if "could not compile" in result.stderr or "error[E" in result.stderr:
                print(f"{label}: build failed, see {log}", file=sys.stderr)
                sys.exit(2)
            for raw in result.stdout.splitlines():
                at = raw.find(TAG)
                if at >= 0:
                    lines.append(raw[at:])
                if raw.startswith("test ") and raw.rstrip().endswith("FAILED"):
                    failed.append(f"{mode}: {raw.split()[1]}")
            if "0 passed" in result.stdout and "launch_gate" not in result.stdout:
                failed.append(f"{mode}: no gate case ran")
    # Each case's lines appear twice (child output, then the parent's copy of
    # it): keep one.
    seen: list[str] = []
    for line in lines:
        seen.append(line)
    unique = dedupe_runs(seen)
    (out / f"{safe(label)}.trace").write_text("\n".join(unique) + "\n")
    return unique, failed


def dedupe_runs(lines: list[str]) -> list[str]:
    """One copy of each (case, mode) block, the first."""
    blocks: dict[tuple[str, str], list[str]] = {}
    order: list[tuple[str, str]] = []
    current: tuple[str, str] | None = None
    done: set[tuple[str, str]] = set()
    for line in lines:
        parts = line.split("|")
        key = (parts[1], parts[2])
        if key != current:
            if current is not None:
                done.add(current)
            current = key
            if key in done:
                continue
        if key in done:
            continue
        if key not in blocks:
            blocks[key] = []
            order.append(key)
        blocks[key].append(line)
    return [line for key in order for line in blocks[key]]


def safe(label: str) -> str:
    return "".join(c if c.isalnum() or c in "-_." else "_" for c in label)


def parse(lines: list[str]) -> dict[tuple[str, str], list[tuple[str, int | None, str]]]:
    """Per (case, mode): (kind, time or None, the rest that must be equal)."""
    out: dict[tuple[str, str], list[tuple[str, int | None, str]]] = {}
    for line in lines:
        parts = line.split("|")
        key, kind, rest = (parts[1], parts[2]), parts[3], parts[4:]
        if kind in ("PKT", "NOTE", "RAW"):
            entry = (kind, int(rest[0]), "|".join(rest[1:]))
        elif kind == "PRESS":
            entry = (kind, int(rest[1]), rest[0])
        else:
            entry = (kind, None, "|".join(rest))
        out.setdefault(key, []).append(entry)
    return out


def compare(reference, other, tolerance: int) -> list[str]:
    diffs: list[str] = []
    for key in sorted(set(reference) | set(other)):
        a, b = reference.get(key), other.get(key)
        name = f"{key[0]}/{key[1]}"
        if a is None or b is None:
            diffs.append(f"{name}: present in only one version")
            continue
        for kind in ("PKT", "NOTE", "STATE", "PRESS", "RAW"):
            xs = [e for e in a if e[0] == kind]
            ys = [e for e in b if e[0] == kind]
            for i in range(max(len(xs), len(ys))):
                x = xs[i] if i < len(xs) else None
                y = ys[i] if i < len(ys) else None
                if x is None or y is None:
                    diffs.append(f"{name} {kind} #{i}: {fmt(x)} <> {fmt(y)}")
                elif x[2] != y[2]:
                    diffs.append(f"{name} {kind} #{i}: {fmt(x)} <> {fmt(y)}")
                elif x[1] is not None and abs(x[1] - y[1]) > tolerance:
                    diffs.append(
                        f"{name} {kind} #{i}: time {x[1]} ms <> {y[1]} ms (> {tolerance} ms): {x[2]}"
                    )
    return diffs


def fmt(entry) -> str:
    if entry is None:
        return "(none)"
    kind, at, rest = entry
    return f"[{at} ms] {rest}" if at is not None else rest


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--ref", action="append", default=[], help="git revision to compare")
    parser.add_argument("--current", action="store_true", help="also this checkout as it is")
    parser.add_argument("--out", type=Path, default=ROOT / "target" / "launch-gate")
    parser.add_argument("--tolerance-ms", type=int, default=400)
    args = parser.parse_args()
    versions = list(args.ref) + (["current"] if args.current else [])
    if len(versions) < 2:
        parser.error("name at least two versions (--ref ... / --current)")
    args.out.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="launch-gate-"))
    traces = {}
    failures = {}
    try:
        for label in versions:
            if label == "current":
                tree = ROOT
            else:
                tree = work / safe(label)
                export(label, tree)
                install_test(tree)
            if label == "current":
                install_test_check(tree)
            print(f"== {label}: building and tracing", flush=True)
            lines, failed = run(tree, label, args.out)
            traces[label] = parse(lines)
            failures[label] = failed
            if label != "current":
                shutil.rmtree(tree)
    finally:
        shutil.rmtree(work, ignore_errors=True)
    reference = versions[0]
    status = 0
    summary = []
    for label in versions:
        cases = len(traces[label])
        summary.append(f"{label}: {cases} case/mode traces, failed cases: {failures[label] or 'none'}")
        if failures[label] or cases == 0:
            status = 1
    for label in versions[1:]:
        diffs = compare(traces[reference], traces[label], args.tolerance_ms)
        if diffs:
            status = 1
            summary.append(f"{label} vs {reference}: {len(diffs)} difference(s)")
            summary.extend(f"  {d}" for d in diffs)
        else:
            summary.append(f"{label} vs {reference}: IDENTICAL")
    text = "\n".join(summary)
    (args.out / "summary.txt").write_text(text + "\n")
    print(text)
    print(f"traces and logs: {args.out}")
    return status


def install_test_check(tree: Path) -> None:
    if "mod launch_gate;" not in (tree / TESTS_RS).read_text():
        raise SystemExit("this checkout does not register the launch gate test")


if __name__ == "__main__":
    sys.exit(main())
