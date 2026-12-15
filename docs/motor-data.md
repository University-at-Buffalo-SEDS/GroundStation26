# The private motor data files

The hybrid motor model (docs/hybrid-motor-model.md) needs a NASA CEA table and a
teammate's motor design data. Neither may be public, so they are in no
repository, release, container image, replay bundle or export. The ground
station, the firmware simulator and the tools read them from one local folder
when they run. Everything builds and starts without them.

When the FlightForge program is installed the station predicts burns with it instead
of the built-in model, and the grain is an explicit setting; see
[motor-provider.md](motor-provider.md). FlightForge keeps its own private data folder
(`data/flightforge`).

## The folder

| File | Needed for |
| --- | --- |
| `hybrid_motor.json` | every burn: geometry, regression laws, calibration |
| `sweet_v6_cea.json` | every burn: the CEA table |
| `sweet_v6_grain.json` | every burn: the ABS share of the grain |
| `hybrid_vectors.json` | the tests only |
| `star_grain.stl` | optional: `tools/flight_profile/hybrid_stl.py` and its test |

The folder is `$SEDS_MOTOR_DATA_DIR`, or when that is unset or empty
`data/motor_data` under the working directory. A station started with
`run_groundstation.py` or Docker Compose runs in the checkout (`./data` is
mounted at `/app/data`), so the folder is `GroundStation26/data/motor_data` in
both cases. FlightSim sessions and the firmware simulation bay, which run elsewhere,
are given the same folder. `data/` is ignored by git and by the Docker build. To use another
folder with Docker, mount it and set the variable in the container.

Each build accepts one version of each file, by its SHA-256 (`DATA_FILES` in
`shared/flight_predictor/src/hybrid.rs`). The files are read once: restart the
station after installing or changing them.

## Install

Copy the files by hand, from a teammate's disk or over SSH. Never put them on
GitHub, in a release, in a public drive or in a chat that others can read.

**A new checkout**, from the machine that has the files, for a station in
`~/GroundStation26`:

```sh
ssh PI 'mkdir -p ~/GroundStation26/data/motor_data'
scp hybrid_motor.json sweet_v6_cea.json sweet_v6_grain.json hybrid_vectors.json \
    PI:GroundStation26/data/motor_data/
```

**A checkout from before the files were removed** (the Pi's) still has them in
`tools/flight_profile/motors/`. Updating git deletes them there, so copy them
first, in the checkout:

```sh
mkdir -p data/motor_data
cp tools/flight_profile/motors/{hybrid_motor,sweet_v6_cea,sweet_v6_grain,hybrid_vectors}.json data/motor_data/
ls -l data/motor_data    # four files, before going on
```

Then update. The history was rewritten, so `git pull` cannot fast-forward.
`git reset --hard` discards local edits to tracked files: look at `git status`
first and keep what is needed. `data/` is untouched.

```sh
git status
git fetch origin
git checkout dev
git reset --hard origin/dev
```

If Docker created `data/`, it belongs to root: use `sudo` for the `mkdir` and
`cp`. Do not push from a checkout that still has the old history.

**Check**, in the checkout, then restart the station:

```sh
python3 tools/flight_profile/motor_data.py
```

It prints that the motor model can run, or which file is missing or of another
version. The files of a checkout older than the last calibration are another
version: get the current ones from a teammate.

## Without the files

The reason everywhere is the same text: "Motor model unavailable:
hybrid_motor.json is missing in (folder). Copy the motor data files into that
folder and restart (docs/motor-data.md)."

Telemetry, recording, commands, the fill, Launch, Abort, GSE sequences, maps,
recovery and replay do not use the model. The rest:

| Where | What it does |
| --- | --- |
| Apogee planner, motor model "physics" (the default) | Compute is refused (409) with the reason. No plan, no targets; the fill targets set by hand stay. |
| Apogee planner, "scaling" | Works: the measured 2026-11-16 curve scaled to the fires' impulse. It is never selected automatically. |
| Flight plans and Simulator runs | "physics" is listed as unavailable with the reason and refused; "scaling" and a custom curve work. |
| Live prediction before launch | No targets and no estimate with "physics"; the motor section shows the reason. |
| Live prediction in flight and after landing | Works: the path and the landing area need no motor. |
| Motor prediction and the watch | No prediction, with the reason. The measured burn is still shown. |
| Burn reports and flight review | The measured burn is complete; there is no predicted curve or comparison with the model (`predicted_unavailable` says why), unless FlightForge is installed ([motor-provider.md](motor-provider.md)). |
| Fire archive | Works; a fire's grain cannot be changed (409 with the reason). |
| Integrated ground test | Streams the measured 2026-11-16 curve, and names it and the reason as its source, when there is no live prediction. |
| Simulated GSE plant | The pilot valve's liquid flow is the fixed `pilot_liquid_kg_s`. |
| `tools/flight_profile` | The hybrid tools stop with the reason; the measured motor works. |

## Exports and bundles

Replay bundles, flight review exports and recordings never carry the files,
installed or not, and a plan's fitted motor parameters
(`physics_fit.values`, `sigma_rel`) are emptied in a bundle. A bundle carries the
predicted curve of the recording's own burn report, as the station drew it.
Opened without a station, a custom window shows the measured burn without a new
prediction (docs/backend/replay-bundle.md).

Bundles saved by an earlier version can contain the table, under
`models/hybrid_motor/`. Do not share them; export the recording again.

## Tests

Tests that need the files are skipped without them and say so: Rust tests print
`SKIPPED (motor data) #n test: reason` (n counts them), the Python tests report
`skipped=n`. To run them:

```sh
SEDS_MOTOR_DATA_DIR=/path/to/folder cargo test --workspace
SEDS_MOTOR_DATA_DIR=/path/to/folder python3 -m unittest discover -s tests
```

With the variable set, files that do not load fail those tests. The tests of a
station without the files (`motor_data_tests`) and the contract fixtures run in a
process without the folder, so they give the same result on every machine.

## Nothing private is tracked

`scripts/check_private_motor_data.py` fails if git tracks one of these files or
numbers copied from them, also inside zip, gzip and base64 content. It runs in
`tests/test_private_motor_data.py` and in the format check workflow, and in the
firmware simulator's tests. `private_motor_data.json` beside it holds hashes only.

After a calibration (`hybrid_calibrate.py`, `hybrid_vectors.py`):

```sh
python3 tools/flight_profile/motor_data.py --pin
python3 scripts/check_private_motor_data.py --fingerprint data/motor_data
```

Commit both changes, copy `hybrid.rs` and the two check files to the firmware
simulator, and hand the new files to every station.
