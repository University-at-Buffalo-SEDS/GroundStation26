"""What `build.py --help` prints; build.py fills in the names in braces."""

USAGE = """\
Usage:
  ./build.py                         # local: build frontend+backend (parallel)
  ./build.py pi_build                # local: backend w/ raspberry_pi feature
  ./build.py no_pi                   # local: backend w/o raspberry_pi feature
  ./build.py testing|hitl-mode|test-fire-mode  # accepted; same binary (modes are chosen at run time)
  ./build.py debug                   # local: build frontend+backend in debug mode
  ./build.py max_size                # web wasm: add wasm-opt --converge (slower, smaller)
  ./build.py --frontend-dev          # build frontend from dev instead of stable main
  ./build.py --plain                 # plain lines instead of the live progress view (as without a terminal)
  ./build.py plain                   # docker only: pass --progress plain
  ./build.py log=build.log           # tee command output into a log file
  ./build.py --yes|--non-interactive [...]  # never wait for Enter at the end (also CI=1 or no terminal)
                                     # after a failure, FlightForge NOT installed or RESTART STILL NEEDED the
                                     # summary otherwise stays until Enter; the exit code is unchanged
  ./build.py --remote HOST [...]     # compile backend and web UI on HOST (user:password@host, user@host or host)
  ./build.py [--remote HOST] sim-bundle  # firmware-simulation bundle (docs/firmware-sim.md); add --sim to a build to include it
                                     # in an Ubuntu 24.04 container, then copy the results back (needs ssh, rsync, docker)
  ./build.py docker [pi_build|no_pi] [testing]
  ./build.py rrls                   # headless recovery backend + web UI, no local launch GPIO
  ./build.py --backend-only          # local: build backend only (backend_only also accepted)
  ./build.py video_transcoder [debug] # separate native video helper only (Linux/macOS/Windows)
  ./build.py frontend_web            # local: build frontend web only
  ./build.py web                     # alias for frontend_web
  ./backend/build.py ...             # backend-only entry point

FlightForge (private, optional; docs/motor-provider.md "Installing FlightForge"):
  beside the station builds (default, --backend-only, docker), fetch FlightForge's newest v1.x.y
  release tag (the major the station supports; never a branch) over SSH, build it for the station at
  lower priority (nice 10, ionice idle, half the cores; --remote HOST builds it there too) and, after
  the station's install, install it with its motors and CEA tables into data/flightforge; without
  access or a release it says why, keeps an installed FlightForge, and the build goes on
  ./build.py flightforge [--remote HOST] [pi_build]  # only this step
  ./build.py no_flightforge [...]    # skip it (or GS26_FLIGHTFORGE=off)
  ./build.py flightforge_ref=REF [...]  # test a tag, commit or branch instead (or GS26_FLIGHTFORGE_REF)
  GS26_FLIGHTFORGE=required ./build.py [...]  # exit 1 when FlightForge is not installed
  not installed: a block at the end says why and how to fix it; data/flightforge/INSTALL_STATUS.json

Frontend checkout:
  default checkout path is {checkout_env} or {checkout}
  the checkout is cloned only when absent and otherwise updated with `git pull --ff-only`
  local changes in the external checkout abort the update instead of being modified
  frontend source defaults to '{stable}'; --frontend-dev selects '{dev}'
"""
