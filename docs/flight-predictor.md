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
`stale_after_ms`, `predicted_landing`) and `sources` (per input: `source`,
`age_s`, `note` — the snapshot the page shows is the one the run used).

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

## In flight (`inflight::Predictor`)

One predictor per flight (the vehicle, environment and aero built once).
`update(&Sample) -> Prediction` flies only what is ahead of the sample: a
point-mass coast to apogee (0.05 s steps, at most 60 s) when still climbing,
then the drogue and main descents drifting with the wind profile (0.1 s
steps), to the ground. `path[0]` is the sample itself, so a viewer joins it to
the flown track; behind it the real track always wins.

Sample: `t_ms`, `lat_deg`, `lon_deg`, `alt_msl_m`, `ve_mps`, `vn_mps`,
`vu_mps`, `phase` (`ascent`, `drogue`, `main`, `landed`).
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
