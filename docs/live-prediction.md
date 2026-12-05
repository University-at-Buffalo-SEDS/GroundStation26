# Live prediction (`backend/src/live_prediction.rs`)

A background station task that runs the flight predictor
([flight-predictor.md](flight-predictor.md)) on the station's live data in
every station mode, and keeps a run history. The UI's view-only **Simulator**
page and the map show it.

It is advisory: it reads telemetry, the planner's settings and weather, and
writes only its own history file. It never changes the station mode, an
output, a setting, a fill target or a command, and its results are labelled
predictions (`predicted: true`), never simulated data. A failed forecast fetch
or a model error only leaves the last result in place.

## Stages

| Stage | When | Inputs |
|---|---|---|
| `pre_fill_targets` | Startup .. NitrogenFill; re-run when its inputs change (at most every 30 s) and every 15 min | the planner's target apogee, nominal supercharge (the pressure target), tank temperature, weather, vehicle and motor fit |
| `post_fill_estimate` | a loaded fill (> 0.2 kg) from NitrogenFill on, before Launch; re-run when the fill moves 0.05 kg or the tank pressure 10 psi (at most every 10 s) | the station's calibrated fill mass (`latest_fill_mass_kg`), the tank pressure telemetry (`OX_TANK_PRESSURE`, else the nominal supercharge), the rest as above |
| `in_flight` | each rocket GPS fix in flight | the newest fix and the velocity from the fix 1–4 s before it; the phase from the FC (drogue/main) |
| `post_landing` | Landed / Recovery, every 5 s | the newest rocket fix, the loss-of-signal staleness threshold, the loss-of-signal predicted landing, the surface wind |

In flight the path predictor is woken per fix and coalesced: a fix arriving
during a computation leaves one wake-up, so the next run starts from the
newest fix and nothing queues. A new flight (back to a pre-fill state) clears
the last path and landing area.

## Weather

The weather is the planner's (`apogee_planner::flight_weather`: the applied or
last plan's, a newer refreshed forecast, the cache, else the manual entry). With
online weather enabled by an administrator and the source `auto` or
`open_meteo`, the task refreshes the forecast once it is older than 15 min,
backing off 30 min after a failure; offline the cached copy keeps flying and
its age is shown. Winds aloft are the forecast's pressure levels; without them
the surface wind is extrapolated with the power-law shear profile, and the
input snapshot says so.

## History

Each run is a record in `<data>/live_prediction/history.jsonl` (bounded):
`id`, `stage`, `seq` (in flight), `created_ms`, `flight_id` (the active
recording file), `model_version`, `model_source`, `predicted`, `label`,
`inputs` (the predictor's `Inputs`, with `sources`), `output`. Targets are
recorded when their inputs change, estimates on each re-run, the path on its
first update and every 20th, the landing area when its source changes and
every 5 min. These are the records a later comparison against the Flight
Review can read.

## API

| Route | Who | |
|---|---|---|
| `GET /api/live_prediction` | view | status: `label`, `predicted`, `advisory`, `layers` (`landing_area`, `predicted_path`), `stage_now`, `flight_state`, `targets` and `estimate` (the newest records), `in_flight` (`seq`, `created_ms`, `compute_us`, `from` (the sample), `prediction` (path and events, flight-predictor.md "In flight"), `actual_apogee_m_agl` (the FC's maximum once observed: the actual wins, the prediction is a comparison)), `landing` (`area`: `source`, `source_label`, `estimate` (`lat_deg`, `lon_deg`, `radius_m`, `moved_m`, `rate_mps`, `last_fix`, `source` with `fix_age_s` or `since_ms`/`elapsed_s`), `polygon`), `overlays`, `history` (summaries, newest first). Also pushed over `/ws` |
| `GET /api/live_prediction/history/{id}` | view | one full record |
| `GET /api/live_prediction/model` | view | the model the station flies now (for `flight-predict --model`) |

`overlays` holds the map overlays (the UI's MapOverlay shape) under their layer
ids: `landing_area` (the post-landing area with a "Last known position"
marker, else the pre-flight 95 % landing zone) and `predicted_path` (a track
of `[lat, lon, alt MSL]` from the rocket's current state to the ground, with
the predicted event markers). Contract fixtures:
`live-prediction/status`, `live-prediction/record`.
