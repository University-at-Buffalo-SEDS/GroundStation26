# Live prediction (`backend/src/live_prediction.rs`)

A background station task that runs the flight predictor
([flight-predictor.md](flight-predictor.md)) on the station's live data in
every station mode, and keeps a run history, and the motor prediction
("Motor prediction"). The UI's view-only **Simulator** page, Mission Live, the
Actions tab's pre-fire line and the map show it.

It is advisory: it reads telemetry, the planner's settings and the weather
sources, and writes only its own history file. It never changes the station mode, an
output, a setting, a fill target or a command, and its results are labelled
predictions (`predicted: true`), never simulated data. A failed forecast fetch
or a model error only leaves the last result in place.

## Stages

Both ground stages fly the planner's motor and carry the apogee band
(flight-predictor.md, "Apogee band": a 90 % interval with each input's source
and share). The targets fly a fill solved for the target apogee, so their
apogee equals the target by construction (`apogee_basis: "solved_for_target"`,
`apogee_label` says so); the estimate flies the loaded fill as measured, with
the fill reading, the tank PT and the pad barometer as measured inputs
(`band.fill_measured`, `tank_pressure_measured`, `pressure_measured`) and the
weather's lead time from the resolved surface values' age. Each flight also
carries the nominal `trajectory` (side profile and map) and the 95 %
`landing_zone`.

| Stage | When | Inputs |
|---|---|---|
| `pre_fill_targets` | Startup .. NitrogenFill; re-run when its inputs change (at most every 30 s) and every 15 min | the planner's target apogee, nominal supercharge (the pressure target), tank temperature, weather, vehicle and the planner's motor (the physics motor with its learned residual when the planner flies it, else the scaling fit) |
| `post_fill_estimate` | a loaded fill (> 0.2 kg) from NitrogenFill on, before Launch; re-run when the fill moves 0.05 kg or the tank pressure 10 psi (at most every 10 s) | the station's calibrated fill mass (`latest_fill_mass_kg`), the tank pressure telemetry (`OX_TANK_PRESSURE`, else the nominal supercharge), the rest as above |
| `in_flight` | every fresh rocket sample in flight (GPS fix, barometer, accelerometer), at most every 100 ms | the fused state (barometer and GPS) at its newest sample, the horizontal velocity from the fixes 1–4 s apart; in the burn the predicted motor scaled by the measured acceleration; the phase from the FC (drogue/main); the weather with the flight-track winds and the gated barometer. Gives the path ahead and the live apogee with its band ("Live apogee") |
| `post_landing` | Landed / Recovery, every 5 s | the newest rocket fix, the loss-of-signal staleness threshold, the loss-of-signal predicted landing, the surface wind |

In flight the path predictor is woken by every rocket GPS fix, barometer and
accelerometer sample (`FC` or `RF`) and coalesced: a sample arriving during a
computation, or in the 100 ms gap after it (`MIN_UPDATE_GAP`), leaves one
wake-up, so the next run starts from the newest data and nothing queues. A new
flight (back to a pre-fill state) clears the last path, landing area and live
apogee.

## Live apogee

Each in-flight update also gives the predicted maximum altitude with its 90 %
band (flight-predictor.md, "The burn and the live apogee"), in
`in_flight.apogee`: `apogee_m_agl`, `band` (`confidence`, `low_m`, `high_m`,
`sigma_m`, `contributors`: altitude now, climb rate now, drag, and in the burn
the thrust), `basis` (`boost` while the motor burns, `coast`, `measured` once
the climb has ended: the highest altitude reached), `apogee_t_ms`,
`time_to_apogee_s`, `motor` (the motor the burn flies), `back_pressure` (the
thrust's exhaust back-pressure correction with altitude in words, e.g. "nozzle
exit 39 cm² (motor model), pad 91.1 kPa"; null: no exit area known, the curve
flies unchanged), `boost`, `from_t_ms`.
It converges to the measured apogee: the climb left shrinks, and no prediction
is below the highest altitude measured.

