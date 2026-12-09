"""The private motor data is not tracked (scripts/check_private_motor_data.py, docs/motor-data.md)."""
from __future__ import annotations

import base64
import contextlib
import gzip
import io
import json
import random
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'scripts'))
import check_private_motor_data as check  # noqa: E402


def packed(name, data):
    out = io.BytesIO()
    with zipfile.ZipFile(out, 'w', zipfile.ZIP_DEFLATED) as z:
        z.writestr(name, data)
    return out.getvalue()


class PrivateMotorData(unittest.TestCase):
    def test_nothing_private_is_tracked(self):
        if not (ROOT / '.git').exists():
            self.skipTest('not a git checkout')
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = check.main([])
        self.assertEqual(code, 0, out.getvalue())

    def test_the_hashes_are_those_the_station_expects(self):
        sys.path.insert(0, str(ROOT / 'tools' / 'flight_profile'))
        import motor_data
        known = json.loads(check.HASHES.read_text())
        self.assertLessEqual(set(motor_data._pins()[3].values()), set(known['files']),
                             'run scripts/check_private_motor_data.py --fingerprint FOLDER')

    def test_names_hashes_numbers_and_archives_are_found(self):
        # Invented numbers stand in for the private files.
        rng = random.Random(1)
        table = {'fields': [round(rng.uniform(1, 2000), 4) for _ in range(400)]}
        with tempfile.TemporaryDirectory() as d:
            for name in check.DATA:
                (Path(d) / name).write_text(json.dumps(table))
            known = check.fingerprint(Path(d), {'files': [], 'fingerprints': []})
        whole = json.dumps(table).encode()
        part = '\n'.join(f'  {x};' for x in table['fields'][100:200]).encode()

        def hit(name, data):
            return bool(check.findings(name, data, known))
        for name in ('a/hybrid_motor.json', 'sweet_v6_cea.json', 'x/star_grain.stl', 'design.myrap', 'motor_design/README.md'):
            self.assertTrue(hit(name, b'{}'), name)
        self.assertTrue(hit('notes.txt', whole))
        self.assertTrue(hit('notes.txt', part), 'reformatted numbers')
        self.assertTrue(hit('a.gsreplay', packed('models/x.json', part)))
        self.assertTrue(hit('a.gsreplay', packed('models/sweet_v6_grain.json', b'{}')))
        self.assertTrue(hit('a.zip', packed('b.zip', packed('c.txt', part))))
        self.assertTrue(hit('a.gz', gzip.compress(part)))
        self.assertTrue(hit('a.js', b'const x = "' + base64.b64encode(whole * 2) + b'"'))
        self.assertTrue(hit('a.zip', packed('c.txt', part)[:-30]), 'a zip that cannot be read is not passed')
        self.assertTrue(hit('p.yaml', b'format: hybrid_sim_some_preset_v1\n'))
        self.assertFalse(hit('docs/model.md', b'reads hybrid_motor.json and sweet_v6_cea.json, format hybrid_sim_x'))
        other = json.dumps([round(rng.uniform(1, 2000), 4) for _ in range(400)]).encode()
        self.assertFalse(hit('other.json', other))


if __name__ == '__main__':
    unittest.main()
