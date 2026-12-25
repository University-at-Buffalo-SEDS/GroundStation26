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
  --tolerance-ms  allowed difference of a packet's or note's time (default 50)
  --press-bound-ms  allowed difference of the press's own times (default 250)
  --keep-targets  keep the exported versions' build folders (default: removed)

The first version named is the reference; every other is compared with it.
Exit status 0: every version built, every case ran and passed in every mode,
and all traces are equal; 1: the traces differ (the summary lists how);
2: a version could not be built, a cargo run failed (a failed case included),
or a case or mode is missing from a version's traces. With status 2 nothing
is compared and IDENTICAL is never printed.

The cases expected are read from the trace test (its `gate!(name, Case)`
lines) and must all appear in both modes in every version.

Equal means: the same packets in the same order with the same type, sender,
endpoints and payload; the same notifications in the same order; the same
state lines; the same presses; packet and note times after the press within
the tolerance. Times after the press are measured from the moment the first
press returned, so a press that takes longer under load shifts nothing after
it. Entries written during the press itself (before it returned, in both
versions) are compared by count, order, kind and payload; their times only
show how long the press's own work (disk writes included) took on this
machine, so they need to agree only within --press-bound-ms (default 250),
as does the time the press took to return. Their gaps are reported in their
own section (PRESS-INTERNAL TIMES), so a slowdown below the bound stays
visible. An entry inside the press in one version only is compared by its
time from the press like any other, so a move out of the press fails.

Load: the runs use real time. When the only differences of a version are
times, that version and the reference are traced once more (the reference
once for all versions) and the second runs decide; packets, order, payloads,
notes and states are never retried.

Expected notes: scripts/launch_gate_expected.json lists operator notes that
the version under test (the last version named) may add: each entry is kind
NOTE and an exact text prefix. A matching note in that version, with no note
of the same prefix in the reference's trace of that case, is left out of the
comparison and listed under EXPECTED NOTES; the verdict then reads
"IDENTICAL (commands, packets, states); N expected notes". Any other note,
and any packet, state, press, order or payload difference, still counts.
Only kind NOTE is accepted; any other entry makes the gate exit 2.

Builds: every version builds in its own folder inside CARGO_TARGET_DIR (or
target/): launch-gate-<version>, and launch-gate-current for this checkout.
No version ever shares a build folder with another, or with a plain cargo
run. Exported versions' folders are removed at the end unless --keep-targets.
Nothing here opens hardware, a serial port or the network beyond what cargo
itself needs.
"""
from __future__ import annotations

import argparse
import json
import os
import re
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
# The mode names the trace lines carry.
MODE_LABELS = {"normal": "Normal", "test_fire": "TestFire"}
TAG = "LAUNCH_GATE|"
EXPECTED_FILE = ROOT / "scripts" / "launch_gate_expected.json"


class BuildFailed(Exception):
    pass


def expected_cases(test_source: str) -> set[tuple[str, str]]:
    """Every (case, mode) the trace test must produce."""
    cases = re.findall(r"^gate!\(\s*\w+\s*,\s*(\w+)\s*\);", test_source, re.MULTILINE)
    if not cases:
        raise SystemExit(f"{TEST_FILE}: no gate!(name, Case) lines")
    return {(case, MODE_LABELS[mode]) for case in cases for mode in MODES}


def load_expected_notes(path: Path) -> list[str]:
    """The note prefixes the version under test may add. Only kind NOTE."""
    data = json.loads(path.read_text())
    prefixes = []
    for entry in data.get("notes", []):
        if entry.get("kind") != "NOTE":
            raise ValueError(f"{path}: only kind NOTE can be expected, not {entry.get('kind')!r}")
        prefix = entry.get("prefix") or ""
        if not prefix.strip():
            raise ValueError(f"{path}: an expected note needs a text prefix")
        prefixes.append(prefix)
    return prefixes


def split_expected(reference, other, prefixes):
    """`other` without the expected notes it adds, and those notes."""
    if not prefixes:
        return other, []
    kept = {}
    matched = []
    for key, entries in other.items():
        in_reference = {
            prefix
            for e in reference.get(key, [])
            if e[0] == "NOTE"
            for prefix in prefixes
            if e[2].startswith(prefix)
        }
        kept[key] = []
        for entry in entries:
            prefix = next((p for p in prefixes if entry[0] == "NOTE" and entry[2].startswith(p)), None)
            if prefix is not None and prefix not in in_reference:
                matched.append(f"{key[0]}/{key[1]} {fmt(entry)}")
            else:
                kept[key].append(entry)
    return kept, matched


def target_dir(label: str) -> str:
    """The version's own build folder."""
    base = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
    return str(base / f"launch-gate-{safe(label)}")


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
    """Trace lines and failures (failed cases, failed cargo runs) of one
    version. Raises BuildFailed when it does not build."""
    lines: list[str] = []
    failed: list[str] = []
    log = out / f"{safe(label)}.log"
    with log.open("w") as handle:
        for mode in MODES:
            env = dict(os.environ)
            env.pop("GS_TEST_STATION_MODE", None)
            env["CARGO_TARGET_DIR"] = target_dir(label)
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
            if (
                "could not compile" in result.stderr
                or "error[E" in result.stderr
                or (result.returncode != 0 and "test result:" not in result.stdout)
            ):
                raise BuildFailed(f"{label} ({mode}): build failed, see {log}")
            if result.returncode != 0:
                failed.append(f"{mode}: cargo exit {result.returncode}")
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


