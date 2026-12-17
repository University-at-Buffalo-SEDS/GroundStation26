"""FlightForge's section of build.py's progress view: the same rows as the station's own builds.

Synthetic only: a stand-in FlightForge build (tests/flightforge_fake_build.py), a fake ssh and a
fake program; no network, no remote build and no private data. With GS26_CAPTURE_DIR set, the
rendered views are also written there as text.
"""
import hashlib
import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.path.insert(0, str(ROOT / "tests"))
import flightforge_install as ff  # noqa: E402
import station_view  # noqa: E402
from buildview import events, layout, model  # noqa: E402
from flightforge_fake_build import (COMMIT, PROGRAM_BYTES, SOURCES_BYTES, fake_checkout, fake_ssh,  # noqa: E402
                                    program_script, remote_output)

DOCKERFILE = "FROM example:1\nRUN install a \\\n && install b 1.2.3 --target aarch64-unknown-linux-gnu\n"
REMOTE_KEYS = ["source", "toolchain", "sync", "compile", "copy", "check", "wait", "install", "verify"]


class StepListTests(unittest.TestCase):
    def test_the_rows_are_those_of_the_station_builds(self) -> None:
        remote = station_view.flightforge_steps("remote")
        self.assertEqual([s.key for s in remote], REMOTE_KEYS)
        backend = {s.key: s for s in station_view.backend_steps("host")}
        for key in ("source", "toolchain", "sync", "compile", "copy"):
            mine = next(s for s in remote if s.key == key)
            self.assertEqual((mine.label, mine.where), (backend[key].label, backend[key].where), key)
        self.assertEqual([s.key for s in station_view.flightforge_steps("pi")],
                         ["source", "compile", "check", "wait", "install", "verify"])
        self.assertIn("Compile (pi)", [s.label for s in station_view.flightforge_steps("pi")])


class Recorder:
    """Steps and progress events as build_program reports them."""

    def __init__(self):
        self.steps, self.notes, self.events = [], [], []

    def step(self, key, note=None):
        self.steps.append(key)
        self.notes.append(note)

    def emit(self, event, build=None, **fields):
        self.events.append((event, fields))


