"""Self-test of scripts/launch_gate.py: it must never print IDENTICAL for a
version that did not build, whose cargo run failed, or that is missing a case
or mode; and it must see a changed payload, an extra packet and a time shift."""
import importlib.util
import io
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location('launch_gate', ROOT / 'scripts/launch_gate.py')
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)

TEST_SOURCE = (ROOT / gate.TEST_FILE).read_text()
EXPECTED = gate.expected_cases(TEST_SOURCE)


def trace(case, mode, packets=(('0', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '06'),), press=0, note=1000):
    lines = [f'LAUNCH_GATE|{case}|{mode}|STATE|before|launch=false']
    for at, kind, sender, endpoints, payload in packets:
        lines.append(f'LAUNCH_GATE|{case}|{mode}|PKT|{at}|{kind}|{sender}|{endpoints}|{payload}')
    lines.append(f'LAUNCH_GATE|{case}|{mode}|PRESS|first|{press}')
    lines.append(f'LAUNCH_GATE|{case}|{mode}|NOTE|{note}|Launch not sent')
    return lines


def full_trace(change=None):
    change = change or {}
    lines = []
    for case, mode in sorted(EXPECTED):
        lines += change.get((case, mode), trace(case, mode))
    return lines


def completed(stdout='', stderr='', code=0):
    return subprocess.CompletedProcess([], code, stdout, stderr)


