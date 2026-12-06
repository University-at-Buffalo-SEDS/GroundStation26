# Live prediction (`backend/src/live_prediction.rs`)

A background station task that runs the flight predictor
([flight-predictor.md](flight-predictor.md)) on the station's live data in
every station mode, and keeps a run history. The UI's view-only **Simulator**
page and the map show it.

It is advisory: it reads telemetry, the planner's settings and the weather
sources, and writes only its own history file. It never changes the station mode, an
output, a setting, a fill target or a command, and its results are labelled
predictions (`predicted: true`), never simulated data. A failed forecast fetch
or a model error only leaves the last result in place.

## Stages

| Stage | When | Inputs |
|---|---|---|
| `pre_fill_targets` | Startup .. NitrogenFill; re-run when its inputs change (at most every 30 s) and every 15 min | the planner's target apogee, nominal supercharge (the pressure target), tank temperature, weather, vehicle and motor fit |
| `post_fill_estimate` | a loaded fill (> 0.2 kg) from NitrogenFill on, before Launch; re-run when the fill moves 0.05 kg or the tank pressure 10 psi (at most every 10 s) | the station's calibrated fill mass (`latest_fill_mass_kg`), the tank pressure telemetry (`OX_TANK_PRESSURE`, else the nominal supercharge), the rest as above |
| `in_flight` | each rocket GPS fix in flight | the fused state (barometer and GPS) at the newest fix, the horizontal velocity from the fixes 1–4 s apart; the phase from the FC (drogue/main); the weather with the flight-track winds and the gated barometer |
| `post_landing` | Landed / Recovery, every 5 s | the newest rocket fix, the loss-of-signal staleness threshold, the loss-of-signal predicted landing, the surface wind |

In flight the path predictor is woken per fix and coalesced: a fix arriving
during a computation leaves one wake-up, so the next run starts from the
newest fix and nothing queues. A new flight (back to a pre-fill state) clears
the last path and landing area.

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
only the launch site rounded to 0.01° and the generic client name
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

## History

Each run is a record in `<data>/live_prediction/history.jsonl` (bounded):
`id`, `stage`, `seq` (in flight), `created_ms`, `flight_id` (the active
recording file), `model_version`, `model_source`, `predicted`, `label`,
`inputs` (the predictor's `Inputs`, with `sources` and `weather_detail`; in
flight `sample`, `altitude`, `rocket_barometer`, `weather`, `weather_detail`),
`collected` (ground stages: `fill_kg`, `fill_source`, `tank_pressure_psi`,
`tank_pressure_age_s`, `tank_temp_c`, `tank_temp_source`, `dry_mass_kg`,
`wet_mass_kg`, `motor_model`, `vehicle`, `model_version`, `model_source`),
`output`. Targets are
recorded when their inputs change, estimates on each re-run, the path on its
first update and every 20th, the landing area when its source changes and
every 5 min. These are the records a later comparison against the Flight
Review can read.

## API

| Route | Who | |
|---|---|---|
| `GET /api/live_prediction` | view | status: `label`, `predicted`, `advisory`, `layers` (`landing_area`, `predicted_path`), `stage_now`, `flight_state`, `targets` and `estimate` (the newest records), `in_flight` (`seq`, `created_ms`, `compute_us`, `from` (the sample), `prediction` (path and events, flight-predictor.md "In flight"), `actual_apogee_m_agl` (the FC's maximum once observed: the actual wins, the prediction is a comparison), `altitude` (the fusion's `Altitude`: `gps_msl_m`, `baro_msl_m`, `fused_msl_m`, `vu_mps`, `bias_m`, `mach`, `baro_rejected`, `disagree`, `gps_altitude_dropout`, ages), `inputs` (as the in-flight record's)), `landing` (`area`: `source`, `source_label`, `estimate` (`lat_deg`, `lon_deg`, `radius_m`, `moved_m`, `rate_mps`, `last_fix`, `source` with `fix_age_s` or `since_ms`/`elapsed_s`), `polygon`), `overlays`, `history` (summaries, newest first). Also pushed over `/ws` |
| `GET /api/live_prediction/history/{id}` | view | one full record |
| `GET /api/live_prediction/model` | view | the model the station flies now (for `flight-predict --model`) |
| `GET /api/simulator/settings` | view | the Weather settings list: `version`, `revision`, `section` (`weather`), `settings` (each `id`, `label`, `section`, `group`, `type` (`bool`, `integer`, `select`), `unit`, `min`/`max`/`step` (integers), `options` (selects: `value`, `label`, `disabled_reason` when it may not be picked), `default`, `value`, `configured`, `help`, `edit_permission` (`simulator_settings`), `editable`, `updated_at_ms`, `updated_by`), `manual` (the entry or null: `entered_ms`, `entered_by`, `surface` {`wind_mps`, `wind_from_deg`, `gust_mps`, `temp_c`, `pressure_hpa`, `relative_humidity_pct`}, `levels` [{`h_agl_m`, `speed_mps`, `from_deg`, `temp_c`}]), `manual_limits`, `provider` (`enabled`, `name`, `observation`, `observation_age_s`, `aloft_model_run_ms`, `model_run_init_ms`, `model_run_available_ms`, `next_surface_ms`, `next_aloft_ms`, `last_error`, `last_error_ms`, `requests`), `ground_baro` (`configured`, `latest` or `note`), `precedence` (the rules in words), `can_edit` |
| `PUT /api/simulator/settings` | `simulator_settings` (or `send_commands`) | `{expected_revision, values: {id: value \| null}}` (null: back to the default); every value is checked first and one bad value refuses the request (400); a stale revision is 409 with `current`; a change is a station message. Replies with the list |
| `PUT /api/simulator/manual_weather` | `simulator_settings` (or `send_commands`) | `{expected_revision, manual: {surface, levels} \| null}`; the station stamps `entered_ms` and `entered_by`; validated (wind 0–60 m/s, directions 0–360°, temperature −40–60 °C, pressure 500–1100 hPa, humidity 0–100 %, at most 40 rows at distinct heights 10–30000 m AGL, row temperature −90–60 °C). Replies with the list |

`overlays` holds the map overlays (the UI's MapOverlay shape) under their layer
ids: `landing_area` (the post-landing area with a "Last known position"
marker, else the pre-flight 95 % landing zone) and `predicted_path` (a track
of `[lat, lon, alt MSL]` from the rocket's current state to the ground, with
the predicted event markers). Contract fixtures:
`live-prediction/status`, `live-prediction/record`, `simulator/settings-viewer`,
`simulator/settings-operator`.
