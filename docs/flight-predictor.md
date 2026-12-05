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
  src/motor.rs, n2o.rs  the impulse-scaling motor and N2O properties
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
```

The station keeps only what needs it: the Open-Meteo fetch
(`backend/src/apogee_planner/open_meteo.rs`), the planner's solver (it reads the
station's regulators and learned model), settings, storage and routes. The
backend re-exports the crate's modules under their old paths
(`crate::apogee_planner::{flight, hybrid, hybrid_fit, motor, n2o, weather}`).

## Model (versioned)

`predict::Model`, `format: "seds.flight_predictor.model"`, `version: 1`:
`source`, `vehicle` (the flight model config: vehicle, aero, launch, recovery,
motor, environment), `motor_fit` (impulse fit against fill and mean tank
pressure), `tank_volume_l`, `max_fill_kg` (the solver's range; the station's
Launch mass window maximum), `dt_s`, `wind_sigma_rel`, `wind_dir_sigma_deg`
(the Monte Carlo's 1σ). A newer version or another format is refused. The
station exports the model it flies at `GET /api/live_prediction/model`.

## Inputs and output

`predict::Inputs`: `stage`, `now_ms` (station clock), `site`, `weather` (the
snapshot, winds aloft in `levels`), `tank_temp_c`, `fill_kg` (loaded mass),
`supercharge_psi` (the pressure target, or the tank pressure for an
estimate), `target_apogee_m`, `samples`, `seed`, `recovery` (`last_fix`,
`stale_after_ms`, `predicted_landing`), `sources` (per input: `source`,
`age_s`, `note` — the snapshot the page shows is the one the run used) and
`weather_detail` (optional: what the weather sources gave, below).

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
`apogee_band_m` (`p05`, `p95`), `time_to_apogee_s`, `max_speed_mps`,
`rail_exit_mps`, the nominal landing (`landing_lat_deg`, `landing_lon_deg`,
`drift_m`, `drift_bearing_deg`) and `landing_zone` (95 % ellipse: centre,
`semi_major_m`, `semi_minor_m`, `major_bearing_deg`, `polygon` as `[lat, lon]`).
The Monte Carlo perturbs the surface wind (speed, direction) and the motor
impulse (the fit's σ). The motor model runs once per run, never per packet.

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
and near apogee on the way up (ejection), and as spikes the filter cannot
explain; a disagreement beyond the tolerance is flagged (`disagree`), never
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
