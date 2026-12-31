"""export_telemetry_csv.py: a rocket fix row without a real position exports
empty lat/lon/alt, never 0, 0 (the station's rule, backend/src/geo_valid.rs)."""
import csv
import importlib.util
import sqlite3
import sys
import tempfile
import unittest
from contextlib import closing
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location('export_telemetry_csv', ROOT / 'export_telemetry_csv.py')
export = importlib.util.module_from_spec(spec)
sys.modules['export_telemetry_csv'] = export
spec.loader.exec_module(export)


class ExportTelemetryCsvTest(unittest.TestCase):
    def test_position_rule(self):
        self.assertTrue(export.valid_lat_lon(42.9999829, -78.7915133))
        self.assertTrue(export.valid_lat_lon(0.0, 0.5))
        for lat, lon in [(0, 0), (0.0, -0.0), (float('nan'), 1.0), (1.0, float('inf')),
                         (91.0, 0.0), (None, 1.0), (True, 1.0), ('43', '-78')]:
            self.assertFalse(export.valid_lat_lon(lat, lon), (lat, lon))

    def test_no_fix_rows_export_empty_positions(self):
        with tempfile.TemporaryDirectory() as tmp:
            db = Path(tmp) / 'gs.db'
            out = Path(tmp) / 'out.csv'
            with closing(sqlite3.connect(db)) as conn, conn:
                conn.execute('CREATE TABLE telemetry (timestamp_ms INTEGER, data_type TEXT, sender_id TEXT, values_json TEXT)')
                conn.executemany('INSERT INTO telemetry VALUES (?,?,?,?)', [
                    (1, 'GPS_DATA', 'RF', '[0,0,0]'),
                    (2, 'GPS_NAV', 'RF', '[null,-78.0,10,0,0,0,-1,-1,-1,0,0]'),
                    (3, 'GPS_DATA', 'FC', '[42.9999829,-78.7915133,180.5]'),
                    (4, 'BAROMETER_DATA', 'FC', '[0,0,0]'),
                ])
            argv = sys.argv
            sys.argv = ['export_telemetry_csv.py', '--db', str(db), '--out', str(out)]
            try:
                export.main()
            finally:
                sys.argv = argv
            with out.open() as f:
                rows = list(csv.DictReader(f))
        values = [r['values_json'] for r in rows]
        self.assertEqual(values[0], '[null,null,null]')
        self.assertEqual(values[1], '[null,null,null,0,0,0,-1,-1,-1,0,0]')
        self.assertEqual(values[2], '[42.9999829,-78.7915133,180.5]')
        self.assertEqual(values[3], '[0,0,0]', 'only rocket fix rows are positions')


if __name__ == '__main__':
    unittest.main()
