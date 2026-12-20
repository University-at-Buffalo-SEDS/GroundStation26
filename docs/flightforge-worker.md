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
3. `system.hello` with profile `station` and API 1.6 or newer (versions are
   compared as numbers: 1.10 is newer than 1.9). The answer's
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
| `manual_motor_refine`: burn a motor with chosen factors | API 1.9, `tasks`, `fires`, `adapt` | `fires.adapt` with `values`, `task.watch`, `task.get`, `task.cancel` |
| `coupled_flight`: burn the motor in flight | API 1.10, `tasks`, `flight_simple`, `coupled_flight` | `flight.submit` with `motor`, `inputs`, `nozzle_flow` |
| `targets`: reach a target apogee | API 1.10, `tasks`, `targets`, `coupled_flight` | `targets.solve` (vary `fill`) |
| `target_vary`: solve for the nitrogen or both | API 1.14, `tasks`, `targets`, `target_vary` | `targets.solve` (vary `nitrogen`, `both`) |

`targets.solve`, those, `system.hello` and `system.allow` are the only calls the station
makes. Nothing is relayed from the app to the worker.

## When the worker may compute

The station profile computes nothing without `system.allow`. While a
FlightForge task runs the station sends it every 4 s (valid 10 s): one core
when the station's flight state is Startup, Idle or Landed, or its data is
simulated; no cores, with the reason ("The station is filling.", "The vehicle
is armed for launch.", "The vehicle is in flight."), otherwise. A refine
started before a fill therefore waits until the station is idle again. The one
exception is the live flight on the pad (below): during the fill it gets one
core while it is the only FlightForge task and its setting is on. Armed,
Launch, InFlight and Aborted always get none.

## Live flight on the pad

`backend/src/flightforge_worker/live.rs`. The Simulator setting **Live
FlightForge flight on the pad** (`live_flightforge`, Run group, off by
default) turns it on. While the flight state is Startup, Idle or Fill, every
5 s the station reads the measured values: the loaded fill, the tank pressure
and the N2O temperature (the motor prediction's basis, each with its source),
the FlightForge motor chosen for the motor provider, and the launch-site
weather (as New flight's default). When one of them moves (fill 0.05 kg, tank
pressure 10 psi, temperature 0.5 °C, wind 1 m/s, motor or weather source) and
no live flight is running, FlightForge flies one (`flight.submit` coupled with
the motor package and those inputs, the rocket's vehicle and rail). Only one
flight runs at a time and it always flies the newest values. Values that move
while it flies start one more flight from the values at its end. Nothing
queues. A flight that fails waits for the values to move again.

The finished flight's burn at the pad's pressure (`curves.pad_thrust_n`)
becomes the live in-flight predictor's motor (`live_prediction::set_refined_motor`,
labelled "Live FlightForge flight: …"), but only while the values still match
and the station is still on the pad. The predictor adds the thrust gained with
altitude itself, so the in-flight curve is not used, which would count it
twice. When the values move past the last flight's, the station's own motor
comes back until the next flight ends. Off the pad nothing new flies, and the
burn keeps the motor it had at arming.

`GET /api/live_prediction` carries `flightforge_live`: `enabled`, `setting`,
`state` (`off`, `ready`, `running`, `idle` with `reason`), `pending` (the
values moved since the last flight), `latest` (the newest flight:
`format` `gs26.flightforge_live_flight`, `id`, `label`, `created_ms`,
`ended_ms`, `state`, `error`, `inputs` {`motor`, `fill_kg`, `tank_psig`,
`tank_c`, `sources`, `weather`, `weather_label`}, `result` (the flights
summary without `track`, plus `burn` {`time_s`, `pad_thrust_n`,
`flight_thrust_n`}), `used_for_burn`), `flights` (older ones, at most 19),
`label` `SIMULATION`, `advisory` true. Each flight also appears in Simulation
progress (kind `live_flight`).

It is advisory only. It reads telemetry and settings and changes only the
prediction's motor. It is no input to a fill target, Launch, ABORT,
deployment, valves or recovery, and it sends no radio traffic.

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

## Flights in FlightForge (coupled)

`POST /api/flightforge/flights {run_id, nozzle_flow?}` (send commands) flies a
finished flight run through FlightForge with the planner's vehicle and rail.
How the motor burns (`basis`):

- `coupled`: the worker has `coupled_flight` (API 1.10) and the run's motor
  is a FlightForge motor package. The station sends the package and the
  run's inputs (fill as `oxidizer_mass_kg`, supercharge as `nitrogen_to_psig`,
  tank temperature as `tank_temperature_c`), no motor file: FlightForge burns
  the motor in the air of the heights it flies through and repeats until the
  apogee moves less than its tolerance. No static-fire run is needed.
  `nozzle_flow` is `attached` (FlightForge's default) or `separated`.
- `pad_curve`: an older worker, or a run with the built-in motor. The run's
  thrust curve (burnt at the pad's pressure) is uploaded and flown, and
  `basis_reason` says why, for the app to show.

The record keeps `result {basis, basis_reason, apogee_m, coupled {passes,
converged, model, last_change_m, tolerance_m, nozzle_flow, tries},
impulse_ns, pad_impulse_ns, impulse_gain_ns, impulse_gain_percent,
peak_thrust_n, pad_peak_thrust_n, curves, track, model, warnings}`; the
impulse and coupling fields are null for `pad_curve`. Curves and track are
thinned to 300 points. Records are in `<data>/flightforge_flights/`.

The Refine page's flights use the same basis: with a coupled worker and a
FlightForge motor, the run's motor burns in flight there too, and the refine
record says which (`basis`, `basis_reason`).

## New flight (FlightForge's options)

The Flight page's "Fly in FlightForge" opens FlightForge's own New flight for
the run, in its structure and words. `GET /api/flightforge/flight_form?run_id=`
describes it; the app draws what the station sends and knows no value itself.

| Card | Options | Sent as |
| --- | --- | --- |
| (top) | "Thrust from": Motor package (burnt in flight; off with the reason without a coupled worker or a FlightForge motor) or Saved run (the run's pad curve). "Goal": Fly this fill or Reach a target apogee. "Flight name" | `flight.submit` with `motor` + `inputs`, or `motor_file`; a target is `targets.solve` |
| Target apogee | "Target apogee" (m), "Tolerance" (m, blank: FlightForge's 1 %, at least 10 m), "Solve for": N2O fill, Nitrogen, Both (the last two need API 1.14) | `target_apogee_m`, `tolerance_m`, `vary`; the run's inputs go without the quantity solved for |
| Vehicle | "Refined vehicle": The rocket's (the apogee planner's vehicle) or Refined (the kept refined drag scale and dry mass). "Dry mass", "Diameter", "Cd", "Drag scale", "Under drogue", "Under main", "Main opens at" (m above the pad), "Drogue delay". Values outside FlightForge's limits are clamped into them; a blank Cd is FlightForge's own | `vehicle` |
| Launch | "Rail", "Rail tilt", "Azimuth" (the planner's rail). "Weather": Launch weather (the plan on the Launch weather card), The station's weather now (the live predictor's sources: fill-system barometer, provider, manual entry) or Standard air (nothing sent). "Ground", "Wind", "Wind from", "Air", "Pad": a typed value wins; a typed wind flies at every height, so the wind profile is not sent (as in FlightForge) | `rail`, `conditions` (FlightForge's block, each value with its `source`), `wind_profile` (the source's levels above the pad) |
| Nozzle flow | Attached (FlightForge's default) or Separated; only for a coupled flight | `nozzle_flow` |

The record keeps what was sent (`request`) and, of FlightForge's result, its
Flight numbers (`figures`), `phases`, `events`, Weather flown (`weather`),
`notes` (show them plainly, not as warnings), the flight model, the landing as
a position with its distance and bearing from the pad (`landing`) and the
ground track (`ground_track`, at most 300 points) for the map; a target adds
FlightForge's `answer`, `tries` and `limits`. Like every FlightForge result it
is a simulation: nothing in it changes a fill target, a setting or a command.

Not on the station yet:

- FlightForge API gaps: Compare's thrust smoothing, time alignment and
  difference table are computed in FlightForge's own app, not its worker;
  landing `nearest`, `farthest` and `ellipse` stay null in FlightForge (one
  landing point per flight).
- Not relayed by the station: a rocket design (.ork, `rocket`) for `model`
  `auto`/`openrocket` (the station holds no design file, so it flies
  `simple`), the fill model (`fill.model`), static-fire runs (`job.submit`),
  fire import/analysis and adapt-by-fit.

## Motor by hand

`POST /api/flightforge/motor_refines {motor, values, fire?}` (send commands)
burns one of the motors the station's FlightForge offers once with its own
values and once with the typed factors (`fires.adapt` with `values`, API 1.9),
against the newest accepted fire FlightForge holds for it, or `fire`. The
factors are FlightForge's: `injector_cd`, `cstar_efficiency`,
`regression_scale`, `vapor_cd_area_mm2`, each a number above 0; nothing is
fitted. `GET /api/flightforge/motor_refines` lists the factors with labels,
the motors offered and the records; the result keeps FlightForge's
`comparison` (measured, before, after), `factors`, `run_inputs`, `conditions`,
`warnings` and thinned `curves`. Nothing uses the values by itself: they are
a comparison, not a change to the motor, a run or the station.

