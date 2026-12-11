"""No operating system metadata, editor leftovers or build output is tracked by git."""
import re
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
UNWANTED = re.compile(
    r"(^|/)("
    r"\.DS_Store|\._[^/]+|\.AppleDouble|\.LSOverride|Thumbs\.db|ehthumbs\.db|desktop\.ini|\.directory"
    r"|[^/]+\.(swp|swo|iml|pyc|pyo|pyd)|[^/]+~"
    r"|(\.idea|\.Spotlight-V100|\.Trashes|\.fseventsd|__pycache__|\.pytest_cache|\.ruff_cache|\.mypy_cache"
    r"|\.venv|\.gradle|DerivedData|node_modules)/.+"
    r"|target/([^/]+/)?(debug|release)/.+"
    r")$|^(target|dist|build|artifacts|frontend/dist|frontend/target)/",
    re.IGNORECASE,
)


def unwanted(paths):
    return [path for path in paths if UNWANTED.search(path)]


def git(*arguments):
    done = subprocess.run(["git", "-C", str(ROOT), *arguments], capture_output=True, check=True)
    return [path for path in done.stdout.decode("utf-8", "surrogateescape").split("\0") if path]


class TrackedFilesTest(unittest.TestCase):
    def test_pattern(self):
        bad = ["a/.DS_Store", "._x", "a/Desktop.ini", "a/__pycache__/b.pyc", "x/target/debug/app", "target/x",
               "x/target/aarch64-unknown-linux-gnu/release/app", "dist/index.html", "a/b.swp", "notes.md~"]
        good = ["USBX/Target/ux_stm32_config.h", "docs/build.md", "src/build/mod.rs", "src/target.rs", "a/distance.rs",
                "station_ui/vendor/map.js", "tests/fixtures/run.log"]
        self.assertEqual(unwanted(bad), bad)
        self.assertEqual(unwanted(good), [])

    def test_nothing_unwanted_is_tracked(self):
        if not (ROOT / ".git").exists():
            self.skipTest("not a git checkout")
        tracked = git("ls-files", "-z")
        self.assertTrue(tracked)
        self.assertEqual(unwanted(tracked), [], "remove with `git rm --cached` and add a rule to .gitignore")


if __name__ == "__main__":
    unittest.main()
