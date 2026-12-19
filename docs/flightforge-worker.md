# FlightForge worker adapter

The station runs FlightForge's JSON-RPC worker for the Simulator's Refine
page and passes FlightForge's task progress to the station's simulation
progress. FlightForge stays a separate program: the station never links it
or copies its files, models or data.

## Starting and checking

1. `flightforge station` `describe` names the worker (`worker.arguments`,
   with `{DATA}` replaced by the FlightForge data folder, `SEDS_FLIGHTFORGE_DATA_DIR`).
2. The station starts it when a feature first needs it, and again after it
   exited. Closing its input stops it.
3. `system.hello` with profile `station` and API 1.6 or newer. The answer's
   `api` and `capabilities` decide which features are on.

`GET /api/flightforge/worker` (view data) shows the worker, its API and each
feature with the API it needs and, when off, why (`reason`). Without
FlightForge, or with an older one, the features are off with the reason and
the rest of the Simulator works as before.

| Feature | Needs | Calls |
| --- | --- | --- |
| `progress`: FlightForge task progress in `/api/sim/progress` | API 1.6, `tasks` | `task.watch` (events), `task.get` |
| `refine`: fit the simple flight model to a recording | API 1.8, `tasks`, `flight_simple`, `flight_refine` | `blob.put`, `flight.submit` (model `simple`), `flights.refine`, `task.watch`, `task.get`, `task.cancel` |
| `manual_refine`: fly chosen drag and mass values | API 1.8, `tasks`, `flight_simple` | `blob.put`, `flight.submit`, `task.watch`, `task.get`, `task.cancel` |

Those, `system.hello` and `system.allow` are the only calls the station
makes. Nothing is relayed from the app to the worker.

## When the worker may compute

The station profile computes nothing without `system.allow`. While a
FlightForge task runs the station sends it every 4 s (valid 10 s): one core
when the station's flight state is Startup, Idle or Landed, or its data is
simulated; no cores, with the reason ("The station is filling.", "The vehicle
is armed for launch.", "The vehicle is in flight."), otherwise. A refine
started before a fill therefore waits until the station is idle again.

## Refine

`POST /api/flightforge/refines {recording_id, run_id, fit?}` (send commands):

1. The run's thrust (`result.series.thrust_n`) becomes the motor file
   (`time_s,thrust_n` CSV); the recording's flight altitude (the flight
   review's `altitude_curve`) becomes the recording (`time_s,altitude_m`).
2. Both go up with `blob.put`. `flight.submit` flies the motor with the
   planner's vehicle (dry mass, diameter, drag scale) and rail, model `simple`.
3. `flights.refine` fits `cd_scale` (default) and/or `dry_mass_kg` to the
   recording. The record keeps the fitted values with their sigma, the
   correlation, the quality (RMS before and after, apogee measured, before
   and after) and the curves.

The progress row is `ff:<refine id>` (kind `refine`, cancellable: Cancel sends
`task.cancel`). Its stages are the station's ("Sending the files to
FlightForge", "Flying the run's motor", "Fitting to the recording"); the
parts done are FlightForge's own counts.

`POST /api/flightforge/refines/{id}/manual {cd_scale?, dry_mass_kg?}` flies
the chosen values (`flight.submit`) and compares the track with the
recording here: both are lined up where they pass max(10 m, 3 % of the
measured apogee), the pad level is taken off, and the RMS is over the climb
to the measured apogee. The last 10 tries are kept in the record's `manual`.

A record left running by a restart reads (and is saved) as interrupted.
Records are in `<data>/flightforge_refine/<id>.json`; deleting one needs an
administrator.

## Refined values

`PUT /api/flightforge/refined {refine_id, method: "fit" | "manual",
manual_index?}` keeps a refine's values as the station's refined values,
labelled `refined` (`<data>/flightforge_refine/refined.json`); `DELETE`
clears them. The station reads them through
`flightforge_worker::refine::refined_values` for the live prediction; nothing
puts them into the planner, a plan or the fill targets by itself.
