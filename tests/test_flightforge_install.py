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
            with patch.dict(os.environ, env, clear=False):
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

    def test_the_pin_is_a_full_commit_and_no_url_holds_a_credential(self) -> None:
        self.assertRegex(ff.PIN, r"^[0-9a-f]{40}$")
        self.assertTrue(ff.REPO_URL.startswith("git@github.com:"))
        self.assertNotRegex(ff.REPO_URL, r"//[^/@]+:[^/@]+@")


class NothingPrivateIsPublishedTests(unittest.TestCase):
    def test_the_data_folder_is_ignored_by_git_and_the_docker_build(self) -> None:
        self.assertIn("data/", (ROOT / ".dockerignore").read_text().split())
        probe = subprocess.run(["git", "check-ignore", "-q", "data/flightforge/cea/x.npz"], cwd=ROOT)
        if probe.returncode != 128:  # 128: not a git checkout (source archive)
            self.assertEqual(probe.returncode, 0, "data/flightforge must be ignored by git")

    def test_the_install_goes_under_data_by_default(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, patch.object(ff, "fetch", side_effect=ff.Skip("no")):
            os.environ.pop(ff.INSTALL_DIR_ENV, None)
            os.environ.pop(ff.CHECKOUT_ENV, None)
            os.environ.pop(ff.SWITCH_ENV, None)
            self.assertFalse(ff.install(Path(tmp), say=lambda _: None))


if __name__ == "__main__":
    unittest.main()
