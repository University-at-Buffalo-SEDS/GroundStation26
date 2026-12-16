"""FlightForge as the third section of build.py's progress view.

Synthetic only: an invented checkout and stubbed fetch and build; no network,
no remote build and no private data.
"""
import io
import os
import sys
import tempfile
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
import station_view  # noqa: E402
from buildview import Session, layout, model  # noqa: E402
from test_flightforge_install import fake_checkout, write  # noqa: E402

COMMIT = "0123456789ab" + "c" * 28


class Run:
    """A model of a remote station build with the FlightForge section, fed by hand."""

    def __init__(self, earlier=None, kind: str = "remote"):
        host = "buildhost"
        builds = [("frontend", "Frontend", station_view.frontend_steps(host, False), False),
                  ("backend", "Backend", station_view.backend_steps(host), False),
                  ("flightforge", "FlightForge", station_view.flightforge_steps(kind), True)]
        self.plan = {"title": "GroundStation26 build", "t": 0.0, "folder": "/nowhere",
                     "closing": {"backend": "RESTART STILL NEEDED"},
                     "builds": [{"name": name, "title": title, "steps": [vars(s) for s in steps],
                                 "earlier": (earlier or {}).get(name), "optional": optional}
                                for name, title, steps, optional in builds]}
        self.model = model.Model(self.plan)

    def at(self, now: float, event: str, build: str = "flightforge", **fields) -> "Run":
        self.model.apply({"t": now, "event": event, "build": build, **fields})
        return self

    def station_done(self, now: float = 300) -> "Run":
        for name in ("frontend", "backend"):
            self.at(0, "step", name, step="source").at(now, "build_end", name, code=0)
        return self

    def screen(self, now: float, width: int = 100, height: int = 40) -> str:
        lines = layout.Screen(self.model).render(now, width, height)
        return "\n".join(map(layout.text_of, lines))

    def summary(self) -> str:
        self.at(self.model.started + 400, "end", code=0)
        return "\n".join(layout.summary(self.model))


class PanelTests(unittest.TestCase):
    def test_the_section_is_shown_from_the_start_with_its_steps(self) -> None:
        screen = Run().at(1, "step", "backend", step="compile").screen(2)
        self.assertRegex(screen, r"─ FlightForge +waiting \(optional\)")
        self.assertRegex(screen, r"· Fetch source +local")
        self.assertRegex(screen, r"· Container/toolchain +remote")
        self.assertRegex(screen, r"· Sync source +local to remote")
        self.assertRegex(screen, r"· Compile +remote")
        self.assertRegex(screen, r"· Copy back +remote to local")
        self.assertRegex(screen, r"· Wait for station build +local")
        self.assertRegex(screen, r"· Verify +local")
        self.assertRegex(screen, r"· Check commit +local")
        self.assertRegex(screen, r"· Install motors and CEA data +local")
        self.assertIn("Compile (pi)", "\n".join(s.label for s in station_view.flightforge_steps("pi")))

    def test_an_install_shows_each_step_and_the_result(self) -> None:
        run = Run().station_done()
        run.at(300, "build").at(300, "step", step="source").at(303, "step", step="compile")
        self.assertRegex(run.screen(310), r"Compile +0:07  remote")
        run.at(400, "step", step="check").at(401, "step", step="install")
        run.at(402, "result", text="installed commit 0123456789ab (2 motors, 3 data files)")
        run.at(402, "build_end", code=0)
        self.assertRegex(run.screen(403), r"FlightForge +done in 1:42, installed commit 0123456789ab "
                                          r"\(2 motors, 3 data files\)")
        summary = run.summary()
        self.assertIn("GroundStation26 build finished", summary)
        self.assertIn("  FlightForge: done in 1:42 (fetch source 0:03, compile 1:37, check commit 0:01, install motors and CEA data 0:01)\n"
                      "    installed commit 0123456789ab (2 motors, 3 data files)", summary)
        self.assertIn("RESTART STILL NEEDED", summary)

    def test_up_to_date_skips_the_build_and_keeps_its_earlier_time(self) -> None:
        run = Run().station_done()
        run.at(300, "step", step="source").at(302, "step", step="install")
        run.at(303, "result", text="up to date (commit 0123456789ab), data refreshed (2 motors, 3 data files)")
        run.at(303, "build_end", code=0)
        screen = run.screen(304)
        self.assertRegex(screen, r"– Compile +remote +skipped")
        self.assertIn("up to date (commit 0123456789ab)", screen)
        with tempfile.TemporaryDirectory() as tmp:
            times = Path(tmp) / "times.json"
            keys = {"frontend": "f", "backend": "b", "flightforge": "ff"}
            first = Run().station_done()
            first.at(0, "step", step="source").at(3, "step", step="compile").at(200, "step", step="check")
            first.at(201, "build_end", code=0)
            model.remember(times, keys, first.model)
            model.remember(times, keys, run.model)
            self.assertEqual(model.earlier(times, "ff")["steps"]["compile"], 197, "a skipped build is no 0 s build")

    def test_a_failure_is_named_and_does_not_fail_the_station_build(self) -> None:
        run = Run().station_done()
        run.at(300, "step", step="source")
        run.at(304, "result", text="not installed: the private repository could not be fetched (no SSH access?)")
        run.at(304, "build_end", code=1)
        self.assertRegex(run.screen(305), r"FlightForge +failed in 0:04, not installed: the private repository")
        summary = run.summary()
        self.assertIn("GroundStation26 build finished", summary)
        self.assertIn('  FlightForge: failed at step "Fetch source" (local) after 0:04, exit code 1 '
                      "(optional: the rest of the build is not affected)\n"
                      "    not installed: the private repository could not be fetched (no SSH access?)", summary)
        self.assertNotIn("    | ", summary, "no FlightForge output in the summary")
        self.assertIn("RESTART STILL NEEDED", summary)

    def test_a_failed_station_build_still_fails(self) -> None:
        run = Run()
        run.at(0, "step", "backend", step="compile").at(9, "build_end", "backend", code=101)
        self.assertIn("GroundStation26 build failed", run.summary())
        self.assertIn("FlightForge: not started", run.summary())


