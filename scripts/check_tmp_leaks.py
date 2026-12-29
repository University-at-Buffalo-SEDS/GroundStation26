#!/usr/bin/env python3
"""Check that backend tests leave nothing in the temporary directory.

Tests used to leave a directory or file in /tmp on every run (about 100 000 on
the build machine, where /tmp is in memory). This script builds the backend
tests, runs a sample of the tests that used to leak (or all of them) with
TMPDIR pointed at a new, empty directory, and checks that it is empty again
afterwards. Test helpers make their paths with backend/src/test_tmp.rs.

  python3 scripts/check_tmp_leaks.py            # the sample
  python3 scripts/check_tmp_leaks.py --all      # every backend test
  python3 scripts/check_tmp_leaks.py FILTER...  # tests whose names contain FILTER

  --keep   keep the directory (and what was left in it) for a look

Exit status 0: nothing was left; 1: something was left (listed by name prefix);
2: the build or a test failed.
"""
import argparse
import collections
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# Tests of the helpers that used to leave paths behind (one or more each).
SAMPLE = [
    "test_tmp::",
    "alert_condition_runtime::tests::",
    "network_variables::tests::",
    "router_link_policy_tests::simulation_clock",
    "launch_history::tests::",
    "launch_history::carried_recovery_tests::",
    "gse::fire_intent::",
    "safety_task::lost_board_tests::",
    "apogee_planner::tests::",
    "burn_report::tests::",
    "board_upload::tests::",
    "board_recovery::tests::",
    "station_mode::tests::",
    "gse::turbocharge::tests::",
]


def prefix_of(name):
    """The name without its process id, random or clock part."""
    return re.sub(r"([-_.]?[0-9a-f]{6,}.*|[-_][0-9]+)$", "", name) or name


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("filters", nargs="*", help="test name filters (default: the sample)")
    parser.add_argument("--all", action="store_true", help="run every backend test")
    parser.add_argument("--keep", action="store_true", help="keep the temporary directory")
    args = parser.parse_args()

    cargo = ["cargo", "test", "-p", "groundstation_backend"]
    # Built with the normal TMPDIR: only the tests run in the checked one.
    if subprocess.run(cargo + ["--no-run"], cwd=ROOT).returncode != 0:
        return 2
    filters = [] if args.all else (args.filters or SAMPLE)
    checked = Path(tempfile.mkdtemp(prefix="gs-tmp-leak-check-"))
    try:
        run = subprocess.run(
            cargo + ["--", *filters],
            cwd=ROOT,
            env={**os.environ, "TMPDIR": str(checked)},
        )
        left = sorted(p.name for p in checked.iterdir())
        if left:
            counts = collections.Counter(prefix_of(name) for name in left)
            print(f"\n{len(left)} entries left in {checked}:")
            for prefix, count in counts.most_common():
                print(f"  {count:6}  {prefix}")
        else:
            print(f"\nnothing left in the temporary directory ({checked})")
        if run.returncode != 0:
            print("a test failed (see above)")
            return 2
        return 1 if left else 0
    finally:
        if args.keep:
            print(f"kept {checked}")
        else:
            shutil.rmtree(checked, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
