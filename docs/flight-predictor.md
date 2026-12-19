# Flight predictor (`shared/flight_predictor`)

The prediction math as its own crate, with no station runtime (no `AppState`,
database, server or async runtime): the station's apogee planner, flight plans
and live predictor use it, and the `flight-predict` CLI runs the same model
outside the station.

```
shared/flight_predictor/
  Cargo.toml            library + the flight-predict binary (serde, serde_json only)
  src/lib.rs            module list, DEFAULT_TANK_VOLUME_L
  src/flight.rs         the flight model (port of tools/flight_profile): fly, coast_to_apogee, descend, WindProfile
  src/hybrid.rs         the hybrid motor model (the UI's review port copies it)
  src/hybrid_fit.rs     the motor fit to the fire archive (FitInput: one accepted fire)
  src/motor.rs, n2o.rs  the MotorModel interface, the impulse-scaling motor and N2O properties
  src/band.rs           the apogee band: the input-uncertainty table and its propagation
  src/weather.rs        the weather snapshot and the flight environment it gives
  src/sources.rs        the weather sources and their precedence per layer (resolve)
  src/winds.rs          winds-aloft layers with a source, interpolation, flight-track winds, blending
  src/fusion.rs         the in-flight altitude from barometer and GPS, the barometer gate
  src/geo.rs            local ENU geometry, ellipses, rounding, a deterministic RNG, format_age
  src/predict.rs        one prediction run: Model + Inputs -> Output (stages below)
  src/inflight.rs       the per-sample predicted path (Predictor::update)
  src/drift.rs          the landing area after landing (rocket GPS, else surface-wind drift)
  src/model/            the committed vehicle, thrust curve and hybrid model files
  src/bin/flight-predict.rs
  examples/*.json       inputs for each ground stage
  examples/apogee_band_study.rs  the band before/after, its check against full flights, what would narrow it
```

The station keeps only what needs it: the Open-Meteo fetch
(`backend/src/apogee_planner/open_meteo.rs`), the planner's solver (it reads the
station's regulators and learned model), settings, storage and routes. The
backend re-exports the crate's modules under their old paths
(`crate::apogee_planner::{flight, hybrid, hybrid_fit, motor, n2o, weather}`).

## Model (versioned)

`predict::Model`, `format: "seds.flight_predictor.model"`, `version: 2`:
`source`, `vehicle` (the flight model config: vehicle, aero, launch, recovery,
motor, environment), `motor_fit` (impulse fit against fill and mean tank
pressure), `tank_volume_l`, `max_fill_kg` (the solver's range; the station's
Launch mass window maximum), `dt_s`, `wind_sigma_rel`, `wind_dir_sigma_deg`
(the landing Monte Carlo's 1σ) and, from version 2, `physics` (optional: the
physics motor's calibrated `values`, `grain`, `impulse_sigma_rel`; when set
the run flies it, else `motor_fit`). A newer version or another format is
refused; a version 1 model still runs (no `physics`). The station exports the
model it flies at `GET /api/live_prediction/model` (its physics motor without
the learned residual, which stays on the station).

## Inputs and output

`predict::Inputs`: `stage`, `now_ms` (station clock), `site`, `weather` (the
snapshot, winds aloft in `levels`), `tank_temp_c`, `fill_kg` (loaded mass),
`supercharge_psi` (the pressure target, or the tank pressure for an
estimate), `target_apogee_m`, `samples`, `seed`, `recovery` (`last_fix`,
`stale_after_ms`, `predicted_landing`), `sources` (per input: `source`,
`age_s`, `note` — the snapshot the page shows is the one the run used),
`weather_detail` (optional: what the weather sources gave, below) and `band`
(`band::Basis`, what the band's table needs: `fill_tolerance_kg`,
`tank_pressure_measured`, `tank_temp_measured`, `drag_sigma_rel` and
`drag_flights`, `pressure_measured`, `weather_lead_h`, `weather_manual`,
`gust_mps`; `fill_measured` is set by the stage).

`predict::Output`: `format: "seds.flight_predictor.result"`, `model_version`,
`model_source`, `stage`, `created_ms`, `predicted: true` (always: a model
estimate, never measured or simulated data), `label`, `targets`,
`current_fill`, `landing_area`, `warnings`.

Stages:

