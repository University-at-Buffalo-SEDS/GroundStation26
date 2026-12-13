"""DAQ SD format v5: kg1000_p5_v, the 1000 kg cell on P5 (DAQ-Board sd_format.h)."""
import json
import unittest

import test_sd_format as base
from test_sd_format import DAQ_KINDS, DAQ_V4_RECORDS, daq_block, sd

DAQ_V5_SCHEMA = '7ac614e3'
DAQ_V5_RECORDS = [DAQ_V4_RECORDS[0].replace(
    'kg50_p6_v:v=ovr:a=code:r=V:c=V@1000000,',
    'kg50_p6_v:v=ovr:a=code:r=V:c=V@1000000,kg1000_p5_v:v=ovr:a=code:r=V:c=V@1000000,')] + DAQ_V4_RECORDS[1:]


class DaqV5Tests(base.FormatBase):
    adc_v4 = base.DaqV4Tests.adc_v4
    replay_rows = base.DaqV4Tests.replay_rows

    def test_v5_block_matches_the_daq_firmware_hash(self):
        block = sd.parse_format_block(daq_block(version=5, records=DAQ_V5_RECORDS).splitlines())
        self.assertEqual(block['schema'], DAQ_V5_SCHEMA, 'same hash as the DAQ firmware header')
        self.assertEqual(block['records']['kg1000_p5_v']['columns'],
                         {'value': ['ovr'], 'raw_adc_code': ['code'], 'raw_value': ['V'], 'calibrated_value': ['V']})
        _, profile, _ = sd._resolution_manifest(
            self.make_manifest(['kg1000_v', 'kg50_v', 'kg1000_kg', 'kg50_kg', 'input_supply'], DAQ_KINDS), block)
        self.assertEqual(profile['sd_format']['profile'], 'daq-v5')
        self.assertIn('kg1000_p5_v', sd.DAQ_OVER_RANGE_LABELS)

    def test_p5_rows_rebuild_kg1000_but_never_take_the_amp1_calibration(self):
        rows = []
        seq = 0
        for i in range(60):  # 60 ms of AMP1, then 60 ms of P5 after the switch
            seq += 1
            rows.append(self.adc_v4('kg1000_v', 1000000 + i * 1000 + 288, 0.2, 50.0, seq))
        for i in range(60):
            seq += 1
            rows.append(self.adc_v4('kg1000_p5_v', 1060000 + i * 1000 + 96, 0.004, 0.004, seq))
        path = self.write('DAQ_0005.CSV', daq_block(version=5, records=DAQ_V5_RECORDS), rows)
        result = sd.import_csv(self.db, path, self.make_manifest(['kg1000_v', 'kg1000_kg'], DAQ_KINDS))
        summary = sd.resolve_recording(self.db)
        self.assertEqual((result['sd_format']['version'], result['sd_format']['schema']), (5, DAQ_V5_SCHEMA))
        self.assertEqual(summary['sd_formats'][0]['profile'], 'daq-v5')
        volts = [round(json.loads(v)[0], 6) for _, v, _, _ in self.replay_rows('KG1000')]
        self.assertIn(0.2, volts)
        self.assertIn(0.004, volts)
        # The DAQ's on-board kg is AMP1's only: P5 rows add no mass rows.
        kg = self.replay_rows('LOADCELL_WEIGHT_KG')
        self.assertTrue(kg)
        self.assertTrue(all(json.loads(v)[0] == 50.0 for _, v, _, _ in kg))


if __name__ == '__main__':
    unittest.main()
