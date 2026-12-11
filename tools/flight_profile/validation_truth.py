#!/usr/bin/env python3
""""Actual" flights for the flight-plan validation harness (docs/flight-validation.md).

The station's harness (backend/src/flight_validation.rs) plans each scenario on a
forecast and exports a job: the day's true weather (surface, winds aloft, sea-level
pressure, gusts), the vehicle's true drag and recovery, and the motor as it really
burned (thrust and propellant curves). This script flies every job through
flightsim.py -- the model behind the firmware simulator's flight profile and the
committed IGT mock flights, with gusts, the rail, weathercocking, ejection and
opening shocks, canopy swing and the touchdown -- and writes what happened:

  python3 tools/flight_profile/validation_truth.py jobs.json truth.json [--dt 0.002] [--procs N]

Pure Python (no numpy); jobs run in parallel processes. Deterministic per job seed.
"""
from __future__ import annotations

import argparse
import copy
import json
import math
import random
import sys
from multiprocessing import Pool
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import flightsim as fs  # noqa: E402

BASE = json.loads((HERE / 'vehicle.json').read_text())


def motor_of(m: dict) -> fs.Motor:
    motor = fs.Motor(list(m['t']), list(m['f']), m['prop_kg'], m['exit_d'], m.get('osc_amp', 0.0),
                     m.get('osc_hz', 0.0))
    if m.get('prop_curve'):
        motor.prop_curve = list(m['prop_curve'])
        motor.exit_area_m2 = m.get('exit_area_m2', 0.0)
        motor.pa_ref = m.get('pa_ref', 0.0)
    motor._integrate()
    return motor


def config(job: dict) -> dict:
    cfg = copy.deepcopy(BASE)
    for section, values in job['config'].items():
        cfg[section].update(values)
    cfg['launch']['ignition_s'] = 0.0
    return cfg


def fly(job: dict) -> dict:
    cfg = config(job)
    motor = motor_of(job['motor'])
    tr = fs.fly(cfg, random.Random(job['seed']), motor, record=True, dt=job.get('dt', 0.002))
    ev = tr.events
    land_i = next((i for i, t in enumerate(tr.t) if t >= ev.get('landing_s', tr.t[-1])), len(tr.t) - 1)
    track = []
    step = max(1, int(round(1.0 / job.get('dt', 0.002))))
    for i in range(0, land_i + 1, step):
        p = tr.pos[i]
        track.append([round(tr.t[i], 3), round(p[0], 2), round(p[1], 2), round(p[2], 2)])
    land = tr.pos[land_i]
    return {
        'id': job['id'],
        'apogee_m': round(ev['apogee_m'], 2),
        'apogee_s': round(ev['apogee_s'], 3),
        'landing_en_m': [round(land[0], 2), round(land[1], 2)],
        'landing_s': round(ev.get('landing_s', tr.t[land_i]), 2),
        'drogue_s': ev.get('drogue_s'),
        'main_s': ev.get('main_s'),
        'track': track,
        'engine': 'flightsim',
    }


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    ap.add_argument('jobs')
    ap.add_argument('out')
    ap.add_argument('--dt', type=float, default=None, help='integration step (default: the job\'s, 0.002 s)')
    ap.add_argument('--procs', type=int, default=None, help='parallel processes (default: CPU count)')
    a = ap.parse_args(argv)
    jobs = json.loads(Path(a.jobs).read_text())['jobs']
    if a.dt:
        for j in jobs:
            j['dt'] = a.dt
    with Pool(a.procs) as pool:
        out = pool.map(fly, jobs)
    Path(a.out).write_text(json.dumps({'truth': out}) + '\n')
    for t in out:
        print(f"{t['id']}: apogee {t['apogee_m']:.0f} m, landing {math.hypot(*t['landing_en_m']):.0f} m "
              f"from the pad at {t['landing_s']:.0f} s")
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
