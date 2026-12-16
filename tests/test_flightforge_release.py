"""FlightForge: the station installs the newest release of the major it supports, never a branch.

Synthetic only: invented tags in local repositories under a temporary folder, stubbed builds and a
fake program; no network, no remote build and no private data.
"""
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.path.insert(0, str(ROOT / "tests"))
import flightforge_install as ff  # noqa: E402
from test_flightforge_install import fake_checkout, write  # noqa: E402

GIT = ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false",
       "-c", "tag.gpgsign=false"]


def git(*args, cwd=None) -> str:
    return subprocess.run([*GIT, *args], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class OrderTests(unittest.TestCase):
    def test_semver_order_not_string_order(self) -> None:
        tags = ["v1.9.0", "v1.10.0", "v1.2.30", "v1.10.0-rc.1", "v2.0.0", "v0.99.0", "1.11.0", "v1.11", "latest"]
        self.assertEqual(ff.newest_release(tags, 1), "v1.10.0")
        self.assertEqual(ff.newest_release(["v1.2.9", "v1.2.10"], 1), "v1.2.10")
        self.assertEqual(ff.newest_release(tags, 2), "v2.0.0")
        self.assertIsNone(ff.newest_release(["v2.0.0", "v0.1.0", "dev"], 1))
        self.assertIsNone(ff.newest_release(["v01.2.3", "v1.02.3"], 1), "no leading zeros")

    def test_pre_releases_are_skipped_unless_asked(self) -> None:
        tags = ["v1.4.0", "v1.5.0-rc.1", "v1.5.0-rc.9", "v1.5.0-rc.10"]
        self.assertEqual(ff.newest_release(tags, 1), "v1.4.0")
        self.assertEqual(ff.newest_release(tags, 1, prerelease=True), "v1.5.0-rc.10")
        self.assertEqual(ff.newest_release([*tags, "v1.5.0"], 1, prerelease=True), "v1.5.0", "a release beats its rcs")
        self.assertIsNone(ff.newest_release(["v1.0.0-beta"], 1))
        # semver: numeric parts before text parts, a longer list after its prefix.
        self.assertEqual(ff.newest_release(["v1.0.0-alpha", "v1.0.0-alpha.1", "v1.0.0-1"], 1, True), "v1.0.0-alpha.1")

    def test_annotated_tags_name_their_commit(self) -> None:
        a, b, c = "a" * 40, "b" * 40, "c" * 40
        listed = f"{a}\trefs/tags/v1.4.0\n{b}\trefs/tags/v1.4.0^{{}}\n{c}\trefs/tags/v1.3.0\nnot a line\n"
        self.assertEqual(ff.parse_tag_list(listed), {"v1.4.0": b, "v1.3.0": c})

    def test_the_supported_major_is_declared_once_by_the_backend(self) -> None:
        source = (ROOT / "backend/src/motor_provider/flightforge.rs").read_text()
        api = int(re.search(r"^pub const API_VERSION: u64 = (\d+);$", source, re.M).group(1))
        self.assertEqual(ff.FLIGHTFORGE_MAJOR, api)
        self.assertEqual(ff.DESCRIBE["version"], api)
        self.assertNotRegex(Path(ff.__file__).read_text(), r"\b[0-9a-f]{40}\b", "no commit pinned in the installer")
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(ff.declared_major(Path(tmp) / "missing.rs"), 0)


class ResolveTests(unittest.TestCase):
    """resolve_release and fetch_any against a local repository with invented tags."""

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.origin = self.tmp / "University-at-Buffalo-SEDS" / "SEDS-FlightForge.git"
        work = self.tmp / "work"
        work.mkdir()
        git("init", "-q", str(work))
        self.commits = {}
        for tag in ["v1.9.0", "v1.10.0", "v1.11.0-rc.1", "v2.0.0"]:
            write(work / "build.py", tag)
            git("add", ".", cwd=work)
            git("commit", "-qm", tag, cwd=work)
            git("tag", "-a", "-m", tag, tag, cwd=work)  # annotated, as a release is
            self.commits[tag] = git("rev-parse", "HEAD", cwd=work)
        write(work / "build.py", "dev")
        git("commit", "-qam", "dev", cwd=work)
        self.commits["dev"] = git("rev-parse", "HEAD", cwd=work)
        git("branch", "dev", cwd=work)
        git("clone", "-q", "--bare", str(work), str(self.origin))
        self.station = self.tmp / "Git" / "GroundStation26"
        self.station.mkdir(parents=True)
        for patcher in (patch.object(ff.Path, "home", return_value=self.tmp / "home"),
                        patch.dict(os.environ, {"XDG_CACHE_HOME": str(self.tmp / "cache"),
                                                "GIT_ALLOW_PROTOCOL": "file"})):
            patcher.start()
            self.addCleanup(patcher.stop)
        for name in (ff.REF_ENV, ff.PRERELEASE_ENV):
            os.environ.pop(name, None)

    def test_the_newest_release_is_fetched_into_the_cache(self) -> None:
        said = []
        ref, tag = ff.resolve_release(self.station, str(self.origin), said.append)
        self.assertEqual((ref, tag), (self.commits["v1.10.0"], "v1.10.0"))
        checkout, commit = ff.fetch_any(self.station, str(self.origin), ref, said.append, f"refs/tags/{tag}")
        self.assertEqual((checkout, commit), (ff.default_cache(), self.commits["v1.10.0"]))
        self.assertEqual((checkout / "build.py").read_text(), "v1.10.0")

    def test_the_newest_release_comes_from_a_local_clone_that_lacks_it(self) -> None:
        clone = self.tmp / "Git" / ff.CLONE_NAME
        git("clone", "-q", "--no-tags", "--single-branch", "--depth", "1", self.origin.as_uri(), str(clone))
        self.assertNotEqual(git("rev-parse", "HEAD", cwd=clone), self.commits["v1.10.0"])
        said = []
        # The private URL is unreachable: the clone's own origin answers.
        ref, tag = ff.resolve_release(self.station, str(self.tmp / "unreachable.git"), said.append)
        self.assertEqual(tag, "v1.10.0")
        checkout, commit = ff.fetch_any(self.station, str(self.tmp / "unreachable.git"), ref, said.append,
                                        f"refs/tags/{tag}")
        self.assertEqual((checkout, commit), (ff.worktree_dir(), self.commits["v1.10.0"]))
        self.assertEqual(git("for-each-ref", "refs/tags", cwd=clone), "", "the clone gets no tag of ours")

    def test_pre_releases_only_when_asked(self) -> None:
        with patch.dict(os.environ, {ff.PRERELEASE_ENV: "1"}):
            self.assertEqual(ff.resolve_release(self.station, str(self.origin), lambda _: None)[1], "v1.11.0-rc.1")

    def test_the_override_is_honoured(self) -> None:
        for ref in ["dev", "v1.9.0", self.commits["v1.9.0"]]:
            with self.subTest(ref=ref), patch.dict(os.environ, {ff.REF_ENV: ref}), \
                    patch.object(ff, "list_release_tags", side_effect=AssertionError("no tag list")):
                said = []
                got, tag = ff.resolve_release(self.station, str(self.origin), said.append)
                self.assertEqual((got, tag), (ref, "v1.9.0" if ref == "v1.9.0" else ""))
                self.assertIn(ff.REF_ENV, said[0])
                _, commit = ff.fetch_any(self.station, str(self.origin), got, said.append)
                self.assertEqual(commit, self.commits["dev" if ref == "dev" else "v1.9.0"])
        with patch.dict(os.environ, {ff.REF_ENV: "--upload-pack=x"}), self.assertRaises(ff.Skip):
            ff.resolve_release(self.station, str(self.origin), lambda _: None)

    def test_a_major_with_no_release_is_one_plain_error(self) -> None:
        with self.assertRaises(ff.Skip) as why:
            ff.resolve_release(self.station, str(self.origin), lambda _: None, major=3)
        self.assertEqual(why.exception.short, "no FlightForge 3 release (no v3.x.y tag)")
        self.assertEqual(why.exception.fix, ff.FIX_NO_RELEASE)
        self.assertIn("No branch is installed instead", str(why.exception))

    def test_tags_that_cannot_be_listed_are_one_plain_error(self) -> None:
        with self.assertRaises(ff.Skip) as why:
            ff.resolve_release(self.station, str(self.tmp / "unreachable.git"), lambda _: None)
        self.assertEqual(why.exception.short, "its release tags could not be fetched (no SSH access?)")
        self.assertEqual(why.exception.fix, ff.FIX_ACCESS)

    def test_a_tag_that_moved_is_refused(self) -> None:
        with self.assertRaises(ff.Skip) as why:
            ff.fetch_any(self.station, str(self.origin), self.commits["v1.9.0"], lambda _: None, "refs/tags/v1.10.0")
        self.assertIn("changed while it was fetched", why.exception.short)


COMMIT = "0123456789abcdef0123456789abcdef01234567"


class RecordAndKeepTests(unittest.TestCase):
    """run(): the release recorded, and an earlier install kept when there is nothing to update to."""

    def run_it(self, root: Path, resolve, built=None) -> ff.Outcome:
        program = write(root / "built/flightforge", f"ELF {COMMIT[:12]}")
        with patch.dict(os.environ, {ff.INSTALL_DIR_ENV: str(root / "data")}), \
                patch.object(ff, "resolve_release", **resolve), \
                patch.object(ff, "fetch_any", return_value=(root / "checkout", COMMIT)), \
                patch.object(ff, "build_program", return_value=built or program), \
                patch.object(ff, "prune_old_cache"):
            for name in (ff.SWITCH_ENV, ff.CHECKOUT_ENV, ff.REF_ENV):
                os.environ.pop(name, None)
            return ff.run(root / "station", remote="buildhost", say=lambda _: None)

    def test_the_tag_and_commit_are_recorded(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_checkout(root)
            outcome = self.run_it(root, {"return_value": (COMMIT, "v1.4.0")})
            self.assertEqual((outcome.state, outcome.tag), (ff.INSTALLED, "v1.4.0"))
            self.assertTrue(outcome.text.startswith("installed v1.4.0 (0123456789ab) · "), outcome.text)
            manifest = json.loads((root / "data" / ff.MANIFEST).read_text())
            self.assertEqual((manifest["tag"], manifest["commit"]), ("v1.4.0", COMMIT))
            status = json.loads((root / "data" / ff.STATUS).read_text())
            self.assertEqual((status["tag"], status["commit"], status["kept"]), ("v1.4.0", COMMIT, None))

    def test_no_release_keeps_the_installed_flightforge_and_says_so(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_checkout(root)
            self.run_it(root, {"return_value": (COMMIT, "v1.4.0")})
            before = (root / "data/flightforge").read_bytes()
            no_release = ff._no_release("the FlightForge repository", 1, False)
            outcome = self.run_it(root, {"side_effect": no_release})
            self.assertEqual(outcome.state, ff.KEPT)
            self.assertFalse(outcome.installed)
            self.assertEqual(outcome.text, "not updated: no FlightForge 1 release (no v1.x.y tag); "
                                           "kept v1.4.0 (0123456789ab)")
            self.assertEqual((root / "data/flightforge").read_bytes(), before, "the program stays")
            block = ff.not_installed_block(outcome)
            self.assertEqual(block.splitlines()[0], "FlightForge NOT updated: no FlightForge 1 release (no v1.x.y tag).")
            self.assertIn("The installed FlightForge v1.4.0 (0123456789ab) stays in use.", block)
            self.assertNotIn("built-in model", block)
            status = json.loads((root / "data" / ff.STATUS).read_text())
            self.assertEqual((status["state"], status["kept"]), (ff.KEPT, "v1.4.0 (0123456789ab)"))

    def test_no_release_and_nothing_installed_is_one_plain_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            outcome = self.run_it(root, {"side_effect": ff._no_release("the FlightForge repository", 1, False)})
            self.assertEqual((outcome.state, outcome.fix), (ff.FAILED, ff.FIX_NO_RELEASE))
            block = ff.not_installed_block(outcome)
            self.assertEqual(block.splitlines()[0], "FlightForge NOT installed: no FlightForge 1 release (no v1.x.y tag).")
            self.assertIn("built-in model", block)


class MajorMismatchTests(unittest.TestCase):
    def test_a_flightforge_of_another_major_is_refused(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            data = Path(tmp)
            for version, refused in [(2, True), (1, False)]:
                answer = json.dumps({"api": "flightforge.station", "version": version, "minor": 4, "ok": True,
                                     "program": {"version": "1.4.0"}})
                write(data / "flightforge", f"#!/bin/sh\n# {COMMIT[:12]}\ncat >/dev/null\necho '{answer}'\n")
                (data / "flightforge").chmod(0o755)
                with self.subTest(version=version), patch.object(ff, "runs_here", return_value=True), \
                        patch.object(ff, "_note"):
                    if refused:
                        with self.assertRaises(ff.Skip) as why:
                            ff.verify(data, COMMIT, "x", lambda _: None)
                        self.assertEqual(why.exception.short, "it speaks station API 2")
                        self.assertIn("this station needs 1", str(why.exception))
                    else:
                        self.assertEqual(ff.verify(data, COMMIT, "x", lambda _: None), " · FlightForge 1.4.0 · API 1.4")


if __name__ == "__main__":
    unittest.main()
