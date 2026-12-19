# Simulator runs

The UI's Simulator page (Mission › Simulator) starts a flight or ground-test
simulation on the station, shows its results and keeps them as runs. The
code is `backend/src/sim_runs.rs` (with `sim_runs/engine.rs`, `store.rs`,
`routes.rs`); the shapes are in the UI's `docs/backend-contract.md`
("Simulator runs") and the contract fixtures `sim/*`.

Everything a run serves says what it is: `label: "SIMULATION"` and
`simulated: true` on every document, list row, CSV and replay bundle.

## Safety

- **Computation only.** A run sends no command, writes no setting and
  touches no recording. A test checks the command queue is untouched by a
  run.
- **Simulated stations only.** A run starts only where the station's data is
  simulated (`firmware_sim_mode::data_simulated()`: firmware simulation, the
  internal flight sim of Testing mode, or the FlightSim runtime). On a station
  flying real hardware (Normal, HITL, test fire, integrated ground test, or
  Testing with the sim off) `POST /api/sim/runs` answers 409 with the reason,
  and the catalog's `run.allowed` is false with the same `run.reason`, which
  the page shows beside its disabled Run button.
- **Permissions.** Viewing needs `view_data`; starting, stopping, renaming,
  pinning, deleting, importing runs and changing the presets or settings need
  `send_commands` (operator or administrator), as flight plans and other
  operator data do.
- **One run at a time** per station (409 while one is in progress).
- **Retention never deletes a recording.** It removes unpinned runs (files
  named `sim-<ms>-<hash>` in `<data>/sim_runs/`) and nothing else; a run id is
  checked against that pattern before any file operation.

## Engines

There is one set of physics: the station's own. A run calls it; nothing is
re-implemented.

