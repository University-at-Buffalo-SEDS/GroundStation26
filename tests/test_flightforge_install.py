"""The optional FlightForge step of build.py (scripts/flightforge_install.py).

Synthetic only: an invented checkout with invented motors and placeholder
files; no network and no private data.
"""
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import flightforge_install as ff  # noqa: E402


def write(path: Path, text: str = "x") -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    return path


def fake_checkout(root: Path) -> Path:
    co = root / "checkout"
    write(co / "build.py", "")
    write(co / "data/cea-private/table_a.npz", "A")
    write(co / "original/cache/cea/table_b.npz", "B")
    write(co / "tests/data/print-files/grain.3mf", "P")
    write(co / "motors/PathMotor/motor.json", json.dumps({"options": {
        "surface": "../../data/cea-private/table_a.npz",
        "print-file": "../../tests/data/print-files/grain.3mf"}}))
    write(co / "motors/PathMotor/case.yaml", "case: 1\n")
    write(co / "motors/NameMotor/motor.json", json.dumps({
        "options": {"surface": "table_b.npz"},
        "grains": {"other": {"surface": "missing.npz"}, "outside": {"print-file": "../../../escape.3mf"}}}))
    write(co / "motors/README.md", "not a motor")
    write(root / "escape.3mf", "secret")
    return co


