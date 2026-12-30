# Frontend contract fixtures

The backend and the UI (Seds-Ground-Station-Frontend) are separate repositories
that agree on JSON shapes. `backend/src/contract_fixtures.rs` records the real
replies of the actual handlers and types, plus the websocket frames, in
`backend/tests/contract-fixtures/`. The UI decodes the same files with its own
serde types, so a shape change on either side fails a test instead of reaching
an operator. (Example: the station mode challenge shipped without
`"version": 2` and every in-app mode change failed with "Unsupported mode
challenge".)

The fixtures are those of a station without the private motor data files
(docs/motor-data.md), on every machine. Two show the physics motor, the
`motor_prediction` of `live-prediction/status` and `sim/run-ground-test`: they are
checked and rewritten only where the files are installed. They are also those
of a station with a complete FirmwareSimulator build, whether or not this
machine has one in its cache (docs/firmware-sim.md): the station-mode
fixtures set `firmware_unavailable: None`, and `sim/catalog` and
`sim/catalog-refused` are read with the build check pinned
(`firmware_sim_mode::test_support::thread_build_present`, carried to the
catalog handler's blocking thread), so the
`firmware_e2e` entry's reason is the same on every machine.

Covered: station mode capability, review (in place and restart), confirmation
receipt, snapshot after a switch and the `StationModeChanged` frame;
`/api/station_mode`; `/api/board-recovery/status` (viewer and operator);
`/api/action_policy` and the `ActionPolicy` frame (with `network_note` and `command_flags`);
the `Notification` frame and `GET /api/notifications` entry of the "Igniter fired" information notice (`websocket/notification-igniter-fired`, `notifications/igniter-fired`, docs/igniter-sense.md); `/api/alerts`, `/api/alerts/ack`, the `AlertAckState` frame (with
`history_cleared_through_ms`) and `/api/alerts/history/clear`; `alerts/condition-limits` (the condition snapshot's key and record bounds, `alert_conditions::MAX_KEYS`);
`/api/network_diagnostics` `radio_tx_budget`; `/api/radio/modem`; `/api/radio/link_stats`;
`/api/rrls/status`; `/api/vehicle/geometry` (the built-in design); `/api/definitions/version`
(hashes pinned to their format); `layout/live-summary` (the
`live_summary` readings of `/api/layout`, which the phone's lock-screen live status shows); `/api/auth/session` (signed in and anonymous) and
`/api/auth/challenge`; `/api/board_abort` in HITL with every board aborted
(each error `dismissible`, keyed by board and `timestamp_ms`); and one
request, `requests/gse-self-test-confirmation`: the isolation checkbox's
`POST /api/gse/self-test-confirmation` as the station accepts it, with its
reply. The UI checks that its checkbox sends exactly that request. Also
`replay-export/flight`: a portable replay file as the app saves it, i.e. the
real `GET /api/recordings/{id}/replay/export` body for a recording of the IGT
`nominal_10k` mock flight (thinned to 0.5 Hz) plus the `layout`, `boards`,
`view_config`, `vehicle_geometry`, `valve_mappings` and `mode` the app attaches; the UI opens
it with no station connected (offline replay). Also `flight-plans/*`: a computed flight plan (8.5 kg, manual weather, 20 dispersion samples, its timings pinned to 0) as `GET /api/flight_plans/{id}` serves it, the plan list with its request defaults, a viewer's refused run and the plan bundle's manifest; and `los-prediction/*`: a simulated signal cut (`POST /api/los_prediction/simulate`, the station position pinned to the launch site) and the idle live view.
`fire-archive/list` is `GET /api/fire_archive` on the seeded archive with its derived
data (each fire's burn `phases`, `tank_psi_max`, `chamber_peak_psi` and the served
`environment`; docs/apogee-planner.md sections 8.1 and 9); the review fixtures
`replay-bundle/review/fire-*` carry the same fields on the burn report.
`flight-review/prediction-accuracy` is the whole-recording
`GET /api/flight_review/recording/{id}` of a flight capture whose segment a
written live-prediction history names (its `prediction_accuracy` compares two
pre-fill targets, a post-fill estimate, three in-flight refinements and a
post-landing area with the flight), and `flight-review/prediction-accuracy-test-fire`
the test-fire capture's review identity with its `prediction_accuracy` (the burn
report's motor comparison); docs/apogee-planner.md section 10.
`flight-review/oscillation*` are the load-cell FFT analysis of that
test-fire capture (docs/loadcell-oscillation.md): a viewer's analysis with
the defaults (the recommended filter, `can_save: false`), a viewer's manual
preview with a notch and a low-pass, the viewer's refused save (403), the
save request and an administrator's save (`saved_ms` pinned);
`oscillation-fft(.request)` a custom FFT run with every advanced option,
`fft-plan(.request)` its plan for 5001 samples at 1 kHz, and
`oscillation-runs` an administrator's saved run. Series, spectra,
spectrogram rows and the run's signal list are cut to their first six
points.
`replay-trajectory/flight` is that recording's
`GET /api/recordings/{id}/replay/trajectory` with its flight-phase `phases`,
`events` and per-point `phase`; `flight-phases/live` is the live
`GET /api/flight_phases` document for the same flight (assembled from fixed
inputs, since the live log is process-wide); `terrain/heightmap-unavailable`
and `terrain/status-empty` are the terrain routes on a station with no DEM, and
`terrain/heightmap` is a grid built from a synthetic Terrarium tile through
the real serializer (docs/backend/terrain.md). `studio/view`, `studio/take`
(with `studio/take.request`) and `studio/program-scene` are the stream
manager's `GET /api/studio`, a fade take and the programme page's resolved
scene on a station without cameras; the station's diagrams are pinned to one
placeholder source, since the diagram files change on their own
(docs/media/stream-manager.md). `program/trajectory` and `program/trajectory-two-stage` are the programme
state's `trajectory` for a scripted flight with fixed times (one stage, and a
booster tracked on its own after separating; docs/backend/program-trajectory.md). `station-pairing/*` is the station pairing
status (`GET /api/station/pairing` and the start, join, cancel and unpair
replies): the primary showing its one-time code to an administrator, the same
status for anyone else (no code), a failed RRLS attempt on both stations, the
RRLS waiting for the primary and a saved pairing. It is assembled from the
real exchange and status types, since the pairing worker is process-wide
(docs/backend/rrls.md). `watch/action-labels` lists every label a watch can
show in its Actions tab across every station mode: each section's
`section_labels` entry and each watch-eligible action's `cmd`, `label`,
`section` and colour `role` (the shipped layouts' labels, else the
catalog's; the UI checks every role is in its shared colour table). The UI's watch
label-fit tests (Apple WatchCore `ActionLabelFitTests`, Wear core
`ActionLabelFitTest`) read it, so a label added or lengthened here is checked
against the smallest supported watches.

Values that change from run to run (tickets, boot epochs, random ids, clock
readings, process-wide counters) are replaced by fixed values of the same type
and format. Routes that read process-wide state other tests change (radio modem,
radio link statistics, RRLS radio) are recorded from their response type, and the test checks that the
route serves the same fields.

## Run

```bash
cargo test -p groundstation_backend contract_fixtures
```

The test fails when a checked-in fixture differs from what the backend now
produces, or when a fixture is no longer produced.

## Regenerate after an intended change

```bash
GS_UPDATE_CONTRACT_FIXTURES=1 cargo test -p groundstation_backend contract_fixtures
git diff backend/tests/contract-fixtures
```

Commit the fixtures with the change, then in the UI repository refresh its copy
and run its contract tests:

```bash
python3 scripts/check_backend_contract_fixtures.py --backend ../GroundStation26/backend/tests/contract-fixtures --update
cargo test backend_contract -- --test-threads=1
```

Or point the UI tests at this directory without copying:

```bash
GS_CONTRACT_FIXTURES_DIR=../GroundStation26/backend/tests/contract-fixtures cargo test backend_contract -- --test-threads=1
```

A new fixture must also get a decoding test in the UI (its
`src/backend_contract.rs` lists every covered fixture and fails on any other).
