"""FlightForge beside the station build: what runs when, at what priority, and that it never fails it.

Stubs only: no fetch, no remote build, no private data. The FlightForge process is a thread here
so that the stubbed installer is the one it runs.
"""
import io
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tests"))
import build  # noqa: E402
import flightforge_install as ff  # noqa: E402
from buildview import Session  # noqa: E402
from test_flightforge_install import write  # noqa: E402

COMMIT = "abcdef123456" + "0" * 28
WAIT_S = 10


class ThreadProcess(threading.Thread):
    """multiprocessing.Process as build.py uses it, run as a thread of this test."""
    started_processes: list = []

    def __init__(self, target, args):
        super().__init__(target=target, args=args, daemon=True)
        self.exitcode = None
        self.terminated = False
        ThreadProcess.started_processes.append(self)

    def run(self) -> None:
        try:
            super().run()
            self.exitcode = 0
        except SystemExit as stop:
            self.exitcode = stop.code if isinstance(stop.code, int) else 1
        except BaseException:
            self.exitcode = 1

    def terminate(self) -> None:
        self.terminated = True

    def kill(self) -> None:
        self.terminated = True


class Installer:
    """A stub flightforge_install.run that logs its steps beside the station's."""

    def __init__(self, outcome=None, error=None):
        self.log: list = []
        self.lock = threading.Lock()
        self.fetching = threading.Event()
        self.options: dict = {}
        self.outcome = outcome or ff.Outcome(ff.INSTALLED, f"installed commit {COMMIT[:12]} (1 motors, 1 data files)")
        self.error = error

    def add(self, entry: str) -> None:
        with self.lock:
            self.log.append(entry)

    def __call__(self, repo_root, **options):
        self.options = options
        self.add("ff fetch")
        self.fetching.set()
        if self.error is not None:
            raise self.error
        self.add("ff build")
        options["step"](ff.INSTALL)
        options["before_install"]()
        self.add("ff install")
        return self.outcome

    def station(self, failure=None):
        """The station build: starts only once the fetch has, installs, then may fail."""
        if not self.fetching.wait(WAIT_S):
            raise AssertionError("FlightForge's fetch did not start beside the station build")
        self.add("station build")
        time.sleep(0.1)  # time for a wrong, early FlightForge install
        self.add("station install")
        if failure is not None:
            raise failure


def beside():
    return build._flightforge_beside(Session(), ROOT, False, None, False)


class OrderTests(unittest.TestCase):
    def setUp(self) -> None:
        ThreadProcess.started_processes = []
        patches = [patch.object(build.mp, "Process", ThreadProcess)]
        for p in patches:
            p.start()
            self.addCleanup(p.stop)

    def test_fetch_starts_at_once_and_install_waits_for_the_station_install(self) -> None:
        installer = Installer()
        out = io.StringIO()
        with patch.object(ff, "run", side_effect=installer), redirect_stdout(out):
            with beside():
                installer.station()
        self.assertEqual(installer.log[0], "ff fetch")
        self.assertLess(installer.log.index("ff fetch"), installer.log.index("station build"))
        self.assertGreater(installer.log.index("ff install"), installer.log.index("station install"))
        self.assertTrue(installer.options["low_priority"], "beside the station build it runs at low priority")
        self.assertIn("waiting for the station build to finish", out.getvalue())
        self.assertIn(f"FlightForge: installed commit {COMMIT[:12]}", out.getvalue())

    def test_a_flightforge_failure_never_fails_the_station_build(self) -> None:
        failed = Installer(outcome=ff.Outcome(ff.FAILED, "not installed: its build failed (exit 101)"))
        for installer in (failed, Installer(error=RuntimeError("unexpected"))):
            out = io.StringIO()
            with patch.object(ff, "run", side_effect=installer), redirect_stdout(out):
                with beside():
                    installer.station()
            self.assertEqual(installer.log[-1] if installer is failed else installer.log[-1], "station install"
                             if installer is not failed else "ff install")
            if installer is failed:
                self.assertIn("FlightForge: not installed: its build failed (exit 101)", out.getvalue())

    def test_a_failed_station_build_still_fails_and_flightforge_still_finishes(self) -> None:
        installer = Installer()
        with patch.object(ff, "run", side_effect=installer), redirect_stdout(io.StringIO()):
            with self.assertRaises(SystemExit) as stop:
                with beside():
                    installer.station(SystemExit(101))
        self.assertEqual(stop.exception.code, 101)
        self.assertEqual(installer.log[-1], "ff install")

    def test_ctrl_c_stops_flightforge(self) -> None:
        installer = Installer()
        with patch.object(ff, "run", side_effect=installer), redirect_stdout(io.StringIO()):
            with self.assertRaises(KeyboardInterrupt):
                with beside():
                    installer.fetching.wait(WAIT_S)
                    raise KeyboardInterrupt
        self.assertTrue(ThreadProcess.started_processes[0].terminated or
                        not ThreadProcess.started_processes[0].is_alive())

    def test_main_starts_flightforge_before_the_station_build(self) -> None:
        installer = Installer()
        environment = {k: v for k, v in os.environ.items() if not k.startswith("GS26_FLIGHTFORGE")}
        with patch.dict(os.environ, environment, clear=True), patch.object(ff, "run", side_effect=installer), \
                patch.object(build.station_view, "open_view", return_value=Session()), \
                patch.object(build, "is_raspberry_pi", return_value=False), \
                patch.object(build, "in_docker_build", return_value=False), \
                patch.object(build, "_configure_log_file"), patch.object(build.sys, "argv", ["build.py"]), \
                patch.object(build, "_build_both", side_effect=lambda *_: installer.station()), \
                redirect_stdout(io.StringIO()):
            build.main()
        self.assertEqual(installer.log, ["ff fetch", "ff build", "station build", "station install", "ff install"])

    def test_no_flightforge_starts_nothing(self) -> None:
        with patch.object(ff, "run") as run, \
                patch.object(build.station_view, "open_view", return_value=Session()), \
                patch.object(build, "_configure_log_file"), \
                patch.object(build.sys, "argv", ["build.py", "--no-flightforge"]), \
                patch.object(build, "_build_both") as station, redirect_stdout(io.StringIO()):
            build.main()
        station.assert_called_once()
        run.assert_not_called()
        self.assertEqual(ThreadProcess.started_processes, [])

    def test_the_real_installer_with_the_switch_off_skips(self) -> None:
        out = io.StringIO()
        with patch.dict(os.environ, {ff.SWITCH_ENV: "off"}), redirect_stdout(out):
            with build._flightforge_beside(Session(), ROOT, False, None, False):
                pass
        self.assertIn("FlightForge: skipped: GS26_FLIGHTFORGE=off", out.getvalue())