- **Sources.** The rocket GPS fixes and the barometer through the fusion (the
  barometer gated as before); the accelerometer (`ACCEL_DATA` from the FC or
  RF board, `motor_prediction::ROCKET_ACCEL_TYPES`) for liftoff and the
  measured thrust; nothing else. No board is asked for anything: only rows the
  station already receives are read.
- **The burn.** The motor is the motor prediction's motor for the loaded fill
  (`motor_prediction::thrust_upload_basis`), else the vehicle model's.
  `set_refined_motor(motor, label)` is the hook for a refined motor model: the
  burn flies it from the next update (and from the start of the next flight).
  The live FlightForge flight on the pad fills it (docs/flightforge-worker.md,
  "Live flight on the pad").
- **Burnout measured** (`live_prediction/burn.rs`). The thrust factor scales
  the motor's thrust but keeps its burn time. Once the accelerometer's axial
  reading has stayed below zero (drag only, so no thrust) for 3 samples in a
  row past half the model's burn, the burn is over. The path then coasts from
  that point even when the model still burns. `inputs.burnout` gives
  `burnout_measured_s` (motor time), `model_burn_s` and `source`.
- **Chamber pressure.** It is not used in flight. The chamber PT
  (`COMBUSTION_CHAMBER_PRESSURE`) is on the ground DAQ and the HTFP stand, not
  on the rocket, so no chamber pressure reaches the station in flight. The
  measured thrust in flight is the accelerometer's.
- **Moved and why.** Each update's `moved` compares the live apogee with the
  update before (`step_m`, `step_reasons`), with the first in-flight update
  (`since_first_m`) and with the pre-flight estimate (`since_preflight_m`,
  `preflight_m`). `causes` holds each cause's share since the first update, in
  metres: `thrust` (the measured thrust factor; the station flies the apogee
  again with the factor before, so this share is computed), `motor` (a new
  motor for the burn), `burnout` (measured), `weather` (re-resolved: flight
  track winds, rocket barometer), `basis` (the climb ended) and `state` (the
  rest: the measured altitude and climb rate). Causes under 0.5 m are left out.
- **Staleness.** The view adds `age_s` (since the newest prediction, station
  clock), `data_age_s` (of the data it started from), `stale_after_s` (3 s)
  and `stale` (older than that: no fresh rocket data, or the predictor
  stopped). The UI shows a stale prediction as stale.
- **Recorded.** Every update's compact entry (`seq`, `created_ms`,
  `from_t_ms`, `apogee_m_agl`, `low_m`, `high_m`, `basis`) is kept in the
  view's `apogee_trace` (this flight, the newest 1200) and written to the
  history in batches: each in-flight record (the first update and every 20th)
  carries `output.apogee` and `output.apogee_trace` (the entries since the last
  record); out of flight the rest goes in one record with
  `output.trace_only: true`. The flight review's `apogee_convergence` reads
  them (docs/apogee-planner.md section 10).
- **Advisory.** Like the rest of this module: it never changes a mode, an
  output, a setting, a fill target or a command, and it is no input to launch,
  ABORT, deployment, valve or link-loss logic (a test replays a flight through
  it with the command channel and the flight state watched).

## Provider burn

The motor prediction block also carries `provider_burn`: the motor provider's burn
(FlightForge when installed, else the built-in model; [motor-provider.md](motor-provider.md))
for the same basis fill, tank temperature, supercharge and pad pressure, with its
provider, motor file and grain, or `reason` when there is none. It is computed in
its own thread; newer conditions cancel a run still going (a FlightForge run is
killed), so the predictor never waits for FlightForge. `motor_setup` is the setup a
prediction uses now (`setup` in `GET /api/station/motor-prediction`).

## Weather sources

The weather every stage flies comes from the station's sources by the flight
predictor's precedence ([flight-predictor.md](flight-predictor.md), "Weather
sources"; `backend/src/sim_weather.rs` collects the inputs):

