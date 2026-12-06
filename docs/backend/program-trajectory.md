# Mission Live trajectory

Once the rocket leaves the ground, Mission Live (the programme page) shows a 3D
side view of the flight beside the camera: the path each stage has flown, the
predictor's path beyond it, and the flight's events. The station records the
flight and hands it to the page with the programme's delay; the page draws
whatever it is sent (the frontend's `docs/media-and-dashboard.md`, "Trajectory").
Code: `backend/src/media/program/trajectory.rs`.

## Recording

The programme's capture loop (every 250 ms) records one launch cycle:

- **Cycle.** A cycle starts when the station's flight state enters Launch or
  InFlight (Launch..Recovery) and ends when it returns to a ground state; the
  next launch starts a new cycle (`cycle` + 1) and drops the last one. Nothing
  is recorded in a test fire.
- **Points.** The rocket's live position (`antenna::snapshot().rocket`: the RF
  or FC GPS fix, never the saved manual position, at most 3 s old), stamped at
  the fix's own time (receipt time minus its age), so a fix seen on several
  samples is one point. A rocket standing still (under about 1 m within 5 s)
  adds nothing. Points are kept in arrival order with a sequence number; at
  most 20 000.
- **Tracks.** Every point names the stage whose track it is on (`track`). The
  live position is the primary stage's: the last entry of the presentation's
  `vehicle.stages` (`stage-1` without stages). A stage that separates and names a
  `position_sender` gets its own track after its separation, from that sender's
  rocket GPS rows (the station's one list, `live_prediction::ROCKET_GPS_TYPES`,
  `GPS_NAV` from the RF board and `GPS_DATA` from the FC; at most 3 s old).
- **Events**, once per cycle, each with the time the station observed it and
  the latest primary position:
  - `liftoff` at the start of the cycle;
  - `apogee` when the FC's phase (or the station's) reaches Apogee or later,
    placed at the highest point recorded;
  - one recovery event per device in the vehicle geometry's `recovery[]`
    (`docs/vehicle-geometry.md`): kind `drogue` for the role `drogue`, else
    `main`, labelled with the device's name. Observed when the FC's phase
    reaches Descent (drogue) or Reefing (main), or when the station's
    deployment notifications already reported it (`recovery_events.rs`: the
    FC's "PD/PR approx altitude" messages);
  - `separation` for a stage whose `separation` binding reads 0.5 or more
    (id `separation:<stage>`, label "<stage label> separation");
  - `landing` when the flight state is Landed or Recovery.
- **Prediction.** While a cycle runs, the live predictor's in-flight
  prediction (`live_prediction.rs`, docs/live-prediction.md: the status's
  `in_flight`, recomputed from each rocket fix, its path starting at the
  rocket's state) is read in-process and adapted to `PredictedPath` (below):
  `lat_deg`/`lon_deg`/`alt_msl_m` become `lat`/`lon`/`alt_m` (metres MSL),
  times stay on the station clock, the events (`apogee`, `drogue`, `main`) and
  the predicted `landing` become the events. Points out of time order or
  without a valid position are dropped, as are events without a kind; a
  prediction made before the cycle began is ignored. The last 64 predictions
  are kept by their `created_ms`.

## Stage configuration

`vehicle.stages[]` in the presentation (`PUT /api/vehicle_visualization`,
`docs/backend/model-animations.md`) lists the stages bottom first; the last one
is the primary (upper) stage. For the trajectory each stage may carry:

| Field | Meaning |
|---|---|
| `separation` | A telemetry binding that reads 0.5 or more once the stage has separated (as before). |
| `position_sender` | Optional. The sender whose rocket GPS (`GPS_NAV` or `GPS_DATA`) is this stage's position after it separated; without it the stage has no track of its own (its separation is still shown). |

Today's configuration has one stage; the multi-stage path is covered by
`trajectory_tests.rs` and the contract fixture `program/trajectory-two-stage`.

## `GET /api/media-assets/program/state`: `trajectory`

The programme page adds `trajectory_after=<cursor>` (empty the first time) to
its state poll. Only a request with that parameter gets a `trajectory`
(monitors and studio sources never ask, so they never pay for it); a replay
programme gets `null`, and so does a station that has not seen a launch yet.

| Field | Meaning |
|---|---|
| `schema`, `version` | `"gs26.program_trajectory"`, `1`. |
| `cycle` | The launch cycle. |
| `reset` | `true` when the reply starts the cycle from the beginning (no cursor, or one of another cycle): the page drops what it had. |
| `cursor` | `"<cycle>.<seq>"`: send it back as `trajectory_after`. |
| `config` | `liftoff_altitude_m` (30: the height above the pad from which the page treats the rocket as off the ground while the station still says Launch), `stages[]` (`id`, `label`, `separates`, `tracked`), `events[]` (the configured recovery events: `id`, `kind` `drogue`/`main`, `label`, `stage_id`, `deploy_altitude_m` for an altitude deployment, else null). |
| `pad` | The saved pad position `{lat, lon, alt_m}`, or null. |
| `points[]` | `{t_ms, lat, lon, alt_m, track}` (later an optional `velocity_ned` `[n, e, d]` m/s from fixes that report a velocity; the page then uses it as the path's tangent) the page has not had yet, in arrival order, up to the first point newer than the programme's delayed time. A fix that arrives late (older than the last one) still reaches the page once. |
| `events[]` | All events observed at or before the programme's time: `{id, kind, label, stage_id, t_ms, lat, lon, alt_m}`. |
| `predicted` | The newest prediction computed at or before the programme's time: `PredictedPath` plus `computed_ms`, or null. |

`PredictedPath` is `{points: [{t_ms, lat, lon, alt_m}], events: [{kind, t_ms,
lat, lon, alt_m}]}` (times on the station clock; a point or event may name a
`stage_id`, else it is the primary stage's). The page draws a prediction only
beyond the last real point and joins it to the flown path.

Contract fixtures: `program/trajectory` (a climb to apogee, the drogue and a
prediction, the programme 1 s behind) and `program/trajectory-two-stage`.

The page's renderer and the path rules it shares with the maps are served at
`/assets/three/trajectory-view.js` and `/assets/three/trajectory-path.js`
(optional assets: an older frontend has neither and the routes answer 404).
