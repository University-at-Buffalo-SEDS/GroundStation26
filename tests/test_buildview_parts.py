"""The parts of the progress view: events, cargo, dx and rsync output, layout, earlier times."""
import io
import json
import os
import sys
import tempfile
import threading
import time
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from buildview import display, events, layout, model, session, tools  # noqa: E402
import remote_build  # noqa: E402
import station_view  # noqa: E402


class Run:
    """A model fed by hand, with its own clock."""

    def __init__(self, folder: str = "/nowhere", earlier=None, host: str = "10.210.155.79"):
        builds = [("frontend", "Frontend", station_view.frontend_steps(host, False)),
                  ("backend", "Backend", station_view.backend_steps(host))]
        self.plan = {"title": "Station build", "t": 0.0, "folder": folder, "closing": {"backend": "Restart."},
                     "builds": [{"name": name, "title": title, "steps": [vars(s) for s in steps],
                                 "earlier": (earlier or {}).get(name)} for name, title, steps in builds]}
        self.model = model.Model(self.plan)
        self.now = 0.0

    def at(self, now: float, event: str, build: str = "backend", **fields) -> "Run":
        self.now = now
        self.model.apply({"t": now, "event": event, "build": build, **fields})
        return self

    def text(self, now: float, width: int = 80, height: int = 24, **options) -> str:
        screen = layout.Screen(self.model, options.get("unicode", True))
        screen.verbose = options.get("verbose", False)
        screen.confirm = options.get("confirm", False)
        screen.tails = {"backend": ["x" * 300] * 50}
        lines = screen.render(now, width, height)
        assert len(lines) == height
        assert all(sum(map(layout.char_width, layout.text_of(line))) <= width for line in lines)
        return "\n".join(map(layout.text_of, lines))


class SecretTests(unittest.TestCase):
    def redact(self, login: str, text: str) -> str:
        return events.redactor({events.SECRETS_ENV: "LOGIN@,TOKEN", "LOGIN": login, "TOKEN": "t0ken"})(text)

    def test_the_password_of_a_login_is_hidden_and_the_host_is_not(self) -> None:
        self.assertEqual(self.redact("rylan:s3cr:et@pi", "rylan@pi s3cr:et t0ken"), "rylan@pi *** ***")
        self.assertEqual(self.redact("rylan:p@ss@pi", "p@ss"), "***")
        self.assertEqual(self.redact("rylan@pi", "rylan@pi"), "rylan@pi")
        self.assertEqual(self.redact("pi", "a pi"), "a pi")

    def test_a_short_password_is_hidden_as_a_word_only(self) -> None:
        self.assertEqual(self.redact("u:pi@h", "pi in a pipeline: u:pi@h"), "*** in a pipeline: u:***@h")

    def test_credentials_in_urls_and_headers(self) -> None:
        self.assertEqual(self.redact("h", "https://me:abc@example.invalid/x"), "https://me:***@example.invalid/x")
        self.assertEqual(self.redact("h", "Authorization: Bearer abc"), "Authorization: Bearer ***")

    def test_password_parsing_agrees_with_the_remote_build(self) -> None:
        for spec in ("rylan:s3cr:et@10.0.0.5", "rylan@jupiter", "jupiter", "rylan:@jupiter", "a:b@c@host", "a@b:c@host"):
            with self.subTest(spec):
                self.assertEqual(events.login_password(spec), remote_build.Remote(spec).password or "")


