"""Keep source files small enough to browse: no own .rs/.py/.js file over 1500 lines.

Split a file that grows past the limit into focused modules. The allowlist is
for files that cannot be split without changing behaviour or a contract; each
entry says why.
"""
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
LIMIT = 1500
EXTENSIONS = {".rs", ".py", ".js"}

ALLOWED = {
    # Build/run scripts stay single files so the whole flow reads top to bottom.
    "build.py": "build script",
    # One `main` function of about 2200 lines: splitting it would change code, not move it.
    "backend/src/main.rs": "single long main()",
    # The UI's offline review keeps an exact copy of this file up to its
    # "committed model files" marker (scripts/check_review_port.py in the UI repo).
    "backend/src/apogee_planner/hybrid.rs": "copied verbatim by the UI review port",
    # Map downloader files under active rework on dev (Nov 2026); split them
    # once that work lands rather than conflicting with it.
    "map_downloader/src/main.rs": "pending split after map downloader rework",
    "map_downloader/src/buildings.rs": "pending split after map downloader rework",
}

# Third-party or generated trees that are not maintained here.
EXCLUDED_PREFIXES = ("vendor/", "target/", "test-data/")


def tracked_sources():
    try:
        out = subprocess.run(
            ["git", "ls-files", "-z"], cwd=ROOT, capture_output=True, check=True
        ).stdout.decode()
        paths = [p for p in out.split("\0") if p]
    except (OSError, subprocess.CalledProcessError):
        paths = [str(p.relative_to(ROOT)) for p in ROOT.rglob("*") if p.is_file()]
    for rel in paths:
        if Path(rel).suffix in EXTENSIONS and not rel.startswith(EXCLUDED_PREFIXES):
            yield rel


class SourceFileSize(unittest.TestCase):
    def test_no_source_file_exceeds_the_limit(self):
        too_long = []
        for rel in tracked_sources():
            path = ROOT / rel
            if rel in ALLOWED or not path.is_file():
                continue
            with path.open(encoding="utf-8", errors="replace") as handle:
                lines = sum(1 for _ in handle)
            if lines > LIMIT:
                too_long.append(f"{rel}: {lines} lines")
        self.assertEqual(too_long, [], f"split these files below {LIMIT} lines")

    def test_allowlist_entries_still_exist(self):
        missing = [rel for rel in ALLOWED if not (ROOT / rel).is_file()]
        self.assertEqual(missing, [], "remove allowlist entries for deleted files")


if __name__ == "__main__":
    unittest.main()
