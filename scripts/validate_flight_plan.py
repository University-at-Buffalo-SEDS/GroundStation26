#!/usr/bin/env python3
"""Validate the flight planner end to end (docs/flight-validation.md).

For each generated scenario the station's planner solves the fill for a target
apogee on a forecast, the plan flies it (trajectory, apogee band, 95 % landing
ellipse), an "actual" flight flies the same fill on the day's true weather with
the motor, drag and recovery as they really were, and the two are compared.
The loss-of-signal estimate is cut along every actual flight, with and without
the winds the flight measured. Then the station's recordings are replayed: the
committed IGT mock flights, the fire archive's test fires and, with --data, a
station's data folder (its accepted fires and recorded flights).

Engines for the actual flight:

  station    the planner's own model with the injected variations and gusts (fast)
  flightsim  tools/flight_profile/flightsim.py: the firmware simulator's flight
             profile model (rail, weathercocking, ejection and opening shocks,
             canopy swing, touchdown); slower, independent of the planner's code

  python3 scripts/validate_flight_plan.py                      # 24 cases, station engine, physics motor
  python3 scripts/validate_flight_plan.py --engine flightsim --cases 12
  python3 scripts/validate_flight_plan.py --engine both --motor scaling --report /tmp/v.json
  python3 scripts/validate_flight_plan.py --data /path/to/station/data   # replay a station's records
  python3 scripts/validate_flight_plan.py --engine flightsim --write-sample  # refresh the committed sample

Runs locally (org GitHub Actions are disabled); nothing touches hardware, serial
ports or the network. The Rust side is `cargo test --release
flight_validation::tests::cli -- --ignored`, configured by GS_VALIDATION_* variables.
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SAMPLE = ROOT / "backend" / "src" / "flight_validation" / "fixtures" / "flightsim_sample.json"
TRUTH = ROOT / "tools" / "flight_profile" / "validation_truth.py"


def cargo(env: dict[str, str], release: bool) -> int:
    cmd = ["cargo", "test", "-p", "groundstation_backend"]
    if release:
        cmd.append("--release")
    cmd += ["flight_validation::tests::cli", "--", "--ignored", "--nocapture", "--test-threads=1"]
    full = dict(os.environ)
    full.update(env)
    proc = subprocess.run(cmd, cwd=ROOT, env=full, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    keep = False
    for line in proc.stdout.splitlines():
        # libtest prints the test's name in front of its first output line.
        if line.startswith("test ") and " ... " in line and not line.endswith((" ok", " ignored", "FAILED")):
            line = line.split(" ... ", 1)[1]
        # The harness's own output: the report tables and the replay lines.
        if line.startswith(("==", "  ", "report written", "sample written")) or "jobs written" in line:
            keep = True
        if line.startswith("test ") or line.startswith("running ") or line.startswith("successes"):
            keep = False
        if keep:
            print(line)
    if proc.returncode != 0:
        print(proc.stdout[-4000:], file=sys.stderr)
    return proc.returncode


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0],
                                 formatter_class=argparse.RawDescriptionHelpFormatter, epilog=__doc__)
    ap.add_argument("--engine", choices=("station", "flightsim", "both"), default="station")
    ap.add_argument("--cases", type=int, default=24)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--motor", choices=("physics", "scaling"), default="physics")
    ap.add_argument("--samples", type=int, default=50, help="Monte Carlo flights per plan (landing ellipse)")
    ap.add_argument("--dt", type=float, default=0.002, help="flightsim integration step (s)")
    ap.add_argument("--report", help="write the JSON report here (both engines: <name>.station/.flightsim)")
    ap.add_argument("--data", help="a station data folder to replay (fire_archive/, model_learning/flights/)")
    ap.add_argument("--debug", action="store_true", help="debug build (faster to compile, slower to run)")
    ap.add_argument("--write-sample", action="store_true",
                    help="flightsim: rewrite the committed sample the regression test checks")
    a = ap.parse_args(argv)
    base = {
        "GS_VALIDATION_CASES": str(a.cases), "GS_VALIDATION_SEED": str(a.seed),
        "GS_VALIDATION_MOTOR": a.motor, "GS_VALIDATION_SAMPLES": str(a.samples),
        "GS_VALIDATION_DT": str(a.dt),
    }
    if a.data:
        base["GS_VALIDATION_DATA"] = str(Path(a.data).resolve())
    release = not a.debug
    engines = ["station", "flightsim"] if a.engine == "both" else [a.engine]
    status = 0
    for engine in engines:
        env = dict(base)
        if a.report:
            env["GS_VALIDATION_REPORT"] = a.report if len(engines) == 1 else f"{a.report}.{engine}"
        if engine == "station":
            env["GS_VALIDATION_STAGE"] = "station"
            status |= cargo(env, release)
            continue
        with tempfile.TemporaryDirectory(prefix="gs-validation-") as tmp:
            jobs, truth = Path(tmp) / "jobs.json", Path(tmp) / "truth.json"
            stage = {k: v for k, v in env.items() if k not in ("GS_VALIDATION_REPORT", "GS_VALIDATION_DATA")}
            stage.update({"GS_VALIDATION_STAGE": "export", "GS_VALIDATION_JOBS": str(jobs)})
            if cargo(stage, release):
                return 1
            print(f"flying {a.cases} actual flights through flightsim.py ...", flush=True)
            r = subprocess.run([sys.executable, str(TRUTH), str(jobs), str(truth), "--dt", str(a.dt)], cwd=ROOT)
            if r.returncode:
                return r.returncode
            env.update({"GS_VALIDATION_STAGE": "score", "GS_VALIDATION_JOBS": str(jobs),
                        "GS_VALIDATION_TRUTH": str(truth)})
            if a.write_sample:
                env["GS_VALIDATION_WRITE_SAMPLE"] = str(SAMPLE)
            status |= cargo(env, release)
    if a.report and len(engines) == 1 and Path(a.report).exists():
        s = json.loads(Path(a.report).read_text()).get("summary", {})
        print(f"apogee error RMS {s.get('apogee_error_pct', {}).get('rms')} %, "
              f"landing error p50 {s.get('landing_error_m', {}).get('p50_abs')} m")
    return status


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
