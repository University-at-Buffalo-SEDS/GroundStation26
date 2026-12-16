"""The end of build.py: after a failure or a note worth reading, the summary stays until Enter.

Interactive cases run in a pseudo-terminal; nothing is built (FlightForge is skipped with
no_flightforge, GS26_FLIGHTFORGE=required makes that a failure).
"""
import os
import pty
import select
import subprocess
import sys
import time
import unittest
import unittest.mock
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import build_end  # noqa: E402

PROMPT = b"press Enter to close"
WAIT_S = 20


def clean_env(**extra) -> dict:
    env = {k: v for k, v in os.environ.items()
           if k not in ("CI", build_end.NO_WAIT_ENV, "GS26_FLIGHTFORGE", "BUILDVIEW_DIR")}
    env.update(extra)
    return env


class Terminal:
    """A command on a pseudo-terminal (stdin and stdout), read until a text or its end."""

    def __init__(self, args: list, env: dict):
        self.process = subprocess.Popen(args, cwd=ROOT, env=env, start_new_session=True,
                                        **self._pty())
        os.close(self.child)
        self.output = b""

    def _pty(self) -> dict:
        self.master, self.child = pty.openpty()
        return {"stdin": self.child, "stdout": self.child, "stderr": self.child}

    def read_until(self, text: bytes, timeout: float = WAIT_S) -> bool:
        end = time.monotonic() + timeout
        while text not in self.output and time.monotonic() < end:
            ready, _, _ = select.select([self.master], [], [], 0.2)
            if ready:
                try:
                    data = os.read(self.master, 4096)
                except OSError:
                    break
                if not data:
                    break
                self.output += data
        return text in self.output

    def finish(self, timeout: float = WAIT_S) -> int:
        try:
            self.read_until(b"\0", timeout=0.5)
            return self.process.wait(timeout=timeout)
        finally:
            if self.process.poll() is None:
                self.process.kill()
                self.process.wait()
            os.close(self.master)


def build_py(*args: str) -> list:
    return [sys.executable, str(ROOT / "build.py"), *args]


class InteractiveTests(unittest.TestCase):
    def test_a_failure_waits_for_enter_then_exits_with_its_code(self) -> None:
        term = Terminal(build_py("flightforge", "no_flightforge"), clean_env(GS26_FLIGHTFORGE="required"))
        self.assertTrue(term.read_until(PROMPT), term.output.decode(errors="replace"))
        self.assertIn(b"exit code 1", term.output)
        time.sleep(0.5)
        self.assertIsNone(term.process.poll(), "it waits for Enter")
        os.write(term.master, b"\n")
        self.assertEqual(term.finish(), 1)

    def test_a_clean_success_exits_at_once(self) -> None:
        term = Terminal(build_py("flightforge", "no_flightforge"), clean_env())
        self.assertEqual(term.finish(), 0)
        self.assertNotIn(PROMPT, term.output)
        self.assertIn(b"FlightForge: nothing to do", term.output)

    def test_yes_and_ci_never_wait(self) -> None:
        for args, env in ((("--yes",), {}), (("--non-interactive",), {}), ((), {"CI": "true"}),
                          ((), {build_end.NO_WAIT_ENV: "1"})):
            with self.subTest(args=args, env=env):
                term = Terminal(build_py("flightforge", "no_flightforge", *args),
                                clean_env(GS26_FLIGHTFORGE="required", **env))
                self.assertEqual(term.finish(), 1)
                self.assertNotIn(PROMPT, term.output)
                self.assertIn(b"is required", term.output, "the same summary")

    def test_an_argument_error_does_not_wait(self) -> None:
        term = Terminal(build_py("no_such_argument"), clean_env())
        self.assertNotEqual(term.finish(), 0)
        self.assertNotIn(PROMPT, term.output)


class NoTerminalTests(unittest.TestCase):
    def test_without_a_terminal_it_prints_the_summary_and_exits_at_once(self) -> None:
        started = time.monotonic()
        done = subprocess.run(build_py("flightforge", "no_flightforge"), cwd=ROOT, stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, env=clean_env(GS26_FLIGHTFORGE="required"),
                              timeout=WAIT_S)
        self.assertEqual(done.returncode, 1)
        self.assertIn("is required", done.stderr)
        self.assertNotIn("press Enter", done.stdout + done.stderr)
        self.assertLess(time.monotonic() - started, WAIT_S)


class ReasonTests(unittest.TestCase):
    def setUp(self) -> None:
        self.saved = dict(build_end._state, notes=list(build_end._state["notes"]))
        build_end._state.update(started=False, notes=[], no_wait=False)

    def tearDown(self) -> None:
        build_end._state.clear()
        build_end._state.update(self.saved)

    def test_what_is_worth_waiting_for(self) -> None:
        self.assertIsNone(build_end.reason(2), "no build began: an argument error")
        build_end.started()
        self.assertIsNone(build_end.reason(0))
        self.assertIn("exit code 3", build_end.reason(3))
        build_end.note("RESTART STILL NEEDED")
        build_end.note("FlightForge NOT installed")
        build_end.note("RESTART STILL NEEDED")
        self.assertEqual(build_end.reason(0), "The build finished with something to read: "
                                              "RESTART STILL NEEDED; FlightForge NOT installed")

    def test_finish_returns_the_code_and_asks_only_a_person(self) -> None:
        build_end.started()
        asked = []
        self.assertEqual(build_end.finish(4, read=asked.append), 4)
        self.assertEqual(asked, [], "a test's stdin is no terminal")
        self.assertEqual(build_end.take_arguments(["docker", "--YES", "pi_build"]), ["docker", "pi_build"])
        self.assertFalse(build_end.interactive())

    def test_flightforge_not_installed_is_a_note_and_an_asked_for_skip_is_not(self) -> None:
        import io
        from contextlib import redirect_stdout
        sys.path.insert(0, str(ROOT))
        import build
        ff = build._flightforge_install()
        env = clean_env()
        for outcome, noted in ((ff.Outcome(ff.SKIPPED, "skipped: no_flightforge given"), []),
                               (ff.Outcome(ff.FAILED, "not installed: no key"), ["FlightForge NOT installed"])):
            build_end._state["notes"] = []
            with unittest.mock.patch.dict(os.environ, env, clear=True), redirect_stdout(io.StringIO()):
                with build._flightforge_report({"outcome": outcome}):
                    pass
            self.assertEqual(build_end.notes(), noted)


if __name__ == "__main__":
    unittest.main()