class PlanAndInstallTests(unittest.TestCase):
    def test_motors_and_every_named_cea_table_and_print_file_land_in_the_data_folder(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            co = fake_checkout(root)
            program = write(root / "built/flightforge", "#!/bin/sh\n")
            data = root / "station/data/flightforge"
            messages = []
            problems = ff.install_data(co, program, data, "c0ffee" * 6, ff.PI_TARGET, messages.append)
            self.assertEqual((data / "cea/table_a.npz").read_text(), "A")
            self.assertEqual((data / "cea/table_b.npz").read_text(), "B")
            # The motor reaches its print file by the same relative path.
            self.assertEqual((data / "motors/PathMotor/../../tests/data/print-files/grain.3mf").read_text(), "P")
            self.assertTrue((data / "motors/PathMotor/case.yaml").is_file())
            self.assertTrue(os.access(data / "flightforge", os.X_OK))
            self.assertFalse((data / "motors/README.md").exists())
            self.assertFalse((data / "escape.3mf").exists())
            self.assertFalse(any(p.name == "escape.3mf" for p in data.rglob("*")))
            self.assertTrue(any("missing.npz" in p for p in problems), problems)
            self.assertTrue(any("outside the checkout" in p for p in problems), problems)
            manifest = json.loads((data / ff.MANIFEST).read_text())
            self.assertEqual(manifest["motors"], ["NameMotor", "PathMotor"])
            self.assertEqual(manifest["target"], ff.PI_TARGET)

    def test_a_reinstall_replaces_a_motor_folder_and_keeps_the_program_when_not_rebuilt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            co = fake_checkout(root)
            data = root / "data/flightforge"
            ff.install_data(co, write(root / "p/flightforge", "v1"), data, "a" * 40, "x", lambda _: None)
            write(data / "motors/PathMotor/stale.txt")
            ff.install_data(co, None, data, "a" * 40, "x", lambda _: None)
            self.assertFalse((data / "motors/PathMotor/stale.txt").exists())
            self.assertEqual((data / "flightforge").read_text(), "v1")


class OptionalStepTests(unittest.TestCase):
    def test_an_unreachable_private_repository_skips_with_the_reason_and_never_raises(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = {ff.REPO_ENV: str(root / "no-such-repo.git"), "XDG_CACHE_HOME": str(root / "cache")}
            env.pop(ff.CHECKOUT_ENV, None)
            messages = []
            # No clone of this machine's own is asked (no network).
            with patch.dict(os.environ, env, clear=False), patch.object(ff.Path, "home", return_value=root / "home"):
                os.environ.pop(ff.REF_ENV, None)
                os.environ.pop(ff.CHECKOUT_ENV, None)
                os.environ.pop(ff.SWITCH_ENV, None)
                self.assertFalse(ff.install(root / "repo", say=messages.append))
            text = "\n".join(messages)
            self.assertIn("could not be fetched", text)
            self.assertIn("built-in model", text)
            self.assertFalse((root / "repo/data/flightforge/flightforge").exists())

    def test_switch_off_skips(self) -> None:
        messages = []
        with patch.dict(os.environ, {ff.SWITCH_ENV: "off"}):
            self.assertFalse(ff.install(Path("/nonexistent"), say=messages.append))
        self.assertIn("skipped", messages[0])

    def test_fetches_the_pinned_commit_from_a_local_repository(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            origin = root / "origin"
            origin.mkdir()
            git = ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"]
            subprocess.run(["git", "init", "-q", str(origin)], check=True)
            write(origin / "build.py", "one")
            subprocess.run([*git, "-C", str(origin), "add", "."], check=True)
            subprocess.run([*git, "-C", str(origin), "commit", "-qm", "one"], check=True)
            first = subprocess.run(["git", "-C", str(origin), "rev-parse", "HEAD"], capture_output=True,
                                   text=True, check=True).stdout.strip()
            write(origin / "build.py", "two")
            subprocess.run([*git, "-C", str(origin), "commit", "-qam", "two"], check=True)
            checkout = root / "cache/ff"
            with patch.dict(os.environ, {"GIT_ALLOW_PROTOCOL": "file"}):
                commit = ff.fetch(checkout, origin.as_uri(), first, lambda _: None)
            self.assertEqual(commit, first)
            self.assertEqual((checkout / "build.py").read_text(), "one")

    def test_no_hand_bumped_pin_and_no_url_holds_a_credential(self) -> None:
        self.assertFalse(hasattr(ff, "PIN"), "the newest release is installed, not a pinned commit")
        self.assertEqual(ff.FLIGHTFORGE_MAJOR, 1)
        self.assertTrue(ff.REPO_URL.startswith("git@github.com:"))
        self.assertNotRegex(ff.REPO_URL, r"//[^/@]+:[^/@]+@")


class NothingPrivateIsPublishedTests(unittest.TestCase):
    def test_the_data_folder_is_ignored_by_git_and_the_docker_build(self) -> None:
        self.assertIn("data/", (ROOT / ".dockerignore").read_text().split())
        probe = subprocess.run(["git", "check-ignore", "-q", "data/flightforge/cea/x.npz"], cwd=ROOT)
        if probe.returncode != 128:  # 128: not a git checkout (source archive)
            self.assertEqual(probe.returncode, 0, "data/flightforge must be ignored by git")

    def test_the_install_goes_under_data_by_default(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, patch.object(ff, "resolve_release", side_effect=ff.Skip("no")):
            os.environ.pop(ff.INSTALL_DIR_ENV, None)
            os.environ.pop(ff.CHECKOUT_ENV, None)
            os.environ.pop(ff.SWITCH_ENV, None)
            self.assertFalse(ff.install(Path(tmp), say=lambda _: None))


class ReviewFixTests(unittest.TestCase):
    def test_options_in_the_ref_or_url_are_refused_before_git_runs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            marker = Path(tmp) / "ran"
            for url, ref in [
                ("git@example.invalid:x.git", f"--upload-pack=touch {marker};git-upload-pack"),
                ("--upload-pack=touch x", "main"),
                ("git@example.invalid:x.git", "a..b"),
                ("git@example.invalid:x.git", "ref with space"),
            ]:
                with self.subTest(url=url, ref=ref), self.assertRaises(ff.Skip):
                    ff.fetch(Path(tmp) / "co", url, ref, lambda _: None)
            self.assertFalse(marker.exists())
            self.assertFalse((Path(tmp) / "co").exists())
        for ok in ["0123456789abcdef0123456789abcdef01234567", "05c17e6", "dev", "release/v1.2", "v1.4.0",
                   "refs/tags/v1.10.0"]:
            ff.check_source("git@example.invalid:x.git", ok)

    def _fake_build(self, root: Path, embed: str) -> Path:
        co = root / "co"
        write(co / "build.py", (
            "import os, pathlib\n"
            "p = pathlib.Path(os.environ['CARGO_TARGET_DIR']) / 'release' / 'flightforge'\n"
            "p.parent.mkdir(parents=True, exist_ok=True)\n"
            f"p.write_text('binary commit {embed}')\n"
        ))
        # A stale program where a build without our target folder would leave it.
        write(co / "target/release/flightforge", "stale binary commit 000000000000")
        return co

    def test_the_program_comes_from_our_own_target_folder_and_names_the_commit(self) -> None:
        commit = "abcdef123456" + "0" * 28
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, {"CARGO_TARGET_DIR": "/shared/elsewhere"}):
            co = self._fake_build(Path(tmp), commit[:12])
            with patch.object(ff, "_on_arm", return_value=False):
                program = ff.build_program(co, False, None, commit, lambda _: None)
            self.assertEqual(program, co.parent / "target" / "release" / "flightforge")
            self.assertIn(commit[:12], program.read_text())

    def test_a_program_naming_another_commit_is_not_installed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            co = self._fake_build(Path(tmp), "999999999999")
            with patch.object(ff, "_on_arm", return_value=False), self.assertRaises(ff.Skip):
                ff.build_program(co, False, None, "abcdef123456" + "0" * 28, lambda _: None)

    def test_a_manifest_that_is_not_an_object_counts_as_none(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp)
            for text in ["[1, 2]", "\"x\"", "7", "null", "{bad"]:
                write(data / ff.MANIFEST, text)
                self.assertEqual(ff.read_manifest(data), {})
            write(data / ff.MANIFEST, "[]")
            with patch.object(ff, "resolve_release", return_value=("a" * 40, "v1.0.0")), \
                    patch.object(ff, "fetch", return_value="a" * 40), \
                    patch.object(ff, "build_program", side_effect=ff.Skip("built nothing")):
                os.environ.pop(ff.CHECKOUT_ENV, None)
                os.environ.pop(ff.SWITCH_ENV, None)
                with patch.dict(os.environ, {ff.INSTALL_DIR_ENV: str(data)}):
                    self.assertFalse(ff.install(Path(tmp), say=lambda _: None))

    def test_motors_and_files_the_pin_no_longer_ships_are_removed_only_if_recorded(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            co = fake_checkout(root)
            data = root / "data/flightforge"
            ff.install_data(co, write(root / "p/flightforge", "v1"), data, "a" * 40, "x", lambda _: None)
            write(data / "motors/OwnMotor/motor.json", "{}")  # not ours: never recorded
            write(data / "cea/own.npz", "mine")
            import shutil
            shutil.rmtree(co / "motors/NameMotor")
            ff.install_data(co, None, data, "b" * 40, "x", lambda _: None)
            self.assertFalse((data / "motors/NameMotor").exists())
            self.assertFalse((data / "cea/table_b.npz").exists())
            self.assertTrue((data / "cea/table_a.npz").exists())
            self.assertTrue((data / "motors/OwnMotor/motor.json").exists())
            self.assertTrue((data / "cea/own.npz").exists())
            # A recorded path that leaves the folder is never touched.
            outside = write(root / "keep.txt", "k")
            write(data / ff.MANIFEST, json.dumps({"motors": ["../.."], "files": ["../../keep.txt"]}))
            ff.install_data(co, None, data, "b" * 40, "x", lambda _: None)
            self.assertTrue(outside.exists())

    def test_a_docker_station_refuses_a_native_build_needing_a_newer_glibc(self) -> None:
        with patch.object(ff.platform, "libc_ver", return_value=("glibc", "2.44")):
            with self.assertRaises(ff.Skip):
                ff.check_container_glibc(True, False, None)
            ff.check_container_glibc(True, False, "user@host")
            ff.check_container_glibc(True, True, None)
            ff.check_container_glibc(False, False, None)
        with patch.object(ff.platform, "libc_ver", return_value=("glibc", "2.39")):
            ff.check_container_glibc(True, False, None)

    def test_after_the_install_the_built_in_model_is_checked_against_the_motor_file(self) -> None:
        messages: list = []
        with tempfile.TemporaryDirectory() as d:
            # A program built for another machine cannot answer here: the station checks itself.
            ff.sync_motor_model(ROOT, Path(d), "made-up-cpu", messages.append)
            self.assertIn("built for another machine", messages[0])
            sys.path.insert(0, str(ROOT / "tools" / "flight_profile"))
            import motor_spec
            with patch.object(motor_spec, "after_install") as after:
                ff.sync_motor_model(ROOT, Path(d), ff.platform.machine(), messages.append)
            after.assert_called_once_with(Path(d), messages.append)


if __name__ == "__main__":
    unittest.main()
