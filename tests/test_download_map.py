import importlib.util, unittest, unittest.mock
from unittest.mock import patch
from pathlib import Path
spec=importlib.util.spec_from_file_location('download_map',Path(__file__).resolve().parents[1]/'download_map.py');module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
class WrapperTests(unittest.TestCase):
 def invoke(self,args,plan=None):
  with patch('sys.argv',['download_map.py']+args),patch.dict(module.os.environ,{},clear=True),patch.object(module,'run')as run,patch.object(module,'fetch_plan',return_value=plan)as fetch:
   module.main()
  self.plan_calls=fetch.call_count
  self.runs=[call.args[0] for call in run.call_args_list]
  return run.call_args_list[0]
 def test_test_flag_forwarded_to_rust_binary(self):
  args=self.invoke(['--test']);self.assertEqual(args.args[0],['cargo','run','--release','-p','map_downloader','--','--test'])
 def test_direct_interface_and_existing_configuration_preserved(self):
  args=self.invoke(['--test','--direct-interface','eth0','--max-concurrent','1024','--max-bandwidth-mibps','0']);self.assertEqual(args.kwargs['env']['MAP_DIRECT_INTERFACE'],'eth0');self.assertEqual(args.kwargs['env']['MAP_MAX_CONCURRENT'],'1024');self.assertEqual(args.kwargs['env']['MAP_MAX_BANDWIDTH_MIBPS'],'0.0')
 def test_direct_interface_has_no_fallback_unless_asked(self):
  args=self.invoke(['--test','--direct-interface','eth1']);self.assertNotIn('MAP_DIRECT_FALLBACK',args.kwargs['env'])
  args=self.invoke(['--test','--direct-interface','eth1','--direct-fallback']);self.assertEqual(args.kwargs['env']['MAP_DIRECT_FALLBACK'],'1')
  with self.assertRaises(SystemExit):self.invoke(['--direct-fallback'])
 def test_auto_interface_flag_and_test_compatible(self):
  args=self.invoke(['--test','--direct-interface']);self.assertEqual(args.kwargs['env']['MAP_DIRECT_INTERFACE'],'auto')
 def test_rrls_profile_is_explicit_and_preserves_other_configuration(self):
  args=self.invoke(['--profile','rrls','--test','--max-concurrent','1024']);self.assertEqual(args.kwargs['env']['MAP_PROFILE'],'rrls');self.assertEqual(args.kwargs['env']['MAP_MAX_CONCURRENT'],'1024');self.assertEqual(args.args[0][-2:],['--','--test'])
 def test_profile_overrides_only_profile_and_preserves_explicit_region(self):
  with patch('sys.argv',['download_map.py','--profile','rrls','--test']),patch.dict(module.os.environ,{'MAP_PROFILE':'groundstation','MAP_REGION':'custom'},clear=True),patch.object(module,'run')as run:
   module.main()
  self.assertEqual(run.call_args.kwargs['env']['MAP_PROFILE'],'rrls');self.assertEqual(run.call_args.kwargs['env']['MAP_REGION'],'custom')
 def test_targeted_repairs_forward_only_selected_coordinates(self):
  args=self.invoke(['--repair-tile','17/37437/48311','--repair-tile','17/36836/48184']);self.assertEqual(args.args[0][-5:],['--','--repair-tile','17/37437/48311','--repair-tile','17/36836/48184'])
 def test_probe_and_repair_are_rejected_before_starting_cargo(self):
  with self.assertRaises(SystemExit)as error:self.invoke(['--test','--repair-tile','0/0/0'])
  self.assertEqual(error.exception.code,2)
 def test_no_bundle_selects_legacy_files_instead_of_a_silent_direct_noop(self):
  args=self.invoke(['--no-bundle']);self.assertEqual(args.kwargs['env']['MAP_BUILD_BUNDLE'],'0');self.assertEqual(args.kwargs['env']['MAP_DIRECT_TO_BUNDLE'],'0')
 def test_regions_flag_selects_high_detail_regions_without_a_prompt(self):
  args=self.invoke(['--regions','URRG,midland']);self.assertEqual(args.kwargs['env']['MAP_REGIONS'],'urrg,midland')
  with self.assertRaises(SystemExit):self.invoke(['--regions','texas'])
 def test_no_prompt_and_default_regions_off_a_terminal(self):
  with patch.object(module.sys.stdin,'isatty',return_value=False):args=self.invoke([])
  self.assertNotIn('MAP_REGIONS',args.kwargs['env'])
 def test_ordinary_download_command_unchanged(self):
  args=self.invoke([]);self.assertEqual(args.args[0],['cargo','run','--release','-p','map_downloader'])
 def test_terrain_follows_the_imagery_for_the_same_regions(self):
  self.invoke(['--regions','midland']);self.assertEqual(self.runs,[['cargo','run','--release','-p','map_downloader'],['cargo','run','--release','-p','map_downloader','--','--terrain'],['cargo','run','--release','-p','map_downloader','--','--buildings']])
  self.invoke(['--test']);self.assertEqual(self.runs[1][-2:],['--test','--terrain'])
 def test_terrain_can_be_skipped_or_run_alone(self):
  self.invoke(['--no-terrain']);self.assertEqual([r[-1] for r in self.runs],['map_downloader','--buildings'])
  args=self.invoke(['--terrain-only','--terrain-max-zoom','14']);self.assertEqual(self.runs,[['cargo','run','--release','-p','map_downloader','--','--terrain']]);self.assertEqual(args.kwargs['env']['MAP_TERRAIN_MAX_ZOOM'],'14')
  for bad in (['--terrain-only','--no-terrain'],['--terrain-max-zoom','16'],['--terrain-only','--via-tiles']):
   with self.assertRaises(SystemExit):self.invoke(bad)
 def test_repairs_and_legacy_files_do_not_start_a_terrain_run(self):
  self.invoke(['--repair-tile','1/0/0']);self.assertEqual(len(self.runs),1)
  self.invoke(['--via-tiles']);self.assertEqual(len(self.runs),1)
 def test_buildings_follow_the_terrain_and_can_be_skipped_or_run_alone(self):
  self.invoke(['--test']);self.assertEqual(self.runs[2][-2:],['--test','--buildings'])
  self.invoke(['--no-buildings','--no-terrain']);self.assertEqual(self.runs,[['cargo','run','--release','-p','map_downloader']])
  args=self.invoke(['--profile','rrls','--buildings-only']);self.assertEqual(self.runs,[['cargo','run','--release','-p','map_downloader','--','--buildings']]);self.assertEqual(args.kwargs['env']['MAP_PROFILE'],'rrls')
  for bad in (['--buildings-only','--no-buildings'],['--buildings-only','--terrain-only'],['--buildings-only','--no-bundle']):
   with self.assertRaises(SystemExit):self.invoke(bad)
