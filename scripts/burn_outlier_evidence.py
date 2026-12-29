#!/usr/bin/env python3
"""Evidence for the burn report's KG1000 reading screen: the same recorded
fires through several versions of the station, side by side.

  python3 scripts/burn_outlier_evidence.py --ref 6c81d865 --ref d6f5a974 --current \\
      --out ~/burn-outlier-evidence RECORDING [RECORDING ...]

  RECORDING       a capture folder (with manifest.json, DAQ/HTFP SD files) or a
                  station recording .db; read only, never copied
  --ref REF       a git revision of this repository (exported with git archive)
  --current       this checkout as it is (with uncommitted changes)
  --out DIR       where the JSON, the logs and table.md go; keep it outside
                  the repository (recordings are not public data)
  --keep-targets  keep the exported versions' build folders (default: removed)

Each version gets backend/src/burn_report/evidence.rs from this checkout (a
test that is ignored unless asked for) and runs it: for every recording the
report's total impulse, peak thrust, burn time, lower-bound mark and flags,
and every KG1000 reading the report left out of its window with the reason.
A version from before the screen was written down (scripts' `VARIANTS`) gets
a copy of the rule it had, so its drops are listed by the same reasons; one
from before the marks of unreliable readings (`burn_report/marks.rs`) gets
the screen without them. The current version applies the marks the shipped
fire archive seeds carry (reason `marked`).

The first version is the reference; table.md lists every fire's numbers per
version, the drops by reason and their time ranges, and the fires whose
numbers changed against the reference (impulse or peak by more than 0.5 %,
burn time by 0.05 s or more).

Builds: the versions build one after another in one folder inside
CARGO_TARGET_DIR (or target/), burn-evidence, removed at the end unless
--keep-targets.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EVIDENCE = Path("backend/src/burn_report/evidence.rs")
BURN_REPORT = Path("backend/src/burn_report.rs")
THRUST = Path("backend/src/burn_report/thrust.rs")
TEST = "burn_report::evidence::burn_outlier_evidence"
BEGIN, END = "// evidence-screen-begin", "// evidence-screen-end"

# The rule of the versions before `thrust::screen_kg1000`: rails outside the
# valid range, readings within 60 ms of one, readings more than 40 kg or 35 %
# from their 7-reading median. `{valid}`, `{prepare}` and `{rating}` differ.
OLD_SCREEN = """
fn screen(_inputs: &Inputs, _t0: i64, window: &[(f64, f64, Option<f64>)]) -> Vec<Drop> {
    let (lo, hi) = {valid};
    let raw: Vec<(f64, f64)> = window
        .iter()
        .map(|&(t, v, above)| (t, if above.is_some() { f64::INFINITY } else { v }))
        .collect();
    let ok = |v: f64| v > lo && v < hi;
    let rails: Vec<f64> = raw.iter().filter(|p| !ok(p.1)).map(|p| p.0).collect();
    let valid: Vec<(f64, f64)> = raw.iter().copied().filter(|p| ok(p.1)).collect();
    let mut out: Vec<Drop> = raw
        .iter()
        .filter(|p| !ok(p.1))
        .map(|p| Drop { t_s: p.0, value: p.1, reason: "rail".into() })
        .collect();
    for (i, &(t, v)) in valid.iter().enumerate() {
        let lo_i = i.saturating_sub(3);
        let hi_i = (i + 4).min(valid.len());
        let mut w: Vec<f64> = valid[lo_i..hi_i].iter().map(|p| p.1).collect();
        w.sort_by(|a, b| a.total_cmp(b));
        let n = w.len();
        let m = if n % 2 == 1 { w[n / 2] } else { 0.5 * (w[n / 2 - 1] + w[n / 2]) };
        let reason = if rails.iter().any(|r| (r - t).abs() <= 0.06) {
            "near_rail"
        } else if (v - m).abs() > 40f64.max(0.35 * m.abs()) {
            "outlier"
        } else {
            continue;
        };
        out.push(Drop { t_s: t, value: v, reason: reason.into() });
    }
    out.sort_by(|a, b| a.t_s.total_cmp(&b.t_s));
    out
}

fn prepare(inputs: &mut Inputs) {
    {prepare}
}

fn rating(inputs: &Inputs, s: &Sample) -> Option<f64> {
    {rating}
}
"""

# The versions with `thrust::screen_kg1000` but from before the marks of
# unreliable readings (`burn_report/marks.rs`): the screen without them.
SCREEN_NO_MARKS = """
fn screen(inputs: &Inputs, _t0: i64, window: &[(f64, f64, Option<f64>)]) -> Vec<Drop> {
    let raw: Vec<(f64, f64)> = window
        .iter()
        .map(|&(t, v, above)| (t, if above.is_some() { f64::INFINITY } else { v }))
        .collect();
    thrust::screen_kg1000(&raw, &inputs.thrust_config())
        .dropped
        .into_iter()
        .map(|(t_s, value, reason)| Drop { t_s, value, reason: reason.to_owned() })
        .collect()
}