class InstallerOutcomeTests(unittest.TestCase):
    """flightforge_install.run(): the steps it reports and its one-line result."""

    def run_it(self, root: Path, **patches):
        steps, said = [], []
        env = {ff.CHECKOUT_ENV: str(root / "checkout"), ff.INSTALL_DIR_ENV: str(root / "data")}
        with patch.dict(os.environ, env), patch.object(ff, "_run") as git:
            os.environ.pop(ff.SWITCH_ENV, None)
            git.return_value.stdout = COMMIT + "\n"
            with patch.object(ff, "build_program", **patches) as built:
                outcome = ff.run(root / "station", remote="buildhost", step=steps.append, say=said.append)
        return outcome, steps, said, built

    def test_install_then_up_to_date(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_checkout(root)
            program = write(root / "built/flightforge", f"ELF {COMMIT[:12]}")

            def build_program(checkout, pi, remote, commit, say, step, env, low_priority=False):
                step(ff.BUILD)
                step(ff.CHECK)
                return program
            outcome, steps, _, _ = self.run_it(root, side_effect=build_program)
            self.assertEqual(steps, [ff.FETCH, ff.BUILD, ff.CHECK, ff.INSTALL, ff.VERIFY])
            self.assertEqual((outcome.state, outcome.commit), (ff.INSTALLED, COMMIT))
            self.assertEqual(outcome.text, "installed commit 0123456789ab (2 motors, 3 data files, 2 problems (see log))")
            outcome, steps, _, built = self.run_it(root)
            built.assert_not_called()
            self.assertEqual(steps, [ff.FETCH, ff.INSTALL, ff.VERIFY])
            self.assertEqual(outcome.state, ff.CURRENT)
            self.assertTrue(outcome.text.startswith("up to date (commit 0123456789ab), data refreshed (2 motors"))
            # Counts and the commit only: no motor, table or file names, nothing from a file.
            for private in ("Motor", "table_", "grain", ".npz", "secret"):
                self.assertNotIn(private, outcome.text)

    def test_failures_and_skips_have_a_short_reason(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_checkout(root)
            outcome, steps, said, _ = self.run_it(root, side_effect=ff.Skip(
                "FlightForge was not installed: its build failed (exit 101); see the output above. The station "
                "uses its built-in model.", "its build failed (exit 101)"))
            self.assertEqual((outcome.state, outcome.text), (ff.FAILED, "not installed: its build failed (exit 101)"))
            self.assertIn("built-in model", said[-1], "the full reason stays in the log")
            self.assertFalse(outcome.installed)
            self.assertEqual(ff._fetch_hint("git@x:y.git", "fatal: denied").short,
                             "the private repository could not be fetched (no SSH access?)")
            self.assertEqual(ff.Skip("FlightForge was not installed: some reason. More.").short, "some reason")
        with patch.dict(os.environ, {ff.SWITCH_ENV: "off"}):
            outcome = ff.run(Path("/nonexistent"), say=lambda _: None, step=self.fail)
        self.assertEqual((outcome.state, outcome.text), (ff.SKIPPED, "skipped: GS26_FLIGHTFORGE=off"))

    def test_build_kind(self) -> None:
        with patch.object(ff, "_on_arm", return_value=False):
            self.assertEqual([ff.build_kind(False, "h"), ff.build_kind(True, None), ff.build_kind(False, None)],
                             ["remote", "pi", "native"])
        with patch.object(ff, "_on_arm", return_value=True):
            self.assertEqual(ff.build_kind(True, None), "native", "on the Pi itself")


class BuildScriptTests(unittest.TestCase):
    def test_a_failure_never_fails_the_build_and_is_printed_without_a_view(self) -> None:
        failed = ff.Outcome(ff.FAILED, "not installed: its build failed (exit 101)")
        out = io.StringIO()
        with patch.object(ff, "run", return_value=failed), redirect_stdout(out):
            self.assertIs(build._run_flightforge(Session(), ROOT, False, None, False), failed)
        self.assertEqual(out.getvalue(), "FlightForge: not installed: its build failed (exit 101)\n")

    def test_remote_ssh_reuses_the_login_and_holds_no_password(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, {"TMPDIR": tmp}):
            tempfile.tempdir = None
            try:
                with build._flightforge_ssh_env("rylan:hunter22@buildhost") as env:
                    wrapper = Path(env["PATH"].split(os.pathsep)[0]) / "ssh"
                    text = wrapper.read_text()
                    self.assertTrue(os.access(wrapper, os.X_OK))
                    self.assertIn("ControlPath=", text)
                    self.assertTrue(text.rstrip().endswith('"$@"'))
                    self.assertNotIn("hunter22", text)
                    self.assertEqual(env["SSH_ASKPASS_REQUIRE"], "force")
                self.assertFalse(wrapper.exists())
                self.assertFalse(wrapper.parent.exists())
            finally:
                tempfile.tempdir = None
        with build._flightforge_ssh_env(None) as env:
            self.assertIsNone(env)


if __name__ == "__main__":
    unittest.main()
