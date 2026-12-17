"""The built-in model's motor values come from the motor file (tools/flight_profile/motor_spec.py, docs/motor-data.md).

Every number here is made up. The last test checks the station's own private files when they are installed (the
motor data folder and FlightForge with its motors) and is skipped without them.
"""
from __future__ import annotations

import json
import math
import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / 'tools' / 'flight_profile'))

import motor_data  # noqa: E402
import motor_spec  # noqa: E402


def made_up_answer(**grain) -> dict:
    g = {'length_m': 0.25, 'outer_d_m': 0.07, 'paraffin_density_kg_m3': 880.0, 'port_shape': 'star',
         'star_points': 7, 'root_radius_m': 0.011, 'tip_radius_m': 0.026, 'port_source': 'print file'}
    g.update(grain)
    return {
        'ok': True, 'op': 'motor_spec',
        'motor': {'name': 'MadeUpMotor', 'use': 'static fire', 'identity': {'sha256': 'ab' * 32, 'files': []}},
        'grain': {'name': 'made-up-star', 'label': 'Made-up star'},
        'spec': {
            'nozzle': {'throat_d_m': 0.0301, 'exit_d_m': 0.0602, 'diverging_half_angle_deg': 14.000000000000002,
                       'throat_erosion_model': 'none'},
            'tank': {'inner_d_m': 0.1201},
            'feed': {'valve_area_m2': 0.000401, 'valve_cd': 0.61, 'injector_holes': 50,
                     'injector_hole_d_m': 0.0011, 'injector_cd': 0.52},
            'regression': {'paraffin_a_m_s': 2.1e-05, 'paraffin_n': 0.6, 'abs_a_m_s': 1.1e-05, 'abs_n': 0.7},
            'cstar_efficiency': 0.77,
            'maximum_time_s': 15.0,
            'grain': g,
        },
    }


def made_up_spec() -> dict:
    return {
        'geometry': {
            'throat_d_m': {'value': 0.05, 'unit': 'm', 'source': 'old'},
            'injector_cd': {'value': 0.5, 'unit': '-', 'source': 'old', 'sigma': 0.15},
            'tank_volume_l': {'value': 12.0, 'unit': 'L', 'source': 'measured'},
        },
        'model': {'eta_cstar': {'value': 0.7, 'sigma': 0.1, 'source': 'old'}},
        'grains': {
            'round_one': {'label': 'Round', 'port_shape': {'value': 'circular'}, 'port_d_m': {'value': 0.04}},
            'pointy': {'label': 'Old', 'port_shape': {'value': 'star'}, 'grain_length_m': {'value': 0.1, 'unit': 'm'},
                       'abs_profile': {'value': 'gyroid_print'}},
        },
        'flight_grain': 'pointy',
        'fire_grain_default': 'pointy',
        'calibrated': {'values': {'injector_cd': 0.4}},
    }


class Apply(unittest.TestCase):
    def test_the_motor_files_values_replace_the_specs_and_the_rest_stays(self):
        spec = made_up_spec()
        out = motor_spec.apply(spec, made_up_answer())
        self.assertEqual(spec, made_up_spec(), 'the input is not changed')
        g = out['geometry']
        self.assertEqual(g['throat_d_m'], {'value': 0.0301, 'unit': 'm', 'source': 'motor file MadeUpMotor: nozzle throat'})
        self.assertEqual(g['injector_cd']['value'], 0.52)
        self.assertEqual(g['injector_cd']['sigma'], 0.15, 'sigma stays')
        self.assertEqual(g['nozzle_half_angle_deg']['value'], 14.0, 'no float noise')
        self.assertEqual(g['injector_holes']['value'], 50)
        self.assertEqual(g['throat_erosion_m_per_s']['value'], 0.0)
        self.assertEqual(g['tank_volume_l']['value'], 12.0, 'not in the motor file: kept')
        self.assertEqual(out['model']['eta_cstar']['value'], 0.77)
        self.assertEqual(out['model']['max_burn_s']['value'], 15.0)
        self.assertAlmostEqual(out['model']['eta_nozzle']['value'], (1 + math.cos(math.radians(14))) / 2, places=6)
        self.assertEqual(out['calibrated'], {'values': {'injector_cd': 0.4}}, 'the calibration is not touched')
        star = out['grains']['pointy']
        self.assertEqual(star['label'], 'Made-up star')
        self.assertEqual(star['grain_length_m'], {'value': 0.25, 'unit': 'm',
                                                  'source': 'motor file MadeUpMotor: grain length_m'})
        self.assertEqual(star['star_points']['value'], 7)
        self.assertEqual((star['star_root_radius_m']['value'], star['star_tip_radius_m']['value']), (0.011, 0.026))
        self.assertEqual(star['abs_profile'], {'value': 'gyroid_print'})
        self.assertEqual(out['grains']['round_one'], spec['grains']['round_one'], 'other grains stay')
        self.assertEqual((out['flight_grain'], out['fire_grain_default']), ('pointy', 'pointy'))
        self.assertEqual(out['motor_file']['name'], 'MadeUpMotor')
        self.assertEqual(out['motor_file']['grain'], 'made-up-star')
        self.assertEqual(out['motor_file']['grain_key'], 'pointy')
        self.assertEqual(out['motor_file']['identity_sha256'], 'ab' * 32)

    def test_a_circular_port_drops_the_star_keys(self):
        out = motor_spec.apply(made_up_spec(), made_up_answer(port_shape='circular', port_d_m=0.03,
                                                              port_source='case.yaml'))
        grain = out['grains']['pointy']
        self.assertEqual(grain['port_shape']['value'], 'circular')
        self.assertEqual(grain['port_d_m']['value'], 0.03)
        self.assertNotIn('star_points', grain)

    def test_a_spec_without_a_default_grain_gets_one(self):
        spec = made_up_spec()
        del spec['fire_grain_default']
        out = motor_spec.apply(spec, made_up_answer())
        self.assertIn(motor_spec.GRAIN_KEY, out['grains'])
        self.assertEqual(out['fire_grain_default'], motor_spec.GRAIN_KEY)
        # Once written, the spec's own record names the key.
        again = motor_spec.apply(out, made_up_answer())
        self.assertEqual(again, out)

    def test_what_the_built_in_model_cannot_fly_is_refused(self):
        answer = made_up_answer()
        answer['spec']['nozzle']['throat_erosion_model'] = 'made_up_erosion'
        with self.assertRaises(motor_spec.Problem):
            motor_spec.apply(made_up_spec(), answer)
        with self.assertRaises(motor_spec.Problem):
            motor_spec.apply(made_up_spec(), made_up_answer(port_shape='slot'))
        answer = made_up_answer()
        answer['spec']['feed']['valve_cd'] = None
        with self.assertRaises(motor_spec.Problem):
            motor_spec.apply(made_up_spec(), answer)