class LocalPriorityTests(unittest.TestCase):
    def fake_build(self, root: Path) -> Path:
        co = root / "co"
        write(co / "build.py", (
            "import os, pathlib\n"
            "p = pathlib.Path(os.environ['CARGO_TARGET_DIR']) / 'release' / 'flightforge'\n"
            "p.parent.mkdir(parents=True, exist_ok=True)\n"
            f"p.write_text('{COMMIT[:12]} nice=%d jobs=%s' % (os.nice(0), os.environ.get('CARGO_BUILD_JOBS')))\n"
        ))
        return co

    def test_the_command_runs_under_nice_and_ionice_with_half_the_cores(self) -> None:
        calls = []

        def which(name):
            return f"/usr/bin/{name}" if name in ("nice", "ionice") else None

        def run(command, cwd, env, follow=None):
            calls.append((command, env))
            raise ff.Skip("stop here")
        env = {k: v for k, v in os.environ.items() if k != "CARGO_BUILD_JOBS"}
        # A remote build's output goes through _run_following (its compiler step).
        with patch.object(ff.shutil, "which", side_effect=which), patch.object(ff.subprocess, "run", side_effect=run), \
                patch.object(ff, "_run_following", side_effect=run), \
                patch.dict(os.environ, env, clear=True), patch.object(ff.os, "cpu_count", return_value=24):
            for remote in (None, "buildhost"):
                with self.assertRaises(ff.Skip):
                    ff.build_program(Path("/co"), False, remote, COMMIT, lambda _: None, low_priority=True)
        (local, local_env), (far, far_env) = calls
        self.assertEqual(local[:5], ["nice", "-n", "10", "ionice", "-c3"])
        self.assertEqual(local[5:], [sys.executable, "build.py"])
        self.assertEqual(local_env["CARGO_BUILD_JOBS"], "12")
        self.assertEqual(far[:5], ["nice", "-n", "10", "ionice", "-c3"])
        self.assertNotIn("CARGO_BUILD_JOBS", far_env, "HOST's half is set on HOST")
        self.assertEqual(ff.priority_command(["x"])[-1], "x")
        with patch.object(ff.os, "cpu_count", return_value=2):
            self.assertEqual(ff.build_jobs(), 2)

    @unittest.skipUnless(shutil.which("nice"), "needs nice")
    def test_a_real_build_runs_niced_and_keeps_a_given_job_count(self) -> None:
        base = os.nice(0)
        with tempfile.TemporaryDirectory() as tmp, patch.object(ff, "_on_arm", return_value=False):
            co = self.fake_build(Path(tmp))
            env = {k: v for k, v in os.environ.items() if k != "CARGO_BUILD_JOBS"}
            with patch.dict(os.environ, env, clear=True):
                program = ff.build_program(co, False, None, COMMIT, lambda _: None, low_priority=True)
                self.assertIn(f"nice={min(19, base + 10)} jobs={ff.build_jobs()}", program.read_text())
            with patch.dict(os.environ, {"CARGO_BUILD_JOBS": "3"}):
                program = ff.build_program(co, False, None, COMMIT, lambda _: None, low_priority=True)
                self.assertIn("jobs=3", program.read_text())
                program = ff.build_program(co, False, None, COMMIT, lambda _: None)
                self.assertIn(f"nice={base} jobs=3", program.read_text(), "alone: normal priority")


