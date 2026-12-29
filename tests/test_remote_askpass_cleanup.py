"""The askpass script of a password --remote login never outlives the process that made it."""
import os
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
import remote_build  # noqa: E402

# Runs in a child with TMPDIR pointed at a fresh directory. argv[1] picks how the child ends.
CHILD = r"""
import os, signal, sys, time
sys.path.insert(0, sys.argv[2])
import remote_build
mode = sys.argv[1]
if mode == "sigint-default":
    signal.signal(signal.SIGINT, signal.SIG_DFL)
if mode == "bare-exception":
    remote_build.Remote("rylan:Pa55word@jupiter").env()  # never closed: atexit removes it
    raise RuntimeError("build failed")
with remote_build.Remote("rylan:Pa55word@jupiter") as remote:
    askpass = remote.env()["SSH_ASKPASS"]
    assert os.path.exists(askpass)
    if mode == "exception":
        raise RuntimeError("build failed")
    if mode.startswith("sig"):
        print("ready", flush=True)
        time.sleep(60)
"""


class AskpassCleanupTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="gs-askpass-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def child(self, mode: str) -> subprocess.Popen:
        env = dict(os.environ, TMPDIR=str(self.tmp))
        return subprocess.Popen([sys.executable, "-c", CHILD, mode, str(SCRIPTS)], env=env,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def assert_clean(self) -> None:
        self.assertEqual(sorted(p.name for p in self.tmp.iterdir()), [])

    def test_normal_exit_leaves_nothing(self) -> None:
        proc = self.child("normal")
        _, err = proc.communicate(timeout=30)
        self.assertEqual(proc.returncode, 0, err)
        self.assert_clean()

    def test_exception_leaves_nothing(self) -> None:
        for mode in ["exception", "bare-exception"]:
            with self.subTest(mode=mode):
                proc = self.child(mode)
                _, err = proc.communicate(timeout=30)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("build failed", err)
                self.assertNotIn("Pa55word", err)
                self.assert_clean()

    def test_signalled_child_leaves_nothing(self) -> None:
        for mode, number in [("sigterm", signal.SIGTERM), ("sighup", signal.SIGHUP), ("sigint", signal.SIGINT),
                             ("sigint-default", signal.SIGINT)]:
            with self.subTest(mode=mode):
                proc = self.child(mode)
                self.assertEqual(proc.stdout.readline().strip(), "ready")
                self.assertEqual(len(list(self.tmp.iterdir())), 1)  # the askpass directory exists meanwhile
                proc.send_signal(number)
                _, err = proc.communicate(timeout=30)
                if mode != "sigint":  # Python's own SIGINT ends with KeyboardInterrupt instead
                    self.assertEqual(proc.returncode, -number, err)
                else:
                    self.assertNotEqual(proc.returncode, 0)
                self.assert_clean()


class AskpassFileTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="gs-askpass-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        tempdir = patch.object(tempfile, "tempdir", str(self.tmp))
        tempdir.start()
        self.addCleanup(tempdir.stop)
        hooked = patch.object(remote_build, "_signals_hooked", True)  # keep the test runner's handlers
        hooked.start()
        self.addCleanup(hooked.stop)

    def test_script_is_private_and_free_of_the_password(self) -> None:
        remote = remote_build.Remote("rylan:Pa55word@jupiter")
        script = Path(remote.env()["SSH_ASKPASS"])
        self.assertEqual(stat.S_IMODE(script.stat().st_mode), 0o700)
        self.assertEqual(stat.S_IMODE(script.parent.stat().st_mode), 0o700)
        self.assertEqual(script.parent.parent, self.tmp)
        self.assertNotIn("Pa55word", script.read_text())
        self.assertEqual(Path(remote.env()["SSH_ASKPASS"]), script)  # one script per Remote
        remote.close()
        self.assertFalse(script.parent.exists())

    def test_script_removed_early_is_made_again(self) -> None:
        with remote_build.Remote("rylan:Pa55word@jupiter") as remote:
            first = Path(remote.env()["SSH_ASKPASS"])
            remote_build._remove_all_askpass()
            second = Path(remote.env()["SSH_ASKPASS"])
            self.assertTrue(second.exists())
        self.assertFalse(first.parent.exists() or second.parent.exists())

    def test_leftovers_of_killed_processes_are_removed(self) -> None:
        dead = subprocess.Popen([sys.executable, "-c", "pass"])
        dead.wait()
        stale = self.tmp / f"{remote_build.ASKPASS_PREFIX}{dead.pid}-abc"
        stale.mkdir()
        (stale / "askpass.sh").write_text("#!/bin/sh\n")
        alive = self.tmp / f"{remote_build.ASKPASS_PREFIX}{os.getppid()}-abc"
        alive.mkdir()
        with remote_build.Remote("rylan:Pa55word@jupiter") as remote:
            remote.env()
        self.assertFalse(stale.exists())
        self.assertTrue(alive.exists())


if __name__ == "__main__":
    unittest.main()