class Differences(unittest.TestCase):
    def test_a_written_spec_agrees_and_a_changed_value_is_named(self):
        answer = made_up_answer()
        out = motor_spec.apply(made_up_spec(), answer)
        self.assertEqual(motor_spec.differences(out, answer), [])
        out['geometry']['throat_d_m']['value'] = 0.0302
        diff = motor_spec.differences(out, answer)
        self.assertEqual(len(diff), 1)
        self.assertIn('geometry.throat_d_m.value: 0.0302', diff[0])
        # Another version of the motor file is a difference too, even with the same values.
        answer['motor']['identity']['sha256'] = 'cd' * 32
        out['geometry']['throat_d_m']['value'] = 0.0301
        self.assertEqual([d.split(':')[0] for d in motor_spec.differences(out, answer)],
                         ['motor_file.identity_sha256'])

    def test_the_same_motor_file_gives_the_same_bytes(self):
        a = motor_spec.text(motor_spec.apply(made_up_spec(), made_up_answer()))
        b = motor_spec.text(motor_spec.apply(json.loads(a), made_up_answer()))
        self.assertEqual(a, b)


FAKE = '''#!{python} -I
import json, sys
request = json.loads(sys.stdin.read())
answers = json.loads(open({answers!r}).read())
print(json.dumps(answers.get(request.get('op'), {{'ok': False, 'error': {{'message': "Unknown op 'x'"}}}})))
'''