DOCKER_STUB = '#!/bin/sh\necho "docker $*"\n'


@unittest.skipUnless(shutil.which("bash") and shutil.which("nice") and os.name == "posix", "needs bash and nice")
class RemotePriorityTests(unittest.TestCase):
    def remote(self, inner: str) -> list[str]:
        """Runs FlightForge's remote command, as its build.py words it, the way HOST would."""
        command = " ".join(shlex.quote(w) for w in ["bash", "-c", inner, "flightforge"])
        args = ff.low_priority_ssh_args(["-T", "-o", "ConnectTimeout=10", "--", "buildhost", command])
        self.assertEqual(args[:5], ["-T", "-o", "ConnectTimeout=10", "--", "buildhost"])
        with tempfile.TemporaryDirectory() as tmp:
            stub = Path(tmp) / "docker"
            stub.write_text(DOCKER_STUB)
            stub.chmod(0o700)
            env = {**os.environ, "PATH": f"{tmp}{os.pathsep}{os.environ['PATH']}"}
            done = subprocess.run(["sh", "-c", args[-1]], env=env, capture_output=True, text=True, timeout=30)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout.splitlines()

    def test_the_remote_build_runs_niced_with_a_lower_cpu_share_and_half_the_cores(self) -> None:
        half = max(2, int(subprocess.run(["nproc"], capture_output=True, text=True).stdout or 4) // 2)
        lines = self.remote("docker run --rm -e A=1 img cargo build & wait; docker image inspect img; "
                            "echo nice=$(nice)")
        self.assertEqual(lines[0], f"docker run --cpu-shares=256 -e CARGO_BUILD_JOBS={half} --rm -e A=1 img cargo build")
        self.assertEqual(lines[1], "docker image inspect img", "other docker commands are unchanged")
        self.assertEqual(lines[2], f"nice={min(19, os.nice(0) + 10)}")

    def test_a_given_job_count_is_kept(self) -> None:
        lines = self.remote("docker run -e CARGO_BUILD_JOBS=3 img cargo build")
        self.assertEqual(lines, ["docker run --cpu-shares=256 -e CARGO_BUILD_JOBS=3 img cargo build"])

    def test_other_ssh_calls_are_unchanged(self) -> None:
        for args in (["-O", "check", "buildhost"], ["--", "buildhost"], ["-T", "--", "buildhost", "a", "b"]):
            self.assertEqual(ff.low_priority_ssh_args(args), args)

    def test_the_ssh_wrapper_adds_the_shared_login_and_the_low_priority(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            real = Path(tmp) / "real-ssh"
            real.write_text('#!/bin/sh\nfor a in "$@"; do printf "%s\\0" "$a"; done\n')
            real.chmod(0o700)
            with patch.object(build.shutil, "which", return_value=str(real)):
                with build._flightforge_ssh_env("buildhost", low_priority=True) as env:
                    wrapper = Path(env["PATH"].split(os.pathsep)[0]) / "ssh"
                    said = subprocess.run([str(wrapper), "-T", "--", "buildhost", "bash -c 'true'"], env=env,
                                          capture_output=True, text=True, timeout=30).stdout.split("\0")[:-1]
                    check = subprocess.run([str(wrapper), "-O", "check", "buildhost"], env=env,
                                           capture_output=True, text=True, timeout=30).stdout.split("\0")[:-1]
        self.assertTrue(any(a.startswith("ControlPath=") for a in said), "the station build's shared login")
        self.assertIn("ControlMaster=auto", said)
        self.assertEqual(said[-3:-1], ["--", "buildhost"])
        self.assertTrue(said[-1].startswith("bash -c ") and "nice -n 10" in said[-1], said[-1])
        self.assertEqual(check[-3:], ["-O", "check", "buildhost"])


if __name__ == "__main__":
    unittest.main()