def press_ms(entries) -> int:
    """When the first press returned (0 if the case has no press)."""
    return next((e[1] for e in entries if e[0] == "PRESS" and e[2] == "first"), 0)


def from_press(at: int, press: int) -> int:
    """Signed time from the moment the press returned (negative: during it)."""
    return at - press


PRESS_BOUND_MS = 250


def compare(
    reference, other, tolerance: int, spread=None, press_bound: int = PRESS_BOUND_MS
) -> list[tuple[bool, str]]:
    """(time only, text) for every difference. The time gaps of entries
    written during the press go to `spread` (case, kind, index, ms, ms)."""
    diffs: list[tuple[bool, str]] = []
    for key in sorted(set(reference) | set(other)):
        a, b = reference.get(key), other.get(key)
        name = f"{key[0]}/{key[1]}"
        if a is None or b is None:
            diffs.append((False, f"{name}: present in only one version"))
            continue
        pa, pb = press_ms(a), press_ms(b)
        if abs(pa - pb) > press_bound:
            diffs.append((
                True,
                f"{name} PRESS first: returned after {pa} ms <> {pb} ms (> {press_bound} ms)",
            ))
        for kind in ("PKT", "NOTE", "STATE", "PRESS", "RAW"):
            xs = [e for e in a if e[0] == kind]
            ys = [e for e in b if e[0] == kind]
            for i in range(max(len(xs), len(ys))):
                x = xs[i] if i < len(xs) else None
                y = ys[i] if i < len(ys) else None
                if x is None or y is None or x[2] != y[2]:
                    diffs.append((False, f"{name} {kind} #{i}: {fmt(x)} <> {fmt(y)}"))
                    continue
                if x[1] is None or (kind == "PRESS" and x[2] == "first"):
                    continue
                if x[1] < pa and y[1] < pb:
                    if spread is not None:
                        spread.append((name, kind, i, x[1], y[1]))
                    if abs(x[1] - y[1]) > press_bound:
                        diffs.append((
                            True,
                            f"{name} {kind} #{i}: during the press at {x[1]} ms <> {y[1]} ms "
                            f"(> {press_bound} ms): {x[2]}",
                        ))
                    continue
                rx, ry = from_press(x[1], pa), from_press(y[1], pb)
                if abs(rx - ry) > tolerance:
                    diffs.append((
                        True,
                        f"{name} {kind} #{i}: time {rx} ms <> {ry} ms from the press "
                        f"(> {tolerance} ms): {x[2]}",
                    ))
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
    parser.add_argument("--tolerance-ms", type=int, default=50)
    parser.add_argument("--press-bound-ms", type=int, default=PRESS_BOUND_MS)
    parser.add_argument("--keep-targets", action="store_true")
    args = parser.parse_args()
    versions = list(args.ref) + (["current"] if args.current else [])
    if len(versions) < 2:
        parser.error("name at least two versions (--ref ... / --current)")
    args.out.mkdir(parents=True, exist_ok=True)
    expected = expected_cases((ROOT / TEST_FILE).read_text())
    try:
        notes = load_expected_notes(EXPECTED_FILE)
    except (OSError, ValueError) as error:
        return report(args.out, [f"expected notes: {error}", "NOT COMPARED"], 2)
    work = Path(tempfile.mkdtemp(prefix="launch-gate-"))
    traces = {}
    failures = {}
    trees = {}
    try:
        for label in versions:
            if label == "current":
                tree = ROOT
            else:
                tree = work / safe(label)
                try:
                    export(label, tree)
                except subprocess.CalledProcessError as error:
                    detail = error.stderr.decode(errors="replace").strip()
                    return report(args.out, [f"{label}: git archive failed: {detail}", "NOT COMPARED"], 2)
                install_test(tree)
            if label == "current":
                install_test_check(tree)
            print(f"== {label}: building and tracing", flush=True)
            try:
                lines, failed = run(tree, label, args.out)
            except BuildFailed as error:
                return report(args.out, [f"{error}", "NOT COMPARED: a version did not build"], 2)
            traces[label] = parse(lines)
            failures[label] = failed
            trees[label] = tree

        def rerun(label):
            print(f"== {label}: only times differ, tracing once more", flush=True)
            try:
                lines, failed = run(trees[label], f"{label}", args.out)
            except BuildFailed:
                return None
            return parse(lines), failed

        return summarize(
            versions, traces, failures, expected, args.tolerance_ms, args.out, rerun, notes,
            args.press_bound_ms,
        )
    finally:
        shutil.rmtree(work, ignore_errors=True)
        if not args.keep_targets:
            for label in versions:
                if label != "current":
                    shutil.rmtree(target_dir(label), ignore_errors=True)