class Program(unittest.TestCase):
    """The station runs the installed FlightForge program; here a made-up one."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.ff = self.dir / 'flightforge-install'
        self.ff.mkdir()
        self.data = self.dir / 'motor_data'
        self.data.mkdir()
        self.env = mock.patch.dict(os.environ, {motor_data.ENV: str(self.data),
                                                motor_spec.INSTALL_DIR_ENV: str(self.ff)})
        self.env.start()

    def tearDown(self):
        self.env.stop()
        self.tmp.cleanup()

    def install(self, answers: dict):
        (self.dir / 'answers.json').write_text(json.dumps(answers))
        program = self.ff / 'flightforge'
        program.write_text(FAKE.format(python=sys.executable, answers=str(self.dir / 'answers.json')))
        program.chmod(program.stat().st_mode | stat.S_IXUSR)

    def write_spec(self, spec: dict) -> Path:
        path = self.data / motor_data.SPEC
        path.write_text(motor_spec.text(spec))
        return path

    def test_a_write_leaves_no_temporary_file(self):
        written = motor_data.write_text(motor_data.SPEC, '{}\n')
        self.assertEqual(written.read_text(), '{}\n')
        self.assertEqual(sorted(p.name for p in self.data.iterdir()), [motor_data.SPEC])

    def test_ask_runs_the_installed_program(self):
        with self.assertRaises(motor_spec.Problem) as e:
            motor_spec.ask('MadeUpMotor')
        self.assertIn('not installed', str(e.exception))
        self.install({'motor_spec': made_up_answer()})
        self.assertEqual(motor_spec.ask('MadeUpMotor')['motor']['name'], 'MadeUpMotor')
        self.install({})
        with self.assertRaises(motor_spec.Problem) as e:
            motor_spec.ask('MadeUpMotor')
        self.assertIn('no motor_spec', str(e.exception))
        self.install({'motor_spec': {'ok': False, 'error': {'message': 'There is no motor X.'}}})
        with self.assertRaises(motor_spec.Problem) as e:
            motor_spec.ask('X')
        self.assertIn('There is no motor X.', str(e.exception))
        # An answer of another shape (a program that answers every op alike) is no motor_spec answer.
        self.install({'motor_spec': {'ok': True, 'op': 'describe', 'motors': []}})
        with self.assertRaises(motor_spec.Problem) as e:
            motor_spec.ask('MadeUpMotor')
        self.assertIn('gave no motor_spec answer', str(e.exception))
        # JSON that is no object at all.
        self.install({'motor_spec': [1, 2]})
        with self.assertRaises(motor_spec.Problem) as e:
            motor_spec.ask('MadeUpMotor')
        self.assertIn('gave no motor_spec answer', str(e.exception))
        lines = []
        self.write_spec(dict(made_up_spec(), motor_file={'name': 'MadeUpMotor'}))
        motor_spec.after_install(self.ff, lines.append)
        self.assertTrue(any('gave no motor_spec answer' in line for line in lines), lines)

    def test_check_write_and_the_pin(self):
        self.install({'motor_spec': made_up_answer()})
        path = self.write_spec(made_up_spec())
        lines = []
        self.assertEqual(motor_spec.main([], say=lines.append), 1)
        self.assertIn('names no motor file', lines[-1])
        lines.clear()
        self.assertEqual(motor_spec.main(['--motor', 'MadeUpMotor'], say=lines.append), 1)
        self.assertIn('differs from motor file MadeUpMotor', lines[0])
        want = motor_spec.text(motor_spec.apply(made_up_spec(), made_up_answer()))
        # This build pins another version: a station keeps the file it has.
        with mock.patch.object(motor_data, 'pins', return_value={motor_data.SPEC: '0' * 64}):
            lines.clear()
            self.assertEqual(motor_spec.main(['--write', '--motor', 'MadeUpMotor'], say=lines.append), 1)
            self.assertIn('Not written', lines[0])
            self.assertEqual(path.read_text(), motor_spec.text(made_up_spec()))
        # This build pins what the motor file gives: written, then it agrees.
        with mock.patch.object(motor_data, 'pins', return_value={motor_data.SPEC: motor_data.sha_text(want)}):
            self.assertEqual(motor_spec.main(['--write', '--motor', 'MadeUpMotor'], say=lines.append), 0)
            self.assertEqual(path.read_text(), want)
            lines.clear()
            self.assertEqual(motor_spec.main([], say=lines.append), 0, lines)
            self.assertIn('has the values of motor file MadeUpMotor', lines[-1])

    def test_after_install_is_quiet_without_a_spec_naming_a_motor_file(self):
        self.install({'motor_spec': made_up_answer()})
        lines = []
        motor_spec.after_install(self.ff, lines.append)
        self.assertEqual(lines, [], 'no motor data: nothing to say')
        self.write_spec(made_up_spec())
        motor_spec.after_install(self.ff, lines.append)
        self.assertEqual(lines, [], 'the spec names no motor file')
        spec = motor_spec.apply(made_up_spec(), made_up_answer())
        spec['geometry']['throat_d_m']['value'] = 0.05
        self.write_spec(spec)
        with mock.patch.object(motor_data, 'pins', return_value={motor_data.SPEC: '0' * 64}):
            motor_spec.after_install(self.ff, lines.append)
        self.assertTrue(lines and all(line.startswith('Motor model: ') for line in lines), lines)
        self.assertTrue(any('geometry.throat_d_m' in line for line in lines), lines)


def _installed_reason() -> str | None:
    why = motor_data.reason((motor_data.SPEC,))
    if why:
        return why
    if not (json.loads(motor_data.read_text(motor_data.SPEC)).get('motor_file') or {}).get('name'):
        return f'{motor_data.SPEC} names no motor file'
    if not (motor_spec.install_dir() / 'flightforge').is_file():
        return f'FlightForge is not installed in {motor_spec.install_dir()}'
    return None


INSTALLED = _installed_reason()


@unittest.skipIf(INSTALLED, f'{INSTALLED}; this checks a station with its private files')
class Installed(unittest.TestCase):
    def setUp(self):
        # A station can run a FlightForge older than motor_spec (station API 1.2, FlightForge 1.6.0): say so.
        motor = json.loads(motor_data.read_text(motor_data.SPEC))['motor_file']['name']
        try:
            motor_spec.ask(motor)
        except motor_spec.Problem as e:
            if 'has no motor_spec' in str(e):
                self.skipTest(f'{e}; update FlightForge (./build.py flightforge) to run this check')
            raise

    def test_the_built_in_model_has_the_motor_files_values(self):
        lines = []
        self.assertEqual(motor_spec.main([], say=lines.append), 0, '\n'.join(lines))


if __name__ == '__main__':
    unittest.main()