| Source | What the station collects | Setting |
|---|---|---|
| `system` (station-collected) | the fill system's ground barometer (surface pressure and temperature, through a configurable telemetry channel, while fresh); the rocket barometer, gated (on the pad before Launch; in flight only subsonic below Mach 0.8, not in the burn, away from a deployment and agreeing with GPS altitude; labelled "rocket barometer (gated)"); the winds estimated from the rocket's GPS track (labelled "estimated from flight track") | Station-collected weather |
| `weather_provider` | Open-Meteo: the current surface conditions every few minutes, the winds aloft (pressure levels) once per new model run | Weather provider (internet) |
| `manual` | the manual entry: surface wind, gust, direction, temperature, optional pressure and humidity, and a winds-aloft table by height AGL (speed, direction, optional temperature), stamped with the entry time and the user | Manual weather entry |

Precedence, per layer: (1) measured or estimated from the flight (`system`);
(2) for the surface layer, the fill-system barometer while fresh, then the
rocket barometer on the pad; (3) the newer of the provider's data and the
manual entry (the manual entry wins only when it was entered after the
provider's newest fetch); (4) the model's assumption, stated on the value:
calm, the standard atmosphere for the site, dry air, the surface wind
extrapolated aloft with the power-law shear. A disabled source is ignored and
shown "disabled". Each run records the outcome in `inputs.weather_detail`
(every surface value and winds-aloft layer with its source and age, the
pressure and density altitude, the source states).

**Fill-system ground barometer** (label "fill system barometer"). For the
upcoming fill-system barometer (new hardware, still being designed): no fill
board publishes a barometric pressure or air temperature today, so the
`system` source reads it through a channel mapping that is empty by default
(shown "fill system barometer: not configured"; the surface then comes from
the provider's observation or the manual entry, and the apogee planner's pad
barometer behaviour is unchanged). Once the board publishes its type, set
the pressure's telemetry type, value index and unit (Pa, hPa, kPa or
psi absolute) and the temperature's type and index (°C), and how long a value
stays fresh (default 120 s). The station reads the newest mapped values from
its recent telemetry (never a scan beyond the freshness window). The rocket's
own `BAROMETER_DATA` cannot be picked there: it is the rocket barometer, used
only gated. The rocket's temperature is never used (the tube is not
ventilated).

