# Station modes

One backend binary holds every station mode: `normal`, `hitl`, `test_fire`,
`testing` and `integrated_ground_test`. Exactly one mode is in force at a time
(`backend/src/runtime_mode.rs`). Each mode behaves exactly as its old
separate build did: launch gates, abort scope, test fire ignoring the AV bay,
HITL manual-only phase controls, overpressure handling and recovery. The same
applies on the primary ground station and on the RRLS.

`firmware_sim` and `raspberry_pi` are still Cargo features.

## Mode at start

1. `GS_STATION_MODE`: `normal`, `hitl`, `test_fire`, `testing` or
   `integrated_ground_test`. The old spellings `hitl_mode`, `test_fire_mode`,
   `hitl-mode` and `test-fire-mode` are accepted too, and `igt` for the
   integrated ground test.
2. Otherwise the saved selection `<GS_STATION_MODE_DIR>/selection.json`
   (default `data/station-mode`), if its role (`primary` or `rrls`) matches.
3. Otherwise `normal`.

`run_groundstation.py` always sets `GS_STATION_MODE` (`normal` unless
`--testing|--hitl-mode|--test-fire-mode|--igt-mode` is given), so the launcher's flag
wins. The supervisor (`--switchable-modes`, systemd) sets it from the saved
selection, so a confirmed switch survives a restart there. A switch on a
backend started without the supervisor lasts until that backend stops.

## Switching from the UI