def summarize(
    versions, traces, failures, expected, tolerance: int, out: Path, rerun=None, notes=(),
    press_bound: int = PRESS_BOUND_MS,
) -> int:
    reference = versions[0]
    summary = []
    incomplete = False
    for label in versions:
        cases = len(traces[label])
        missing = sorted(expected - set(traces[label]))
        summary.append(f"{label}: {cases} case/mode traces, failed cases: {failures[label] or 'none'}")
        if missing:
            summary.append(f"  missing: {', '.join('/'.join(key) for key in missing)}")
        if failures[label] or missing:
            incomplete = True
    if incomplete:
        summary.append("NOT COMPARED: a version failed or is missing cases")
        return report(out, summary, 2)
    status = 0
    rerun_done: set[str] = set()
    under_test = versions[-1]

    def compared(label):
        prefixes = notes if label == under_test else ()
        other, matched = split_expected(traces[reference], traces[label], prefixes)
        spread.clear()
        return compare(traces[reference], other, tolerance, spread, press_bound), matched

    spread: list = []

    for label in versions[1:]:
        diffs, matched = compared(label)
        if diffs and rerun is not None and all(time_only for time_only, _ in diffs):
            summary.append(f"{label} vs {reference}: only times differ ({len(diffs)}); both traced once more")
            for name in ([reference] if reference not in rerun_done else []) + [label]:
                again = rerun(name)
                if again is None or again[1] or expected - set(again[0]):
                    summary.append(f"NOT COMPARED: the second run of {name} failed or is missing cases")
                    return report(out, summary, 2)
                traces[name] = again[0]
                rerun_done.add(name)
            diffs, matched = compared(label)
        if spread:
            worst = max(spread, key=lambda e: abs(e[3] - e[4]))
            gap = abs(worst[3] - worst[4])
            summary.append(
                f"PRESS-INTERNAL TIMES ({label} vs {reference}, checked against the {press_bound} ms press bound): "
                f"{len(spread)} entries, largest gap {gap} ms "
                f"({worst[0]} {worst[1]} #{worst[2]}: {worst[3]} ms <> {worst[4]} ms from the press start)"
            )
            summary.extend(
                f"  {e[0]} {e[1]} #{e[2]}: {e[3]} ms <> {e[4]} ms"
                for e in spread
                if abs(e[3] - e[4]) > tolerance
            )
        if matched:
            summary.append(f"EXPECTED NOTES ({label}, scripts/launch_gate_expected.json): {len(matched)}")
            summary.extend(f"  {text}" for text in matched)
        if diffs:
            status = 1
            summary.append(f"{label} vs {reference}: {len(diffs)} difference(s)")
            summary.extend(f"  {text}" for _, text in diffs)
        elif matched:
            summary.append(
                f"{label} vs {reference}: IDENTICAL (commands, packets, states); "
                f"{len(matched)} expected notes"
            )
        else:
            summary.append(f"{label} vs {reference}: IDENTICAL")
    return report(out, summary, status)


def report(out: Path, summary: list[str], status: int) -> int:
    text = "\n".join(summary)
    (out / "summary.txt").write_text(text + "\n")
    print(text)
    print(f"traces and logs: {out}")
    return status


def install_test_check(tree: Path) -> None:
    if "mod launch_gate;" not in (tree / TESTS_RS).read_text():
        raise SystemExit("this checkout does not register the launch gate test")


if __name__ == "__main__":
    sys.exit(main())