| `kind` | Engine | What it gives |
| --- | --- | --- |
| `flight` | `flight_plan::compute` (the apogee planner's flight model, the chosen motor model, the weather, the rail, the drogue and main descent, the landing dispersion; docs/flight-plans.md) | the trajectory, events, thrust and burn curves, landing and 95 % landing ellipse |
| `ground_test` | a burn plan, then `igt::thrust_stream::link` (the station's thrust-stream frame builder over a modelled radio; docs/integrated-ground-test.md 13.4) | thrust, tank and chamber pressure, N2O mass; the thrust batches the FC fills from the predicted curve and whether it falls back to it |
| `firmware_e2e` | FirmwareSimulator (the boards' real firmware) | listed with `available: false` and the reason: it runs on a development machine in firmware-simulation mode and is flown with the normal sequence, not started from this page; a Raspberry Pi station needs an armhf bundle (docs/firmware-sim.md) |

### Motor models

`motor_models` in the catalog is `flight_plan::motor_models`: `physics` (the
hybrid model calibrated to the static fires, the predicted curve), `scaling`
(the measured curve scaled to the fitted impulse) and `curve` (a thrust curve
the request supplies as `thrust_curve_csv`, `t_s,thrust_n` lines, flown as
given). The apogee planner's setting is `default: true`, except as below. A new
`flight_predictor::motor::MotorModel` (for example the new motor simulation)
is one more entry there and one more arm in `flight_plan::simulation::build_motor`;
the page lists whatever is served.

**FlightForge.** When FlightForge is the station's motor provider
(docs/motor-provider.md), the catalog adds `flightforge`: FlightForge's
`predict_burn` through the station's adapter, with the motor file and grain
of Settings › Ground Station › Motor prediction, labelled with its version,
motor and grain. It is the page's default (`default: true`,
`defaults.motor_model`), and a run that names no `motor_model` flies it.
The flight flies its thrust curve as given (no learned correction, which
belongs to the built-in model); the burn curves are its thrust, tank and
chamber pressure (no mass flows or N2O mass). A fill solved for a target
apogee is chosen with the planner's model, and the run says so in its
warnings. A failed FlightForge burn fails the run with the reason; the station
never flies another model instead. When FlightForge cannot burn (its motor or
grain does not resolve), the model is listed as unavailable with the reason
and the planner's model stays the default.

`catalog.model` is the model the page runs: `{provider, label,
program_version, program_commit, program_release, api_version, reason}`. With FlightForge,
`reason` is null, and also when FlightForge is not installed (nothing
mentions it then); with an installed FlightForge that cannot be used it says
why, once and plainly. The sidebar entry gets the same from `GET
/api/station/simulator` (`label` "FlightForge" when its burn runs the page,
else "Simulator"; `title` "Simulator · FlightForge"; `model`).

Every plan and run records what made its motor (`motor_provider`, also at the
top of the run document): for FlightForge `{provider: "flightforge", label,
model, program_version, program_commit, program_release, api_version, motor_file: {name,
sha256}, grain, grain_source}`; otherwise `{provider: "built-in", label,
model, reason}` (`reason`: why an installed FlightForge's model was not
flown; null when FlightForge is not installed or another model was chosen
while it was offered).
`program_commit` is FlightForge's `program.commit` when its answer names
one, else the commit the installer recorded in `INSTALLED.json`, else null;
`program_release` is the release tag recorded there (e.g. `v1.4.0`), null
when a commit or branch was installed for testing.
`inputs_summary` names the FlightForge version, motor file and grain.

### The radio

- **Flight.** The rocket's GPS fixes are sent at 5 Hz from ignition to
  landing. Each is lost with `radio_loss_pct` (seeded, deterministic per
  `seed`); after `radio_cut_s` none arrive. `result.link` gives the fixes
  sent and received, the received times and the longest gap. After a cut, the
  station's loss-of-signal estimate (`los_predict::predict`, 48 descents)
  flies from the last fix received in the run's weather; `link.los` gives its
  landing, its 95 % ellipse and its distance from the simulated landing, and
  the events mark `radio_cut` and `los_fallback` (5 s after the last fix, the
  station's timeout).
- **Ground test.** The burn is the stand's load, streamed by the station's own
  `Runtime` to a modelled FC over a link that loses `radio_loss_pct` each way
  (50-400 ms latency) and is cut entirely `radio_cut_s` after ignition. A batch
  not held when due is filled from the predicted curve (`thrust_filled`
  events, `link.filled_spans_s`); ten in a row switch the FC to the predicted
  curve (`fallback`, the same kind the flight-phase documents use).

## Inputs (`POST /api/sim/runs`)

Every field is optional; the defaults are the apogee planner's settings, the
station's launch site and vehicle (`catalog.defaults`).

| Field | Meaning |
| --- | --- |
| `name` | up to 80 characters (default "Flight 8.20 kg" / "Ground test 8.00 kg") |
| `kind` | `flight` (default) or `ground_test` |
| `motor_model`, `thrust_curve_csv` | a catalog motor model; `curve` needs the CSV; absent: the page's default (`flightforge` when offered) |
| `fill_kg` or `target_apogee_m` | the fill, or the target the planner's solver fills for |
| `supercharge_psi`, `tank_temp_c` | the tank |
| `wind` | `{speed_mps, from_deg, gust_mps}`: manual weather (else the planner's source) |
| `launch` | `{rail_length_m, tilt_deg, azimuth_deg}` |
| `radio_loss_pct` | 0-90 % each way (the page offers 0/10/30/50) |
| `radio_cut_s` | the radio is lost for good this long after ignition |
| `dispersion_samples`, `seed` | the landing dispersion (0-500, default 50) and the draws |
| `preset` | the preset it started from |

## Results (`GET /api/sim/runs/{id}`)

The run document without the engine's own document (that is in the `/json`
export):

- `status` (`running`, `done`, `stopped`, `failed`), `progress` (0-1) and
  `stage` while running, `error`;
- `name`, `note`, `pinned`, `created_ms`, `created_by`, `kind`, `engine`,
  `request`, `inputs_summary` (one line), `headline` (the list's figures);
- `result`:
  - `series`: columns on one time axis from ignition (`t_s`, `altitude_m`,
    `speed_mps`, `vertical_mps`, `accel_mps2` from the velocity, `thrust_n`,
    `tank_psi`, `n2o_kg` (null for a thrust-only motor), `phase`); a ground
    test's are the burn's (`thrust_n`, `tank_psi`, `chamber_psi`, `n2o_kg`);
  - `phases`: `{phase, start_s, end_s}`;
  - `events`: `{kind, label, t_s, e_m, n_m, u_m, lat_deg, lon_deg}`
    (`ignition`, `liftoff`, `rail_exit`, `burnout`, `apogee`, `drogue`,
    `main`, `landing`, `radio_cut`, `los_fallback`, `thrust_filled`,
    `fallback`);
  - `stats`: apogee (AGL and MSL), time to apogee, maximum speed, Mach and
    acceleration (m/s² and g; the ascent's), rail exit, liftoff and burnout,
    impulse, the drogue and main deployment times and altitudes, the landing
    (time, position, drift and its bearing from the pad), the dispersion's
    apogee band;
  - `checks`: `{id, label, pass, detail}`: leaves the rail, rail exit speed,
    apogee within 5 % of the target (when there is one), main above ground,
    lands inside the landing circle, the 95 % ellipse inside it, the
    loss-of-signal estimate holding the landing (after a cut); for a ground
    test: the motor burns, every batch in time, no fallback;
  - `link` (above), `site` (the pad), `wind`, `landing_zone` (the 95 %
    ellipse: centre east/north, semi-axes, bearing, polygon), `landing_circle_m`,
    `trajectory` (`[t, east, north, up]`), `warnings`.

## Progress

A run is listed in the station's simulation progress (backend contract,
"Simulation progress") as `run:<id>` from the moment it starts: its stages
("Flying the model", "Landing dispersion" with the flights done of the
total, "Modelling the radio link", "Saving"), the share done and an estimate
of the time left, served by `GET /api/sim/progress` and pushed over the
WebSocket as that route's resource. It ends finished (with the run to open), cancelled
("Stopped before it finished.") or failed (with the reason). Cancel there is
the run's Stop. The dispersion reports its flights through a hook of the
computing thread (`sim_progress::with_dispersion_hook`); the flights and
their order are the same without it.

## Flight setup and Targets

Planning labels only. **Flight setup** (`POST /api/sim/flight_setup
{target_apogee_m}`) runs the apogee planner's solve for the target with the
planner's current inputs, as a progress task (`planner:<ms>`, kind
`flight_setup`), and keeps the result in `<data>/sim_runs/flight_setup.json`.
The planner's own plan, its history and the station's fill targets are not
changed. **Targets** (`/api/sim/targets`) are the planning fill mass and
pressure the Simulator's runs start from (the catalog's `defaults.fill_kg`
and `supercharge_psi`), kept in `<data>/sim_runs/planning_targets.json`. A
Flight setup result reaches them only when the user chooses "Use as targets"
(`PUT /api/sim/targets` with `source: "flight_setup"`).

The station's operational fill targets (`config/fill_targets.json`, read by
the fill, the GSE limits and the launch checks) are a separate setting: the
Targets page shows them read-only and nothing here writes them. The apogee
planner's own "Set as fill targets" (`POST /api/apogee_planner/apply`) is
still the only way a plan becomes the operational fill target.

## Compare

`GET /api/sim/compare` puts sim runs next to the station's recordings:
flights as altitude from liftoff (runs and recorded flights), burns as
thrust from ignition (ground tests, flight runs' thrust, the fire archive).
The first recording is the reference; each figure (apogee, time to apogee,
max speed; impulse, peak thrust, burn time) carries its delta and percent
against it.

## Routes

| Route | Who |
| --- | --- |
| `GET /api/sim/catalog` | view: engines, motor models, radio choices, defaults, limits, presets, settings, storage, `run` (allowed, reason, mode) |
| `GET /api/sim/runs` | view: the list rows newest first, storage, settings, the running id |
| `POST /api/sim/runs` | send commands, simulated station: starts a run (202 and its row) |
| `GET /api/sim/runs/{id}` | view |
| `PATCH /api/sim/runs/{id}` | send commands: `{name?, note?, pinned?}` |
| `DELETE /api/sim/runs/{id}` (`?protected=1`), `POST /api/sim/runs/delete` `{ids, protected}` | the station's delete checks: administrators (`delete_saved_data`), a pinned run needs the `protected` confirmation (409 for one run, `not_deleted` for many), a running run is refused, every request audited. Answers `{deleted: [id]}` / `{deleted, not_deleted, results}` (`results`: the per-run plans of `POST /api/data/delete`) |
| `POST /api/data/delete` `{items: [{kind: "sim_run", id}]}` (preview: `/api/data/delete/preview`) | the same checks ([backend contract](backend-contract.md#deleting-saved-data)) |
| `POST /api/sim/runs/{id}/stop` | send commands: a stopped run keeps no results |
| `GET /api/sim/progress`, `POST /api/sim/progress/{id}/cancel` | view / send commands: the live progress of every simulation (above) |
| `GET`, `PUT`, `DELETE /api/sim/targets` | view / send commands: the planning targets (above) |
| `GET`, `POST /api/sim/flight_setup` | view / send commands: the Flight setup (above) |
| `GET /api/sim/compare` | view: runs against recordings (above) |
| `GET /api/sim/runs/{id}/json`, `/csv`, `/bundle` | view: the whole document, the series as CSV (headed `# SIMULATION: …`), a predicted `.gsreplay` (flight runs) that the replay view opens |
| `POST /api/sim/runs/import` | send commands: a `/json` export (up to 16 MB) under a new id, `imported: true` |
| `GET`, `PUT /api/sim/settings` | view / send commands: `{keep_days (0-3650, 0 no age limit), max_runs (1-500), landing_radius_m (50-50000)}`; a change applies the retention at once |
| `POST /api/sim/presets` `{name, request}`, `DELETE /api/sim/presets/{id}` | send commands (the station's own presets cannot be deleted) |

## Storage and retention

`<data>/sim_runs/<id>.json` (the document with the engine's) and
`<id>.meta.json` (the list row), `settings.json`, `presets.json`. After every
run and every settings change, unpinned runs older than `keep_days` go, then
the oldest unpinned beyond `max_runs` (defaults 30 days, 100 runs). A run left
`running` by a restart reads as failed.