**Provider refresh.** While the provider source is on, a task of its own
fetches the current surface conditions every *Surface refresh interval*
(default 5 min), checks the provider's model-update metadata (GFS,
`/data/ncep_gfs013/static/meta.json`) at most every 10 min, and fetches the
winds aloft when a newer model run is available, at the latest once the cached
forecast is *Winds-aloft refresh at the latest* old (default 60 min). A failed
fetch backs off (doubling from the interval, at most 30 min); the last good
copies stay on disk (`<data>/apogee_planner/weather_cache.json` for the
forecast, `<data>/sim_weather/provider_cache.json` for the observation and
the schedule) and keep flying offline with their age shown. Requests carry
only the launch site rounded to 0.01°, its altitude and the generic client name
`groundstation-weather/1`. Turning the source off stops all fetching (the
apogee planner's Fetch and its automatic refresh too); until it is set in
Weather it follows the apogee planner's online weather setting. Nothing waits
on a fetch: telemetry, commands and the predictor never do.

### Settings (Settings › Ground Station › Weather)

Served as one generic list, like the station parameters: the three source
toggles, the provider refresh intervals and the fill-system barometer
mapping, plus the manual entry. Editing needs the `simulator_settings`
permission or command permission (which implies it); it grants no command or
action ([application-administration.md](application-administration.md)).
The Simulator page stays view-only for everyone else; editors also reach the
same settings and the manual entry from its weather section.

To set up an offline site: turn *Weather provider (internet)* off, open
*Manual weather entry*, type the surface values and the winds-aloft rows
(height AGL, speed, direction, optional temperature) and save. The entry is
stamped with the time and your user; a newer provider fetch (when the provider
is on) takes over until a newer entry is saved.

## In flight: barometer and GPS

Each path update feeds the barometer/GPS fusion (`flight_predictor::fusion`)
the rocket fixes and `BAROMETER_DATA` samples since the last update, in time
order: the path starts from the fused altitude and vertical rate (barometer
for the smooth short term, GPS for the absolute; a GPS altitude dropout keeps
the barometer; transonic, ejection and spike samples are rejected; a
disagreement is flagged). The drift of each fix feeds the flight-track winds,
and the weather is re-resolved with them and the gated barometer pressure at
most every 2 s (at least every 10 s); the path predictor flies the blended
profile from the next update. The fixes come through one list,
`ROCKET_GPS_TYPES` (`GPS_NAV` from the RF board, `GPS_DATA` from the FC), and
one helper (`gps_fix`): a `GPS_NAV` fix gives the fusion its GNSS velocity
(north/east/down turned into east/north/up, only when the receiver reports its
speed accuracy) and its horizontal and vertical accuracies; a `GPS_DATA` fix is
position only, so its velocity is differenced from the fixes.

## Motor prediction (`backend/src/motor_prediction.rs`)

The status carries one `motor_prediction` block. It is **always computed**, in
every station mode (normal, HITL, test fire, testing, integrated ground test)
and for either run kind, whenever the planner's inputs exist: the run kind only
changes what the UI puts first. It runs in the ground tick (off the async
runtime), cached by its inputs (basis fill to 0.05 kg, pressure to 5 psi, N₂O
temperature to 0.1 °C, target, weather, vehicle, motor fit, learned model):
re-run at most every 10 s when they change and every 15 min regardless. Once a
burn starts (a load-cell ignition, a derived liftoff, or the flight state in
flight) it is held as it was (`frozen`) for 15 min, so the comparison is
against the pre-ignition prediction.

**Basis** (`basis`, each value with its source): the loaded fill (the station's
calibrated fill mass, before launch) with the tank pressure telemetry
(`OX_TANK_PRESSURE`, when at most 60 s old; else the planner's nominal
supercharge); else the applied apogee plan's fill and supercharge; else the
planner's own solution for the target apogee. The N₂O temperature is the
planner's tank-temperature setting, else the resolved surface temperature.
The weather is the live predictor's resolved weather (same precedence).

**The motor** is the planner's: the physics hybrid motor
(`flight_predictor::motor::physics_burn_for_fill`, `hybrid::simulate`) with the
learned residual and the accepted learned impulse correction
(`impulse_correction`), or the impulse-scaling fallback (`motor_model`
`impulse_scaling`) when the planner has no physics motor.

- `curves` (each `id`, `label`, `unit`, `points` [s from the motor's start,
  value], ≤ 101 points): `thrust` (N, with the applied factor), `chamber_pressure`
  (psig at the pad), `tank_pressure` (psig, the blowdown), `ox_mass_flow` and
  `fuel_mass_flow` (kg/s), `of_ratio`, `ox_remaining` (kg of N₂O in the tank).
  The fallback gives the thrust only and says why in `unavailable`.
- `phases`: `liquid_burn_s` and `vapour_burn_s` (the model's, times the
  accepted learned phase correction, `Input::phase_factors`), `total_burn_s`,
  `ignition_s`, `transition_s`, `burnout_s` on the curves' time base, and the
  model's own `model_liquid_burn_s`, `model_vapour_burn_s`,
  `model_transition_s` (where the liquid runs out in the model burn,
  `hybrid::Summary::liquid_end_s`). Ignition and burnout are 5 % of peak
  thrust (`model_learning::burn_phases`).
- `markers`: `ignition`, `transition` (the model's), `transition_predicted`
  (only when the learned correction moves it) and `burnout`.
- `motor` (scalars `id`, `label`, `value`, `text`, `unit`): total impulse,
  average thrust (impulse over the 5 % burn time), peak thrust, burn time,
  motor class (`text` like `M (90 %)`: A is up to 2.5 N·s and each letter
  doubles), specific impulse (impulse over the propellant used × g₀), oxidiser
  used, fuel burned, oxidiser left at burnout, mean O/F, peak chamber pressure.
- `flight` (the flight model, `flight::fly`, on this motor and the weather):
  apogee AGL, time to apogee (from liftoff), rail exit speed, thrust-to-weight
  at rail exit, max Mach, max dynamic pressure (kPa), max acceleration (g,
  the trajectory's, gravity included), max speed, burnout, landing drift and
  bearing; `landing` (lat/lon). In a test fire the UI heads these "Apogee if
  flown".
- `impulse`: `required_ns`, the total impulse that reaches the target apogee:
  a bisection on the impulse multiple `k` (0.1–4) of this motor rescaled the
  way the flight model rescales a motor to `total_impulse_ns` (`k^e` on the
  thrust axis, `k^(1-e)` on time, `e` the vehicle's
  `impulse_scaling_thrust_exponent`, and with `scale_propellant_with_impulse`
  the propellant times `k`); `required_status` (`ok`, `unreachable_high`,
  `unreachable_low`, `no_target`); `available_ns` (this motor's) and its
  `sigma_ns`; `margin_ns`/`margin_pct` (available − required);
  `fill_for_required_kg` (the fill whose motor gives the required impulse at
  the basis temperature and pressure, inside the planner's fill limits,
  `fill_for_required_status`) and `apogee_at_fill_for_required_m` (that fill
  flown, as a check).
- `sensitivities` (central differences through the whole chain: motor,
  correction, flight): apogee and impulse change `per kg` of fill (±0.1 kg),
  `per °C` of N₂O temperature (±1 °C) and `per 10 psi` of supercharge (±10 psi).
- `warnings`, `unavailable` (what the model could not give, and why),
  `flights` (flights flown), `compute_ms`, `created_ms`.

`summary` holds the compact numbers (`required_impulse_ns`,
`available_impulse_ns`, `margin_ns`, `margin_pct`, `liquid_burn_s`,
`vapour_burn_s`): the Actions tab's pre-fire line and the watch's
`/api/watch/status` `motor` field read it.

### Run kind

`run_kind` (Simulator settings, group *Simulator run*; a select of
`auto`, `flight`, `test_fire`, default `auto`; editing needs
`simulator_settings`, which command permission implies) is separate from the
station mode and the data source. `auto` is a test fire while the 1000 kg
thrust cell sends live finite values (newest at most 2 s old, the layouts'
stand-in timing), or while the station is in Test Fire mode; otherwise a
flight. The block's `run_kind` gives `setting`, `effective`, `reason` (for
example "1000 kg thrust cell (HTFP) live"), `flight_heading` ("Flight" or
"Apogee if flown"), `emphasis` (`motor` or `flight`) and `thrust_cell`
(`live`, `source`, `label`, `age_ms`, `channel`). It is display only: nothing
is computed differently, and HITL data stays real (the SIMULATED flag is
provenance, never the run kind).

The thrust cell is defined once (`motor_prediction::THRUST_CELL`): the DAQ's
`LOADCELL_WEIGHT_KG` (index 0) and the HTFP live stream's KG1000
(`HTFP_LIVE` index 0, which the layouts' `stand_ins` show for it); the DAQ's
is preferred while both are live. The fill cell (`LOADCELL_50_WEIGHT_KG` /
`HTFP_LIVE` 1) and the chamber PT (`COMBUSTION_CHAMBER_PRESSURE` / `HTFP_LIVE`
4) are defined next to it for the overlays. A test checks them against the
burn report's channel definitions and the layout.

`overlays` (always computed when the model gives the curve): `thrust` (kg, the
thrust cell's channel), `tank_weight` (kg change relative to ignition, the
fill cell; on the stand the fill cell also unloads as the thrust lifts the
rocket) and `chamber_pressure` (psig, the chamber PT), each with its
`channel`, `predicted` and `measured` points with the `measured_label` (the board the series came from) (s from ignition; measured from
the station's own buffers, aligned at the load cell's ignition) and the
predicted `transition_s`.

### Measured thrust

`measured` carries both measured sources whenever their inputs exist, in every
mode, and which one is active:

- `load_cell`: the thrust cell after tare. The readings are binned (0.05 s
  medians); ignition is the first bin 20 kg above the median of the 3 s to
  0.5 s before it, and that median is the tare (on top of any zero the DAQ
  applied). Thrust = (reading − tare)·g₀; the total impulse integrates it from
  ignition; the burn time is the time above 5 % of peak; the burn is
  `complete` once the thrust has stayed under 5 % for 1 s. Only that ends a
  burn. When no sample has come for 5 s and the thrust had not fallen (under
  5 % for at least the last 0.2 s of the data), `data_ended` is true and the
  first note says "Data ended during the burn" and when: the impulse and the
  peak are then lower bounds, there is no burn time and no knee, and neither
  value is held against the prediction. The `label` next to
  `measured_thrust_source` then ends in ": data ended during the burn".
- `trajectory_weather`: thrust derived from the rocket's data and the weather
  (below).
- `measured_thrust_source`: `load_cell` while the cell is live, else
  `trajectory_weather` when there is a derived burn, else a load-cell burn
  measured earlier, else `none`; `label` is the human label ("Measured: 1000 kg
  thrust cell (HTFP)" / "Derived from trajectory and weather").
- `comparison`: predicted against the active source (`id`, `label`, `unit`,
  `predicted`, `measured`, `error` = measured − predicted, `error_pct`): total
  impulse, burn time, liquid burn, vapour burn, liquid→vapour transition from
  ignition, peak thrust.

Each measured burn has `source`, `label`, `complete`, `data_ended`, `ignition_ms`,
`curve` (s from ignition, N), `total_impulse_ns`, `peak_thrust_n`,
`burn_time_s`, `transition_s`, `liquid_burn_s`, `vapour_burn_s` and `notes`.
The liquid→vapour knee is the burn report's detector
(`burn_report::phases::detect`, docs/apogee-planner.md section 8.1) on the
measured thrust and, when the station has it, the ox tank pressure; it runs
once the burn is complete. A measured burn is shown for 6 h, or until the
next one.

**Derived from trajectory and weather.** Along the flight path

```text
IMU:        F = m(t)·f + D                  (f: the accelerometer's specific force)
kinematic:  F = m(t)·dv/dt + D + m(t)·g·sin γ
D = ½·ρ(h)·v²·Cd(M, Re, thrusting)·A
```

- acceleration: the rocket accelerometer (`ROCKET_ACCEL_TYPES`: `ACCEL_DATA`
  from the FC or RF board, the station's split of `IMU_DATA`; its
  axial component is the axis that reads the most on the pad, +1 g there, so
  it turns negative in the coast; without pad samples the magnitude stands in)
  when it arrives at 2 Hz or more over the burn, else the
  speed from the GNSS velocity (`GPS_NAV` with a known speed accuracy) or the
  barometer's climb rate, differenced and smoothed (±0.15 s; the curve is computed 0.5 s past its end and never into the newest 0.5 s of data, so neither end is a one-sided estimate);
- `m(t)`: the vehicle's dry mass plus the propellant left on the predicted
  motor's own curve, with the difference between the fill loaded (the
  station's fill mass before launch) and the predicted fill depleted at the
  predicted burn fraction;
- `ρ`, the speed of sound and viscosity: the standard atmosphere shifted to
  the resolved weather (the same precedence as the predictor, the gated rocket
  barometer included) at the barometric altitude; the wind is taken out of
  the GNSS velocity for the airspeed;
- `Cd` and `A`: the vehicle model the predictor flies
  (`flight::drag_coefficient_with`, power-on while the predicted motor burns);
- `γ`: the path angle from the velocity (the launch tilt when only the climb
  rate is known).

Liftoff is the accelerometer above 1.5 g on two samples in a row, else the
climb rate above 5 m/s; the curve is placed on the time from ignition with the
predicted liftoff delay, and starts at liftoff (thrust below the weight on the
rail is not observable). `form` says which form was used. `impulse_band_ns`
spans the drag coefficient ±10 % and the loaded mass ±0.2 kg; sensor noise is
not in it (integrating the accelerometer averages it, but a biased or
saturated accelerometer is not caught). A test flies the predictor's own model
forward from a known motor and rebuilds its post-liftoff impulse within 5 %
(accelerometer) and 10 % (velocity only).

After the burn, the burn report and the flight review carry the same
comparison from their own data (`comparison`, `measured_thrust_source`,
`measured_thrust_label`; the report's prediction is the calibrated model for
the fire's fill and ignition tank pressure, now with its `liquid_burn_s`,
`vapor_burn_s` and `transition_s`).

## History

Each run is a record in `<data>/live_prediction/history.jsonl` (bounded):
`id`, `stage`, `seq` (in flight), `created_ms`, `flight_id` (the active
recording file), `model_version`, `model_source`, `predicted`, `label`,
`inputs` (the predictor's `Inputs`, with `sources` and `weather_detail`; in
flight `sample`, `altitude`, `rocket_barometer`, `weather`, `weather_detail`,
`state_sigma`, `boost` (the burn tracker: `liftoff_ms`, `liftoff_source`
(`accelerometer` or `climb_rate`), `accel_samples`, `accel_last_ms`, `axis`,
`thrust_factor`, `thrust_updates`)),
`collected` (ground stages: `fill_kg`, `fill_source`, `tank_pressure_psi`,
`tank_pressure_age_s`, `tank_temp_c`, `tank_temp_source`, `dry_mass_kg`,
`wet_mass_kg`, `motor_model`, `vehicle`, `model_version`, `model_source`,
`compute_ms` (the run's time on the station)),
`output`. Targets are
recorded when their inputs change, estimates on each re-run, the path on its
first update and every 20th, the landing area when its source changes and
every 5 min.

The Flight Review compares these records with the flight
(`prediction_accuracy` of `GET /api/flight_review/recording/{id}` without a
range; docs/apogee-planner.md section 10, "Prediction accuracy"): it reads the
file, never writes it, matches records by `flight_id` to the files the reviewed
recording covers (a capture's `source_segments`) and by time to the flight, and
compares each stage's apogee, maximum speed and landing point with the review's
actuals (the in-flight records' error over `seq`). An actual the review does not
have is shown "not recorded". Because the file is bounded, the records of an old
flight may have been dropped (the review then says there is no matching history).

## Landing and recovery

`backend/src/live_prediction/recovery.rs`.

- **In flight.** The map's `landing_area` layer is the loss-of-signal
  module's live estimate once it is fresh (under 10 s old). That module
  computes it every 2 s while the signal holds, from the measured winds under
  the canopies and the measured descent (docs/flight-plans.md, "In-flight
  data"). The layer holds its landing point and its 95 % ellipse, labelled
  "Predicted landing area (in flight, measured winds)". The loss-of-signal
  view's `tracking` carries the same ellipse as `landing_area`. The order is:
  the post-landing area, then the fresh in-flight estimate, then the
  pre-flight zone.
- **After landing.** `recovery` (null before the station has a landed
  position):
  - `landed` {`lat_deg`, `lon_deg`, `radius_m`, `source`, `last_fix`};
  - `drift_from_pad` {`distance_m`, `bearing_deg`};
  - `preflight` (the pre-flight prediction: `lat_deg`, `lon_deg`,
    `distance_m` and `bearing_deg` from it to the landing, and `inside_area`,
    whether the rocket landed inside its 95 % area);
  - `in_flight` (the last in-flight estimate, the same fields plus
    `computed_ms`);
  - `from_station` {`distance_m`, `bearing_deg`, `source`}. The source is the
    ground station's GPS, else the launch site, labelled "launch site (no
    ground station position)";
  - `note`, `label` `SIMULATION`, `advisory` true.

  Bearings are from north. It is advisory only: map layers and text, never an
  input to recovery firing or any command.
- **Landing trace (drift over time).** Every 5 s, from launch until the next
  fill or arming, the station keeps each landing estimate as it comes, with
  `source`, `label`, `t_ms`, `lat_deg` and `lon_deg`. The sources are:
  - `in_flight_estimate`: the live estimate from the measured winds;
  - `flightforge`: the live FlightForge flight with the measured inputs;
  - `post_landing`: re-run from the last fix with the latest winds.

  An unchanged estimate is kept again only after 60 s; at most 600 entries are
  kept. Once the rocket's GPS fixes it on the ground, each entry gets
  `error_m` and `error_bearing_deg` from the actual landing.
  `recovery.landing_trace` holds {`actual`, `entries`, `note`, `label`}.
  Every post-landing history record carries it as `output.landing_trace`, so
  the flight review's `landing_convergence` shows how the estimate converged
  (docs/apogee-planner.md, prediction accuracy).

## API

| Route | Who | |
|---|---|---|
| `GET /api/live_prediction` | view | status: `label`, `predicted`, `advisory`, `display_unit` (the planner's altitude unit, `ft` or `m`; values stay metres), `layers` (`landing_area`, `predicted_path`), `stage_now`, `flight_state`, `targets` and `estimate` (the newest records), `in_flight` (`seq`, `created_ms`, `compute_us`, `from` (the sample), `prediction` (path and events, flight-predictor.md "In flight"), `apogee` ("Live apogee"), `moved` ("Moved and why"), `age_s`, `data_age_s`, `stale`, `stale_after_s`, `actual_apogee_m_agl` (the FC's maximum once observed: the actual wins, the prediction is a comparison), `altitude` (the fusion's `Altitude`: `gps_msl_m`, `baro_msl_m`, `fused_msl_m`, `vu_mps`, `bias_m`, `mach`, `baro_rejected`, `disagree`, `gps_altitude_dropout`, ages), `inputs` (as the in-flight record's)), `apogee_trace` (this flight's live apogee per update), `landing` (`area`: `source`, `source_label`, `estimate` (`lat_deg`, `lon_deg`, `radius_m`, `moved_m`, `rate_mps`, `last_fix`, `source` with `fix_age_s` or `since_ms`/`elapsed_s`), `polygon`), `overlays`, `history` (summaries, newest first), `motor_prediction` ("Motor prediction" above: `available`, `reason`, `prediction`, `summary`, `run_kind`, `measured`, `overlays`), `flightforge_live` (docs/flightforge-worker.md "Live flight on the pad"), `recovery` ("Landing and recovery"). Also pushed over `/ws` |
| `GET /api/live_prediction/history/{id}` | view | one full record |
| `GET /api/live_prediction/model` | view | the model the station flies now (for `flight-predict --model`) |
| `GET /api/simulator/settings` | view | the Weather settings list: `version`, `revision`, `section` (`weather`), `settings` (each `id`, `label`, `section`, `group`, `type` (`bool`, `integer`, `select`), `unit`, `min`/`max`/`step` (integers), `options` (selects: `value`, `label`, `disabled_reason` when it may not be picked), `default`, `value`, `configured`, `help`, `edit_permission` (`simulator_settings`), `editable`, `updated_at_ms`, `updated_by`), `manual` (the entry or null: `entered_ms`, `entered_by`, `surface` {`wind_mps`, `wind_from_deg`, `gust_mps`, `temp_c`, `pressure_hpa`, `relative_humidity_pct`}, `levels` [{`h_agl_m`, `speed_mps`, `from_deg`, `temp_c`}]), `manual_limits`, `provider` (`enabled`, `name`, `observation`, `observation_age_s`, `aloft_model_run_ms`, `model_run_init_ms`, `model_run_available_ms`, `next_surface_ms`, `next_aloft_ms`, `last_error`, `last_error_ms`, `requests`), `ground_baro` (`configured`, `latest` or `note`), `precedence` (the rules in words), `can_edit` |
| `PUT /api/simulator/settings` | `simulator_settings` (or `send_commands`) | `{expected_revision, values: {id: value \| null}}` (null: back to the default); every value is checked first and one bad value refuses the request (400); a stale revision is 409 with `current`; a change is a station message. Replies with the list |
| `PUT /api/simulator/manual_weather` | `simulator_settings` (or `send_commands`) | `{expected_revision, manual: {surface, levels} \| null}`; the station stamps `entered_ms` and `entered_by`; validated (wind 0–60 m/s, directions 0–360°, temperature −40–60 °C, pressure 500–1100 hPa, humidity 0–100 %, at most 40 rows at distinct heights 10–30000 m AGL, row temperature −90–60 °C). Replies with the list |

`overlays` holds the map overlays (the UI's MapOverlay shape) under their layer
ids: `landing_area` (the post-landing area with a "Last known position"
marker, else the fresh in-flight estimate, else the pre-flight 95 % landing zone) and `predicted_path` (a track
of `[lat, lon, alt MSL]` from the rocket's current state to the ground, with
the predicted event markers). Contract fixtures:
`live-prediction/status` (with a `motor_prediction` block), `live-prediction/record`, `simulator/settings-viewer`,
`simulator/settings-operator`.
