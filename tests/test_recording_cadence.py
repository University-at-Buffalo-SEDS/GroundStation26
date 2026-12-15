"""Cadence fixtures are invented timestamps from an ordinary desk scale."""
import csv
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / 'tools' / 'recording_cadence.py'
STATION = ['id', 'received_timestamp_ms', 'source_timestamp_ms', 'sender_id', 'data_type', 'values_json']
SD = ['timestamp_ms', 'monotonic_ms', 'sensor', 'value', 'raw_adc_code', 'raw_value',
      'calibrated_value', 'time_source', 'adc_temperature_c', 'adc_temperature_code',
      'uptime_ticks', 'uptime_frequency_hz', 'record_sequence']


class CadenceTest(unittest.TestCase):
    def invoke(self, columns, rows, *options, expect=0):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / 'invented.csv'
            with path.open('w', newline='') as out:
                writer = csv.writer(out)
                writer.writerow(columns)
                writer.writerows(rows)
            result = subprocess.run([sys.executable, '-B', SCRIPT, path, *options],
                                    capture_output=True, text=True)
        self.assertEqual(result.returncode, expect, result.stderr)
        return json.loads(result.stdout) if expect == 0 else result.stderr

    def test_station_packet_and_delivery_clocks_are_independent(self):
        rows = [[i, r, s, 'Desk', 'Weight', '[0]']
                for i, (r, s) in enumerate([(50, 0), (50, 20), (51, 40), (120, 60)])]
        rows += [[9, 999, 999, 'Other', 'Weight', '[]'], [10, 999, 999, 'Desk', 'Other', '[]']]
        result = self.invoke(STATION, rows, '--station', 'Desk', 'Weight', '--gap-ms', '25')
        self.assertEqual(result['selected_rows'], 4)
        self.assertEqual(result['axes']['packet_source_ms']['window_row_rate_hz'], 50)
        self.assertEqual(result['axes']['station_receipt_ms']['duplicate_timestamps'], 1)
        self.assertEqual(result['axes']['station_receipt_ms']['intervals_above_gap'], 1)
        self.assertEqual(result['axes']['packet_source_ms']['intervals_above_gap'], 0)

    def test_raw_ticks_keep_submillisecond_precision_and_interleaving(self):
        def row(sensor, ticks, seq):
            return [0, ticks // 1000, sensor, '', '', '', '', 'uptime', '', '', ticks, 1000000, seq]
        rows = [['# seds-sd', 'fixture'], row('desk', 500, 1), row('room', 600, 2),
                row('desk', 750, 3), row('desk', 1000, 5), row('desk', 1500, 8)]
        data = self.invoke(SD, rows, '--sd', 'desk', '--gap-ms', '0.25')
        axis = data['axes']['board_ticks_ms']
        self.assertEqual((axis['valid'], axis['mean_positive_interval_ms'], axis['intervals_above_gap']),
                         (4, 1 / 3, 1))
        self.assertEqual(data['axes']['board_uptime_ms']['duplicate_timestamps'], 2)
        self.assertEqual(data['tick_uptime_disagreements'], 0)
        self.assertEqual(data['record_sequence']['duplicates'], 0)

    def test_missing_or_malformed_source_breaks_intervals_without_receipt_substitution(self):
        rows = [[n, 100+n, s, 'Desk', 'Weight', '[]'] for n,s in enumerate(['0', '', 500, 'bad', 1000])]
        axis = self.invoke(STATION, rows, '--station', 'Desk', 'Weight')['axes']['packet_source_ms']
        self.assertEqual((axis['valid'], axis['missing'], axis['invalid'], axis['positive_intervals']),
                         (3, 1, 1, 0))
        self.assertIsNone(axis['window_row_rate_hz'])
        self.assertIsNone(axis['intervals_above_gap'])

    def test_backward_and_nonadjacent_repeated_stamps_do_not_form_one_rate(self):
        rows = [[i, value, value, 'Desk', 'Weight', '[]'] for i,value in enumerate([40, 60, 20, 40, 40])]
        axis = self.invoke(STATION, rows, '--station', 'Desk', 'Weight')['axes']['packet_source_ms']
        self.assertEqual((axis['duplicate_timestamps'], axis['equal_adjacent'], axis['backward_steps']), (2, 1, 1))
        self.assertIsNone(axis['window_row_rate_hz'])

    def test_ticks_use_their_own_frequency_and_check_coarse_stamp_and_sequence(self):
        def row(ticks, hz, coarse, seq):
            return [0, coarse, 'desk', 0, '', '', '', '', '', '', ticks, hz, seq]
        result = self.invoke(SD, [row(4, 1000, 4, 5), row(5000, 1000000, 6, 5),
                                  row(6000, 0, 6, 4)], '--sd', 'desk')
        self.assertEqual(result['axes']['board_ticks_ms']['invalid'], 1)
        self.assertEqual(result['tick_uptime_disagreements'], 1)
        self.assertEqual(result['record_sequence']['duplicates'], 1)
        self.assertEqual(result['record_sequence']['backward_steps'], 1)

    def test_old_or_empty_stream_has_no_invented_capture_clock(self):
        row = [0, 'plain', 0]
        result = self.invoke(['monotonic_ms','sensor','value'], [row], '--sd','plain')
        self.assertEqual(result['axes']['board_ticks_ms']['missing'], 1)
        self.assertIsNone(result['axes']['board_uptime_ms']['window_row_rate_hz'])
        result = self.invoke(STATION, [], '--station', 'Desk', 'Weight')
        self.assertEqual(result['selected_rows'], 0)
        self.assertIsNone(result['axes']['station_receipt_ms']['window_row_rate_hz'])

    def test_structural_errors_and_invalid_threshold_are_explicit(self):
        self.assertIn('header', self.invoke(['time'], [], '--sd', 'desk', expect=2))
        self.assertIn('row', self.invoke(SD, [[0, 0]], '--sd', 'desk', expect=2))
        for threshold in ['0','-1','NaN']:
            with self.subTest(threshold=threshold):
                self.assertIn('gap', self.invoke(SD, [], '--sd','desk','--gap-ms', threshold, expect=2))