class UpgradeFlagTests(unittest.TestCase):
 def env(self,args):
  with patch('sys.argv',['download_map.py']+args),patch.dict(module.os.environ,{},clear=True),patch.object(module,'run')as run,patch.object(module,'fetch_plan',return_value=None):
   module.main()
  return run.call_args_list[0].kwargs['env']
 def test_pruning_defaults_on_and_flags_choose_keep_or_selection(self):
  env=self.env([]);self.assertNotIn('MAP_PRUNE',env);self.assertNotIn('MAP_COMPACT',env)
  self.assertEqual(self.env(['--keep-outside'])['MAP_PRUNE'],'off')
  self.assertEqual(self.env(['--regions','urrg','--prune'])['MAP_PRUNE'],'selected')
  with self.assertRaises(SystemExit):self.env(['--keep-outside','--prune'])
 def test_refresh_and_compact_are_forwarded(self):
  env=self.env(['--refresh-older-than','30','--compact']);self.assertEqual(env['MAP_REFRESH_OLDER_THAN_DAYS'],'30.0');self.assertEqual(env['MAP_COMPACT'],'1')
  with self.assertRaises(SystemExit):self.env(['--refresh-older-than','-1'])
class LegacyMigrationTests(unittest.TestCase):
 def env(self,args,tty=False,answer='n',root=None):
  with patch('sys.argv',['download_map.py']+args),patch.dict(module.os.environ,{},clear=True),patch.object(module,'run')as run,patch.object(module,'fetch_plan',return_value=None),patch.object(module.sys.stdin,'isatty',return_value=tty),patch.object(module,'pick_regions_tui',return_value=['ub']),patch('builtins.input',return_value=answer)as ask,patch.object(module,'legacy_leftovers',return_value=[Path('/x/tiles')]if root else []):
   module.main()
  self.asked=ask.call_count
  return run.call_args_list[0].kwargs['env']
 def test_flag_migrates_without_asking(self):
  self.assertEqual(self.env(['--migrate-legacy'])['MAP_MIGRATE_LEGACY'],'1')
  with self.assertRaises(SystemExit):self.env(['--migrate-legacy','--via-tiles'])
 def test_terminal_asks_only_when_leftovers_exist(self):
  self.assertEqual(self.env([],tty=True,answer='y',root=True)['MAP_MIGRATE_LEGACY'],'1');self.assertEqual(self.asked,1)
  self.assertNotIn('MAP_MIGRATE_LEGACY',self.env([],tty=True,answer='n',root=True))
  self.assertNotIn('MAP_MIGRATE_LEGACY',self.env([],tty=True,root=False));self.assertEqual(self.asked,0)
  self.assertNotIn('MAP_MIGRATE_LEGACY',self.env([],tty=False,root=True));self.assertEqual(self.asked,0)
 def test_leftovers_are_found_for_the_selected_region(self):
  import tempfile
  with tempfile.TemporaryDirectory()as tmp:
   root=Path(tmp);base=root/'backend/data/maps/rrls';(base/'tiles/3').mkdir(parents=True);(base/'tiles.sqlite.tmp').write_bytes(b'')
   self.assertEqual(module.legacy_leftovers(root,{'MAP_PROFILE':'rrls'}),[base/'tiles',base/'tiles.sqlite.tmp'])
   self.assertEqual(module.legacy_leftovers(root,{}),[])
