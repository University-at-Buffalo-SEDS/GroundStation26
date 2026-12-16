"""FlightForge: a local clone as the source, and a not-installed result that cannot be missed.

Synthetic only: invented repositories under a temporary folder and stubbed builds; no network,
no remote build and no private data.
"""
import io
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tests"))
import build  # noqa: E402
import flightforge_install as ff  # noqa: E402
from buildview import Session  # noqa: E402
from test_flightforge_install import fake_checkout, write  # noqa: E402

GIT = ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"]
FAILED = ff.Outcome(ff.FAILED, "not installed: the private repository could not be fetched (no SSH access?)",
                    fix=ff.FIX_ACCESS)


def git(*args, cwd=None) -> str:
    return subprocess.run([*GIT, *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class LocalCloneTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        # The private repository, as a local bare repository on a path like its URL.
        self.origin = self.tmp / "University-at-Buffalo-SEDS" / "SEDS-FlightForge.git"
        work = self.tmp / "work"
        work.mkdir()
        git("init", "-q", str(work))
        write(work / "build.py", "old")
        git("add", ".", cwd=work)
        git("commit", "-qm", "old", cwd=work)
        git("clone", "-q", "--bare", str(work), str(self.origin))
        # The clone already on the station, beside its GroundStation26 checkout, at the old commit.
        self.station = self.tmp / "Git" / "GroundStation26"
        self.station.mkdir(parents=True)
        self.clone = self.tmp / "Git" / ff.CLONE_NAME
        git("clone", "-q", str(self.origin), str(self.clone))
        self.old = git("rev-parse", "HEAD", cwd=self.clone)
        # The pin is newer than the clone.
        write(work / "build.py", "pinned")
        git("commit", "-qam", "pinned", cwd=work)
        git("push", "-q", str(self.origin), "HEAD", cwd=work)
        self.pin = git("rev-parse", "HEAD", cwd=work)
        home = patch.object(ff.Path, "home", return_value=self.tmp / "home")
        home.start()
        self.addCleanup(home.stop)
        env = patch.dict(os.environ, {"XDG_CACHE_HOME": str(self.tmp / "cache")})
        env.start()
        self.addCleanup(env.stop)

    def test_the_pin_is_built_from_a_worktree_of_the_local_clone_which_stays_as_it_was(self) -> None:
        said = []
        self.assertEqual(ff.local_clones(self.station), [self.clone.resolve()])
        branches = git("for-each-ref", "refs/heads", cwd=self.clone)
        checkout, commit = ff.fetch_any(self.station, str(self.tmp / "unreachable.git"), self.pin, said.append)
        self.assertEqual((checkout, commit), (ff.worktree_dir(), self.pin))
        self.assertEqual((checkout / "build.py").read_text(), "pinned")
        self.assertEqual(git("rev-parse", "HEAD", cwd=self.clone), self.old, "the clone's checkout is unchanged")
        self.assertEqual(git("for-each-ref", "refs/heads", cwd=self.clone), branches, "and its branches")
        self.assertEqual((self.clone / "build.py").read_text(), "old")
        self.assertEqual(git("status", "--porcelain", cwd=self.clone), "")
        self.assertTrue(any("fetching" in line and "into the local clone" in line for line in said))
        self.assertFalse((ff.default_cache() / ".git").exists(), "no second full copy")
        # Again: the worktree is at the pin, so nothing is fetched or checked out, quickly.
        said.clear()
        started = time.monotonic()
        self.assertEqual(ff.fetch_any(self.station, str(self.tmp / "unreachable.git"), self.pin, said.append),
                         (ff.worktree_dir(), self.pin))
        self.assertLess(time.monotonic() - started, 5)
        self.assertEqual(len(said), 1)
        self.assertIn("nothing fetched", said[0])
        # A changed file in the worktree is put back; the clone already has the pin: no fetch.
        write(checkout / "build.py", "changed")
        said.clear()
        ff.fetch_any(self.station, str(self.tmp / "unreachable.git"), self.pin, said.append)
        self.assertEqual((checkout / "build.py").read_text(), "pinned")
        self.assertFalse(any("fetching" in line for line in said), said)

    def test_a_foreign_folder_in_the_worktree_place_is_replaced(self) -> None:
        write(ff.worktree_dir() / ".git", "gitdir: /somewhere/else")
        write(ff.worktree_dir() / "junk", "x")
        checkout, _ = ff.fetch_any(self.station, str(self.tmp / "unreachable.git"), self.pin, lambda _: None)
        self.assertFalse((checkout / "junk").exists())
        self.assertEqual((checkout / "build.py").read_text(), "pinned")

    def test_the_clone_fetches_with_its_own_ssh_command(self) -> None:
        git("config", "core.sshCommand", "ssh -i ~/.ssh/flightforge_deploy", cwd=self.clone)
        with patch.dict(os.environ):
            os.environ.pop("GIT_SSH_COMMAND", None)
            self.assertTrue(ff._git_env(self.clone)["GIT_SSH_COMMAND"].startswith("ssh -i ~/.ssh/flightforge_deploy "))
        self.assertNotIn("negotiationAlgorithm", Path(ff.__file__).read_text(), "normal negotiation")

    def test_the_old_full_cache_is_pruned_after_a_worktree_build_only(self) -> None:
        old = ff.default_cache()
        write(old / ".git" / "HEAD", "x")
        said = []
        ff.prune_old_cache(old, said.append)
        self.assertTrue(old.exists(), "not the checkout just built from")
        ff.prune_old_cache(ff.worktree_dir(), said.append)
        self.assertFalse(old.exists())
        self.assertIn("removed the old full cache", said[0])
        self.assertTrue(old.parent.exists(), "only that folder")

    def test_a_clone_of_another_repository_is_not_used(self) -> None:
        git("remote", "set-url", "origin", "git@github.com:someone/other.git", cwd=self.clone)
        with self.assertRaises(ff.Skip) as why:
            ff.fetch_any(self.station, str(self.tmp / "unreachable.git"), self.pin, lambda _: None)
        self.assertEqual(why.exception.fix, ff.FIX_ACCESS, "the cache's failure and fix")
        self.assertFalse((ff.worktree_dir() / "build.py").exists())

    def test_options_are_still_refused(self) -> None:
        with self.assertRaises(ff.Skip):
            ff.worktree_from_clone(self.clone, str(self.origin), "--upload-pack=x", lambda _: None)


class StatusTests(unittest.TestCase):
    def run_it(self, root: Path, **patches) -> ff.Outcome:
        env = {ff.CHECKOUT_ENV: str(root / "checkout"), ff.INSTALL_DIR_ENV: str(root / "data")}
        with patch.dict(os.environ, env), patch.object(ff, "_run") as git_run:
            os.environ.pop(ff.SWITCH_ENV, None)
            git_run.return_value.stdout = "f" * 40 + "\n"
            with patch.object(ff, "build_program", **patches):
                return ff.run(root / "station", remote="buildhost", say=lambda _: None)

    def test_every_attempt_is_recorded_without_private_data(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_checkout(root)
            outcome = self.run_it(root, side_effect=ff.Skip("its build failed", "its build failed (exit 1)",
                                                             ff.FIX_RUN_ALONE))
            status = json.loads((root / "data" / ff.STATUS).read_text())
            self.assertEqual((status["state"], status["installed"]), (ff.FAILED, False))
            self.assertEqual(status["reason"], "not installed: its build failed (exit 1)")
            self.assertEqual(status["fix"], ff.FIX_RUN_ALONE)
            self.assertEqual(outcome.fix, ff.FIX_RUN_ALONE)
            self.assertGreater(status["time"], 0)
            program = write(root / "built/flightforge", "ELF " + "f" * 12)
            self.run_it(root, return_value=program)
            status = json.loads((root / "data" / ff.STATUS).read_text())
            self.assertEqual((status["state"], status["installed"], status["commit"]), (ff.INSTALLED, True, "f" * 40))
            for private in ("Motor", "table_", "grain", ".npz", "secret"):
                self.assertNotIn(private, json.dumps(status))

    def test_switched_off_writes_nothing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, {ff.SWITCH_ENV: "off",
                                                                          ff.INSTALL_DIR_ENV: tmp}):
            self.assertEqual(ff.run(Path(tmp), say=lambda _: None).state, ff.SKIPPED)
            self.assertEqual(list(Path(tmp).iterdir()), [])

    def test_the_block(self) -> None:
        block = ff.not_installed_block(FAILED, Path("/runs/1/flightforge.log"))
        self.assertEqual(block.splitlines(), [
            "FlightForge NOT installed: the private repository could not be fetched (no SSH access?).",
            f"  Fix: {ff.FIX_ACCESS}.",
            "  The station uses its built-in model until FlightForge is installed.",
            "  Log: /runs/1/flightforge.log"])
        self.assertTrue(ff.not_installed_block(FAILED, color=True).startswith("\033[1;31mFlightForge NOT installed"))
        self.assertEqual(ff.not_installed_block(ff.Outcome(ff.INSTALLED, "installed commit x")), "")
        self.assertEqual(ff.not_installed_block(ff.Outcome(ff.SKIPPED, "skipped: GS26_FLIGHTFORGE=off")),
                         "FlightForge NOT installed: skipped: GS26_FLIGHTFORGE=off.")
        self.assertIn("ended without a result", ff.not_installed_block(None))


class BuildEndTests(unittest.TestCase):
    def report(self, outcome, body=lambda: print("summary of the view"), env=None):
        out, err = io.StringIO(), io.StringIO()
        result = {"outcome": outcome}
        with patch.dict(os.environ, env or {}), redirect_stdout(out), redirect_stderr(err):
            if env is None:
                os.environ.pop(ff.SWITCH_ENV, None)
            try:
                with build._flightforge_report(result):
                    body()
            finally:
                self.out, self.err = out.getvalue(), err.getvalue()

    def test_the_block_comes_last_after_the_summary(self) -> None:
        self.report(FAILED)
        self.assertTrue(self.out.startswith("summary of the view\n\nFlightForge NOT installed: the private"))
        self.assertTrue(self.out.rstrip().endswith("installed."))

    def test_nothing_when_installed(self) -> None:
        self.report(ff.Outcome(ff.INSTALLED, "installed commit x"))
        self.assertEqual(self.out, "summary of the view\n")

    def test_required_fails_the_build_only_when_not_installed(self) -> None:
        with self.assertRaises(SystemExit) as stop:
            self.report(FAILED, env={ff.SWITCH_ENV: "required"})
        self.assertEqual(stop.exception.code, 1)
        self.assertIn("required", self.err)
        self.report(ff.Outcome(ff.CURRENT, "up to date"), env={ff.SWITCH_ENV: "required"})

    def test_a_failed_station_build_keeps_its_failure_and_still_shows_the_block(self) -> None:
        def body():
            raise SystemExit(101)
        with self.assertRaises(SystemExit) as stop:
            self.report(FAILED, body=body, env={ff.SWITCH_ENV: "required"})
        self.assertEqual(stop.exception.code, 101)
        self.assertIn("FlightForge NOT installed", self.out)

    def test_main_with_a_failed_install_ends_with_the_block(self) -> None:
        out = io.StringIO()
        environment = {k: v for k, v in os.environ.items() if not k.startswith(("GS26_FLIGHTFORGE", "GROUNDSTATION"))}
        with patch.dict(os.environ, environment, clear=True), patch.object(ff, "run", return_value=FAILED), \
                patch.object(build.station_view, "open_view", return_value=Session()), \
                patch.object(build, "in_docker_build", return_value=False), \
                patch.object(build, "_configure_log_file"), patch.object(build.sys, "argv", ["build.py", "flightforge"]), \
                redirect_stdout(out):
            build.main()
        self.assertTrue(out.getvalue().rstrip().endswith("The station uses its built-in model until FlightForge "
                                                         "is installed."), out.getvalue())

    def test_a_host_with_groundstation_no_parallel_is_named_as_the_reason(self) -> None:
        out = io.StringIO()
        with patch.dict(os.environ, {"GROUNDSTATION_NO_PARALLEL": "1"}), patch.object(ff, "run") as run, \
                patch.object(build, "_configure_log_file"), patch.object(build.sys, "argv", ["build.py", "flightforge"]), \
                redirect_stdout(out):
            os.environ.pop(ff.SWITCH_ENV, None)
            build.main()
        run.assert_not_called()
        self.assertIn("FlightForge NOT installed: this looks like a container or image build "
                      "(GROUNDSTATION_NO_PARALLEL is set)", out.getvalue())


if __name__ == "__main__":
    unittest.main()
