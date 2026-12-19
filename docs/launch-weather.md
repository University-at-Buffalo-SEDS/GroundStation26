# Launch weather

The apogee planner, the Simulator's runs and the live predictor's launch-day
stages can fly the weather for a launch **date, time and place** instead of
"now at the FC launch site". The station keeps one launch plan; it asks
Open-Meteo for that hour and shows where every value came from.

Advisory only. Launch weather feeds predictions and nothing else: no Launch,
ABORT, deployment, valve, sequence or command path reads it, it sends nothing
to a board, it adds no radio traffic and it changes no station state other
than its own plan and cache.

Code: `backend/src/launch_weather.rs` (plan, cache, results, accessors),
`launch_weather/open_meteo.rs` (endpoint, request, reading the answer),
`launch_weather/routes.rs`. API: [backend-contract.md](backend-contract.md#launch-weather).

## The plan

- **Time**: a date and time with its offset (RFC 3339,
  `2027-01-16T09:30:00-06:00`), plus the time zone's name for display. The
  station asks for the nearest whole UTC hour.
- **Place**: a saved place or typed coordinates.
  - `launch_site`: the FC launch site (the configured one, else the FC's
    compiled default);
  - `pad`: the saved pad position (Settings › Positions), when it has an altitude;
  - `ground_station`: the station's own position (live GPS, else the saved one),
    when its altitude is above mean sea level;
  - `rocket`: the rocket's latest live GPS fix (never the manual rocket position);
  - typed latitude, longitude and altitude (m MSL). The altitude is required:
    it decides the pressure.
- **Typed values** (optional): temperature, site pressure (psia), wind speed and
  direction, relative humidity. Each typed value wins over the fetched one and
  is shown as "typed".

Setting the plan needs the `simulator_settings` permission (command permission
implies it), like the other weather inputs. Viewers see the plan and its weather.

## Forecast or archive

The same rule as FlightForge (`gs-sim-core/src/site.rs`):

| Launch day (UTC) | Endpoint | What it gives |
|---|---|---|
| more than 90 days ago | `archive-api.open-meteo.com/v1/archive`, that day | surface, winds at 10 m and 100 m |
| 90 days ago to 16 days ahead | `api.open-meteo.com/v1/forecast`, that hour | surface and pressure levels 1000-500 hPa |
| more than 16 days ahead | none | standard atmosphere and the typed values, said so |

The request holds only the position rounded to 0.01° (about 1 km), the
altitude (`elevation`), the hour or day, the fields, `wind_speed_unit=ms` and
`timezone=GMT`. No names, IDs, station or user data are sent. The client
name is the generic `groundstation-weather/1`. Nothing is fetched while the
weather provider source is off (Settings › Ground Station › Weather).

## Pressure at the site

Weather services mostly show pressure reduced to sea level. Used as the site
pressure it would put every site at sea level, so the station (as FlightForge)
uses `surface_pressure` for the sent elevation. Without it, `pressure_msl` is
converted to the site's altitude with the site's air temperature (lapse 0.0065
K/m); without that temperature the answer has no pressure and is not used. An
answer for another altitude (more than 1 m off) or without the asked hour is
refused. Without any weather the standard atmosphere for the site altitude is
used, labelled `standard_atmosphere`.

The apogee planner's "now" forecast and the provider's current conditions send
the site altitude as `elevation` too, so their `surface_pressure` is the site's.

## Wind profile

Forecast: the pressure levels 1000, 975, 950, 925, 900, 850, 800, 700, 600 and
500 hPa (geopotential height minus the site altitude; levels below or within
50 m of the ground are the model's extrapolation and are skipped), with the
temperature at each level. Between levels the predictor interpolates; above the
top and below the first level it extrapolates the surface wind (power law).
Archive: the 100 m wind only (the archive has no pressure levels); above it the
wind is extrapolated. `wind_profile_note` says which.

## Cache

Answers are kept by their request: rounded position, altitude, hour (forecast)
or day (archive), endpoint. A forecast is used again for 30 minutes, an archive
answer for good. The cache (at most 200 answers, oldest forecasts dropped
first) is saved in `launch_weather/cache.json` in the station's data
directory and survives restarts. Setting the same plan again within 30 minutes
asks nothing.

The weather provider's refresh task also refreshes the plan: an expired
forecast, a result still pending after a restart, an offline result every 5
minutes, a refusal or "too far ahead" once an hour.

## Every result says where it came from

Each value is `{value, source, from, time, fetched}` with FlightForge's source
names (`typed`, `launch_site`, `saved_site`, `ground_station`, `rocket`,
`weather_service`, `standard_atmosphere`, ...). The result adds the endpoint,
the service (`Open-Meteo.com`), the model family, the hour the values are for
(`valid_time`), the newest model run the provider had announced (forecast,
when known), when it was fetched, the exact request and a `status`:

- `fetched`, `cached`: the service's values;
- `stale_cache`: the fetch failed, an older copy is flown (its age is said);
- `offline`: no network; `failed`: the service refused or answered with
  something unusable; `disabled`: the provider source is off; `out_of_range`:
  more than 16 days ahead; `pending`: not fetched yet since the station
  started. These fly the typed values over the standard atmosphere, with a
  plain `note`.

## Who uses it

- **Apogee planner and Simulator runs**: while a plan is set, the plan's
  weather is the planner's weather input whatever its weather source (its
  place and altitude, its hour for the forecast lead time); a Simulator run
  that asks for the manual or cached weather itself (`weather.source`) keeps
  it. The pad barometer is
  not applied over it (it reads now and here). A note in the plan's warnings
  says when it is the standard atmosphere. Clear the plan to go back to the
  planner's own weather source.
- **Live predictor (pre-fill targets, post-fill estimate, advisory in-flight
  prediction)**: on launch day (the plan's hour within 24 h of now) and at the
  FC launch site (within 0.02°), the plan's forecast takes the place of the
  site's own forecast in the weather sources
  ([live-prediction.md](live-prediction.md), "Weather sources"); the
  provider's current conditions, the station's barometers, flight-track winds
  and the manual entry keep their precedence over it. Its label names the
  source, the hour and the fetch age.
- **Accessor for other code** (the in-flight prediction work reads it):
  `crate::launch_weather::current(state) -> Option<LaunchWeather>` (surface in
  `conditions`, profile in `wind_profile`, source and age in `status`,
  `fetched_ms` and `label(now_ms)`; `snapshot()` gives the predictor's
  `Snapshot`), and `crate::launch_weather::prediction_snapshot(state, site)`,
  which applies the launch-day and same-site rule above.

## Where FlightForge reads places

FlightForge's "use the ground station's location" and "use the rocket's last GPS
fix" read `GET /api/launch_weather/places` (viewing permission): the FC launch
site, the saved pad, the station's position with its ground altitude when
known (MSL only), and the rocket's latest live GPS fix with its time
(`time_ms`, station network time) and age. The older `GET /api/antenna/status`
(also viewing permission) serves the same positions with ages only.

## What was ported from FlightForge

From `SEDS-FlightForge` `crates/gs-sim-core/src/site.rs` (Rylan Meilutis,
GPL-2.0-or-later), into `launch_weather/open_meteo.rs`: the `Source`, `Value`,
`Place` and `Conditions` types and their JSON names, `Conditions::update`
(typed values stay), `from_sea_level_hpa` and `standard` (same constants),
`weather_url`'s endpoints and base parameters, and `read_weather`'s checks and
pressure handling. Its tests' recorded answers (`contract/weather-182-m.json`,
`weather-890-m.json`) and expected pressures are reused in
`launch_weather/tests.rs`. The station adds humidity, gusts, the profile aloft,
the endpoint rule's code (FlightForge states the 90-day rule in a comment), the
cache and the HTTP API. Nothing from FlightForge's simulator engine, its
`original/` folder, CEA tables or motor data is used.
