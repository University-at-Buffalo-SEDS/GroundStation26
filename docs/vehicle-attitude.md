# Vehicle attitude and heading

The station turns the Flight Computer's attitude estimate into a quaternion in
east-north-up and a compass heading, and serves them as the derived telemetry
type `VEHICLE_ATTITUDE` (`backend/src/vehicle_attitude.rs`). The 2D and 3D maps
and the watches point the rocket by it at all times, at rest on the pad as in
flight; there is no speed gate. Only when no attitude has been received do they
fall back to the GPS course (the last few metres of movement on the maps,
GPS_NAV's ground velocity on the watch).

## Source: the FC's `ASCENT_STATE`

`ASCENT_STATE` values 0..3 are the FC's ascent filter quaternion `w, x, y, z`
(FlightComputer26 `kalman.c`): body to navigation frame, Hamilton convention.

- The navigation frame's z is up (the accelerometer reads +1 g on z on the
  pad). The rocket's nose is body +Z, so the identity quaternion is a rocket
  standing upright; it never reads as upside down on the rail.
- The FC has **no magnetometer**. It starts its yaw at 0 when it calibrates
  (`accel_to_quaternion`), so its navigation +X is wherever its body +X pointed
  (levelled) at that moment. The station parameter **FC heading reference**
  (`fc_heading_reference_deg`, Settings > Ground Station > Flight, card
  Vehicle attitude; [backend/station-parameters.md](backend/station-parameters.md))
  is that direction's true compass bearing. Set it on the pad (the bearing the
  FC's +X faces); the default 0 assumes north.

The real FC reports `ASCENT_STATE` once when it calibrates and then while its
ascent filter runs (Launch to apogee); the station keeps the newest, so a
rocket at rest on the pad shows the attitude it calibrated with.

## `VEHICLE_ATTITUDE`

One row for each `ASCENT_STATE`, from the same sender, stored and streamed like
any telemetry row (`/ws`, history, recordings):

| Index | Value | Unit |
| --- | --- | --- |
| 0..3 | `w, x, y, z`: body to ENU (x east, y north, z up), unit length, `w >= 0` | |
| 4 | heading: true compass bearing, clockwise from north, 0..360 | deg |
| 5 | tilt: the nose's angle from vertical (0 upright) | deg |

The heading is where the nose leans. A rocket within about a degree of vertical
has no lean to speak of, so there the heading is the bearing of the body +X
axis (its roll orientation); between 1° and 3° of tilt the two are blended
smoothly (a smoothstep), so it never jumps. Rolling about the nose does not turn
a leaning rocket's heading.

## Who uses it

- **2D map** (frontend `static/ground_map/`): the rocket glyph is rotated to the
  heading (relative to the map's bearing).
- **3D map** (frontend `station_ui/rendering/three/map-3d.js`): the glyph points
  along the nose as the camera sees it (the quaternion projected on screen;
  looking straight down on an upright rocket, along the heading).
- **Watches**: `GET /api/watch/status` gives the live `rocket` target
  `heading_deg` and `heading_source` (`attitude`, else `gps_course`;
  [backend/watch-direct.md](backend/watch-direct.md)); the phone's watch
  snapshot carries the same keys.

## Testing mode

The software simulator (`backend/src/flight_sim/attitude.rs`) reports a real
attitude with no noise: on the pad a steady 3° rail lean downrange (the drift
bearing, 40°), the same quaternion every report; from Launch a smooth pitch-over
downrange (22° more by apogee) with a slow roll about the nose, held from apogee
on. Tests: `flight_sim/attitude_tests.rs`, `vehicle_attitude/tests.rs`.