class SummaryTests(unittest.TestCase):
    def summarize(self, traces, failures=None, rerun=None, notes=()):
        versions = list(traces)
        failures = failures or {label: [] for label in versions}
        with tempfile.TemporaryDirectory() as out, redirect_stdout(io.StringIO()) as text:
            status = gate.summarize(
                versions,
                {label: gate.parse(lines) for label, lines in traces.items()},
                failures,
                EXPECTED,
                50,
                Path(out),
                rerun,
                notes,
            )
        return status, text.getvalue()

    def test_expected_cases_come_from_the_test_file(self):
        cases = {case for case, _ in EXPECTED}
        self.assertIn('Accepted', cases)
        self.assertIn('ValveBoardNearLimit', cases)
        self.assertEqual({mode for _, mode in EXPECTED}, {'Normal', 'TestFire'})

    def test_equal_traces_are_identical(self):
        status, text = self.summarize({'a': full_trace(), 'b': full_trace()})
        self.assertEqual(status, 0)
        self.assertIn('b vs a: IDENTICAL', text)

    def test_payload_extra_packet_and_time_shift_differ(self):
        key = ('Accepted', 'Normal')
        for packets in (
            (('0', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '07'),),
            (('0', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '06'), ('9', 'ABORT', 'GS', 'VALVE_BOARD', '')),
            (('60', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '06'),),
        ):
            status, text = self.summarize({'a': full_trace(), 'b': full_trace({key: trace(*key, packets)})})
            self.assertEqual(status, 1, packets)
            self.assertNotIn('IDENTICAL', text)

    PRESS_PACKETS = (
        ('0', 'FLIGHT_COMMAND', 'GS', 'FLIGHT_CONTROLLER', '01'),
        ('0', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '06'),
    )

    def pressed(self, packets, press=20, note=1000):
        key = ('Accepted', 'Normal')
        return full_trace({key: trace(*key, packets, press=press, note=note)})

    def test_press_internal_time_jitter_passes_and_is_reported(self):
        late = (('0', 'FLIGHT_COMMAND', 'GS', 'FLIGHT_CONTROLLER', '01'),
                ('54', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '06'))
        status, text = self.summarize(
            {'a': self.pressed(self.PRESS_PACKETS), 'b': self.pressed(late, press=60, note=1040)}
        )
        self.assertEqual(status, 0, text)
        self.assertIn('PRESS-INTERNAL TIMES', text)
        self.assertIn('largest gap 54 ms', text)
        self.assertIn('b vs a: IDENTICAL', text)

    def test_press_internal_order_payload_or_count_differences_fail(self):
        a = self.pressed(self.PRESS_PACKETS)
        swapped = self.pressed(tuple(reversed(self.PRESS_PACKETS)))
        payload = self.pressed((self.PRESS_PACKETS[0], ('0', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '07')))
        fewer = self.pressed(self.PRESS_PACKETS[:1])
        for b in (swapped, payload, fewer):
            status, text = self.summarize({'a': a, 'b': b})
            self.assertEqual(status, 1, text)
            self.assertNotIn('IDENTICAL', text)

    def test_an_entry_inside_the_press_on_one_side_only_is_timed(self):
        moved = (self.PRESS_PACKETS[0], ('3050', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '06'))
        status, text = self.summarize(
            {'a': self.pressed(self.PRESS_PACKETS, press=40), 'b': self.pressed(moved, press=40)}
        )
        self.assertEqual(status, 1, text)
        self.assertNotIn('IDENTICAL', text)

    def test_a_slower_press_beyond_the_bound_fails(self):
        slow = (self.PRESS_PACKETS[0], ('300', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '06'))
        status, text = self.summarize(
            {'a': self.pressed(self.PRESS_PACKETS, press=20), 'b': self.pressed(slow, press=320, note=1300)}
        )
        self.assertEqual(status, 1, text)
        self.assertIn('(> 250 ms)', text)
        self.assertNotIn('IDENTICAL', text)
        late_return = self.pressed(self.PRESS_PACKETS, press=400, note=1380)
        status, text = self.summarize({'a': self.pressed(self.PRESS_PACKETS, press=20), 'b': late_return})
        self.assertEqual(status, 1, text)
        self.assertIn('returned after 20 ms <> 400 ms', text)

    def test_an_entry_on_the_press_boundary_passes(self):
        # Just after the return (50 ms, returned at 50) vs just before it
        # (60 ms, returned at 61): both about 0 ms from the return.
        a = self.pressed((self.PRESS_PACKETS[0], ('50', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '06')), press=50, note=1050)
        b = self.pressed((self.PRESS_PACKETS[0], ('60', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '06')), press=61, note=1061)
        status, text = self.summarize({'a': a, 'b': b})
        self.assertEqual(status, 0, text)
        self.assertIn('b vs a: IDENTICAL', text)
        far = self.pressed((self.PRESS_PACKETS[0], ('5', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '06')), press=61, note=1061)
        status, text = self.summarize({'a': a, 'b': far})
        self.assertEqual(status, 1, text)

    def test_a_post_press_shift_of_60_ms_still_fails(self):
        status, text = self.summarize(
            {'a': self.pressed(self.PRESS_PACKETS), 'b': self.pressed(self.PRESS_PACKETS, note=1060)}
        )
        self.assertEqual(status, 1, text)
        self.assertNotIn('IDENTICAL', text)

    def test_times_are_measured_from_the_press(self):
        # The press's own packet (at 0 ms) is inside the press in both.
        key = ('Accepted', 'Normal')
        quick = full_trace({key: trace(*key, press=10, note=1010)})
        slow = trace(*key, press=120, note=1120)
        status, text = self.summarize({'a': quick, 'b': full_trace({key: slow})})
        self.assertEqual(status, 0, text)
        late = trace(*key, press=0, note=1120)
        status, text = self.summarize({'a': full_trace(), 'b': full_trace({key: late})})
        self.assertEqual(status, 1, text)

    def test_a_time_only_difference_is_traced_once_more(self):
        key = ('Accepted', 'Normal')
        late = full_trace({key: trace(*key, note=1120)})
        calls = []

        def settles(label):
            # The second runs agree.
            calls.append(label)
            return gate.parse(full_trace()), []

        status, text = self.summarize({'a': full_trace(), 'b': late}, rerun=settles)
        self.assertEqual((status, calls), (0, ['a', 'b']), text)
        self.assertIn('b vs a: IDENTICAL', text)
        status, text = self.summarize(
            {'a': full_trace(), 'b': late},
            rerun=lambda label: (gate.parse(late if label == 'b' else full_trace()), []),
        )
        self.assertEqual(status, 1)
        self.assertNotIn('IDENTICAL', text)

    def test_other_differences_are_not_retried(self):
        key = ('Accepted', 'Normal')
        changed = full_trace({key: trace(*key, (('0', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '07'),))})
        calls = []
        status, _ = self.summarize(
            {'a': full_trace(), 'b': changed}, rerun=lambda label: calls.append(label)
        )
        self.assertEqual((status, calls), (1, []))

    OFFLINE = 'Board offline since the launch: automatic abort off until heard:'

    def with_note(self, key, text, packets=None):
        lines = trace(*key) if packets is None else trace(*key, packets)
        return lines + [f'LAUNCH_GATE|{key[0]}|{key[1]}|NOTE|16400|{text}']

    def test_an_expected_note_passes_and_is_listed(self):
        key = ('Accepted', 'Normal')
        b = full_trace({key: self.with_note(key, f'{self.OFFLINE} Valve Board.')})
        status, text = self.summarize({'a': full_trace(), 'b': b}, notes=[self.OFFLINE])
        self.assertEqual(status, 0, text)
        self.assertIn('EXPECTED NOTES', text)
        self.assertIn('Valve Board.', text)
        self.assertIn('IDENTICAL (commands, packets, states); 1 expected notes', text)

    def test_an_unlisted_note_fails(self):
        key = ('Accepted', 'Normal')
        b = full_trace({key: self.with_note(key, 'Something else')})
        status, text = self.summarize({'a': full_trace(), 'b': b}, notes=[self.OFFLINE])
        self.assertEqual(status, 1, text)
        self.assertNotIn('IDENTICAL', text)

    def test_an_expected_note_never_hides_a_packet_difference(self):
        key = ('Accepted', 'Normal')
        packets = (('0', 'VALVE_COMMAND', 'GS', 'VALVE_BOARD', '07'),)
        b = full_trace({key: self.with_note(key, f'{self.OFFLINE} Valve Board.', packets)})
        status, text = self.summarize({'a': full_trace(), 'b': b}, notes=[self.OFFLINE])
        self.assertEqual(status, 1, text)
        self.assertNotIn('IDENTICAL', text)

    def test_expected_notes_apply_only_to_the_version_under_test(self):
        key = ('Accepted', 'Normal')
        b = full_trace({key: self.with_note(key, f'{self.OFFLINE} Valve Board.')})
        status, text = self.summarize({'a': full_trace(), 'b': b, 'c': full_trace()}, notes=[self.OFFLINE])
        self.assertEqual(status, 1, text)

    def test_only_notes_can_be_expected(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'expected.json'
            path.write_text('{"notes": [{"kind": "PKT", "prefix": "VALVE_COMMAND"}]}')
            with self.assertRaises(ValueError):
                gate.load_expected_notes(path)
            path.write_text('{"notes": [{"kind": "NOTE", "prefix": " "}]}')
            with self.assertRaises(ValueError):
                gate.load_expected_notes(path)
        self.assertEqual(gate.load_expected_notes(gate.EXPECTED_FILE), [self.OFFLINE])

    def test_a_missing_case_is_never_identical(self):
        missing = [line for line in full_trace() if '|ValveBoardNearLimit|TestFire|' not in line]
        for traces in ({'a': full_trace(), 'b': missing}, {'a': missing, 'b': missing}):
            status, text = self.summarize(traces)
            self.assertEqual(status, 2)
            self.assertNotIn('IDENTICAL', text)
            self.assertIn('ValveBoardNearLimit/TestFire', text)

    def test_a_failed_run_is_never_identical(self):
        status, text = self.summarize(
            {'a': full_trace(), 'b': full_trace()},
            {'a': [], 'b': ['normal: cargo exit 101']},
        )
        self.assertEqual(status, 2)
        self.assertNotIn('IDENTICAL', text)


class RunTests(unittest.TestCase):
    def run_version(self, *results):
        with tempfile.TemporaryDirectory() as out, mock.patch.object(
            gate.subprocess, 'run', side_effect=list(results)
        ):
            return gate.run(ROOT, 'x', Path(out))

    def test_a_build_failure_raises(self):
        for result in (
            completed(stderr='error[E0425]: cannot find value'),
            completed(stderr='error: could not compile `groundstation_backend`', code=101),
            completed(stderr='linker killed', code=137),
        ):
            with self.assertRaises(gate.BuildFailed):
                self.run_version(result)

    def test_a_nonzero_test_run_is_a_failure(self):
        stdout = '\n'.join(trace('Accepted', 'Normal')) + '\ntest result: FAILED. 0 passed; 1 failed\n'
        _, failed = self.run_version(completed(stdout=stdout, code=101), completed(stdout=stdout))
        self.assertIn('normal: cargo exit 101', failed)

    def test_every_version_builds_in_its_own_folder(self):
        with mock.patch.dict(gate.os.environ, {'CARGO_TARGET_DIR': '/t/shared'}):
            self.assertEqual(gate.target_dir('cfc98f99'), '/t/shared/launch-gate-cfc98f99')
            self.assertEqual(gate.target_dir('origin/dev'), '/t/shared/launch-gate-origin_dev')
            self.assertEqual(gate.target_dir('current'), '/t/shared/launch-gate-current')

    def test_main_prints_no_identical_when_a_version_does_not_build(self):
        with tempfile.TemporaryDirectory() as out, mock.patch.object(
            gate, 'export'
        ), mock.patch.object(gate, 'install_test'), mock.patch.object(
            gate, 'run', side_effect=gate.BuildFailed('b: build failed')
        ), mock.patch.object(
            gate.sys, 'argv', ['launch_gate.py', '--ref', 'a', '--ref', 'b', '--out', out]
        ), redirect_stdout(io.StringIO()) as text:
            status = gate.main()
            summary = (Path(out) / 'summary.txt').read_text()
        self.assertEqual(status, 2)
        self.assertNotIn('IDENTICAL', text.getvalue() + summary)


if __name__ == '__main__':
    unittest.main()
