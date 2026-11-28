import importlib.util, unittest
from unittest.mock import patch
from pathlib import Path
spec=importlib.util.spec_from_file_location('download_map',Path(__file__).resolve().parents[1]/'download_map.py');module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
class WrapperTests(unittest.TestCase):
 def invoke(self,args):
  with patch('sys.argv',['download_map.py']+args),patch.dict(module.os.environ,{},clear=True),patch.object(module,'run')as run:
   module.main()
  self.runs=[call.args[0] for call in run.call_args_list]
  return run.call_args_list[0]
 def test_test_flag_forwarded_to_rust_binary(self):
  args=self.invoke(['--test']);self.assertEqual(args.args[0],['cargo','run','--release','-p','map_downloader','--','--test'])
 def test_direct_interface_and_existing_configuration_preserved(self):
  args=self.invoke(['--test','--direct-interface','eth0','--max-concurrent','1024','--max-bandwidth-mibps','0']);self.assertEqual(args.kwargs['env']['MAP_DIRECT_INTERFACE'],'eth0');self.assertEqual(args.kwargs['env']['MAP_MAX_CONCURRENT'],'1024');self.assertEqual(args.kwargs['env']['MAP_MAX_BANDWIDTH_MIBPS'],'0.0')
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
if __name__=='__main__':unittest.main()
