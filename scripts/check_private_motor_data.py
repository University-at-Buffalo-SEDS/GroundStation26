#!/usr/bin/env python3
"""Fails if the private motor data is tracked in this repository (docs/motor-data.md).

The NASA CEA table and the motor design files must never be public. This looks at every file in the git index, and
inside zip, gzip and base64 content, for:

  * their file names, and those of the design bundle they come from;
  * the SHA-256 of a whole file, and the design bundle's format marker in data;
  * copied numbers, whatever the formatting: a fingerprint is the truncated SHA-256 of eight numbers in a row.

private_motor_data.json beside this script holds only hashes. The same two files are in GroundStation26 and
FirmwareSimulator.

  python3 scripts/check_private_motor_data.py                       # check the index; exit 1 on a hit
  python3 scripts/check_private_motor_data.py --fingerprint FOLDER  # after a calibration: add the new files' hashes
"""
from __future__ import annotations

import base64
import binascii
import gzip
import hashlib
import io
import json
import re
import subprocess
import sys
import zipfile
import zlib
from pathlib import Path

HERE = Path(__file__).resolve().parent
HASHES = HERE / 'private_motor_data.json'
DATA = ('hybrid_motor.json', 'hybrid_vectors.json', 'sweet_v6_cea.json', 'sweet_v6_grain.json')
NAMES = re.compile(r'(^|/)(hybrid_motor\.json|hybrid_vectors\.json|sweet_v6_(cea|grain)[^/]*\.json|star_grain\.stl|'
                   r'[^/]*single_port_baseline[^/]*\.ya?ml|[^/]*\.myrap|cea_surface[^/]*\.npz|liquid_n2o_cea[^/]*|'
                   r'literal_material_field[^/]*)$|(^|/)motor_design/', re.I)
# The design bundle's own format line, as data (the tools that read the bundle only mention the format).
BUNDLE = re.compile(rb'''^["'\s{]*(format|schema|schema_version|kind|type)["']?\s*:\s*["']?hybrid_sim_''', re.M)
NUMBER = re.compile(rb'(?<![\w.])-?\d+(?:\.\d+)?(?:[eE][-+]?\d+)?(?![\w.])')
BASE64 = re.compile(rb'[A-Za-z0-9+/]{4000,}={0,2}')
WINDOW = 8
# The most fingerprints kept of one file (a sample of the large table; every window of the small files).
KEEP = 900
MAX_DEPTH = 4


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def windows(data: bytes) -> set[str]:
    """The fingerprints of eight successive numbers, those with enough distinct digits to be telling."""
    texts = [f'{float(m):.6g}' for m in NUMBER.findall(data)]
    telling = [len(t.split('e')[0].replace('.', '').strip('-0')) >= 4 for t in texts]
    out = set()
    for i in range(len(texts) - WINDOW + 1):
        if len({t for t, k in zip(texts[i:i + WINDOW], telling[i:i + WINDOW]) if k}) >= 5:
            out.add(sha(','.join(texts[i:i + WINDOW]).encode())[:16])
    return out


def unpack(name: str, data: bytes, depth: int = 0):
    """(name, bytes) of the content and of everything packed inside it."""
    yield name, data
    if depth >= MAX_DEPTH:
        return
    if data[:2] == b'PK':
        try:
            with zipfile.ZipFile(io.BytesIO(data)) as z:
                members = [(i.filename, z.read(i)) for i in z.infolist() if not i.is_dir()]
        except (zipfile.BadZipFile, NotImplementedError, RuntimeError, zlib.error) as e:
            raise ValueError(f'{name}: this zip cannot be checked ({e})') from None
        for member, content in members:
            yield from unpack(f'{name}!/{member}', content, depth + 1)
    elif data[:2] == b'\x1f\x8b':
        try:
            content = gzip.decompress(data)
        except (OSError, EOFError, zlib.error):
            return
        yield from unpack(f'{name}!/gzip', content, depth + 1)
    for m in BASE64.finditer(data):
        text = m.group()
        try:
            content = base64.b64decode(text[:len(text) // 4 * 4])
        except binascii.Error:
            continue
        if content[:2] in (b'PK', b'\x1f\x8b') or b'\0' not in content[:1000]:
            yield from unpack(f'{name}!/base64', content, depth + 1)


def findings(name: str, data: bytes, hashes: dict) -> list[str]:
    files, prints = set(hashes['files']), set(hashes['fingerprints'])
    out = []
    try:
        for inner, content in unpack(name, data):
            why = []
            if NAMES.search(inner.replace('!/', '/')):
                why.append('the name of a private file')
            if sha(content) in files:
                why.append('a private file')
            if b'\0' not in content[:1000]:
                if BUNDLE.search(content):
                    why.append("the motor design bundle's format")
                hits = len(windows(content) & prints)
                if hits:
                    why.append(f'numbers copied from a private file ({hits} matches)')
            if why:
                out.append(f'{inner}: {", ".join(why)}')
    except ValueError as e:
        out.append(str(e))
    return out


def tracked(root: Path):
    """(path, content) of every file in the index: what a commit would hold."""
    listing = subprocess.run(['git', '-C', str(root), 'ls-files', '-s', '-z'], capture_output=True, check=True).stdout
    cat = subprocess.Popen(['git', '-C', str(root), 'cat-file', '--batch'], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    for entry in filter(None, listing.split(b'\0')):
        meta, path = entry.split(b'\t', 1)
        mode, blob, _ = meta.split()
        if mode == b'160000':  # a submodule
            continue
        cat.stdin.write(blob + b'\n')
        cat.stdin.flush()
        size = int(cat.stdout.readline().split()[2])
        content = cat.stdout.read(size)
        cat.stdout.read(1)
        yield path.decode(errors='replace'), content
    cat.stdin.close()
    cat.stdout.close()
    cat.wait()


def fingerprint(folder: Path, hashes: dict) -> dict:
    """The hashes with those of a folder's files added; earlier versions stay private too."""
    files, prints = set(hashes['files']), set(hashes['fingerprints'])
    for name in DATA:
        data = (folder / name).read_bytes()
        files.add(sha(data))
        found = sorted(windows(data))
        prints.update(found[::-(-len(found) // KEEP)] if found else [])
    return {'files': sorted(files), 'fingerprints': sorted(prints)}


def main(argv) -> int:
    hashes = json.loads(HASHES.read_text()) if HASHES.exists() else {'files': [], 'fingerprints': []}
    if argv[:1] == ['--fingerprint']:
        HASHES.write_text(json.dumps(fingerprint(Path(argv[1]), hashes), indent=0) + '\n')
        return 0
    n, bad = 0, []
    for path, content in tracked(HERE.parent):
        n += 1
        bad += findings(path, content, hashes)
    for line in bad:
        print(f'PRIVATE MOTOR DATA: {line}')
    print(f'{n} tracked files checked for private motor data, {len(bad)} findings')
    if bad:
        print('Take it out of the index and out of history before any push (docs/motor-data.md).')
    return 1 if bad or not n else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
