"""A build host for tests: `ssh` runs its command in a temporary home folder here.

rsync is the real one and reaches the "host" through this ssh. No network, SSH
server, key or Docker is used; `docker` is a stand-in too.
"""
import os
import sys
from pathlib import Path

SSH = r'''#!%(python)s -S
import os, subprocess, sys
args, words = sys.argv[1:], []
while args:
    arg = args.pop(0)
    if not words and arg in ("-o", "-O", "-l", "-p"):
        value = args.pop(0)
        if arg == "-O":
            sys.exit(0)  # the shared connection is up
    elif not words and arg == "-G":
        sys.exit(1)
    else:
        words.append(arg)
home = %(home)r
with open(home + "/../ssh.log", "a") as log:
    log.write(" ".join(words) + "\n")
if os.path.exists(home + "/../link-down"):
    sys.stderr.write("ssh: connect to host: No route to host\n")
    sys.exit(255)
keep = {k: os.environ[k] for k in ("PATH", "LANG", "STAND_IN") if k in os.environ}
os.chdir(home)
os.execvpe("bash", ["bash", "-c", " ".join(words[1:])], {**keep, "HOME": home})
'''


class StandIn:
    def __init__(self, root: Path):
        self.root = root.resolve()
        self.home = self.root / "host-home"
        self.bin = self.root / "bin"
        self.home.mkdir()
        self.bin.mkdir()
        self.tool("ssh", SSH % {"python": sys.executable, "home": str(self.home)})

    def tool(self, name: str, text: str) -> None:
        path = self.bin / name
        path.write_text(text)
        path.chmod(0o755)

    def env(self) -> dict[str, str]:
        return {"PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}"}

    def commands(self) -> str:
        log = self.root / "ssh.log"
        return log.read_text() if log.exists() else ""