class EventSource(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.folder = Path(temporary.name)
        (self.folder / events.FILE).touch()
        environment = patch.dict(os.environ, {events.DIR_ENV: temporary.name, events.BUILD_ENV: "backend"})
        environment.start()
        self.addCleanup(environment.stop)

    def sent(self) -> list[dict]:
        return model.parse_events((self.folder / events.FILE).read_text().splitlines())


class CargoTests(EventSource):
    def test_package_ids_of_every_form(self) -> None:
        for given, wanted in {
            "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.229": "serde@1.0.229",
            "path+file:///a/backend#groundstation_backend@0.1.0": "groundstation_backend@0.1.0",
            "path+file:///a/flight_predictor#0.1.0": "flight_predictor@0.1.0",
            "git+https://example.invalid/x/SEDSnet.git?branch=main#9.0.0": "SEDSnet@9.0.0",
            "serde 1.0.2 (registry+https://github.com/rust-lang/crates.io-index)": "serde@1.0.2",
        }.items():
            with self.subTest(given):
                self.assertEqual(tools._crate(given), wanted)

    def artifact(self, progress, name: str, kind: str = "lib", **fields) -> None:
        progress.stdout(json.dumps({"reason": "compiler-artifact", "package_id": f"path+file:///x#{name}@1.0.0",
                                    "target": {"kind": [kind]}, "fresh": False, **fields}))

    def test_counts_packages_and_names_the_last_one(self) -> None:
        progress = tools.CargoProgress("app", show=lambda line: None)
        progress.stdout('{"reason": "packages", "names": "a@1.0.0 b@1.0.0 app@1.0.0 "}')
        for name in ("a", "b"):
            self.artifact(progress, name, "custom-build")
        progress.stderr("   Compiling a v1.0.0")
        progress.stderr("   Compiling app v1.0.0 (/x)")
        self.artifact(progress, "a")
        self.artifact(progress, "app")  # its library; the program is still to come
        self.artifact(progress, "b")
        last = self.sent()[-1]
        self.assertEqual((last["done"], last["total"], last["crate"], last["last"]), (2, 3, "app", True))
        self.artifact(progress, "app", "bin", executable="/x/app")
        progress.stdout('{"reason": "build-finished", "success": true}')
        last = self.sent()[-1]
        self.assertEqual((last["done"], last["total"], last["last"]), (3, 3, False))

    def test_a_list_that_lacks_a_built_crate_is_no_total(self) -> None:
        progress = tools.CargoProgress(show=lambda line: None)
        progress.expect("a@1.0.0")
        self.artifact(progress, "b")
        time.sleep(tools.INTERVAL_S * 1.5)  # the last state is sent late, not dropped
        self.assertNotIn("total", self.sent()[-1])
        self.assertEqual(self.sent()[-1]["done"], 1)

    def test_a_slow_reader_never_sends_an_older_state_last(self) -> None:
        progress = tools.CargoProgress(show=lambda line: None)
        progress.expect("a@1.0.0 b@1.0.0")
        self.artifact(progress, "a")
        send, held, go = progress._out.send, threading.Event(), threading.Event()

        def slow(*args, **fields) -> None:
            if threading.current_thread() is reader:
                held.set()
                go.wait(5)
            send(*args, **fields)

        progress._out.send = slow
        reader = threading.Thread(target=progress.stderr, args=("   Compiling b v1.0.0",))
        reader.start()
        self.assertTrue(held.wait(5))  # it has read "1 done" and not sent it yet

        def finish() -> None:
            self.artifact(progress, "b")
            progress.stdout('{"reason": "build-finished", "success": true}')

        other = threading.Thread(target=finish)
        other.start()
        other.join(0.2)
        go.set()
        reader.join()
        other.join()
        self.assertEqual(self.sent()[-1]["done"], 2)

    def test_other_output_is_shown(self) -> None:
        shown = []
        progress = tools.CargoProgress(show=shown.append)
        for line in ("hello", "[1]", '{"a": 1}'):
            progress.stdout(line)
        self.assertEqual(shown, ["hello", "[1]", '{"a": 1}'])


class LayoutTests(unittest.TestCase):
    def compiling(self, **options) -> Run:
        run = Run(**options)
        run.at(0, "step", "frontend", step="source").at(3, "step", "frontend", step="compile")
        run.at(5, "crates", "frontend", done=40, about=500, finished="dioxus", compiled=40, warnings=0)
        run.at(0, "step", step="sync").at(10, "step", step="compile").at(10, "beat", host="10.210.155.79", load="9.1")
        return run.at(60, "crates", done=267, total=268, crate="groundstation_backend", since=55.0, last=True,
                      compiled=2, warnings=3)

    def test_every_size_fits_and_keeps_the_running_step(self) -> None:
        for width in range(10, 130, 7):
            for height in range(2, 60, 5):
                for options in ({}, {"verbose": True}, {"confirm": True}, {"unicode": False}):
                    self.compiling().text(61, width, height, **options)
        self.assertIn("Compile", self.compiling().text(61, 40, 12))
        self.compiling().text(61, 80, 24, unicode=False).encode("ascii")

    def test_a_slow_step_and_a_dead_link_look_different(self) -> None:
        run = self.compiling(earlier={"backend": {"crates": {"groundstation_backend": 390}, "steps": {}}})
        run.at(305, "beat", host="10.210.155.79", load="9.1")
        slow = run.text(307)
        self.assertIn("267/268 crates, compiling groundstation_backend, 4:12 (last time 6:30)", slow)
        self.assertIn("✓ Remote build machine answers, load 9.1", slow)
        dead = run.text(330)
        self.assertIn("! No answer from the remote build machine for 0:25. The connection may be lost", dead)
        self.assertRegex(dead, "  ! Compile")
        self.assertRegex(run.text(330.2), "  ! Compile", "nothing moves")
        self.assertNotEqual(run.text(307), run.text(307.2), "something moves")
        run.at(331, "beat", host="10.210.155.79", load="9.1")
        self.assertIn("answers", run.text(332))

    def test_estimates_are_marked_and_never_invented(self) -> None:
        self.assertNotIn("left", self.compiling().text(61))
        steps = {"toolchain": 1, "source": 1, "sync": 4, "compile": 400, "copy": 5, "install": 0}
        run = self.compiling(earlier={"backend": {"steps": steps, "crates": {}}})
        self.assertIn("Backend   about 6 min left (estimate), 3 warnings", run.text(61))
        self.assertNotIn("left", run.text(500), "longer than last time: nothing to go by")
        self.assertNotIn("%", run.text(61))

    def test_copies(self) -> None:
        run = Run().at(0, "step", step="copy").at(0, "copy", done=0, total=60_000_000)
        run.at(5, "copy", done=30_000_000, total=60_000_000)
        self.assertRegex(run.text(5), r"█{10}░{10} 50%  30\.0 MB of 60\.0 MB  6\.0 MB/s  0:05 left")
        self.assertIn("no data for 0:20", run.text(25))
        run = Run().at(0, "step", step="copy").at(5, "copy", done=3_000_000)
        self.assertNotIn("%", run.text(6))

    def test_plain_status_line(self) -> None:
        self.assertEqual(layout.status_line(self.compiling().model.builds["backend"], 62),
                         "[backend] Compile (remote): running for 0:52, 267/268 crates, compiling "
                         "groundstation_backend, 0:07, No answer from the remote build machine for 0:52. "
                         "The connection may be lost")

    def test_errors_are_found_in_a_log(self) -> None:
        log = ["Compiling a"] * 400 + ["error[E1]: bad", "  --> x.rs", "error: could not compile", "Process P-2:",
                                       "Traceback (most recent call last):", "  File", "CalledProcessError: 101"]
        self.assertEqual(model.relevant(log), log[400:403])
        self.assertEqual(model.relevant(log[403:]), ["CalledProcessError: 101"])
        self.assertEqual(len(model.relevant(["fine"] * 100)), 12)


class HistoryTests(unittest.TestCase):
    def test_times_are_kept_per_host_and_only_of_finished_builds(self) -> None:
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "times.json"
            run = LayoutTests().compiling()
            run.at(400, "crates", done=268, total=268, compiled=3, last=False, warnings=0)
            run.at(400, "step", step="copy").at(405, "build_end", code=0)
            run.at(405, "build_end", "frontend", code=1)
            model.remember(path, {"frontend": "h/frontend", "backend": "h/backend"}, run.model)
            saved = model.earlier(path, "h/backend")
            self.assertEqual(saved["steps"]["compile"], 390)
            self.assertEqual(saved["crates"], {"groundstation_backend": 345.0})
            self.assertEqual(model.earlier(path, "h/frontend"), {})
            self.assertEqual(model.earlier(path, "other/backend"), {})
            path.write_text("broken")
            self.assertEqual(model.earlier(path, "h/backend"), {})


class PlainDisplayTests(EventSource):
    def test_heartbeat_and_silence_lines(self) -> None:
        run = Run(str(self.folder))
        (self.folder / model.PLAN).write_text(json.dumps({**run.plan, "t": time.monotonic()}))
        events.step("compile")
        events.emit("beat", host="pi", load="1")
        polls = 0

        def sleep(_: float) -> None:
            nonlocal polls
            polls += 1
            time.sleep_(0.02)
            if polls == 15:
                events.emit("end", code=0)

        out = io.StringIO()
        time.sleep_ = time.sleep
        self.addCleanup(lambda: delattr(time, "sleep_"))
        with patch.object(display, "PLAIN_HEARTBEAT_S", 0.1), patch.object(model, "SILENT_S", 0.15), \
                patch.object(display.time, "sleep", sleep), redirect_stdout(out):
            display.run_plain(self.folder)
        self.assertIn("[backend] Compile (remote): running for 0:00, Remote build machine answers, load 1", out.getvalue())
        self.assertIn("[backend] No answer from the remote build machine for", out.getvalue())


class SessionTests(unittest.TestCase):
    def test_without_a_view_nothing_is_reported_or_changed(self) -> None:
        with patch.dict(os.environ):
            os.environ.pop(events.DIR_ENV, None)
            events.step("compile")  # no file, no error
            self.assertNotIn("BatchMode=yes", remote_build.Remote("pi").ssh_options())
            plain = session.Session()
            self.assertIs(plain.task("backend", print), print)

    def test_ssh_never_asks_on_the_screen_of_the_view(self) -> None:
        with patch.dict(os.environ, {events.SCREEN_ENV: "1"}):
            self.assertIn("BatchMode=yes", remote_build.Remote("rylan@pi").ssh_options())
            self.assertNotIn("BatchMode=yes", remote_build.Remote("rylan:pw@pi").ssh_options(), "askpass answers")

    def test_a_cache_that_cannot_be_written_does_not_stop_the_build(self) -> None:
        with tempfile.NamedTemporaryFile() as blocked, patch.object(sys, "stderr", io.StringIO()) as said:
            view = session.open_session("x", [session.Build("a", "A", [])], cache=Path(blocked.name) / "x")
        self.assertIs(type(view), session.Session)
        self.assertIn("without the progress view", said.getvalue())


if __name__ == "__main__":
    unittest.main()
