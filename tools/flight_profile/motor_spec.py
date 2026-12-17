#!/usr/bin/env python3
"""The built-in motor model's motor values come from the motor file (docs/motor-data.md, "From the motor file").

The motor file (a FlightForge motor folder: motor.json, case.yaml and the print file it names) is the one place
those values are kept. FlightForge reads it and answers the station API's `motor_spec` (FlightForge
docs/station-api.md); this tool writes that answer into the private hybrid_motor.json and checks that the two agree.
The station never links FlightForge: it runs the installed program (data/flightforge/flightforge).

  python3 tools/flight_profile/motor_spec.py                  # check; exit 1 if hybrid_motor.json differs
  python3 tools/flight_profile/motor_spec.py --write          # write the motor file's values into hybrid_motor.json
  python3 tools/flight_profile/motor_spec.py --write --motor NAME [--grain GRAIN]   # first time: name the motor
  python3 tools/flight_profile/motor_spec.py --write --pin    # developers: also rewrite the vectors and pin both
  python3 tools/flight_profile/motor_spec.py --write --force  # developers: write without pinning (to calibrate)

Without --pin or --force the file is written only when the result is the version this build pins: a station never
swaps a file it can fly for one its build refuses.

What it writes is listed in FIELDS and GRAIN below; the rest of hybrid_motor.json (measured tank volume, assumed
wall mass, the calibration) is kept. The same motor file always gives the same bytes, so a station that writes the
file at install gets the version this build pins (hybrid.rs DATA_FILES) unless the motor file has changed.
"""
from __future__ import annotations

import copy
import json
import math
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import motor_data  # noqa: E402

ROOT = HERE.parents[1]
# FlightForge's install folder (scripts/flightforge_install.py): the program and its motors.
INSTALL_DIR_ENV = 'GS26_FLIGHTFORGE_INSTALL_DIR'
API = {'api': 'flightforge.station', 'version': 1}
TIMEOUT_S = 120

# (section, key, path in the answer's `spec`, what it is). A value replaces the key's "value"; other keys
# (sigma) stay. injector_cd and eta_cstar are the priors: the spec's "calibrated" block overrides them.
FIELDS = (
    ('geometry', 'throat_d_m', ('nozzle', 'throat_d_m'), 'nozzle throat'),
    ('geometry', 'exit_d_m', ('nozzle', 'exit_d_m'), 'nozzle exit'),
    ('geometry', 'nozzle_half_angle_deg', ('nozzle', 'diverging_half_angle_deg'), 'diverging half angle'),
    ('geometry', 'tank_id_m', ('tank', 'inner_d_m'), 'tank inner diameter'),
    ('geometry', 'valve_area_m2', ('feed', 'valve_area_m2'), 'valve effective area'),
    ('geometry', 'valve_cd', ('feed', 'valve_cd'), 'valve discharge coefficient'),
    ('geometry', 'injector_holes', ('feed', 'injector_holes'), 'injector holes'),
    ('geometry', 'injector_hole_d_m', ('feed', 'injector_hole_d_m'), 'injector hole diameter'),
    ('geometry', 'injector_cd', ('feed', 'injector_cd'), 'injector discharge coefficient (prior)'),
    ('geometry', 'paraffin_a', ('regression', 'paraffin_a_m_s'), 'paraffin regression coefficient'),
    ('geometry', 'paraffin_n', ('regression', 'paraffin_n'), 'paraffin regression exponent'),
    ('geometry', 'abs_a', ('regression', 'abs_a_m_s'), 'ABS regression coefficient'),
    ('geometry', 'abs_n', ('regression', 'abs_n'), 'ABS regression exponent'),
    ('model', 'eta_cstar', ('cstar_efficiency',), 'c* efficiency (prior)'),
    ('model', 'max_burn_s', ('maximum_time_s',), 'longest simulated burn'),
)
# Grain keys of the spec from the answer's spec.grain.
GRAIN = (
    ('grain_length_m', 'length_m', 'm'),
    ('grain_od_m', 'outer_d_m', 'm'),
    ('paraffin_rho', 'paraffin_density_kg_m3', 'kg/m^3'),
)
STAR = (
    ('star_points', 'star_points', '-'),
    ('star_root_radius_m', 'root_radius_m', 'm'),
    ('star_tip_radius_m', 'tip_radius_m', 'm'),
)
# The spec's key of the motor file's grain when the spec has none yet.
GRAIN_KEY = 'motor_file'


class Problem(RuntimeError):
    """The motor file's values cannot be read or written; the text says why."""


def install_dir() -> Path:
    return Path(os.environ.get(INSTALL_DIR_ENV) or ROOT / 'data' / 'flightforge').absolute()