| Stage | Needs | Gives |
|---|---|---|
| `pre_fill_targets` | `target_apogee_m` | `targets`: `fill_mass_kg` (bisection on the nominal flight at `supercharge_psi`), `pressure_psi`, `reachable`, and the flight of that fill |
| `post_fill_estimate` | `fill_kg` > 0.2 | `current_fill`: the flight of the loaded fill |
| `in_flight` / `post_landing` | `recovery` | `landing_area` |

A flight (`FlightPrediction`): `fill_kg`, `supercharge_psi`, `apogee_m` (AGL),
`apogee_basis` and `apogee_label` (below), `apogee_band_m` (`p05`, `p95`: the
band's ends), `apogee_band` (the band in full, "Apogee band" below),
`motor_model` (`physics` or `scaling`), `impulse_ns`, `time_to_apogee_s`,
`max_speed_mps`, `rail_exit_mps`, the nominal landing (`landing_lat_deg`,
`landing_lon_deg`, `drift_m`, `drift_bearing_deg`), `landing_zone` (95 %
ellipse: centre, `semi_major_m`, `semi_minor_m`, `major_bearing_deg`,
`confidence`, `polygon` as `[lat, lon]`; a Monte Carlo of the surface wind's
speed and direction and the motor impulse) and `trajectory` (the nominal
flight: `points` as `[t_s, east_m, north_m, up_m]` from the pad, every 0.5 s
to apogee and every 5 s under the chutes, and `events`: `kind` (`ignition`,
`liftoff`, `rail_exit`, `burnout`, `apogee`, `drogue`, `main`, `landing`),
`t_s`, `east_m`, `north_m`, `up_m`). The motor model runs once per input
case, never per packet.

**Solved or measured.** For the targets the fill is solved (bisection) so the
nominal flight reaches the target apogee, and the flight then flies that fill
as shown (to 10 g): its `apogee_m` equals the target by construction (to a few
metres), `apogee_basis: "solved_for_target"`, and `apogee_label` says so. It is
not an independent prediction of the target; the band around it is. For the
estimate the loaded fill is flown as measured: `apogee_basis: "loaded_fill"`.

## Motor models (`motor::MotorModel`)

The predictor, the planner and the band fly any `MotorModel`: given the
vehicle config, a GS fill reading (kg), the N₂O temperature (°C), the tank
pressure (psig), the tank volume and an impulse factor, it returns a
`FillMotor` (the thrust curve as `flight::Motor`: time, thrust, propellant,
nozzle; its `impulse_ns`; and `sigma_rel`, the impulse's relative 1σ). It also
names itself (`kind`), says where its 1σ comes from (`sigma_source`, shown in
the band's table) and whether its impulse factor only scales thrust
(`impulse_scales_thrust`: a scaled copy of a burn then stands for a new one).

- `MotorFit` (`scaling`): the measured 2026-11-16 curve scaled to the fitted
  impulse. Its 1σ is the fit (one fire: ±9.8 %), the pressure exponent n
  (prior 0.3 ± 0.2) extrapolated from the fire's self-pressurised ~404 psi to a
  supercharged 750 psi (±10.6 % there) and the fill extrapolation: ±14.7 % at
  7.4 kg and 750 psi.
- `PhysicsMotor` (`physics`, the planner's default): the hybrid model
  (docs/hybrid-motor-model.md) calibrated to the fire's thrust curve and tank
  pressure trace. Its 1σ is the fires' measured impulse (the load-cell budget:
  ±9.8 % for the one fire) and the fitted parameters' spread carried to the
  flight's fill and tank state (`hybrid_fit::parameter_impulse_sigma`: ±2.3 %,
  mostly η_c*): ±10.3 %. The pressure dependence is physics, not a free
  exponent, so it does not carry the scaling model's ±10.6 %.

A new motor (another simulation, a table of curves from an offline script) is
one more `impl MotorModel`: return the curve for the fill and tank state and
its impulse 1σ with its source. `predict::run_with(model, inputs, &motor)` and
the planner fly it; the band, its table and its contributors follow with no
other change.

## Apogee band (`band`)

The band is a **90 % interval** (`band::CONFIDENCE`): the apogee lands in it
with 90 % probability if the inputs are as uncertain as the table states. It
replaces a 40-sample Monte Carlo of the wind and the scaling fit's impulse
(the 5th–95th percentile, which left out drag, mass, fill and the tank).

1. **The input table** (`band::spreads`, each input a 1σ normal and its
   source; `measured` when a sensor or the fill reading gives it):

   | Input | 1σ | Source |
   |---|---|---|
   | `impulse` | the motor's `sigma_rel` | the motor model (above) |
   | `fill` | targets: √(tol²/3 + 0.12²) kg (the cutoff lands uniformly within ±`gse.fill_tolerance_kg`, plus the reading); estimate: 0.12 kg | KG50 noise 0.03–0.1 kg and zero drift ≤ 0.07 kg/min (docs/loadcell-investigation-2026-11.md §2.4), re-tared before the fill |
   | `tank_temp` | 4 °C; 1 °C with a sensor | no tank sensor: the surface temperature stands in |
   | `tank_pressure` | 15 psi (regulator set point); 5 psi (tank PT) | regulator droop and setting; the PT reading |
   | `drag` | 8 % before a flight; after flights their scatter (one flight: 5 %), at least 3 % | the build-up is within 2 % of the .ork's OpenRocket simulations (apogee-planner.md §11); OpenRocket against flights is typically within ±10 % |
   | `dry_mass` | 0.55 kg | the weighed 40.84 kg; whether the ~1.1 kg grain was in it is not recorded (±1.1 kg as 2σ) |
   | `wind` | 1.5 m/s + 0.25 m/s per hour of lead + the gust (manual 2 m/s), the whole profile | the forecast's age or lead (apogee-planner.md §4) |
   | `air_temp` | 1.5 °C + 0.2 °C/h (manual 3 °C) | as above |
   | `air_pressure` | 1.5 hPa; 0.5 hPa from the pad barometer | the forecast; the station's barometer |

2. **The propagation** (`band::compute`): each input is flown at ±z·σ (z =
   1.645 for 90 %), everything else nominal, giving a quadratic response per
   input (the curvature keeps the asymmetry: more impulse gains less than less
   impulse loses). 20 000 Monte Carlo samples of all inputs together over that
   response surface (arithmetic, no flights) give the 5th and 95th
   percentiles. Inputs are independent and add in quadrature, never worst-case.
   Interactions between inputs are not modelled; a test flies 300 full flights
   with every input sampled together and checks the ends agree within 8 % of
   the width (the study: 2215–3785 m from 600 full flights against 2244–3770 m).
   Cost: 2 flights per input plus the nominal (19); with the physics motor only
   the fill and tank inputs need a new burn.

3. **The output** (`band::ApogeeBand`): `confidence`, `low_m`, `high_m`,
   `nominal_m`, `sigma_m` (1σ), `method`, `flights` and `contributors`
   (largest share first: `key`, `label`, `spread` ("±10.3 %"), `source`,
   `measured`, `minus_m` and `plus_m` (the apogee at the input's −1σ and +1σ),
   `sigma_m`, `share` (of the variance, the shares add to 1)).

**Study** (`cargo run --release -p flight_predictor --example apogee_band_study [surface °C]`,
4 °C forecast 2 h ahead, 4 m/s wind, 750 psi, target 3048 m):

| | Motor | Fill | Apogee | 90 % band | Largest shares |
|---|---|---|---|---|---|
| Before (40-sample MC) | scaling | 7.37 kg | 3048 m | 2302–4330 m (7.6k–14.2k ft) | impulse ~100 %, wind ~0 %; nothing else modelled |
| Method only | scaling | 7.37 kg | 3047 m | 1946–4142 m | impulse 97 %, fill 1 %, drag 1 % |
| Now (targets) | physics | 8.35 kg | 3052 m | 2244–3770 m (7.4k–12.4k ft) | impulse 96 %, drag 2 %, fill 1 %, dry mass 1 % |
| Now (loaded fill) | physics | 8.35 kg | 3052 m | 2241–3765 m | impulse 96 % |

What would narrow it (targets, physics): a tank temperature sensor or a
re-weighed dry mass changes the width by < 1 %; a flight calibrating drag to
±3 % by 1 %. The motor impulse is the band: ±5 % impulse (the KG1000 gain
checked against known weights and a second accepted fire) gives 2629–3444 m
(width 816 m, 2.7k ft); ±3 % gives 2764–3318 m (553 m). The measured fill, PT
and barometer do tighten their own inputs (the estimate's table marks them
measured), but they are a few percent of the variance while the impulse is
±10 %.

Compute (this workstation, release): a targets run with the physics motor
(fill bisection, band, landing Monte Carlo, trajectory) takes about 0.12 s, an
estimate 60 ms, a scaling run 30 ms. The station runs it off the async runtime when its inputs
change (at most every 30 s for the targets, every 10 s for the estimate), so a
Raspberry Pi at several times slower stays within a couple of seconds a run.

The planner's own solver (with the regulator caps, the supercharge search and
the learned corrections) stays the source of the fill targets an operator
applies (Settings › Flight › Apogee planner, with its confirmation); the
predictor's targets are shown, never applied.

## Weather sources (`sources`)

`sources::resolve(&SourceInputs) -> Resolved` picks the weather a run flies
from everything the station has, by source and layer, and says where each
value came from. Pure: no clock, no network, no files.

Sources (each enabled or disabled by the station, `Enabled`; a disabled one is
ignored and reported with the note `disabled`):

| Id | What |
|---|---|
| `system` | collected by the station: the fill system's ground barometer (`GroundBaro`: surface pressure and temperature), the rocket barometer that passed the gate (`RocketPressure`, `in_flight` false on the pad), the winds estimated from the rocket's GPS track (`WindLayer`s) |
| `weather_provider` | the fetched forecast (`Snapshot`, winds aloft by pressure level) and the provider's current surface observation (`SurfaceObs`) |
| `manual` | an operator's entry (`ManualEntry`: surface wind, gust, direction, temperature, optional pressure and humidity, a winds-aloft table by height AGL with optional temperature), stamped `entered_ms` and `entered_by` |

Precedence, per layer:

1. measured or estimated from the flight (`system`): in each layer with a
   flight-track estimate, that estimate (blended with the layer below in
   precedence by its weight, `winds::blend`); a flight-track layer centred
   at most 100 m AGL sets the surface wind; the gated rocket barometer's
   pressure at its altitude, reduced to the surface with the column's
   temperature, sets the pressure;
2. for the surface layer: the fill-system ground barometer while fresh
   (`ground_baro_max_age_s`) for pressure and temperature, then the rocket
   barometer on the pad for pressure;
3. the newer of the provider's data and the manual entry, per field: the
   manual entry wins only when it was entered after the provider's newest
   fetch (the observation for the surface when it is newer than the forecast
   hour; the forecast for the layers);
4. the model's assumption, stated in the value's `note`: calm (no wind
   source), no gusts, the standard-atmosphere temperature and pressure for the
   site altitude, dry air, and aloft the surface wind extrapolated with the
   power-law shear (`layers_note`).

`Resolved.snapshot` is the `Snapshot` the run flies (`provider`: `open_meteo`,
`manual`, `flight` or `assumed` after the surface wind's source; an assumed
wind flies the manual entry's larger uncertainty). `Resolved.detail`
(`WeatherDetail`, recorded as `Inputs.weather_detail`): `surface` (per field
`surface_wind`, `wind_from_deg`, `gust`, `surface_temp_c`,
`surface_pressure_pa`, `relative_humidity_pct`: `value`, `source` kind
(`measured`, `estimated`, `forecast`, `manual`, `assumed`), `label`, `age_s`,
`note`), `layers` (winds aloft by height: `h_agl_m`, `speed_mps`, `from_deg`,
`temp_c`, `source`, `label`, `age_s`, and for flight-track layers `samples`
and `weight`), `layers_note`, `sources` (per source: `id`, `label`,
`enabled`, `available`, `used_for`, `age_s`, `note`), `pressure_altitude_m`
and `density_altitude_m` (at the site, humidity included).

## Winds from the flight track (`winds`)

Under a canopy the rocket drifts with the air, so its horizontal GPS velocity
is the wind at its height. `FlightWinds::add(&DriftSample)` bins samples by
150 m of height with a weight: main 1.0, drogue 0.6, and on the way up only
near apogee (|vertical rate| ≤ 20 m/s) at 0.15 (the airframe weathercocks into
the wind while it climbs, so ascent drift is a weak, biased estimate); samples
within 3 s of a deployment, after landing, not finite or above 60 m/s are
rejected (`drift_weight`). `layers()` gives each bin's weighted mean.
`blend(base, layers, now)` lays them over the base profile: a layer of weight
`w` takes `min(1, w / 3)` of its estimate and the rest from the base wind at
that height (labelled "estimated from flight track", with "N % blended with
..." when part base), and base layers inside an estimated bin give way to it.
`wind_at(levels, h)` interpolates layers by components (the nearest layer
beyond either end).

## Barometer and GPS (`fusion`)

`StateEstimator` (one per flight, `FusionConfig`: the site altitude and the
environment's temperature offset and sea-level pressure, and the motor's burn
time from `inflight::Predictor::burn_s`) corroborates the rocket barometer
with GPS: an alpha-beta filter on the barometer altitude (the FC's altitude
above its ground reference on MSL plus a bias) for a smooth altitude and
vertical rate, with the bias pulled to GPS (10 s time constant) while both are
current and within the tolerance (40 m, or 3σ of the GPS altitude when the
receiver reports it). A GPS altitude dropout keeps the barometer and the last
bias (`gps_altitude_dropout` flagged); a rejected or missing barometer leaves
the filter following GPS. Barometer samples are rejected at Mach ≥ 0.8 (from
the estimator's own velocity at its altitude), within 3 s after a deployment
and near apogee on the way up (ejection; never during the burn), and as spikes
the filter cannot explain (more than 10 m plus 60 m/s times the gap from its
prediction, so a single noisy sample cannot kick the vertical rate). The Mach and near-apogee gates use the filter's own
velocity, which only the rejected samples could correct, so either lasting 2 s
with no current GPS altitude restarts the filter on the barometer instead of
freezing it (the apogee wait is then not used again). A disagreement beyond the tolerance is flagged (`disagree`), never
hidden. `altitude(now)` gives `Altitude` (`fused_msl_m`, `vu_mps`,
`gps_msl_m`, `gps_age_s`, `baro_msl_m`, `baro_age_s`, `bias_m`, `mach`,
`baro_rejected`, `disagree`, `gps_altitude_dropout`); `sample(phase)` the
path predictor's state (the newest fix's position, the fused altitude and
vertical rate, the receiver's velocity when the fix carries it, else
differenced over 1–4 s).

`pressure_input(now)` passes the barometer pressure to the weather profile
(`sources`, label "rocket barometer (gated)") only when the newest sample was
used, subsonic below Mach 0.8, not during the burn (liftoff + burn time),
away from a deployment, and its altitude agrees with a current GPS altitude
within the tolerance; otherwise it says why (`BaroReject`). The rocket's
temperature is never used: the tube is not ventilated.

`GpsFix` carries optional `vel_enu_mps`, `h_acc_m` and `v_acc_m` for a
receiver that reports a navigation solution; plain fixes leave them empty.

## In flight (`inflight::Predictor`)

One predictor per flight (the vehicle, environment and aero built once).
`update(&Sample) -> Prediction` flies only what is ahead of the sample: a
point-mass coast to apogee (0.05 s steps, at most 60 s) when still climbing,
then the drogue and main descents drifting with the wind profile (0.1 s
steps), to the ground. `path[0]` is the sample itself, so a viewer joins it to
the flown track; behind it the real track always wins.

Sample: `t_ms`, `lat_deg`, `lon_deg`, `alt_msl_m`, `ve_mps`, `vn_mps`,
`vu_mps`, `phase` (`ascent`, `drogue`, `main`, `landed`). `set_weather`
replaces the environment between updates (the blended profile of the moment);
`environment()` and `burn_s()` feed the barometer fusion.
Prediction: `from_t_ms`, `path` (`t_ms`, `lat_deg`, `lon_deg`, `alt_msl_m`
MSL, `phase`), `events` (`kind`: `apogee`, `drogue`, `main`, `landing`, each
with `t_ms` and position), `apogee_m_agl`, `landing`, `predicted: true`.
Cost: 0.07 ms per update on the development host in release (the
`a_path_update_is_cheap` test prints it); a Raspberry Pi 5 is several times
slower, still far under a telemetry interval.

**The burn and the live apogee.** `update_with(&Sample, Option<&Boost>)` flies
the rest of the burn first while the motor still burns (`flight::ascend`:
thrust along the air-relative velocity, 0.02 s steps, the mass the flight
model's, dry plus the propellant on board), then the coast. The thrust follows
the exhaust back-pressure with altitude, F(h) = F_pad + (p_pad − p(h)) · A_exit
(`inflight::with_back_pressure`, through `Motor::thrust_at` and the flight
model's atmosphere): a physics motor carries its own exit area and the pad
pressure its curve was computed at; a measured or scaled curve takes the exit
area from its nozzle exit diameter (the vehicle model's `nozzle_exit_diameter_m`)
and the pad pressure of the environment flown, so the curve counts as the pad
thrust (a static fire at another site's pressure is not re-referenced). A motor
without an exit diameter flies its curve unchanged (`back_pressure: null`; the
TODO hook is in `with_back_pressure`). The pre-flight flight model applies the
correction to physics motors only, so for a measured curve the in-flight burn
is slightly stronger at altitude than the pre-flight plan; the accelerometer's
thrust factor corrects whatever remains. `Boost`
(`motor_time_s`, `thrust_factor`, `thrust_sigma`, `thrust_source`) comes from
`boost::BoostTracker`: liftoff from the accelerometer's axial reading (the axis
reading the most on the pad, above 1.5 g on two samples in a row), else the
fused climb rate's 15 m/s crossing less the model's time to reach it; the
thrust factor is the measured thrust (mass × axial specific force + drag) over
the model's at the same motor time, averaged over the burn weighted by the
model's thrust (kept within 0.6–1.4; the first 0.3 s and thrust under a quarter
of peak left out), and counts as measured after 3 updates (1σ 4 %, else the
model's 10 %). The motor is the vehicle model's until `set_motor(motor, label)`
supplies a better one (the station's predicted motor for the loaded fill, or a
refined motor model).

`apogee(&Sample, Option<&Boost>, &StateSigma, highest_agl)` gives `LiveApogee`:
`from_t_ms`, `apogee_m_agl`, `band` (the ground band's `ApogeeBand`, "Apogee
band": each input flown at ±1.645σ, 90 %), `basis` (`boost`, `coast`,
`measured`), `apogee_t_ms`, `time_to_apogee_s`, `motor`, `boost`,
`predicted: true`. The band's inputs: the altitude and climb rate now
(`StateSigma` from the fusion, `StateEstimator::state_sigma`: 4 m / 3 m/s with
the barometer in use, GPS with the receiver's velocity 8 m (or its vertical
accuracy) / 2.5 m/s, GPS differenced 10 m / 6 m/s; doubled on a disagreement
or a GPS altitude dropout), the drag (8 %) and, in the burn, the thrust. No
apogee is below the highest altitude measured (`StateEstimator::highest_msl_m`);
once the climb has ended (descending, or a canopy out) the apogee is that
altitude with the altitude's σ as its band. `StateEstimator::latest` gives the
state at the fusion's newest sample (a barometer sample after the newest fix
moves it on), so the path follows every source, not only the fixes.

Replayed on the committed IGT flights (`test-data/igt`, generated mock flights
with sensor noise; no real flight of this vehicle is recorded yet), at their
own rates (barometer 50 Hz, GPS 10 Hz, IMU 100 Hz, an update per fix and at
most every 100 ms): within 8 % one second after burnout, 3 % five seconds
before apogee, 1 % once measured, the band holding the actual apogee at least
80 % of the time from burnout; the noisy and off-nominal flights within 2 %
once measured. Mid-burn the boost flight is within 10 % where a coast from the
same state is several times further off, and with a motor model 15 % short the
measured acceleration cuts the mid-burn error by at least 40 %
(`boost_tests.rs`).

## After landing (`drift`)

The rocket's GPS always wins: while its newest fix is fresh (within the
station's rocket-position staleness threshold, the loss-of-signal timeout,
default 5 s) the landing area is that fix (`source: rocket_gps`, "Rocket GPS
(fix 12s ago)"). Only when it is stale does the drift model take over from the
last good fix (`source: predicted_drift`, "Predicted drift (since 4m 00s ago,
from last fix 4m 00s ago)"), and a fresh fix switches back at once. A last fix
more than 20 m above the site (lost under a canopy) starts the drift at the
loss-of-signal prediction's landing.

The drift is a conservative ground-drag assumption (no measured data for the
airframe): below 4 m/s surface wind nothing moves; above, the rocket moves
downwind at 0.25 × (wind − 4 m/s), for at most 500 m. The radius starts at
10 m and grows by half the distance dragged plus 0.05 m/s.

## CLI

```
cargo run --release -p flight_predictor --bin flight-predict -- \
    --inputs shared/flight_predictor/examples/pre_fill_targets.json \
    [--model model.json] [--out result.json]
```

Without `--model` it flies the committed reference vehicle and fire; with the
station's export (`GET /api/live_prediction/model`) it flies the station's.
Without `--out` it prints the result.