class FollowTests(unittest.TestCase):
    def follow(self, lines, remote=True, markers=True, ready=True) -> Recorder:
        seen = Recorder()
        with patch.object(events, "emit", seen.emit), redirect_stdout(io.StringIO()):
            progress = ff.BuildProgress(seen.step, remote, markers, ready)
            for line in lines:
                progress.line(line)
            progress.close()
        return seen

    def test_markers_drive_sync_toolchain_compile_and_copy_with_sizes_and_crates(self) -> None:
        seen = self.follow(remote_output(prepare=True), ready=False)
        self.assertEqual(seen.steps, ["toolchain", "sync", "toolchain", "compile", "copy"])
        self.assertEqual(seen.notes[0], ff.PREPARING_NOTE)
        self.assertEqual(seen.notes[2], "preparing compiler (once)")
        copies = [f for e, f in seen.events if e == "copy"]
        self.assertEqual([(c["done"], c["total"], c.get("ended")) for c in copies],
                         [(SOURCES_BYTES // 2, SOURCES_BYTES, None), (SOURCES_BYTES, SOURCES_BYTES, True),
                          (PROGRAM_BYTES, PROGRAM_BYTES, True)])
        crates = [f for e, f in seen.events if e == "crates"]
        self.assertEqual(crates[-1]["total"], 5)
        self.assertEqual(crates[-1]["done"], 5)

    def test_a_ready_compiler_goes_from_toolchain_straight_to_sync(self) -> None:
        self.assertEqual(self.follow(remote_output()).steps, ["toolchain", "sync", "compile", "copy"])

    def test_an_older_flightforge_without_markers_gets_the_coarse_steps(self) -> None:
        lines = ["Sending private source code", ff.PREPARING_MARK + ".", "#5 RUN apt", "   Compiling a v1",
                 "   Compiling b v1"]
        seen = self.follow(lines, markers=False, ready=False)
        self.assertEqual(seen.steps, ["toolchain", "toolchain", "compile"])
        self.assertEqual(seen.notes[-1], ff.NO_MARKERS_NOTE)
        self.assertEqual(self.follow(["   Compiling a v1"], markers=False, ready=True).steps, ["toolchain", "compile"])

    def test_a_local_build_compiles_with_the_crate_count(self) -> None:
        lines = [line for line in remote_output() if not line.startswith(("FFSTEP", "Sending"))]
        seen = self.follow(lines, remote=False)
        self.assertEqual(seen.steps, ["compile"])
        self.assertEqual([f for e, f in seen.events if e == "crates"][-1]["done"], 5)

    def test_bad_marker_lines_are_ignored(self) -> None:
        seen = self.follow(["FFSTEP not json", "FFSTEP [1]", 'FFSTEP {"step":"elsewhere"}',
                            'FFSTEP {"copy":{"done":"x"}}'])
        self.assertEqual(seen.steps, ["toolchain"])
        self.assertEqual(seen.events, [])


class ImageTests(unittest.TestCase):
    def test_the_image_name_is_flightforges(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            checkout = fake_checkout(Path(tmp), [])
            expected = "flightforge-builder:" + hashlib.sha256(DOCKERFILE.encode()).hexdigest()[:16]
            self.assertEqual(ff.remote_image(checkout), expected)
            text = (checkout / "scripts/remote_build.py").read_text()
            (checkout / "scripts/remote_build.py").write_text(text.replace("{TARGET}", "{OTHER}"))
            self.assertIsNone(ff.remote_image(checkout), "an unknown value: not known")
        self.assertIsNone(ff.remote_image(Path("/nonexistent")))

    def test_the_check_asks_the_host_without_a_prompt(self) -> None:
        image = "flightforge-builder:" + "0" * 16
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            self.assertTrue(ff.remote_image_ready("user@host", image, fake_ssh(folder, "GS26-IMAGE-PRESENT")))
            args = (folder / "ssh.args").read_text().splitlines()
            self.assertIn("BatchMode=yes", args)
            self.assertEqual(ff.low_priority_ssh_args(args), args, "left as it is by the low priority wrapper")
            self.assertIs(ff.remote_image_ready("host", image, fake_ssh(folder, "GS26-IMAGE-MISSING")), False)
            self.assertIsNone(ff.remote_image_ready("host", image, fake_ssh(folder, "motd only")))
            self.assertIsNone(ff.remote_image_ready("host", "bad; rm -rf /", fake_ssh(folder, "GS26-IMAGE-PRESENT")))


class VerifyTests(unittest.TestCase):
    def program(self, folder: Path, text: str) -> Path:
        folder.mkdir(parents=True, exist_ok=True)
        (folder / "flightforge").write_text(text)
        (folder / "flightforge").chmod(0o755)
        return folder

    def test_the_program_answers_the_station_and_names_the_commit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, patch.object(ff, "runs_here", return_value=True), \
                patch.object(ff, "_note"):
            data = self.program(Path(tmp), program_script())
            self.assertEqual(ff.verify(data, COMMIT, "x", lambda _: None), " · FlightForge 1.4.0 · API 1.1")
            self.program(data, program_script(api=2))
            with self.assertRaises(ff.Skip) as why:
                ff.verify(data, COMMIT, "x", lambda _: None)
            self.assertIn("station API 2", str(why.exception))
            self.program(data, program_script(commit="f" * 40))
            with self.assertRaises(ff.Skip):
                ff.verify(data, COMMIT, "x", lambda _: None)
            self.program(data, f"#!/bin/sh\n# {COMMIT[:12]}\necho not json\n")
            with self.assertRaises(ff.Skip):
                ff.verify(data, COMMIT, "x", lambda _: None)

    def test_a_program_for_another_computer_is_only_checked(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, patch.object(ff, "runs_here", return_value=False), \
                patch.object(ff, "_note") as note:
            data = self.program(Path(tmp), "not runnable here " + COMMIT[:12])
            self.assertEqual(ff.verify(data, COMMIT, ff.PI_TARGET, lambda _: None), "")
            self.assertIn("not run here", note.call_args.args[0])


def capture(tmp: Path, output: list, ready: str = "GS26-IMAGE-PRESENT", code: int = 0, waits: bool = True,
            width: int = 100):
    """A whole FlightForge install through the real installer and event file, rendered by the view.

    Returns (screens while it ran, final screen, summary); the station's own builds are stand-ins."""
    folder = tmp / "run"
    folder.mkdir()
    (folder / events.FILE).touch()
    checkout = fake_checkout(tmp, output, code=code)
    data = tmp / "data"
    env = fake_ssh(tmp / "bin", ready)
    builds = [("frontend", "Frontend", station_view.frontend_steps("host", False), False),
              ("backend", "Backend", station_view.backend_steps("host"), False),
              ("flightforge", "FlightForge", station_view.flightforge_steps("remote"), True)]
    plan = {"title": "GroundStation26 build", "t": 0.0, "folder": str(folder),
            "closing": {"backend": station_view.RESTART},
            "builds": [{"name": n, "title": t, "steps": [vars(s) for s in steps], "earlier": None, "optional": o}
                       for n, t, steps, o in builds]}
    # No motor data: the install's motor model check (motor_spec.after_install) stays quiet on every machine.
    view_env = {events.DIR_ENV: str(folder), events.BUILD_ENV: "flightforge", ff.CHECKOUT_ENV: str(checkout),
                ff.INSTALL_DIR_ENV: str(data), "SEDS_MOTOR_DATA_DIR": str(tmp / "no-motor-data")}

    def git(cmd, cwd=None, env=None):
        return ff.subprocess.CompletedProcess(cmd, 0, COMMIT + "\n", "")

    def wait_for_station():
        if waits:
            events.step("wait", "waits for the station build to finish")

    with patch.dict(os.environ, view_env), patch.object(ff, "_run", side_effect=git), \
            patch.object(ff, "runs_here", return_value=True), redirect_stdout(io.StringIO()):
        os.environ.pop(ff.SWITCH_ENV, None)
        events.emit("build")
        outcome = ff.run(ROOT, remote="user@host", step=events.step, env=env, before_install=wait_for_station)
        events.result(outcome.text + (f"; first error: {outcome.detail}" if outcome.detail else ""))
        events.emit("build_end", code=0 if outcome.installed else 1)
    recorded = model.parse_events((folder / events.FILE).read_text().splitlines())
    start = recorded[0]["t"]
    state = model.Model({**plan, "t": start - 30})
    for name in ("frontend", "backend"):
        state.apply({"t": start - 30, "event": "step", "build": name, "step": "source"})
    screens = {}
    for event in recorded:
        state.apply(event)
        if event["event"] == "step":
            screens[event["step"]] = render(state, event["t"], width)
        if event["event"] == "crates" and event.get("done") == 3:
            screens["crates"] = render(state, event["t"], width)
    end = recorded[-1]["t"]
    for name in ("frontend", "backend"):
        state.apply({"t": end, "event": "build_end", "build": name, "code": 0})
    final = render(state, end, width)
    state.apply({"t": end, "event": "end", "build": "", "code": 0})
    return screens, final, "\n".join(layout.summary(state)), outcome


def render(state, now: float, width: int = 100) -> str:
    return "\n".join(map(layout.text_of, layout.Screen(state).render(now, width, 40)))


class WholeViewTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)

    def keep(self, name: str, text: str) -> None:
        folder = os.environ.get("GS26_CAPTURE_DIR")
        if folder:
            Path(folder).mkdir(parents=True, exist_ok=True)
            (Path(folder) / name).write_text(text + "\n")

    def test_a_successful_remote_install_shows_every_row(self) -> None:
        screens, final, summary, outcome = capture(self.tmp, remote_output(prepare=True), ready="GS26-IMAGE-MISSING")
        self.assertTrue(outcome.installed, outcome.text)
        self.assertIn("preparing compiler (once)", screens["toolchain"])
        self.assertRegex(screens["crates"], r"Compile .*remote")
        self.assertIn("3/5 crates", screens["crates"])
        self.assertRegex(final, r"Sync source .*3\.1 MB")
        self.assertRegex(final, r"Copy back .*9\.4 MB")
        self.assertRegex(final, r"✓ Wait for station build")
        self.assertRegex(final, r"FlightForge +done in [0-9:]+ ─*\n +installed 0123456789ab · FlightForge 1\.4\.0 · API 1\.1 · "
                                r"1 motor, 1 data file")
        self.assertRegex(final, r"✓ Fetch source +[0-9:]+ +local *\n", "crate counts belong to Compile alone")
        self.assertRegex(final, r"Install motors and CEA data [^\n]*\s+program \d.* B · motors \(1\) \d.* B · "
                                r"CEA data 120 kB in\s+\S*/data\n")
        self.assertRegex(final, r"Verify .*FlightForge 1\.4\.0 · API 1\.1 · commit ok")
        self.assertNotIn("…", final)
        self.assertRegex(summary, r"FlightForge program, \d+ B: .*/data/flightforge\n")
        self.assertRegex(summary, r"FlightForge motors \(1\), .*/data/motors\n")
        self.assertRegex(summary, r"FlightForge CEA data, 120 kB: .*/data/cea\n")
        self.assertIn("flightforge 01234567", final)
        for key in ("toolchain", "crates", "copy", "verify"):
            self.keep(f"success-during-{key}.txt", screens[key])
        self.keep("success-final.txt", final)
        self.keep("success-summary.txt", summary)

    def test_nothing_is_cut_off_at_80_columns(self) -> None:
        screens, final, summary, outcome = capture(self.tmp, remote_output(prepare=True), ready="GS26-IMAGE-MISSING",
                                                   width=80)
        self.assertTrue(outcome.installed, outcome.text)
        for screen in [final, *screens.values()]:
            self.assertNotIn("…", screen)
            self.assertTrue(all(len(line) <= 80 for line in screen.splitlines()))
        joined = " ".join(final.split())
        self.assertIn("installed 0123456789ab · FlightForge 1.4.0 · API 1.1 · 1 motor, 1 data file", joined)
        self.assertIn("FlightForge 1.4.0 · API 1.1 · commit ok", joined)
        self.assertIn("CEA data 120 kB", joined)
        self.keep("success-final-80.txt", final)

    def test_a_failed_compile_is_named_with_its_step(self) -> None:
        screens, final, summary, outcome = capture(self.tmp, remote_output(fail="compile"), code=1)
        self.assertFalse(outcome.installed)
        self.assertIn('FlightForge: failed at step "Compile" (remote)', summary)
        self.assertIn("not installed: its build failed (exit 1); first error: error[E0308]: mismatched types", summary)
        self.assertIn("First error: error[E0308]: mismatched types", ff.not_installed_block(outcome))
        self.assertEqual(outcome.text, "not installed: its build failed (exit 1)", "never recorded")
        self.keep("failure-final.txt", final)
        self.keep("failure-summary.txt", summary)

    def test_an_installed_flightforge_skips_to_install_and_verify(self) -> None:
        capture(self.tmp, remote_output())
        second = self.tmp / "again"
        second.mkdir()
        (second / "data").symlink_to(self.tmp / "data")
        _, final, _, outcome = capture(second, remote_output(), waits=False)
        self.assertEqual(outcome.state, ff.CURRENT, outcome.text)
        self.assertRegex(final, r"– Compile +remote +skipped")
        self.assertRegex(final, r"– Wait for station build +local +skipped")
        self.keep("up-to-date-final.txt", final)


if __name__ == "__main__":
    unittest.main()
