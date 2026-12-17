#!/usr/bin/env python3
"""The hybrid motor model's private data files (docs/motor-data.md).

They are in no repository: the station, the firmware simulator and these tools read them from one local folder,
$SEDS_MOTOR_DATA_DIR or data/motor_data in this checkout. The version each file must have is its SHA-256 in
shared/flight_predictor/src/hybrid.rs (DATA_FILES).

  python3 tools/flight_profile/motor_data.py          # check the folder; exit 1 if the model is unavailable
  python3 tools/flight_profile/motor_data.py --pin    # after a calibration: make the folder's files the expected ones
"""
from __future__ import annotations

import hashlib
import os
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PORT = ROOT / 'shared' / 'flight_predictor' / 'src' / 'hybrid.rs'
ENV = 'SEDS_MOTOR_DATA_DIR'
SPEC, CEA, GRAIN, VECTORS = 'hybrid_motor.json', 'sweet_v6_cea.json', 'sweet_v6_grain.json', 'hybrid_vectors.json'
# The DATA_FILES entries, in this order.
NAMES = (SPEC, CEA, GRAIN, VECTORS)
# What a burn needs; the vectors are for the tests.
REQUIRED = (SPEC, CEA, GRAIN)
# Optional, for hybrid_stl.py: the flight grain's STL.
STL = 'star_grain.stl'


class Unavailable(RuntimeError):
    """The model has no usable data files; the text names the folder."""


def folder() -> Path:
    return Path(os.environ.get(ENV) or ROOT / 'data' / 'motor_data').absolute()


def path(name: str) -> Path:
    return folder() / name


def _pins():
    text = PORT.read_text()
    start = text.index('pub const DATA_FILES')
    end = text.index('];', start)
    hashes = re.findall(r'"([0-9a-f]{64})"', text[start:end])
    assert len(hashes) == len(NAMES), 'DATA_FILES in hybrid.rs'
    return text, start, end, dict(zip(NAMES, hashes))


def pins() -> dict[str, str]:
    """The SHA-256 this build needs of each file, by name."""
    return _pins()[3]


def sha_text(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def _sha(name: str) -> str:
    try:
        return hashlib.sha256(path(name).read_bytes()).hexdigest()
    except FileNotFoundError:
        raise Unavailable(_why(f'{name} is missing')) from None
    except OSError as e:
        raise Unavailable(_why(f'{name} cannot be read ({e.strerror})')) from None


def _why(what: str) -> str:
    return f'Motor model unavailable: {what} in {folder()} (docs/motor-data.md)'


def read_text(name: str) -> str:
    """A file's text, whatever its version: the calibration tools change the files. `reason` checks versions."""
    _sha(name)
    return path(name).read_text()


def write_text(name: str, text: str) -> Path:
    """Writes a file of the folder whole or not at all (a temporary file beside it, then a rename)."""
    target = path(name)
    tmp = target.with_name(f'.{target.name}.tmp')
    tmp.write_text(text)
    os.replace(tmp, target)
    return target


def reason(names=NAMES) -> str | None:
    """Why the files cannot be used, or None when all are there in the expected version."""
    pins = _pins()[3]
    for name in names:
        try:
            got = _sha(name)
        except Unavailable as e:
            return str(e)
        if got != pins[name]:
            return _why(f'{name} is another version (SHA-256 {got[:12]}, expected {pins[name][:12]})')
    return None


def pin() -> None:
    text, start, end, pins = _pins()
    block = text[start:end]
    for name in NAMES:
        block = block.replace(pins[name], _sha(name))
    PORT.write_text(text[:start] + block + text[end:])


def main(argv) -> int:
    if '--pin' in argv:
        try:
            pin()
        except Unavailable as e:
            print(e)
            return 1
    why = reason(REQUIRED)
    if why:
        print(why)
        return 1
    print(f'{folder()}: the motor model can run')
    vectors = reason((VECTORS,))
    if vectors:
        print(f'Only the tests need this one. {vectors}')
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
