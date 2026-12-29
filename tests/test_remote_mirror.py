"""The copy on the build host matches the checkout, and only that copy is cleaned."""
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import remote_build  # noqa: E402
from remote_stand_in import StandIn  # noqa: E402

WORKSPACE = remote_build.REMOTE_ROOT + "/ws/pi-station"


@unittest.skipUnless(all(map(shutil.which, ("rsync", "flock", "bash", "git"))), "needs rsync and flock")
class MirrorTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.host = StandIn(root)
        self.local = root / "checkout"
        self.local.mkdir()
        self.there = self.host.home / WORKSPACE
        environment = patch.dict(os.environ, self.host.env())
        environment.start()
        self.addCleanup(environment.stop)
        os.environ.pop(remote_build.RUN_ID_ENV, None)
        self.git("init", "-q")
        self.write(self.local, ".gitignore", "/target\nvendor/\nCargo.lock\n/private/\n")
        for name in ("Cargo.toml", "src/main.rs", "src/old/model.json", "src/keep.rs"):
            self.write(self.local, name, name)
        self.commit()

    def git(self, *args: str) -> None:
        subprocess.run(["git", "-C", str(self.local), "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                        "-c", "commit.gpgsign=false", *args], check=True, capture_output=True)

    def commit(self) -> None:
        self.git("add", "-A")
        self.git("commit", "-qm", "state")

    @staticmethod
    def write(root: Path, name: str, text: str = "x") -> Path:
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def push(self, run: str = "") -> None:
        with patch.dict(os.environ, {remote_build.RUN_ID_ENV: run} if run else {}), patch("builtins.print"):
            remote = remote_build.Remote("rylan:Pa55word@jupiter")
            try:
                remote.push(self.local, WORKSPACE)
            finally:
                remote.close()  # removes the askpass script

    def names(self) -> set[str]:
        return {str(p.relative_to(self.there)) for p in self.there.rglob("*") if not p.is_dir()}

    def test_removes_old_files_of_earlier_builds_and_keeps_build_output(self) -> None:
        # What builds before this rule left behind: no record of sent files.
        for name in ("src/gone.rs", "docs/a b\nc.md", "deep/er/est.txt"):
            self.write(self.there, name)
        output = ["target/release/bin", "dist/public/index.html", "sub/target/x", "web/node_modules/m.js",
                  "vendor/maplibre.js", "Cargo.lock"]
        for name in output:
            self.write(self.there, name)
        outside = self.write(self.host.home, remote_build.REMOTE_ROOT + "/ws/pi-other/src/gone.rs")
        cargo_home = self.write(self.host.home, remote_build.REMOTE_ROOT + "/cargo-home/registry/x")
        self.push()
        self.assertEqual(self.names(), set(remote_build._checkout_files(self.local)) | set(output))
        self.assertFalse((self.there / "deep").exists(), "emptied folders go too")
        self.assertTrue(outside.exists() and cargo_home.exists())

    def test_a_file_that_leaves_the_checkout_leaves_the_host(self) -> None:
        self.push()
        self.assertIn("src/old/model.json", self.names())
        self.git("rm", "-q", "src/old/model.json")
        self.commit()
        self.push()
        self.assertEqual(self.names(), set(remote_build._checkout_files(self.local)))

    def test_a_sent_file_that_is_now_ignored_is_removed(self) -> None:
        self.write(self.local, "private/motor.csv")
        self.git("add", "-f", "private/motor.csv")
        self.commit()
        self.push()
        self.assertIn("private/motor.csv", self.names())
        self.git("rm", "-q", "--cached", "private/motor.csv")  # stays here, as private data does
        self.commit()
        self.push()
        self.assertNotIn("private/motor.csv", self.names())

    def test_a_once_tracked_ignored_file_is_removed_without_a_record(self) -> None:
        self.write(self.local, "private/motor.csv")
        self.git("add", "-f", "private/motor.csv")
        self.commit()
        self.git("rm", "-q", "private/motor.csv")
        self.commit()
        self.write(self.there, "private/motor.csv")
        self.write(self.there, "private/made-there.txt")
        self.push()
        self.assertNotIn("private/motor.csv", self.names())
        self.assertIn("private/made-there.txt", self.names())

    def test_a_personal_exclude_does_not_keep_an_old_file(self) -> None:
        # The motor data that left the repository, excluded in .git/info/exclude.
        self.write(self.local, ".git/info/exclude", "/model/\n")
        self.write(self.local, "model/cea.json", "stays on this disk")
        self.write(self.there, "model/cea.json", "sent by an earlier build")
        self.push()
        self.assertNotIn("model/cea.json", self.names())
        self.assertTrue((self.local / "model/cea.json").exists())

    def test_a_folder_can_become_a_file(self) -> None:
        self.push()
        shutil.rmtree(self.local / "src/old")
        self.write(self.local, "src/old", "now a file")
        self.commit()
        self.push()
        self.assertEqual((self.there / "src/old").read_text(), "now a file")

    def test_the_second_sync_of_one_build_deletes_nothing(self) -> None:
        self.push("run-1")
        made = self.write(self.there, "src/generated-while-compiling.rs")
        self.push("run-1")
        self.assertTrue(made.exists(), "the other build may be using it")
        self.push("run-2")
        self.assertFalse(made.exists())

    def test_parallel_syncs_end_with_the_exact_checkout(self) -> None:
        for index in range(40):
            self.write(self.there, f"stale/{index}/{index}.rs")
        errors: list[BaseException] = []

        def sync() -> None:
            try:
                remote_build.Remote("jupiter").push(self.local, WORKSPACE)
            except BaseException as error:  # noqa: BLE001
                errors.append(error)

        with patch.dict(os.environ, {remote_build.RUN_ID_ENV: "run"}), patch("builtins.print"):
            threads = [threading.Thread(target=sync) for _ in range(4)]
            [t.start() for t in threads]
            [t.join() for t in threads]
        self.assertEqual(errors, [])
        self.assertEqual(self.names(), set(remote_build._checkout_files(self.local)))

    def test_refuses_an_empty_or_gutted_checkout_before_touching_the_host(self) -> None:
        self.push()
        before, commands = self.names(), self.host.commands()
        for name in ("Cargo.toml", "src/main.rs", "src/keep.rs", "src/old/model.json"):
            (self.local / name).unlink()
        with self.assertRaisesRegex(SystemExit, "4 of 5 tracked files are missing"):
            self.push()
        with patch.object(remote_build, "_checkout_files", return_value=[]), \
                self.assertRaisesRegex(SystemExit, "it is empty"):
            self.push()
        for bad in ("/etc/passwd", "../x", "a/../../x", "a//b"):
            with self.subTest(bad=bad), patch.object(remote_build, "_checkout_files", return_value=[bad]), \
                    self.assertRaisesRegex(SystemExit, "outside the checkout"):
                self.push()
        self.assertEqual(self.names(), before)
        self.assertNotIn("gs-remote-mirror", self.host.commands()[len(commands):])

    def test_refuses_any_folder_but_a_workspace(self) -> None:
        remote = remote_build.Remote("jupiter")
        for folder in ("", ".", "/", remote_build.REMOTE_ROOT, remote_build.REMOTE_ROOT + "/ws",
                       remote_build.REMOTE_ROOT + "/ws/..", WORKSPACE + "/src", WORKSPACE + "/../x"):
            with self.subTest(folder=folder), self.assertRaisesRegex(SystemExit, "not a build workspace"):
                remote.remove_old_files(self.local, folder, ["Cargo.toml"])
        self.assertEqual(self.host.commands(), "")

    def test_links_on_the_host_never_lead_outside(self) -> None:
        precious = self.write(self.host.home, "precious/data.txt")
        self.there.mkdir(parents=True)
        (self.there / "link").symlink_to(precious.parent)
        self.push()
        self.assertTrue(precious.exists())
        self.assertFalse((self.there / "link").is_symlink(), "the link itself is an old file")
        (self.there / "link").symlink_to(precious.parent)
        remote = remote_build.Remote("jupiter")
        for name in (b"link/data.txt", b"../../../../precious/data.txt", b"target/x", b"a/dist/x"):
            with self.subTest(name=name), self.assertRaises(subprocess.CalledProcessError):
                remote._locked(remote_build.MIRROR_DELETE, WORKSPACE, "key", name + b"\0\0Cargo.toml\0")
        self.assertTrue(precious.exists())

    def test_a_cut_off_list_is_not_recorded_as_done(self) -> None:
        self.push()
        marker = self.there.with_name(self.there.name + ".mirrored")
        before = marker.read_text()
        with self.assertRaises(subprocess.CalledProcessError):
            remote_build.Remote("jupiter")._locked(remote_build.MIRROR_DELETE, WORKSPACE, "new", b"src/keep.r")
        self.assertEqual(marker.read_text(), before)
        self.assertTrue((self.there / "src/keep.rs").exists())

    def test_no_password_on_any_command_line(self) -> None:
        self.push()
        self.assertNotIn("Pa55word", self.host.commands())


if __name__ == "__main__":
    unittest.main()
