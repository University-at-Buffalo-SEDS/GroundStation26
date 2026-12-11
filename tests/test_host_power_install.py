"""deploy/host-power/install.sh finds the GroundStation directory by itself.

The script is run as a normal user here, so it stops at its root check after
printing the directory it chose; nothing is installed.
"""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
SCRIPT = REPO / "deploy" / "host-power" / "install.sh"


def run(args, systemctl_dir):
    env = dict(os.environ)
    env["PATH"] = f"{systemctl_dir}:{env.get('PATH', '/usr/bin:/bin')}"
    return subprocess.run(
        ["/bin/sh", str(SCRIPT), *args],
        capture_output=True,
        text=True,
        env=env,
        cwd="/",
    )


def fake_systemctl(tmp: Path, working_dir: str) -> Path:
    bin_dir = tmp / "bin"
    bin_dir.mkdir()
    exe = bin_dir / "systemctl"
    exe.write_text(
        "#!/bin/sh\n"
        'if [ "$1" = show ]; then printf "%s\\n" "' + working_dir + '"; fi\n'
    )
    exe.chmod(0o755)
    return bin_dir


@unittest.skipIf(os.geteuid() == 0, "the script would install as root")
class HostPowerInstallPath(unittest.TestCase):
    def test_docs_and_header_show_no_placeholder(self):
        for path in (SCRIPT, REPO / "docs" / "backend" / "host-power.md"):
            text = path.read_text()
            self.assertNotIn("/path/to", text, path)
            self.assertIn("sudo deploy/host-power/install.sh\n", text, path)

    def test_uses_the_service_working_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            gs = Path(tmp) / "GroundStation26"
            gs.mkdir()
            out = run([], fake_systemctl(Path(tmp), str(gs)))
            self.assertIn(f"GroundStation directory: {gs.resolve()}", out.stdout)
            self.assertIn("WorkingDirectory of seds-ground-station.service", out.stdout)
            self.assertIn("run as root", out.stderr)

    def test_strips_systemd_modifiers(self):
        with tempfile.TemporaryDirectory() as tmp:
            gs = Path(tmp) / "gs"
            gs.mkdir()
            out = run([], fake_systemctl(Path(tmp), f"-{gs}"))
            self.assertIn(f"GroundStation directory: {gs.resolve()}", out.stdout)

    def test_falls_back_to_this_checkout(self):
        with tempfile.TemporaryDirectory() as tmp:
            # unknown unit: systemctl reports an empty WorkingDirectory
            out = run([], fake_systemctl(Path(tmp), ""))
            self.assertIn(f"GroundStation directory: {REPO}", out.stdout)
            self.assertIn("the checkout this script is in", out.stdout)

    def test_missing_argument_directory_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = run(["/path/to/GroundStation26"], fake_systemctl(Path(tmp), ""))
            self.assertEqual(out.returncode, 2)
            self.assertIn("does not exist", out.stderr)
            self.assertNotIn("cd:", out.stderr)

    def test_existing_argument_directory_is_used(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = run([tmp], fake_systemctl(Path(tmp), ""))
            self.assertIn(f"GroundStation directory: {Path(tmp).resolve()}", out.stdout)
            self.assertIn("given on the command line", out.stdout)


if __name__ == "__main__":
    unittest.main()
