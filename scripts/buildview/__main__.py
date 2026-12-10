"""Entry point of the view's helper processes; see session.py."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

if __name__ == "__main__":
    if sys.argv[1] == "keeper":
        from buildview import keeper
        keeper.main(sys.argv[2], int(sys.argv[3]), sys.argv[4] == "screen", sys.argv[5:])
    else:
        from buildview import display
        display.main(sys.argv[1], sys.argv[2], int(sys.argv[3]))