def ask(motor: str, grain: str | None = None, folder: Path | None = None) -> dict:
    """FlightForge's `motor_spec` answer for a motor of its install folder."""
    folder = folder or install_dir()
    program = folder / 'flightforge'
    if not program.is_file():
        raise Problem(f'FlightForge is not installed in {folder} (./build.py flightforge, docs/motor-provider.md)')
    request = dict(API, op='motor_spec', motor=motor, grain=grain)
    try:
        run = subprocess.run([str(program), 'station', '--data', str(folder)], input=json.dumps(request),
                             capture_output=True, text=True, timeout=TIMEOUT_S, check=False)
    except (OSError, subprocess.TimeoutExpired) as e:
        raise Problem(f'{program} did not answer ({e.__class__.__name__})') from None
    try:
        answer = json.loads(run.stdout)
    except ValueError:
        raise Problem(f'{program} gave no JSON answer (exit {run.returncode})') from None
    if not isinstance(answer, dict):
        raise Problem(f'the FlightForge in {folder} gave no motor_spec answer')
    if not answer.get('ok'):
        error = answer.get('error') or {}
        if 'Unknown op' in str(error.get('message', '')):
            raise Problem(f'the FlightForge in {folder} has no motor_spec (station API 1.2 or later needed)')
        raise Problem(f'FlightForge: {error.get("message") or "no answer"}')
    if answer.get('op') != 'motor_spec' or not all(isinstance(answer.get(k), dict) for k in ('motor', 'spec')):
        raise Problem(f'the FlightForge in {folder} gave no motor_spec answer')
    return answer


def _r(x):
    """Floats to 15 significant digits: no float noise from unit conversions (12.000000000000002)."""
    return float(f'{x:.15g}') if isinstance(x, float) else x


def _at(answer: dict, path: tuple):
    value = answer['spec']
    for key in path:
        value = value[key]
    if value is None or isinstance(value, bool) or not isinstance(value, (int, float)):
        raise Problem(f'the motor file gives no number for {".".join(path)}')
    return _r(value)


def _put(parent: dict, key: str, value, source: str, unit: str | None = None) -> None:
    """Sets an entry's value and source; its other keys (unit, sigma) stay."""
    entry = parent.setdefault(key, {})
    entry['value'] = value
    if unit is not None:
        entry.setdefault('unit', unit)
    entry['source'] = source


def apply(spec: dict, answer: dict) -> dict:
    """The spec with the motor file's values (a new dict)."""
    out = copy.deepcopy(spec)
    name = answer['motor']['name']
    grain = answer['grain']
    src = f'motor file {name}'
    for section, key, path, what in FIELDS:
        _put(out.setdefault(section, {}), key, _at(answer, path), f'{src}: {what}')
    nozzle = answer['spec']['nozzle']
    if nozzle.get('throat_erosion_model') != 'none':
        raise Problem(f'the motor file\'s throat erosion model {nozzle.get("throat_erosion_model")!r} has no '
                      'counterpart in the built-in model')
    _put(out['geometry'], 'throat_erosion_m_per_s', 0.0, f'{src}: throat_erosion_model none', 'm/s')
    half = out['geometry']['nozzle_half_angle_deg']['value']
    _put(out['model'], 'eta_nozzle', round((1 + math.cos(math.radians(half))) / 2, 6),
         f'divergence factor (1 + cos half angle)/2 of the {src} nozzle')
    g = answer['spec']['grain']
    key = (spec.get('motor_file') or {}).get('grain_key') or spec.get('fire_grain_default') or GRAIN_KEY
    entry = out.setdefault('grains', {}).setdefault(key, {})
    entry['label'] = grain['label']
    entry['_about'] = (f'The grain of {src} ({grain["name"]}): its port from the {g["port_source"]}, its length '
                       'and OD from the motor file (tools/flight_profile/motor_spec.py writes them). The ABS share '
                       'of the print is remapped onto the port (hybrid_motor.py Grain.abs_share).')
    for spec_key, answer_key, unit in GRAIN:
        _put(entry, spec_key, _at(answer, ('grain', answer_key)), f'{src}: grain {answer_key}', unit)
    if g['port_shape'] == 'star':
        _put(entry, 'port_shape', 'star', f'{src}: {g["port_source"]}', '-')
        for spec_key, answer_key, unit in STAR:
            _put(entry, spec_key, _at(answer, ('grain', answer_key)), f'{src}: {g["port_source"]}, {answer_key}', unit)
        _put(entry, 'star_tip_fillet_m', 0.0, 'straight-sided star, sharp tips', 'm')
        entry.pop('port_d_m', None)
    elif g['port_shape'] == 'circular':
        _put(entry, 'port_shape', 'circular', f'{src}: {g["port_source"]}', '-')
        _put(entry, 'port_d_m', _at(answer, ('grain', 'port_d_m')), f'{src}: port diameter', 'm')
        for spec_key in ('star_points', 'star_root_radius_m', 'star_tip_radius_m', 'star_tip_fillet_m'):
            entry.pop(spec_key, None)
    else:
        raise Problem(f'the motor file\'s port shape {g["port_shape"]!r} has no counterpart in the built-in model')
    entry.setdefault('abs_rho', {'value': 1020.0, 'unit': 'kg/m^3', 'source': 'ABS'})
    entry.setdefault('abs_profile', {'value': 'gyroid_print', 'unit': '-', 'source': 'printed ABS gyroid'})
    out['flight_grain'] = key
    out['fire_grain_default'] = key
    out['motor_file'] = {
        '_about': 'The motor file these values come from (tools/flight_profile/motor_spec.py, docs/motor-data.md). '
                  'Its identity is the SHA-256 FlightForge gives every file a run of the motor reads.',
        'name': name,
        'grain': grain['name'],
        'grain_key': key,
        'identity_sha256': answer['motor']['identity']['sha256'],
    }
    return out


