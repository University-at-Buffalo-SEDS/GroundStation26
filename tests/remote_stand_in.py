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
        print("proxyjump stand-in")  # so that no port is tried
        sys.exit(0)
    else:
        words.append(arg)
home = %(home)r
root = os.path.dirname(home)
command = " ".join(words[1:])
with open(root + "/ssh.log", "a") as log:
    log.write(" ".join(words) + "\n")
refused = root + "/refuse"
if os.path.exists(refused) and open(refused).read() in command:
    sys.stderr.write("stand-in host: refused\n")
    sys.exit(1)
keep = {k: os.environ[k] for k in ("PATH", "LANG") if k in os.environ}
def down():
    if os.path.exists(root + "/link-down"):
        sys.stderr.write("ssh: connection to host lost\n")
        os._exit(255)
down()
child = subprocess.Popen(["bash", "-c", command], cwd=home, env={**keep, "HOME": home})
while True:
    try:
        sys.exit(child.wait(timeout=0.1))
    except subprocess.TimeoutExpired:
        down()
'''


class StandIn:
    """Files in `root` change how the host behaves: `refuse` holds a piece of
    the commands that fail, `link-down` cuts every connection."""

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