1. Settings > Station shows **Operating mode and Simulation**. The UI reads
   `GET /api/station-modes` (wire V2, see the UI's `station_mode_contract.rs`).
   It lists all five modes, the Simulation flag where it is supported, and why
   a change is refused right now.
2. **Review mode change** calls `POST /api/station-modes/prepare` with the
   status it read (instance, policy epoch, revision, current and target). The
   server re-checks the rules below. It returns a single-use 15 s review ticket (its id is compared in constant
   time, `secret_compare.rs`).
   Nothing is typed: `required_confirmation` is `null`, and Confirm in the
   review is the confirmation.
3. **Confirm mode change** calls `POST /api/station-modes/confirm`. The server
   checks the ticket, session and rules again. An older UI may still send a
   `confirmation` phrase; it is ignored. It writes
   `selection.json` (fsync and atomic rename) and answers `accepted` with a
   pending transition. Then:
   - **Same Simulation flag (in process):** about 0.2 s later the backend
     takes the runtime-mode gate exclusively. While it holds the gate, no
     mode-dependent operation can start. It checks again that the station is
     idle, then publishes the new mode with a higher epoch and resets the
     mode-dependent state (see below). Sign-ins and connections are kept. If
     the station became active, nothing changes, the previous selection is
     restored and the transition is reported as `failed` with the reason.
   - **Simulation change (restart):** about 0.6 s later the backend checks that
     the station is still idle. It then shuts down through the normal SIGTERM
     path and exits with status **75**. The supervisor restarts it into the
     selection. The new process reports the transition as `applied`.

Every option has `transition_kind: "restart"`, meaning the server fences the
switch itself. An option also has `in_process: true` when no restart is
needed. `epoch_fencing_supported` stays `false`: clients never need the
per-request epoch protocol.

`policy_epoch` is `<boot id>:epoch-<n>`, and `n` grows with every switch. A
review or confirmation made under an older epoch is refused. Any operation
admitted under the old mode carries the old epoch and is refused before it
commits.

## What each mode means to a client

Clients never branch on a mode id. The station serves what each mode means
(`backend/src/station_mode/profile.rs`), and a mode added there needs no UI
change. Presentation only: the station still enforces every command, abort,
fill and launch rule itself.

- `GET /api/station_mode` (and `operating_mode` in the auth session and GSE
  status) carries `mode_profile` for `effective_mode` (`null` while the mode
  is unknown).
- `GET /api/station-modes` carries it per mode as `modes[].profile`, and each
  option (and a prepared challenge's `target`) carries the mode's
  `switch_note`.

| Property | Meaning |
|---|---|
| `label` | The operator-facing mode name. |
| `action_sections` | Actions-tab sections after Safety (which always leads), in order, each `{"section","label","open"}`: the section id, its operator label and its default open state. A section holding a control that is not listed is appended open, except `ground_test`. |
| `section_labels` | The operator label of every section a client may show, `[{"section","label"}]`, including `safety`, `ground_test` and the client-side `other` (an action with no section), whether or not this mode lists them. Clients show these labels (Actions tab, watch header) and key stored open/closed choices by the unchanged `section` id. |
| `ground_test` | Where the integrated-ground-test presentation applies (Ground test section and commands, SIMULATED FLIGHT DATA banner, stand panels): `always`; `with_replay` (only while `/api/igt` reports `igt_active`: the section leads open then, else it is listed last, closed, without commands); `never`. |
| `ground_test_settings` | The `/api/igt/settings` toggles this mode offers (`mock_wet_dress`, `hitl_replay`). |
| `primary_interlocks` | The primary enforces the operator bench interlocks (button, launch, safety, physical-launch source) and keeps their retained configuration. |
| `switch_note` | Shown in the review before switching into this mode, or `null`. |

| Mode | `label` | `ground_test` | `ground_test_settings` | `primary_interlocks` | `switch_note` |
|---|---|---|---|---|---|
| `normal` | Normal | `never` | none | no | none |
| `hitl` | HITL | `with_replay` | `hitl_replay` | yes | none |
| `test_fire` | Test fire | `never` | none | no | none |
| `testing` | Testing | `never` | none | no | none |
| `integrated_ground_test` | Integrated ground test | `always` | `mock_wet_dress` | no | the IGT fill/fire and live-pyro note |

Section labels (`sequences::ControlSection::label`, the same in every mode;
short enough to sit whole beside the clock on the smallest supported
watches, which the UI's watch label-fit tests check against the
`watch/action-labels` contract fixture):

| `section` | `label` |
|---|---|
| `safety` | Safety / Abort |
| `ground_test` | Ground test |
| `fill_system` | Fill system |
| `sequences` | Launch |
| `flight_computer` | FC |
| `av_bay` | AV bay |
| `recovery` | Recovery |
| `testing` | Testing |
| `other` | Other |

Section order (open unless marked closed):

- `normal`: sequences, flight_computer, fill_system, av_bay, recovery, testing (closed).
- `test_fire`: sequences, fill_system, recovery, flight_computer (closed), av_bay (closed), testing (closed).
- `hitl`: sequences, fill_system, flight_computer, av_bay, recovery, testing.
- `integrated_ground_test`: ground_test, sequences, fill_system, flight_computer, av_bay, recovery, testing (closed).
- `testing`: testing, sequences, flight_computer, fill_system, av_bay, recovery.

About safety (`GET /api/safety/about`) serves `build_label`, the name
of its `build_mode`, and a saved-data replay's context serves
`view_profiles` (see [../saved-data-replay.md](../saved-data-replay.md)).

## What a switch resets

The rule is: whatever a fresh start in the new mode would have.

- HITL operator interlocks (button, launch, safety and physical-launch source)
  are released.
- HITL phase control returns to the ground station. The phase-control revision
  grows.
- GSE qualification state is rebuilt as at start. Outside HITL it is restored
  from the saved qualification file, including the automatic-abort latch. The
  engine status and claim are rebuilt with it.
- Supercharge evidence and its binding are cleared.
- The sequence step starts over. The testing-mode modeled retraction is
  dropped.
- The load-cell calibration is reloaded when the switch changes the
  calibration file: testing uses `loadcell_calibration_testing.json`, test fire
  and the integrated ground test share `loadcell_calibration_test_fire.json`,
  and normal and HITL use `loadcell_calibration.json` (all in
  `backend/calibration/`). The reloaded calibration is then published to the DAQ.
- The action policy is re-derived for the new mode.
- Mode-specific tasks follow the mode epoch on their own:
  - The full safety task runs in normal, testing and the integrated ground
    test. Test fire runs its control-board disconnect watch and the 10 s
    packet-silence warning. HITL idles. Each restarts fresh on a mode change.
    The board table (when each board was last heard) is not reset by a
    switch; it carries over unchanged. Before a launch, a disconnect watch
    that starts after a switch therefore watches every board heard since the
    station started, however long ago; a board lost after a launch stays
    warning-only across the switch until it is heard again. After an automatic disconnect abort the watch stops, and
    it starts again when that abort has ended: see
    [the disconnect watch](../gse-pressure-and-liveness.md#disconnect-watch).
  - The sequence task runs the HITL loop or the automatic loop.
  - The paired settings and shared checklist workers pause in HITL.
- Connected UIs receive a websocket
  `{"ty":"StationModeChanged","data":{"mode","label","policy_epoch","layout_revision"}}`
  frame, then a fresh `ActionPolicy`. They then refetch `/api/layout`, which
  always follows the mode in force.

The abort and launch indicator latches are kept until the process restarts, as
before.

## Who may switch, and when

- An authenticated administrator may switch. So may an operator with Send
  commands whose command list allows `StationMode` (an empty list allows every
  command, as for other commands). Anonymous sessions never may.
- The station must be idle:
  - no GSE sequence, fill and dump test, supercharge, or claimed or manual valve
    control;
  - no pending Launch;
  - flight state Startup or Idle, and the T clock idle;
  - outputs settled: no pending abort, no cold flow, and no queued abort, valve,
    actuator or flight commands;
  - no board recovery or reset;
  - on an RRLS, not relaying recovery traffic.

  The same check runs at review, at confirm and at the switch itself.
- Normal and the integrated ground test are never entered while a link uses a
  DummyComms stand-in, and both refuse to start without their configured
  links. Fix the link and restart.
- A Simulation change needs the supervisor. A backend started directly can
  still switch modes in process.
- An isolated FlightSim session cannot switch.
- An RRLS switches only itself. The primary's mode is never changed from it.

## Integrated ground test

`integrated_ground_test` (wire code 4; label "Integrated ground test") is a
real fill and motor fire on the stand with the whole rocket powered, the FC
replaying a flight from its SD card after Launch. The contract is
[../integrated-ground-test.md](../integrated-ground-test.md). In the backend:

- Fill and fire follow test fire (`runtime_mode::is_test_fire_or_igt`): the
  test-fire fill sequence, supercharge, QD and overpressure handling, the
  test-fire load-cell calibration, the DAQ launch log and load-cell zero at
  Launch, and the test-fire CSV on recording close.
- The AV bay follows normal (`runtime_mode::is_test_fire` stays test fire
  only): FC, RF and PB are required and shown, FC warnings and refusals are
  raised, the estimator is expected, the safety task runs, board recovery and
  abort scopes are 0x7f, and the mission phase shows In flight and Landed
  (with `simulated: true` while the FC replays).
- Launch sends FC Launch and the Valve Board Sequence. It needs the FC routes
  and the FC reporting ground test Ready (BOARD_HEALTH word 14), not an RF GPS
  fix. GroundStationLaunch and the phase steps are not offered.
- The served layout is `layout.json` with the Ground test actions first and
  `igt_mode: true`. `GET /api/igt`, the websocket `IgtStatus` frame and
  `POST /api/igt/prepare|confirm` live in `backend/src/igt.rs`.
- Mock wet dress (`GET/PUT /api/igt/settings`, Admin) switches the fill to the
  flight steps (`igt::test_fire_fill`); the QD and the rest of the stand
  handling stay as above.
- `igt::igt_active` is the integrated ground test mode, or HITL with the
  `hitl_replay` setting on. It gates the Ground test controls, the IGT Launch
  gate, the IGT status, SIMULATED labels and the replay recording rows. In
  HITL with the replay, Launch takes the FC path and needs IGT Ready,
  GroundStationLaunch is refused and Advance/Rewind are refused while the FC
  reports Sim; the fill side stays HITL's. HITL lists the Ground test actions
  and refuses them while the replay is off.
- In normal, testing and test fire a ground-test FC image latches Launch
  closed until the FC reports a flight image (`igt::latch_refusal`); HITL
  only notifies and the integrated ground test only shows it. The latch and
  the settings persist in `data/igt_settings.json`, the FC launch site
  (`GET/PUT /api/fc/launch-site`, `backend/src/launch_site.rs`) in
  `data/fc_launch_site.json`.

- HITL valve warning (to-do 413): after the station saw a Launch in HITL and
  until a Reset all boards completes, the action policy carries
  `hitl_launch_reset` and the app warns at every manual valve press, and at
  Start fill and dump test and Open Dump and Vent (to-do 697), that the boards
  may still be in the launch state. A warning only: no command is held,
  refused or changed ([frontend/api.md](../frontend/api.md), `GET /api/action_policy`).
  An RRLS shows its primary's warning, carried in the observation it already
  fetches (six bytes, only while the warning is on; [rrls.md](rrls.md)); never
  one it computes itself, and none during RRLS takeover.

## What stays fixed at start

- The links opened at start: a missing link becomes a stand-in outside normal.
- The RFD modem startup check runs once, under the boot mode. It is skipped by
  default in HITL and testing. The operator check stays available.
- The simulator clock source (`GS_SIM_CLOCK_FILE`, HITL or `firmware_sim`
  only).
- The Simulation flag.

## Simulation

- **Primary:** Simulation is testing mode's internal flight model
  (`GS_SIM_MODE`, on by default in testing; `GS_SIM_MODE=0` runs testing on
  hardware links). It is offered only with `testing` and is fixed at start.
  A process running the model must restart to leave testing, because several
  checks trust the model flag alone.
  - The simulated rocket starts at the station's configured site: the FC
    launch site (`GET/PUT /api/fc/launch-site` or the Station locations
    form, `data/fc_launch_site.json`), else the saved pad position, else a
    built-in default (31.7619, -106.485). The model reads it at start, at
    Reset Sim and when a simulated Launch is dispatched (never during a
    flight), so a changed site takes effect on the next run without a
    restart (`backend/src/flight_sim/origin.rs`).
  - The simulated `GPS_NAV` altitude is MSL: the site's `alt_msl_m` (or
    the pad's altitude) plus the height above the pad. With neither it is
    the height above the pad. The barometer, `ASCENT_STATE` and
    `DESCENT_STATE` altitudes stay heights above the pad.
  - The simulated fix never carries fresh noise per report: the maps point
    the rocket glyph along its last few metres of movement (3 m in 3D, 5 m in
    2D), and per-fix noise of ±2 m made it spin on the pad and in flight. The
    fix is the true position plus a slow receiver wander (±0.25 m per axis,
    periods of about a minute), so a resting rocket's fixes stay within
    about a metre of each other and it has no course. From Launch until
    Landed the rocket drifts downwind at 4 m/s along 40° (the `GPS_NAV`
    north/east velocity and the `DESCENT_STATE` position follow the same
    drift), so in flight and after landing its course is that bearing
    (`backend/src/flight_sim/position.rs`, tests in `position_tests.rs`).
- **RRLS:** Simulation is offered in every mode and simulates the paired
  primary (`backend/src/rrls_sim_primary.rs`).
  - The RRLS radio stack is unchanged, but opens the slave side of a local
    pseudo-terminal instead of the radio.
  - On the other side a simulated primary runs:
    - a primary-role recovery mesh (HEALTH, session);
    - the signed station-mode responder;
    - the command-proxy responder. Every forwarded command is answered
      `Unavailable` and never executed.
    - an idle telemetry stream.
  - It uses a fresh simulated installation pairing created at each start.
  - The supervisor points every paired or primary-derived state path into
    `<GS_STATION_MODE_DIR>/rrls-simulation`. No radio is opened.

## Running it

Interactive:

```sh
python3 run_groundstation.py --hitl-mode --switchable-modes all
python3 run_rrls.py --switchable-modes all --radio-port /dev/ttyUSB0
```

`--switchable-modes` builds the backend once (the mode list is accepted for
older callers) and supervises it. The usual mode flag is the default when no
switch has been saved. The binary is copied to
`target/station-modes/<profile>/groundstation_backend`. On a Pi the primary
adds `raspberry_pi`; the RRLS does not.

systemd: build once, then let the unit exec the binary. systemd restarts the
unit after status 75 and the launcher runs again:

```sh
python3 station_modes.py build            # primary on a Pi: add --pi
```

```ini
ExecStart=/usr/bin/python3 /opt/rrls/GroundStation26/station_modes.py exec --rrls --default-mode normal
Restart=on-failure
```

For the primary, use `exec --default-mode <mode>` without `--rrls`. See
[rrls.service](rrls.service). `python3 station_modes.py list` prints the
installed modes and the saved selection.

The supervisor passes `GS_STATION_MODE`, `GS_STATION_MODE_SUPERVISOR=1` and
`GS_STATION_MODE_DIR`, plus `GS_SIM_MODE` for a selected testing mode.

## Cost on a Raspberry Pi (estimate)

Release builds use fat LTO with one codegen unit. One backend link takes about
3 minutes on a 4-core x86-64 host once dependencies are built. A Pi 5 is
roughly 3 to 5 times slower, and a Pi 4 roughly twice that again. There is
only one binary to build. A stripped release binary is about 30 MB.
