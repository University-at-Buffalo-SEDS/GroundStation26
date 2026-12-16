"""build.py's progress view with stand-in builds: on a pseudo-terminal, and without one."""
import json
import os
import re
import shlex
import shutil
import signal
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from fake_station import FakeStation, Terminal  # noqa: E402

ESCAPE = "\x1b"


@unittest.skipUnless(sys.platform == "linux" and all(map(shutil.which, ("rsync", "flock", "setsid", "git"))),
                     "needs Linux, rsync and flock")
class FakeBuild(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(temporary.cleanup)
        self.station = FakeStation(Path(temporary.name))

    def terminal(self, *args: str, **options) -> Terminal:
        terminal = Terminal(self.station, *args, **options)
        self.addCleanup(terminal.close)
        return terminal

    def check_clean_end(self, terminal: Terminal) -> None:
        self.assertTrue(terminal.restored(), "the terminal was left in another state")
        self.assertEqual(self.station.left_over(), {})
        self.assertNotIn(self.station.PASSWORD, terminal.raw.decode(errors="replace"))
        self.assertNotIn(self.station.PASSWORD, self.station.everything_written())


class LiveViewTests(FakeBuild):
    def test_shows_both_builds_and_ends_with_a_summary(self) -> None:
        self.station.plan(crate=0.2, last=2, app_crate=0.2, bundle=0.5)
        terminal = self.terminal()
        screen = terminal.until("5/6 crates, compiling groundstation_backend, 0:01")
        self.assertRegex(screen, r"GroundStation26 build   station [0-9a-f]{8} · app [0-9a-f]{8} +0:0\d")
        self.assertIn("✓ Remote build machine answers", screen)
        self.assertRegex(screen, r"✓ Sync source +0:\d\d  local to remote")
        self.assertRegex(screen, r"· Install in place +local")
        # FlightForge runs beside the station build: (with GS26_FLIGHTFORGE=off) done while it compiles.
        self.assertRegex(screen, r"FlightForge +done in 0:00, skipped: GS26_FLIGHTFORGE=off")
        self.assertTrue(any(len(line) == 80 for line in screen.splitlines()), "the last column is used")
        self.assertEqual(terminal.finish(), 0)
        printed = terminal.printed()
        self.assertIn("GroundStation26 build finished after", printed)
        self.assertIn("FlightForge: done in 0:00\n    skipped: GS26_FLIGHTFORGE=off", printed)
        self.assertRegex(printed, r"Backend: done in 0:\d\d, 1 warning")
        self.assertIn(f"Backend program, 300 kB: {self.station.station}/target/release/groundstation_backend", printed)
        self.assertIn(f"Web UI, 200 kB: {self.station.station}/frontend/dist/public", printed)
        self.assertIn("RESTART STILL NEEDED", printed)
        self.check_clean_end(terminal)

    def printed_until(self, terminal, text: str, timeout: float = 60) -> None:
        """Wait for a text printed after the live view (the end's question has no line end)."""
        end = time.monotonic() + timeout
        while text not in terminal.printed():
            if time.monotonic() > end or terminal.proc.poll() is not None and not terminal.read():
                raise AssertionError(f"{text!r} never printed:\n{terminal.printed()}")
            terminal.read()

    def test_the_summary_stays_until_enter_when_it_is_worth_reading(self) -> None:
        # A built backend ends with RESTART STILL NEEDED: the summary stays, then the exit code is 0.
        self.station.plan(crate=0.01, last=1, app_crate=0.01, bundle=0.01)
        terminal = self.terminal(GS26_BUILD_NO_WAIT="")
        self.printed_until(terminal, "press Enter to close")
        self.assertIsNone(terminal.proc.poll(), "it waits for Enter")
        printed = terminal.printed()
        self.assertIn("GroundStation26 build finished after", printed)
        self.assertIn("RESTART STILL NEEDED", printed)
        terminal.keys("\r")
        self.assertEqual(terminal.finish(), 0)
        self.check_clean_end(terminal)
        # A failure: the same, then its exit code.
        self.station.plan(fail="compile")
        terminal = self.terminal("--backend-only", GS26_BUILD_NO_WAIT="")
        self.printed_until(terminal, "press Enter to close")
        self.assertIn('Backend: failed at step "Compile"', terminal.printed())
        terminal.keys("\r")
        self.assertEqual(terminal.finish(), 101)
        # --yes never waits.
        terminal = self.terminal("--backend-only", "--yes", GS26_BUILD_NO_WAIT="")
        self.assertEqual(terminal.finish(), 101)
        self.assertNotIn("press Enter", terminal.printed())

    def test_the_next_build_tells_how_long_it_took_before(self) -> None:
        self.station.plan(last=2)
        self.assertEqual(self.station.run().returncode, 0)
        terminal = self.terminal()
        screen = terminal.until(r"compiling groundstation_backend, 0:0\d \(last time 0:02\)")
        self.assertIn("Backend   under 1 min left (estimate)", screen)
        self.assertEqual(terminal.finish(), 0)

    def test_a_copy_shows_share_size_speed_and_time_left(self) -> None:
        self.station.plan(size=3_000_000, copy_rate=800)
        terminal = self.terminal("--backend-only")
        terminal.until(r"Copy back[^\n]+remote to local\n +█+░+ +\d+%  [\d.]+ [kM]B of 3\.0 MB  \d+ kB/s  0:0\d left")
        self.assertEqual(terminal.finish(), 0)
        self.check_clean_end(terminal)

    def test_resize_and_narrow_screens(self) -> None:
        self.station.plan(crate=0.1, last=5, app_crate=0.5)
        terminal = self.terminal()
        terminal.until("compiling groundstation_backend")
        for columns, rows in ((40, 24), (34, 12), (120, 50), (20, 5), (80, 24)):
            with self.subTest(columns=columns, rows=rows):
                terminal.resize(columns, rows)
                # The stand-in terminal fails on text outside the screen.
                screen = terminal.until("q stop" if columns > 25 else "verb")
                if rows >= 12:
                    self.assertRegex(screen, "(?s)Compile.*compiling groundstation_b")
        self.assertEqual(terminal.finish(), 0)
        self.check_clean_end(terminal)

    def test_log_and_verbose_keys(self) -> None:
        self.station.plan(crate=0.1, last=4, app_crate=0.3)
        terminal = self.terminal()
        terminal.until("compiling groundstation_backend")
        terminal.keys("v")
        self.assertIn("Frontend output", terminal.until("Backend output[^Z]*Compiling groundstation_backend v1.0.0"))
        terminal.keys("l")
        terminal.until(r"Frontend log .*frontend\.log|Frontend log")
        terminal.keys("l")
        terminal.until("Backend log[^Z]*Compiling tokio")
        terminal.keys("\x1b[A")  # an arrow key means nothing
        terminal.keys("l")
        terminal.until("FlightForge log")
        terminal.keys("l")
        terminal.until("✓ Fetch source|steps done")
        self.assertEqual(terminal.finish(), 0)

    def test_one_build_only(self) -> None:
        for argument, there, missing in (("frontend_web", "Frontend", "Backend"),
                                         ("--backend-only", "Backend", "Frontend")):
            with self.subTest(argument=argument):
                self.station.plan(last=1, app_crate=0.15)
                terminal = self.terminal(argument)
                screen = terminal.until(f"{there} [^Z]*Compile +0:0")
                self.assertNotIn(missing, screen)
                self.assertEqual(terminal.finish(), 0)
                self.assertEqual("RESTART" in terminal.printed(), there == "Backend")

    def test_a_local_build_without_a_remote_host(self) -> None:
        self.station.plan(crate=0.1, last=1, app_crate=0.2)
        terminal = self.terminal(remote=False)
        screen = terminal.until("compiling groundstation_backend")
        self.assertNotIn("Sync source", screen)
        self.assertNotIn("answers", screen)
        self.assertEqual(terminal.finish(), 0)
        self.assertTrue((self.station.station / "target/release/groundstation_backend").is_file())
        self.check_clean_end(terminal)


class StoppingTests(FakeBuild):
    def compiling(self, **options) -> Terminal:
        self.station.plan(crate=0.05, last=60, app_crate=60)
        terminal = self.terminal(**options)
        terminal.until("compiling groundstation_backend")
        return terminal

    def test_stopping_asks_first_and_ends_the_remote_containers(self) -> None:
        for keys in ("\x03\x03", "qy"):
            with self.subTest(keys=keys):
                terminal = self.compiling()
                terminal.keys(keys[0])
                terminal.until("Stop Frontend and Backend")
                terminal.keys("n")
                terminal.until("q stop")
                terminal.keys(keys[0])
                terminal.until("Stop Frontend and Backend")
                terminal.keys(keys[1])
                self.assertEqual(terminal.finish(), 130)
                printed = terminal.printed()
                self.assertIn("GroundStation26 build stopped after", printed)
                self.assertIn('Backend: stopped at step "Compile" (remote)', printed)
                self.assertIn("Build interrupted.", printed)
                self.check_clean_end(terminal)
        removed = (self.station.root / "removed.log").read_text().split()
        self.assertEqual(len(set(removed)), 4, "every container is removed")

    def test_ctrl_c_in_plain_output_stops_at_once(self) -> None:
        self.station.plan(crate=0.05, last=60, app_crate=60)
        terminal = self.terminal("--plain")
        while "Compiling groundstation_backend" not in terminal.printed():
            self.assertIsNone(terminal.proc.poll(), terminal.printed())
            terminal.read()
        terminal.keys("\x03")
        self.assertEqual(terminal.finish(), 130)
        self.check_clean_end(terminal)

    def test_a_cut_connection_is_named_and_stops_the_build(self) -> None:
        terminal = self.compiling()
        self.station.cut_link()
        self.assertNotEqual(terminal.finish(), 0)
        printed = terminal.printed()
        self.assertIn('Backend: failed at step "Compile" (remote)', printed)
        self.assertIn("The connection to the remote build machine was lost", printed)
        self.check_clean_end(terminal)

    def test_a_killed_build_process_fails_that_build(self) -> None:
        terminal = self.compiling()
        (script, _), = self.station.processes("backend/build.py").items()
        status = Path(f"/proc/{script}/status").read_text()
        os.kill(int(re.search(r"PPid:\t(\d+)", status)[1]), signal.SIGKILL)
        os.kill(script, signal.SIGKILL)
        terminal.until("Backend   failed in")
        self.station.plan()
        for process in self.station.processes("python3 build.py frontend_web"):
            os.kill(process, signal.SIGKILL)
        self.assertNotEqual(terminal.finish(), 0)
        self.assertIn('Backend: failed at step "Compile"', terminal.printed())
        self.check_clean_end(terminal)

    def test_the_terminal_is_restored_when_the_view_or_the_script_is_killed(self) -> None:
        for number in (signal.SIGKILL, signal.SIGTERM):
            with self.subTest(view=number):
                self.station.plan(crate=0.05, last=3)
                terminal = self.terminal()
                terminal.until("compiling groundstation_backend")
                (view, _), = self.station.processes("buildview screen").items()
                os.kill(view, number)
                while "The build goes on" not in terminal.printed():
                    self.assertIsNone(terminal.proc.poll(), terminal.printed())
                    terminal.read()
                self.assertTrue(terminal.restored())
                self.assertEqual(terminal.finish(), 0, "the build does not depend on the view")
                self.assertIn("RESTART STILL NEEDED", terminal.printed())
                self.check_clean_end(terminal)
        # Under a shell, whose terminal outlives the script.
        shell = ["bash", "-c", shlex.join(self.station.command()) + "; sleep 60"]
        terminal = self.compiling(command=shell)
        terminal.strict = False  # the shell reports the kill
        script = min(p for p, line in self.station.processes("station/build.py").items() if "bash" not in line)
        os.kill(script, signal.SIGKILL)
        while "stopped from outside" not in terminal.printed():
            self.assertTrue(terminal.read(5), terminal.printed())
        self.assertTrue(terminal.restored())
        for process in self.station.processes():
            try:
                os.kill(process, signal.SIGKILL)
            except ProcessLookupError:
                pass


class PlainOutputTests(FakeBuild):
    def test_no_escape_codes_without_a_capable_terminal(self) -> None:
        for name, args, extra in (("--plain", ["--plain"], {}), ("NO_COLOR", [], {"NO_COLOR": "1"}),
                                  ("TERM=dumb", [], {"TERM": "dumb"})):
            with self.subTest(name):
                terminal = self.terminal(*args, **extra)
                self.assertEqual(terminal.finish(), 0)
                self.assertNotIn(ESCAPE, terminal.raw.decode())
                self.assertIn("[backend] Compile (remote): started", terminal.printed())
                self.check_clean_end(terminal)

    def test_a_pipe_gets_the_tools_output_and_step_lines(self) -> None:
        result = self.station.run()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertNotIn(ESCAPE, result.stdout)
        for line in ("   Compiling tokio v1.0.0", "    Finished `release` profile", "INFO Running wasm-bindgen...",
                     "Remote backend build installed:", "RESTART STILL NEEDED"):
            self.assertIn(line, result.stdout)
        self.assertRegex(result.stdout, r"\[backend\] Compile: done in \d:\d\d, 6 crates, 6 compiled")
        self.assertRegex(result.stdout, r"\[frontend\] Verify: done in \d:\d\d")
        self.assertNotIn("compiler-artifact", result.stdout)
        log = (self.station.last_run() / "backend.log").read_text()
        self.assertIn("   Compiling tokio v1.0.0", log)

    def test_a_first_remote_build_needs_no_local_target_folder(self) -> None:
        target = self.station.app.parent / "target"
        target.rmdir()
        for arguments in (("frontend_web",), ("frontend_web", "existing")):  # the receipt allows the reuse
            with self.subTest(arguments):
                result = self.station.run(*arguments)
                self.assertEqual(result.returncode, 0, result.stdout)
                self.assertTrue((target / ".gs-frontend-source.json").is_file())

    def test_everything_unchanged(self) -> None:
        self.station.plan(cached=True)
        result = self.station.run("--backend-only")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertRegex(result.stdout, r"\[backend\] Compile: done in \d:\d\d, 6 crates, all unchanged")
        times = json.loads((self.station.cache / "times.json").read_text())
        self.assertNotIn("compile", times["builds"]["buildhost/release/backend"]["steps"])

    def test_without_cargo_tree_there_is_no_total(self) -> None:
        self.station.plan(no_tree=True, last=1)
        terminal = self.terminal("--backend-only")
        terminal.until("5 crates done, compiling groundstation_backend")
        self.assertEqual(terminal.finish(), 0)

    def test_each_failing_step_is_named_with_its_output_and_log(self) -> None:
        cases = [
            ("toolchain", {}, "docker image inspect", "Container/toolchain", "backend", 1),
            ("sync", {}, "rsync --server -", "Sync source", "backend", 12),
            ("compile", {"fail": "compile"}, "", "Compile", "backend", 101),
            ("copy", {}, "rsync --server --sender", "Copy back", "backend", 12),
            ("app compile", {"fail": "app-compile"}, "", "Compile", "frontend", 1),
            ("bundle", {"fail": "bundle"}, "", "Bundle and assets", "frontend", 1),
        ]
        for name, plan, refused, label, build, code in cases:
            with self.subTest(name):
                self.station.plan(**plan)
                (self.station.root / "refuse").unlink(missing_ok=True)
                if refused:
                    self.station.refuse(refused)
                result = self.station.run("--backend-only" if build == "backend" else "frontend_web")
                self.assertEqual(result.returncode, code, result.stdout)
                self.assertIn(f'{build.title()}: failed at step "{label}"', result.stdout)
                self.assertIn(f"Full log of {build.title()}: {self.station.last_run()}/{build}.log", result.stdout)
                self.assertNotIn("RESTART", result.stdout)
        self.assertIn("    | Error: wasm-bindgen failed: schema version mismatch", result.stdout)

    def test_failures_on_this_side(self) -> None:
        manifest = self.station.app / "station_ui/manifest.json"
        good = manifest.read_text()
        manifest.write_text("{}")
        result = self.station.run()
        self.assertEqual(result.returncode, 1)
        self.assertIn('Frontend: failed at step "Fetch source" (local)', result.stdout)
        self.assertIn("Backend: not started", result.stdout)
        manifest.write_text(good)
        blocked = self.station.station / "target/release/groundstation_backend"
        (blocked / "in the way").mkdir(parents=True)
        result = self.station.run("--backend-only")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('Backend: failed at step "Install in place" (local)', result.stdout)
        self.assertIn("Is a directory", result.stdout)

    def test_one_failed_build_lets_the_other_finish(self) -> None:
        self.station.plan(fail="app-compile", last=1)
        result = self.station.run()
        self.assertEqual(result.returncode, 1)
        self.assertIn("Backend: done", result.stdout)
        self.assertIn("could not compile `app`", result.stdout)
        self.assertTrue((self.station.station / "target/release/groundstation_backend").is_file())

    def test_a_password_that_a_tool_prints_stays_out_of_everything(self) -> None:
        self.station.plan(leak=f"rylan:{self.station.PASSWORD}@buildhost")
        result = self.station.run()
        self.assertEqual(result.returncode, 0)
        self.assertIn("debug: login was rylan:***@buildhost", result.stdout)
        self.assertNotIn(self.station.PASSWORD, result.stdout + self.station.everything_written())

    def test_old_runs_are_removed_and_other_files_kept(self) -> None:
        runs = self.station.cache / "runs"
        for number in range(12):
            (runs / f"20200101-0000{number:02}-1").mkdir(parents=True)
            (runs / f"20200101-0000{number:02}-1/backend.log").write_text("x")
        (runs / "20200101-000000-1/mine.txt").write_text("x")
        (runs / "notes").mkdir()
        self.assertEqual(self.station.run("--backend-only").returncode, 0)
        names = sorted(p.name for p in runs.iterdir())
        self.assertIn("notes", names)
        self.assertTrue((runs / "20200101-000000-1/mine.txt").exists())
        self.assertNotIn("20200101-000002-1", names)
        self.assertEqual(len(names), 12)  # ten runs, the one with a foreign file, and notes


if __name__ == "__main__":
    unittest.main()
