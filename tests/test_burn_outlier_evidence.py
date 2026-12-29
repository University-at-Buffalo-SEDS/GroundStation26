"""Self-test of scripts/burn_outlier_evidence.py: each version gets the
evidence test with its own rule, and the table names every changed fire."""
import importlib.util
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location('evidence', ROOT / 'scripts/burn_outlier_evidence.py')
ev = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ev)


def tree(thrust: str, burn_report: str) -> Path:
    root = Path(tempfile.mkdtemp())
    (root / ev.THRUST).parent.mkdir(parents=True)
    (root / ev.THRUST).write_text(thrust)
    (root / ev.BURN_REPORT).write_text(burn_report)
    return root


def report(impulse, peak=3000.0, burn=5.0, bound=False, drops=()):
    return {'total_impulse_ns': impulse, 'peak_thrust_n': peak, 'burn_time_s': burn,
            'impulse_lower_bound': bound, 'drops': list(drops)}


class Evidence(unittest.TestCase):
    def test_each_version_gets_its_rule(self):
        current = tree('pub(crate) fn screen_kg1000(', 'kg1000_rated_kg fn thrust_config_at(')
        self.assertEqual(ev.evidence_source(current), (ROOT / ev.EVIDENCE).read_text())
        # The screen from before the marks of unreliable readings: no marks.
        no_marks = ev.evidence_source(tree('pub(crate) fn screen_kg1000(', 'kg1000_rated_kg'))
        self.assertIn('screen_kg1000(&raw, &inputs.thrust_config())', no_marks)
        self.assertNotIn('thrust_config_at', no_marks)
        self.assertNotIn('shipped_marks', no_marks)
        rated = ev.evidence_source(tree('fn kg1000_good(', 'pub kg1000_rated_kg'))
        fixed = ev.evidence_source(tree('fn kg1000_good(', '#[cfg(test)]\nmod htfp_only_tests;\n'))
        self.assertIn('(-50.0, f64::INFINITY)', rated)
        self.assertIn('set_station_ratings', rated)
        self.assertIn('(-50.0, 600.0)', fixed)
        self.assertNotIn('set_station_ratings', fixed)
        for text in (rated, fixed):
            self.assertNotIn('screen_kg1000', text)
            self.assertNotIn('{valid}', text)
            self.assertIn('fn load(', text)

    def test_the_test_is_registered_once(self):
        root = tree('fn kg1000_good(', '#[cfg(test)]\nmod htfp_only_tests;\n')
        ev.install(root)
        ev.install(root)
        self.assertEqual((root / ev.BURN_REPORT).read_text().count('mod evidence;'), 1)
        self.assertTrue((root / ev.EVIDENCE).exists())

    def test_drops_are_grouped_into_time_ranges(self):
        drops = [{'t_s': 0.1, 'reason': 'rail'}, {'t_s': 0.12, 'reason': 'near_rail'},
                 {'t_s': 2.0, 'reason': 'spike'}]
        self.assertEqual(ev.ranges(drops), ['T+0.100…+0.120 s 2× near_rail/rail', 'T+2.000 s 1× spike'])
        self.assertEqual(ev.by_reason(drops), 'near_rail 1, rail 1, spike 1')

    def test_changed_fires_are_listed(self):
        self.assertEqual(ev.changed(report(1000.0), report(1004.0)), [])
        self.assertEqual(len(ev.changed(report(1000.0), report(1010.0, burn=5.05))), 2)
        self.assertEqual(ev.changed({'error': 'x'}, {'error': 'x'}), [])
        text = ev.table(['a', 'b'], {'a': {'f': report(1000.0)}, 'b': {'f': report(900.0)}})
        self.assertIn('- f, b: total_impulse_ns 1000 -> 900', text)
        same = ev.table(['a', 'b'], {'a': {'f': report(1000.0)}, 'b': {'f': report(1000.0)}})
        self.assertIn('- none', same)


if __name__ == '__main__':
    unittest.main()