PLAN={'imagery':{'unit':'tiles','planned':100,'pending':40},'terrain':{'unit':'tiles','planned':50,'pending':50},'buildings':{'unit':'chunks','planned':10,'pending':0}}
class ProgressPlanTests(unittest.TestCase):
 def invoke(self,args,plan=PLAN):
  with patch('sys.argv',['download_map.py']+args),patch.dict(module.os.environ,{},clear=True),patch.object(module,'run')as run,patch.object(module,'fetch_plan',return_value=plan)as fetch,patch.object(module.time,'monotonic',side_effect=[0.0,8.0,10.0,15.0,20.0,21.0]):
   module.main()
  return fetch,run
 def test_every_run_gets_the_whole_plan_and_its_own_index(self):
  fetch,run=self.invoke(['--regions','ub'])
  self.assertEqual(fetch.call_count,1)
  plans=[module.json.loads(c.kwargs['env']['MAP_PROGRESS_PLAN'])for c in run.call_args_list]
  self.assertEqual([p['index']for p in plans],[0,1,2])
  self.assertEqual([ph['name']for ph in plans[0]['phases']],['imagery','terrain','buildings'])
  self.assertEqual(plans[0]['phases'][0],{'name':'imagery','unit':'tiles','planned':100,'pending':40,'seconds_per_unit':None})
  # The imagery run took 8 s for its 40 pending tiles: 0.2 s per tile for the later ETAs.
  self.assertEqual(plans[1]['phases'][0]['seconds_per_unit'],0.2)
  self.assertEqual(plans[2]['phases'][1]['seconds_per_unit'],0.1)
  self.assertEqual(run.call_args_list[0].kwargs['env']['MAP_REGIONS'],'ub')
 def test_skipped_phases_are_not_in_the_overall_plan(self):
  fetch,run=self.invoke(['--no-terrain'])
  plans=[module.json.loads(c.kwargs['env']['MAP_PROGRESS_PLAN'])for c in run.call_args_list]
  self.assertEqual([ph['name']for ph in plans[1]['phases']],['imagery','buildings'])
 def test_probes_repairs_and_single_runs_do_not_plan(self):
  for args in (['--test'],['--repair-tile','1/0/0'],['--terrain-only']):
   fetch,run=self.invoke(args)
   self.assertEqual(fetch.call_count,0)
   self.assertTrue(all('MAP_PROGRESS_PLAN' not in c.kwargs['env']for c in run.call_args_list))
 def test_without_a_plan_the_runs_still_go_ahead(self):
  fetch,run=self.invoke([],plan=None)
  self.assertEqual(len(run.call_args_list),3)
  self.assertTrue(all('MAP_PROGRESS_PLAN' not in c.kwargs['env']for c in run.call_args_list))
 def test_plan_line_is_found_among_other_output(self):
  out='Planning...\nz=3: 2 invalid cached tile headers queued\nMAP_PLAN_JSON {"imagery":{"unit":"tiles","planned":5,"pending":1}}\n'
  self.assertEqual(module.parse_plan(out),{'imagery':{'unit':'tiles','planned':5,'pending':1}})
  self.assertIsNone(module.parse_plan('MAP_PLAN_JSON {broken'))
  self.assertIsNone(module.parse_plan(''))
  self.assertEqual(module.describe_plan(PLAN,['imagery','buildings']),'Overall plan: imagery 100 tiles (60 already saved); buildings 10 chunks (10 already saved); 70/110 done')
 def test_slow_or_failed_planning_falls_back_without_stalling(self):
  with patch.object(module.subprocess,'run',side_effect=module.subprocess.TimeoutExpired(['x'],1)):self.assertIsNone(module.fetch_plan(Path('.'),{}))
  with patch.object(module.subprocess,'run',side_effect=module.subprocess.CalledProcessError(1,['x'])):self.assertIsNone(module.fetch_plan(Path('.'),{}))
  done=unittest.mock.MagicMock(stdout='MAP_PLAN_JSON {"imagery":{"planned":1,"pending":0}}\n')
  with patch.object(module.subprocess,'run',return_value=done)as run:self.assertEqual(module.fetch_plan(Path('.'),{}),{'imagery':{'planned':1,'pending':0}})
  self.assertEqual(run.call_args.kwargs['timeout'],module.PLAN_TIMEOUT_S);self.assertEqual(run.call_args.kwargs['stdout'],module.subprocess.PIPE);self.assertNotIn('stderr',run.call_args.kwargs)
 def test_ctrl_c_waits_for_the_downloader_to_commit(self):
  process=unittest.mock.MagicMock();process.wait.side_effect=[KeyboardInterrupt,0]
  with patch.object(module.subprocess,'Popen',return_value=process):module.run(['x'],Path('.'))
  self.assertEqual(process.wait.call_count,2);process.kill.assert_not_called()
  process=unittest.mock.MagicMock();process.wait.return_value=130
  with patch.object(module.subprocess,'Popen',return_value=process),self.assertRaises(module.subprocess.CalledProcessError)as error:module.run(['x'],Path('.'))
  self.assertEqual(error.exception.returncode,130)
if __name__=='__main__':unittest.main()
