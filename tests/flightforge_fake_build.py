"""Stand-ins for FlightForge's build and program, for the station's FlightForge tests.

Synthetic only: invented crates, sizes and versions; no FlightForge source, motor or CEA table.
"""
import json
import os
import stat
from pathlib import Path

COMMIT = "0123456789ab" + "d" * 28
SOURCES_BYTES = 3_100_000
PROGRAM_BYTES = 9_400_000
CRATES = ["serde@1.0.0", "libm@0.2.0", "rusqlite@0.30.0", "flightforge-core@0.1.0", "flightforge@0.1.0"]

# A FlightForge remote_build.py as far as the station reads it: its Dockerfile (for the image name)
# and its progress lines (FFSTEP), or without them (an older FlightForge).
REMOTE_BUILD = '''
TARGET = "aarch64-unknown-linux-gnu"
RUST_VERSION = "1.2.3"
# FFSTEP lines with FLIGHTFORGE_PROGRESS=1
DOCKERFILE = f"""FROM example:1
RUN install a \\\\
 && install b {RUST_VERSION} --target {TARGET}
"""

def command_for(dockerfile):
    image = "flightforge-builder:" + hashlib.sha256(dockerfile.encode()).hexdigest()[:16]
'''


def marker(event: dict) -> str:
    return "FFSTEP " + json.dumps(event, separators=(",", ":"))


def artifact(crate: str) -> str:
    name, version = crate.split("@")
    message = {"reason": "compiler-artifact", "package_id": f"path+file:///src/crates/{name}#{version}",
               "target": {"kind": ["bin" if name == "flightforge" else "lib"]}, "fresh": False}
    if name == "flightforge":
        message["executable"] = "/out/target/aarch64-unknown-linux-gnu/release/flightforge"
    return json.dumps(message)


def remote_output(prepare: bool = False, fail: str = "") -> list[str]:
    """What FlightForge's build.py --remote prints with FLIGHTFORGE_PROGRESS=1."""
    lines = [f"Sending private source code to user@host ({SOURCES_BYTES / 1e6:.1f} MB; no CEA tables, motors or print files)",
             marker({"step": "sync", "total": SOURCES_BYTES}),
             marker({"copy": {"done": SOURCES_BYTES // 2, "total": SOURCES_BYTES}}),
             marker({"copy": {"done": SOURCES_BYTES, "total": SOURCES_BYTES, "ended": True}})]
    if prepare:
        lines += ["Preparing the compiler on the remote computer. This is needed once, and takes some minutes.",
                  marker({"step": "toolchain", "note": "preparing compiler (once)"}), "#5 [2/3] RUN apt-get update"]
        if fail == "toolchain":
            return lines + ["#5 ERROR: failed", "error on the remote computer: the compiler could not be prepared"]
    lines += [marker({"step": "compile"}), json.dumps({"reason": "packages", "names": " ".join(CRATES)})]
    for crate in CRATES:
        name, version = crate.split("@")
        lines.append(f"   Compiling {name} v{version}")
        if fail == "compile" and name == "flightforge-core":
            return lines + ["error[E0308]: mismatched types", "error on the remote computer: the build failed: "
                            "see the first error above"]
        lines.append(artifact(crate))
    lines += [json.dumps({"reason": "build-finished", "success": True}),
              marker({"step": "copy", "total": PROGRAM_BYTES}),
              marker({"copy": {"done": PROGRAM_BYTES, "total": PROGRAM_BYTES, "ended": True}})]
    return lines


def program_script(commit: str = COMMIT, version: str = "1.4.0", api: int = 1) -> str:
    """A stand-in program that names its commit and answers the station's describe."""
    answer = json.dumps({"api": "flightforge.station", "version": api, "minor": 1, "ok": True, "op": "describe",
                         "program": {"name": "flightforge", "version": version}, "motors": [], "problem": None})
    return f"#!/bin/sh\n# FLIGHTFORGE-COMMIT {commit[:12]}\ncat >/dev/null\nprintf '%s\\n' '{answer}'\n"


def fake_checkout(root: Path, output: list[str], markers: bool = True, code: int = 0) -> Path:
    """A FlightForge checkout whose build.py prints `output` and, unless `code`, makes the program."""
    checkout = root / "worktree"
    (checkout / "scripts").mkdir(parents=True, exist_ok=True)
    text = REMOTE_BUILD if markers else REMOTE_BUILD.replace("# FFSTEP lines with FLIGHTFORGE_PROGRESS=1\n", "")
    (checkout / "scripts/remote_build.py").write_text(text)
    # An invented motor naming an invented CEA table (placeholder bytes).
    (checkout / "motors/DemoMotor").mkdir(parents=True, exist_ok=True)
    (checkout / "motors/DemoMotor/motor.json").write_text(json.dumps({"options": {"surface": "demo_table.npz"}}))
    (checkout / "data/cea").mkdir(parents=True, exist_ok=True)
    (checkout / "data/cea/demo_table.npz").write_bytes(bytes(120_000))
    # A crate's message a little after the last one: the view counts at most five times a second.
    lines = "".join(f"print({line!r}, flush=True)\n" + ("time.sleep(0.25)\n" if "compiler-artifact" in line else "")
                    for line in output)
    (checkout / "build.py").write_text(
        "import os, sys, time\nfrom pathlib import Path\n" + lines +
        f"if {code}:\n    sys.exit({code})\n"
        "folder = Path(os.environ['CARGO_TARGET_DIR'])\n"
        "for p in (folder / 'release', folder / 'aarch64-unknown-linux-gnu/release'):\n"
        "    p.mkdir(parents=True, exist_ok=True)\n"
        f"    (p / 'flightforge').write_text({program_script()!r})\n"
        "    (p / 'flightforge').chmod(0o755)\n")
    return checkout


def fake_ssh(folder: Path, answer: str) -> dict:
    """An `ssh` first on PATH that logs its arguments and prints `answer`."""
    folder.mkdir(parents=True, exist_ok=True)
    ssh = folder / "ssh"
    ssh.write_text(f'#!/bin/sh\nprintf "%s\\n" "$@" > "{folder}/ssh.args"\necho "{answer}"\n')
    ssh.chmod(ssh.stat().st_mode | stat.S_IEXEC)
    return {**os.environ, "PATH": f"{folder}{os.pathsep}{os.environ.get('PATH', '')}"}
