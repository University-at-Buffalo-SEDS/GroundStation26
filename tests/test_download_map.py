import importlib.util
import unittest
import unittest.mock
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('download_map', Path(__file__).resolve().parents[1] / 'download_map.py')
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

CARGO = ['cargo', 'run', '--release', '-p', 'map_downloader', '--']
ALL = ['--session', '--phases', 'imagery,terrain,buildings']


class LauncherTests(unittest.TestCase):
    """download_map.py checks the options, sets the environment and execs one
    `map_downloader --session` that runs every phase."""

    def invoke(self, args, tty=False, env=None):
        with patch('sys.argv', ['download_map.py'] + args), \
                patch.dict(module.os.environ, env or {}, clear=True), \
                patch.object(module.sys.stdin, 'isatty', return_value=tty), \
                patch.object(module.sys.stdout, 'isatty', return_value=tty), \
                patch.object(module, 'launch') as launch:
            module.main()
        self.assertEqual(launch.call_count, 1)
        call = launch.call_args
        self.cmd = call.args[0]
        self.env = call.kwargs['env']
        self.cwd = call.kwargs['cwd']
        return self.cmd

    def test_one_session_runs_every_phase_from_the_repository(self):
        self.assertEqual(self.invoke([]), CARGO + ALL)
        self.assertEqual(self.cwd, Path(module.__file__).resolve().parent)

    def test_test_flag_goes_to_the_session(self):
        self.assertEqual(self.invoke(['--test']), CARGO + ALL + ['--test'])
        # --test never opens the picker, even on a terminal.
        self.assertEqual(self.invoke(['--test'], tty=True), CARGO + ALL + ['--test'])

    def test_the_terminal_ui_asks_for_regions_unless_given(self):
        self.assertEqual(self.invoke([], tty=True), CARGO + ALL + ['--pick-regions'])
        self.assertEqual(self.invoke(['--regions', 'URRG,midland'], tty=True), CARGO + ALL)
        self.assertEqual(self.env['MAP_REGIONS'], 'urrg,midland')
        # Off a terminal, under CI or --non-interactive: no picker, default regions.
        self.assertEqual(self.invoke([]), CARGO + ALL)
        self.assertNotIn('MAP_REGIONS', self.env)
        self.assertEqual(self.invoke([], tty=True, env={'CI': '1'}), CARGO + ALL)
        self.assertEqual(self.invoke(['--non-interactive'], tty=True), CARGO + ALL + ['--non-interactive'])
        with self.assertRaises(SystemExit):
            self.invoke(['--regions', 'texas'])

    def test_failure_policy_is_forwarded_and_checked(self):
        self.assertEqual(self.invoke(['--non-interactive', '--on-failure', 'skip']),
                         CARGO + ALL + ['--non-interactive', '--on-failure', 'skip'])
        self.assertEqual(self.invoke(['--on-failure', 'retry'])[-2:], ['--on-failure', 'retry'])
        with self.assertRaises(SystemExit), patch('sys.stderr'):
            self.invoke(['--on-failure', 'later'])

    def test_direct_interface_and_existing_configuration_preserved(self):
        self.invoke(['--test', '--direct-interface', 'eth0', '--max-concurrent', '1024', '--max-bandwidth-mibps', '0'])
        self.assertEqual(self.env['MAP_DIRECT_INTERFACE'], 'eth0')
        self.assertEqual(self.env['MAP_MAX_CONCURRENT'], '1024')
        self.assertEqual(self.env['MAP_MAX_BANDWIDTH_MIBPS'], '0.0')

    def test_direct_interface_has_no_fallback_unless_asked(self):
        self.invoke(['--test', '--direct-interface', 'eth1'])
        self.assertNotIn('MAP_DIRECT_FALLBACK', self.env)
        self.invoke(['--test', '--direct-interface', 'eth1', '--direct-fallback'])
        self.assertEqual(self.env['MAP_DIRECT_FALLBACK'], '1')
        with self.assertRaises(SystemExit):
            self.invoke(['--direct-fallback'])
        self.invoke(['--test', '--direct-interface'])
        self.assertEqual(self.env['MAP_DIRECT_INTERFACE'], 'auto')

    def test_profile_overrides_only_profile_and_preserves_explicit_region(self):
        self.invoke(['--profile', 'rrls', '--test'], env={'MAP_PROFILE': 'groundstation', 'MAP_REGION': 'custom'})
        self.assertEqual(self.env['MAP_PROFILE'], 'rrls')
        self.assertEqual(self.env['MAP_REGION'], 'custom')

    def test_targeted_repairs_run_only_the_imagery_with_those_tiles(self):
        cmd = self.invoke(['--repair-tile', '17/37437/48311', '--repair-tile', '17/36836/48184'], tty=True)
        self.assertEqual(cmd, CARGO + ['--session', '--phases', 'imagery', '--repair-tile', '17/37437/48311',
                                       '--repair-tile', '17/36836/48184'])
        with self.assertRaises(SystemExit) as error, patch('sys.stderr'):
            self.invoke(['--test', '--repair-tile', '0/0/0'])
        self.assertEqual(error.exception.code, 2)

    def test_no_bundle_selects_legacy_files_and_only_the_imagery(self):
        cmd = self.invoke(['--no-bundle'])
        self.assertEqual(self.env['MAP_BUILD_BUNDLE'], '0')
        self.assertEqual(self.env['MAP_DIRECT_TO_BUNDLE'], '0')
        self.assertEqual(cmd[-1], 'imagery')
        self.assertEqual(self.invoke(['--via-tiles'])[-1], 'imagery')

    def test_terrain_and_buildings_can_be_skipped_or_run_alone(self):
        self.assertEqual(self.invoke(['--no-terrain'])[-1], 'imagery,buildings')
        self.assertEqual(self.invoke(['--no-buildings', '--no-terrain'])[-1], 'imagery')
        self.assertEqual(self.invoke(['--terrain-only', '--terrain-max-zoom', '14'])[-1], 'terrain')
        self.assertEqual(self.env['MAP_TERRAIN_MAX_ZOOM'], '14')
        self.assertEqual(self.invoke(['--profile', 'rrls', '--buildings-only'])[-1], 'buildings')
        self.assertEqual(self.env['MAP_PROFILE'], 'rrls')
        for bad in (['--terrain-only', '--no-terrain'], ['--terrain-max-zoom', '16'], ['--terrain-only', '--via-tiles'],
                    ['--buildings-only', '--no-buildings'], ['--buildings-only', '--terrain-only'],
                    ['--buildings-only', '--no-bundle']):
            with self.assertRaises(SystemExit), patch('sys.stderr'):
                self.invoke(bad)

    def test_pruning_refresh_and_compact_are_forwarded(self):
        self.invoke([])
        self.assertNotIn('MAP_PRUNE', self.env)
        self.assertNotIn('MAP_COMPACT', self.env)
        self.invoke(['--keep-outside'])
        self.assertEqual(self.env['MAP_PRUNE'], 'off')
        self.invoke(['--regions', 'urrg', '--prune'])
        self.assertEqual(self.env['MAP_PRUNE'], 'selected')
        self.invoke(['--refresh-older-than', '30', '--compact'])
        self.assertEqual(self.env['MAP_REFRESH_OLDER_THAN_DAYS'], '30.0')
        self.assertEqual(self.env['MAP_COMPACT'], '1')
        for bad in (['--keep-outside', '--prune'], ['--refresh-older-than', '-1']):
            with self.assertRaises(SystemExit), patch('sys.stderr'):
                self.invoke(bad)

    def test_overpass_hosts_are_forwarded_in_order(self):
        self.invoke([])
        self.assertNotIn('MAP_BUILDINGS_OVERPASS_URLS', self.env)
        with patch('builtins.print'):
            self.invoke(['--overpass-url', 'https://b.example/api/interpreter',
                         '--overpass-url', 'https://a.example/api/interpreter,https://b.example/api/interpreter'])
        self.assertEqual(self.env['MAP_BUILDINGS_OVERPASS_URLS'],
                         'https://b.example/api/interpreter,https://a.example/api/interpreter')
        with self.assertRaises(SystemExit), patch('sys.stderr'):
            self.invoke(['--overpass-url', 'b.example/api'])

    def test_legacy_migration_flag_is_forwarded_and_the_ui_asks_otherwise(self):
        self.invoke(['--migrate-legacy'])
        self.assertEqual(self.env['MAP_MIGRATE_LEGACY'], '1')
        # Without the flag nothing asks here; the session's UI does when it finds leftovers.
        with patch('builtins.input') as ask:
            self.invoke([], tty=True)
        ask.assert_not_called()
        self.assertNotIn('MAP_MIGRATE_LEGACY', self.env)
        with self.assertRaises(SystemExit), patch('sys.stderr'):
            self.invoke(['--migrate-legacy', '--via-tiles'])

    def test_launch_replaces_the_process_in_the_repository(self):
        with patch.object(module.os, 'chdir') as chdir, patch.object(module.os, 'execvpe') as execvpe, \
                patch('builtins.print'):
            module.launch(['cargo', 'run'], Path('/repo'), {'A': '1'})
        chdir.assert_called_once_with(Path('/repo'))
        execvpe.assert_called_once_with('cargo', ['cargo', 'run'], {'A': '1'})


if __name__ == '__main__':
    unittest.main()