fn prepare(inputs: &mut Inputs) {
    inputs.set_station_ratings();
}

fn rating(inputs: &Inputs, s: &Sample) -> Option<f64> {
    inputs.kg1000_rating(s.source).filter(|r| s.value > *r)
}
"""

VARIANTS = {
    # dev before the ratings: every reading from 600 kg up was a rail.
    "fixed_600": dict(valid="(-50.0, 600.0)", prepare="let _ = inputs;",
                      rating="let _ = (inputs, s);\n    None"),
    # the ratings with the 85 % approach rule (a reading above its rating is
    # handed over as +inf).
    "rated": dict(valid="(-50.0, f64::INFINITY)", prepare="inputs.set_station_ratings();",
                  rating="inputs.kg1000_rating(s.source).filter(|r| s.value > *r)"),
}


def variant(tree: Path) -> str | None:
    """Which copied rule a version needs; None: it has the screen and the
    marks itself."""
    if "fn screen_kg1000" in (tree / THRUST).read_text():
        return None if "fn thrust_config_at" in (tree / BURN_REPORT).read_text() else "no_marks"
    return "rated" if "kg1000_rated_kg" in (tree / BURN_REPORT).read_text() else "fixed_600"


def evidence_source(tree: Path) -> str:
    """This checkout's evidence test, with the screen of `tree`'s rule."""
    text = (ROOT / EVIDENCE).read_text()
    kind = variant(tree)
    if kind is None:
        return text
    start, end = text.index(BEGIN), text.index(END)
    body = SCREEN_NO_MARKS if kind == "no_marks" else OLD_SCREEN
    for key, value in VARIANTS.get(kind, {}).items():
        body = body.replace("{" + key + "}", value)
    return text[: start + len(BEGIN)] + "\n" + body.strip("\n") + "\n" + text[end:]


def install(tree: Path) -> None:
    (tree / EVIDENCE).write_text(evidence_source(tree))
    path = tree / BURN_REPORT
    text = path.read_text()
    if "mod evidence;" not in text:
        anchor = "#[cfg(test)]\nmod htfp_only_tests;\n"
        if anchor not in text:
            raise SystemExit(f"{path}: no `mod htfp_only_tests;` to put the evidence after")
        text = text.replace(anchor, "#[cfg(test)]\nmod evidence;\n" + anchor, 1)
        path.write_text(text)


def export(ref: str, into: Path) -> None:
    archive = subprocess.run(["git", "-C", str(ROOT), "archive", "--format=tar", ref],
                             check=True, capture_output=True).stdout
    into.mkdir(parents=True)
    with tempfile.TemporaryFile() as handle:
        handle.write(archive)
        handle.seek(0)
        with tarfile.open(fileobj=handle) as tar:
            tar.extractall(into, filter="data")
    # Cargo decides by file times: every exported file is new now.
    for path in into.rglob("*"):
        if path.is_file():
            os.utime(path)


def safe(label: str) -> str:
    return "".join(c if c.isalnum() or c in "-_." else "_" for c in label)


def target_dir(label: str) -> str:
    base = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
    return str(base / "burn-evidence")


def run(tree: Path, label: str, recordings: list[str], out: Path) -> dict[str, dict]:
    folder = out / safe(label)
    shutil.rmtree(folder, ignore_errors=True)
    env = dict(os.environ, CARGO_TARGET_DIR=target_dir(label),
               BURN_EVIDENCE_PATHS=";".join(recordings), BURN_EVIDENCE_OUT=str(folder))
    result = subprocess.run(
        ["cargo", "test", "-p", "groundstation_backend", "--", "--ignored", "--exact", TEST],
        cwd=tree, env=env, capture_output=True, text=True)
    (out / f"{safe(label)}.log").write_text(result.stdout + result.stderr)
    if result.returncode != 0:
        raise SystemExit(f"{label}: the evidence run failed, see {out / (safe(label) + '.log')}")
    return {p.stem: json.loads(p.read_text()) for p in sorted(folder.glob("*.json"))}


def ranges(drops: list[dict], gap_s: float = 0.1) -> list[str]:
    """Drops as time ranges: `T+a…b s n× reasons`."""
    out, cur = [], []
    for d in sorted(drops, key=lambda d: d["t_s"]):
        if cur and d["t_s"] - cur[-1]["t_s"] > gap_s:
            out.append(cur)
            cur = []
        cur.append(d)
    if cur:
        out.append(cur)

    def text(group):
        kinds = sorted({d["reason"] for d in group})
        a, b = group[0]["t_s"], group[-1]["t_s"]
        span = f"T{a:+.3f}" if a == b else f"T{a:+.3f}…{b:+.3f}"
        return f"{span} s {len(group)}× {'/'.join(kinds)}"
    return [text(g) for g in out]


def by_reason(drops: list[dict]) -> str:
    counts: dict[str, int] = {}
    for d in drops:
        counts[d["reason"]] = counts.get(d["reason"], 0) + 1
    return ", ".join(f"{k} {v}" for k, v in sorted(counts.items())) or "none"


def changed(ref: dict, other: dict) -> list[str]:
    """How `other`'s numbers differ from the reference's (empty: the same)."""
    if "error" in ref or "error" in other:
        a, b = ref.get("error"), other.get("error")
        return [] if a == b else [f"no report: {a!r} -> {b!r}"]
    out = []
    for key, unit, tol in (("total_impulse_ns", "N·s", 0.005), ("peak_thrust_n", "N", 0.005)):
        a, b = ref[key], other[key]
        if abs(b - a) > tol * max(abs(a), 1.0):
            out.append(f"{key} {a:.0f} -> {b:.0f} {unit} ({(b - a) / max(abs(a), 1.0):+.1%})")
    if abs(other["burn_time_s"] - ref["burn_time_s"]) >= 0.05 - 1e-9:
        out.append(f"burn_time_s {ref['burn_time_s']:.2f} -> {other['burn_time_s']:.2f}")
    if ref["impulse_lower_bound"] != other["impulse_lower_bound"]:
        out.append(f"impulse_lower_bound {ref['impulse_lower_bound']} -> {other['impulse_lower_bound']}")
    return out


def table(labels: list[str], results: dict[str, dict[str, dict]]) -> str:
    fires = sorted({name for r in results.values() for name in r})
    lines = ["# KG1000 reading screen: recorded fires per version", "",
             f"Versions: {', '.join(labels)} (the first is the reference).", ""]
    changes = []
    for name in fires:
        lines += [f"## {name}", "",
                  "| version | impulse N·s | peak N | burn s | lower bound | drops by reason | drop ranges |",
                  "|---|---|---|---|---|---|---|"]
        for label in labels:
            r = results[label].get(name)
            if r is None:
                lines.append(f"| {label} | not run | | | | | |")
            elif "error" in r:
                lines.append(f"| {label} | no report: {r['error']} | | | | | |")
            else:
                lines.append(
                    f"| {label} | {r['total_impulse_ns']:.0f} | {r['peak_thrust_n']:.0f} | "
                    f"{r['burn_time_s']:.2f} | {'yes' if r['impulse_lower_bound'] else 'no'} | "
                    f"{by_reason(r['drops'])} | {'; '.join(ranges(r['drops'])) or '-'} |")
        lines.append("")
        ref = results[labels[0]].get(name)
        for label in labels[1:]:
            other = results[label].get(name)
            if ref is not None and other is not None:
                diff = changed(ref, other)
                if diff:
                    changes.append(f"- {name}, {label}: " + "; ".join(diff))
    lines += ["## Numbers that changed against the reference", ""] + (changes or ["- none"]) + [""]
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("recordings", nargs="+")
    parser.add_argument("--ref", action="append", default=[])
    parser.add_argument("--current", action="store_true")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--keep-targets", action="store_true")
    args = parser.parse_args()
    out = args.out.resolve()
    if out == ROOT or ROOT in out.parents:
        parser.error("--out must be outside the repository")
    labels = list(args.ref) + (["current"] if args.current else [])
    if not labels:
        parser.error("name at least one --ref or --current")
    recordings = [str(Path(p).resolve()) for p in args.recordings]
    out.mkdir(parents=True, exist_ok=True)
    results: dict[str, dict[str, dict]] = {}
    with tempfile.TemporaryDirectory(prefix="burn-evidence-") as tmp:
        for label in labels:
            if label == "current":
                tree = Path(tmp) / "current"
                shutil.copytree(ROOT, tree, ignore=shutil.ignore_patterns("target", ".git"))
            else:
                tree = Path(tmp) / safe(label)
                export(label, tree)
            install(tree)
            print(f"== {label}: building and running", flush=True)
            results[label] = run(tree, label, recordings, out)
    if not args.keep_targets:
        shutil.rmtree(target_dir(labels[0]), ignore_errors=True)
    text = table(labels, results)
    (out / "table.md").write_text(text)
    print(f"table: {out / 'table.md'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