def differences(spec: dict, answer: dict) -> list[str]:
    """Where hybrid_motor.json differs from the motor file, one line each; empty when they agree."""
    want = apply(spec, answer)
    out: list[str] = []

    def walk(a, b, path):
        if isinstance(a, dict) and isinstance(b, dict):
            for k in sorted(set(a) | set(b)):
                if k == 'source' or k == '_about':
                    continue
                walk(a.get(k), b.get(k), f'{path}.{k}' if path else k)
        elif a != b:
            out.append(f'{path}: {json.dumps(a)} in {motor_data.SPEC}, {json.dumps(b)} from the motor file')

    walk(spec, want, '')
    return out


def text(spec: dict) -> str:
    """The file's bytes, as hybrid_calibrate.py writes them."""
    return json.dumps(spec, indent=2) + '\n'


def _arg(argv, name):
    if name in argv:
        i = argv.index(name)
        if i + 1 >= len(argv):
            raise Problem(f'{name} needs a value')
        return argv[i + 1]
    return None


def main(argv, say=print, folder: Path | None = None) -> int:
    try:
        spec = json.loads(motor_data.read_text(motor_data.SPEC))
        named = spec.get('motor_file') or {}
        motor = _arg(argv, '--motor') or named.get('name')
        if not motor:
            raise Problem(f'{motor_data.SPEC} names no motor file yet: give --motor NAME (a folder of '
                          f'{(folder or install_dir()) / "motors"})')
        answer = ask(motor, _arg(argv, '--grain') or named.get('grain'), folder)
        if '--write' in argv:
            new = text(apply(spec, answer))
            pinned = motor_data.pins()[motor_data.SPEC]
            if not ('--pin' in argv or '--force' in argv) and motor_data.sha_text(new) != pinned:
                # A station keeps the file it can fly rather than one this build refuses.
                say(f'Not written: motor file {motor} gives another {motor_data.SPEC} than this build pins '
                    f'({pinned[:12]}). A developer runs tools/flight_profile/motor_spec.py --write --pin and '
                    'commits the pin.')
                for line in differences(spec, answer):
                    say(f'  {line}')
                return 1
            if new == text(spec) and '--pin' not in argv:
                say(f'{motor_data.SPEC} has the values of motor file {motor}')
                return 0
            written = motor_data.write_text(motor_data.SPEC, new)
            say(f'{written}: values of motor file {motor} written')
            if '--pin' in argv:
                import hybrid_vectors
                hybrid_vectors.main([])
                motor_data.pin()
                say('hybrid.rs DATA_FILES pinned; run scripts/check_private_motor_data.py --fingerprint '
                    'data/motor_data and copy hybrid.rs to the firmware simulator (docs/motor-data.md)')
            return 0
        diff = differences(spec, answer)
        if diff:
            say(f'{motor_data.SPEC} differs from motor file {motor} ({len(diff)}):')
            for line in diff:
                say(f'  {line}')
            say('Run tools/flight_profile/motor_spec.py --write (docs/motor-data.md).')
            return 1
        say(f'{motor_data.SPEC} has the values of motor file {motor}')
        return 0
    except (Problem, motor_data.Unavailable) as e:
        say(str(e))
        return 1


def after_install(folder: Path, say=print) -> None:
    """After FlightForge is installed in `folder`: write the motor file's values into hybrid_motor.json when this
    build pins the result, else say how they differ. Quiet when the station has no motor data or the spec names no
    motor file. Never raises."""
    try:
        if not motor_data.path(motor_data.SPEC).is_file():
            return
        if not (json.loads(motor_data.read_text(motor_data.SPEC)).get('motor_file') or {}).get('name'):
            return
    except (ValueError, OSError, motor_data.Unavailable):
        return
    try:
        main(['--write'], say=lambda line: say(f'Motor model: {line.strip()}'), folder=folder)
    except (KeyError, TypeError, ValueError, OSError) as e:  # an answer of an unexpected shape
        say(f'Motor model: not checked against the motor file ({e.__class__.__name__}: {e})')


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
