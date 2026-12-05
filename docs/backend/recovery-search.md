# Recovery search coverage

After landing, an operator starts a **recovery search**. Searchers who opt in
on their phone (or on a watch, through the phone) share their GPS track while
the search runs. The station combines the tracks, each widened by a
configurable **swath width** (how far to either side a searcher can spot the
rocket), into a coverage layer. It reports how much of the predicted landing
area has been searched and which parts have not, so the team does not search
the same ground twice and can see the spots it missed.

Each searcher's swept ground is also published as one shared **searched
area** layer (below): every user's area in their own colour, with who searched
it and when, pushed to every app over the WebSocket.

Code: `backend/src/recovery_search.rs` (session, privacy gating, routes,
persistence), `backend/src/recovery_search/coverage.rs` (the geometry),
`backend/src/recovery_search/searched_area.rs` (the searched-area layer). The
UI side is the Map tab's recovery search panel (the UI repository's
`docs/backend-contract.md`, "Recovery search").

## Privacy

The proximity lock keeps location on the device and sends only an in/out
flag (`docs/proximity-lock.md`). The recovery search is the one feature that
sends a track, so it is narrow and explicit:

- **Opt-in for each device and each session.** A device shares only after its
  user opts in (`POST /api/recovery_search/opt_in` with `sharing: true`). The
  app's per-device setting "Share my searched area during recovery" (off by
  default) is that user's standing consent: with it on, the app sends this
  opt-in by itself when a search starts, and never while no search runs. The
  station records the opt-in for that user and device and returns an
  `opt_in_id`. Every upload must carry the current session id, the device id
  and that opt-in id. Opting in is refused while no search is running.
- **Stoppable at any time.** `sharing: false` is always accepted. It voids the
  opt-in id at once. With `delete_my_track: true` it also deletes that
  device's uploaded track.
- **Refused otherwise.** An upload is refused (409 `search_off`) when no
  search is running, (409 `session_mismatch`) for another session, or (403
  `not_opted_in`) without a valid opt-in. Fixes from before the opt-in (more
  than 2 minutes, for clock skew) are rejected. After a stop, fixes recorded
  **before** the stop are still accepted for 30 minutes, so a searcher who
  was out of signal can upload what they buffered. Nothing recorded after the
  stop is accepted.
- **Session-scoped storage.** Starting a new search drops the previous
  tracks and opt-ins. An administrator can clear the tracks at any time
  (`DELETE /api/recovery_search/tracks`). The tracks live in memory and in
  `recovery_search.json` in the data directory, so a station restart in the
  middle of a search keeps them. They are never written to the telemetry
  database. A replay bundle copies them (below). Station messages name the
  device and user ("Ada's iPhone (ada) is sharing a recovery search track"),
  never a place.
- **What viewers see.** Anyone with view permission sees the searchers' names,
  tracks and the coverage: that is the point of the feature. The status
  never contains device ids or opt-in ids, except the caller's own (`you`,
  requested with `?device_id=`).
- **Display only.** The tracks, the coverage and the searched area are drawn
  for people. Nothing on the station (no sequence, abort, alert or command
  gate) reads them.
- **Local-only track.** A user who does not opt in can still draw their own
  track on their own map. The UI keeps it on the device and never sends it.

## Routes

| Route | Permission | |
|---|---|---|
| `GET /api/recovery_search[?device_id=]` | view | status (below) |
| `POST /api/recovery_search/start` | send commands | optional `{"swath_width_m", "target": {"polygon", "source", "label"}}`; 409 `already_active` |
| `POST /api/recovery_search/stop` | send commands | 409 `not_active` |
| `PUT /api/recovery_search/settings` | send commands | `{"swath_width_m"?: 2–500, "target"?: {...} or null}` |
| `POST /api/recovery_search/opt_in` | view, signed in | `{"device_id", "device_name", "platform"?, "sharing", "delete_my_track"?, "swath_width_m"?}` |
| `POST /api/recovery_search/track` | view, signed in, opted in | a batch of fixes (below) |
| `GET /api/recovery_search/searched_area` | view | the searched-area layer (below); also pushed over `/ws` |
| `DELETE /api/recovery_search/tracks` | admin, or the recovery lead | clears every track (the searched area resets) |
| `GET /api/recovery_search/export[?from_ms&to_ms]` | view | the session with its tracks trimmed to the window, without ids; 404 `no_tracks` when empty |

Start, stop, settings and clear answer with the status. Refusals are
`{"error": text, "code": code}`.

`swath_width_m` on an opt-in is that device's own sweep width (2–500 m; the
user's setting in the app). Without it (or null) the device uses the session's
width. Sending the opt-in again with another width re-buffers that device's
whole track with it.

The **recovery lead** is the signed-in user who started the current search,
while they still hold command permission. The lead or an administrator may
clear the tracks; anyone else gets 403 `forbidden`. The status's `can_clear`
says whether the caller may.

`target.polygon` is `[lat, lon]` points, a closed ring without the first point
repeated, 3–200 points and at most 30 km across. `source` is a lowercase name:
`los_prediction`, `flight_plan` or `manual` (the default when an operator
sets it).

### Upload

```json
{"v": 1, "session_id": "rs-…", "opt_in_id": "…", "device_id": "phone-…",
 "points": [{"seq": 17, "t_ms": 1767225600000, "lat": 31.76, "lon": -102.03, "acc_m": 5.0}]}
```

- At most 500 points per batch and 30 batches a minute per device. Unknown
  fields are rejected.
- **Idempotent.** The station keeps one fix per (user, device, `seq`). A
  retried batch counts as `duplicates`, and a late or out-of-order batch merges
  in place. The coverage orders each track by `t_ms`.
- A fix is rejected when its coordinates are invalid or (0, 0), its accuracy
  is worse than 100 m, or its time is outside the opt-in window.
- Limits: 20,000 fixes per device, 200,000 per session and 64 devices (8 per
  user). Past a limit the reply has `full: true`.
- Reply: `{"accepted", "duplicates", "rejected", "full", "stored_points",
  "max_seq"}`. The device drops what it sent once it gets the reply.

### Status

```json
{"format": "gs26.recovery_search", "version": 1,
 "active": true, "session_id": "rs-…", "started_ms": 0, "started_by": "operator", "stopped_ms": null, "stopped_by": null,
 "cleared_ms": null, "cleared_by": null,
 "accepting_uploads": true, "late_upload_until_ms": null,
 "settings": {"swath_width_m": 30.0},
 "limits": {"swath_width_m": [2.0, 500.0], "max_batch_points": 500, "max_points_per_device": 20000, "max_points_total": 200000,
            "max_devices": 64, "late_upload_grace_s": 1800, "max_accuracy_m": 100.0, "polygon_max_points": 200},
 "target": {"polygon": [[31.76, -102.03]], "source": "los_prediction", "label": "95% landing area", "set_ms": 0, "set_by": "station"},
 "stats": {"percent_covered": 42.5, "target_m2": 250000, "covered_in_target_m2": 106250, "uncovered_m2": 143750, "swath_m2": 180000,
           "cell_m": 3.75, "target_cell_m": 3.75, "searchers": 3, "sharing": 2, "points": 5200, "distance_m": 12400},
 "searchers": [{"id": "26de433f44f4", "name": "Ada's iPhone", "username": "ada", "platform": "ios", "color": "#0ea5e9",
                "sharing": true, "points": 2100, "distance_m": 5100, "first_ms": 0, "last_ms": 0, "opted_in_ms": 0, "opted_out_ms": null}],
 "overlay": {"id": "search_coverage:rs-…", "kind": "search_coverage", "label": "Search coverage 42%", "predicted": false,
             "tracks": [{"id": "searcher:26de433f44f4", "phase": null, "label": "Ada's iPhone", "style": "search", "color": "#0ea5e9", "points": [[31.76, -102.03, null]]}],
             "markers": [],
             "areas": [{"id": "search_swath-0", "kind": "search_swath", "label": "Searched", "polygon": [[31.76, -102.03]]},
                       {"id": "uncovered-0", "kind": "uncovered", "label": "Not yet searched", "polygon": [[31.76, -102.03]]}]},
 "you": {"device_id": "phone-…", "id": "…", "sharing": true, "opt_in_id": "…", "points": 2100, "max_seq": 2100}}
```

- The `stats` area fields and `percent_covered` are null without a target.
- `can_clear` is whether the caller may clear the tracks (above).
- Each searcher has its effective `swath_width_m`. All devices of one user
  share one colour.
- `you` is null without `?device_id=` or for an anonymous caller.
- `overlay` is a MapOverlay (the flight-predict contract) of kind
  `search_coverage`: the tracks and the `uncovered` areas. The searched ground
  itself is the separate `searched_area` layer. Each searcher's track has a stable id and a colour from
  `#0ea5e9 #eab308 #ec4899 #14b8a6 #f97316 #8b5cf6`, and is thinned to 2,000
  displayed points. The coverage itself uses every fix.

### Searched area

`GET /api/recovery_search/searched_area` (view permission; pushed over `/ws`
as a `Resource` of that path, sampled every second and sent on change). The
same document for every reader, cached per change:

```json
{"format": "gs26.searched_area", "version": 1, "session_id": "rs-…", "active": true,
 "cleared_ms": null, "cleared_by": null,
 "users": [{"id": "35cc85dbfc14", "username": "operator", "label": "Searched by operator", "color": "#eab308",
            "devices": 1, "sharing": true, "points": 25, "area_m2": 2725.0, "swath_width_m": [20.0],
            "first_ms": 0, "last_ms": 0}],
 "overlay": {"id": "searched_area", "kind": "searched_area", "label": "Searched area", "predicted": false,
             "tracks": [], "markers": [],
             "areas": [{"id": "searched_area:35cc85dbfc14:0", "kind": "searched_area", "label": "Searched by operator",
                        "color": "#eab308", "user": "35cc85dbfc14", "last_ms": 0, "polygon": [[31.76, -102.03]]}]}}
```

- One entry in `users` per user (case-insensitive username), with every
  device of that user merged: `area_m2` is the union of their tracks, each
  buffered by its device's `swath_width_m` (the distinct widths are listed),
  `last_ms` the newest fix. `id` is a stable hash, never a device id.
- `overlay` is a MapOverlay with the stable id `searched_area` (the map's
  "Searched area" layer). Each area is one piece of one user's swept ground,
  traced like the coverage (weakly simple rings, fill without an outline),
  largest first; only the largest piece of a user carries the label. `color`
  and `user` tie it to its `users` entry; a client shows "searched by X, N
  min ago" from `label` and `last_ms`.
- Overlapping users' areas overlap on the map (each in its colour); the
  coverage percentage counts the union once.
- No session: `session_id` null and no areas. A clear empties it (`cleared_ms`,
  `cleared_by` set). It is persisted with the tracks, survives a restart, and
  a replay bundle's `derived/recovery_search.json` carries it as
  `searched_area`.

#### How a device sends its searched area

A device sends **track points plus its sweep width**, not polygons: the
opt-in carries `swath_width_m`, each upload batch carries sequence-numbered
fixes (above). Points are compact (about 60 bytes a fix after the device's
5 m / 30 s thinning), merge idempotently by `seq`, and let the station
re-buffer and union them exactly; polygons from a phone would overlap,
could not be de-duplicated and would grow with every update. Out of signal
the device queues fixes (bounded, persisted) and uploads them when back;
retried batches count as `duplicates`.

### Target area hook

The loss-of-signal prediction (or a flight plan) sets the predicted landing
area with:

```rust
pub(crate) fn set_target_area(state: &AppState, polygon: &[[f64; 2]], source: &str) -> Result<bool, String>
```

`source` must be a lowercase name other than `manual`. The hook returns
`Ok(false)` and changes nothing when an operator has set a manual area. Remove
that area (`PUT … {"target": null}`) to follow the prediction again. An
operator can also copy the prediction's polygon from the UI ("Use predicted
landing area"), which stores it with source `los_prediction` or `flight_plan`.

## Coverage algorithm

The work is done on a bounded raster in a local east/north frame in metres
(equirectangular around a reference point):

1. Each track is ordered by time and split into segments. A pause of more
   than 120 s or a jump of more than 150 m breaks a segment: a GPS dropout is
   not coverage.
2. A cell is covered when its centre lies within half the swath width of a
   segment (a capsule). Overlapping tracks set the same cells, so nothing is
   counted twice: that is the union.
3. The target polygon is scan-converted onto its own grid. The percentage is
   covered target cells divided by target cells. The remaining target cells
   are the uncovered area.
4. The covered cells (over the extent of all tracks) and the uncovered cells
   are traced into polygons along the cell edges. A component with holes
   becomes one weakly simple ring, cut by a zero-width bridge from each hole up
   to its outer boundary. Any renderer then fills it correctly, and a missed
   patch inside a searched area stays visible as a hole. Rings are simplified
   (Douglas–Peucker, starting at half a cell) to at most 400 points. At most
   64 polygons of each kind are drawn, the largest first. Uncovered specks
   under 2 cells are not drawn, and holes under 8 cells (a gap between two
   overlapping lanes) are filled in the drawing. Both are still counted
   exactly. Renderers should fill these areas without an outline: an outline
   would trace the zero-width bridges.

The cell size is the swath width / 8, clamped to 2–5 m (3.75 m for the
default 30 m swath). It grows only when an area would need more than 250,000
cells, so each grid is bounded. The cost is O(cells + fixes × cells per
capsule). A large search (10 searchers, 8,460 fixes, a 1.2 × 0.6 km area,
114,000 cells) computes in about 34 ms in a debug build on a desktop. Expect
a few milliseconds in release, and roughly three times that on a Raspberry Pi
5. The result is cached per change. The status route recomputes only after a
change and runs off the async runtime.

## Replay bundles

`GET /api/recordings/{id}/bundle` adds `derived/recovery_search.json` when
the session has fixes between the recording's first row and 6 hours after
its last row. The file is the `export` body (the status shape without ids,
with `window`). A bundle without search fixes is unchanged. The UI replay
draws its overlay on the replay map.

## Checks

- `recovery_search::coverage::tests`: a straight track through a rectangle
  (7.5 %), overlapping and half-overlapping tracks (no double counting), lanes
  one swath apart (everything covered), a missed spot inside a loop (bridged
  hole), a GPS gap, no tracks, bounded grids, tracing.
- `recovery_search::searched_area_tests`: two users merged into one layer, a
  colour and label each, per-device sweep widths, a user's devices merged,
  retried batches not changing the layer, refusal while no search runs and
  for bad widths, clearing by the lead or an administrator only, the layer
  surviving a restart and riding in the export, the pushed route.
- `recovery_search::tests`: opt-in gating (no session, no opt-in, a wrong id,
  another user, another session, unknown fields, opting out, anonymous), the
  time window and the late-upload grace, retried and out-of-order batches
  merging to the same coverage, permissions, session scoping and clearing,
  the target hook, the export window and persistence.
- `contract_fixtures` writes `recovery-search/*.json`, including
  `searched-area.json` (two users) and `refused-clear-viewer.json`.
- `large_search_cost` (ignored) prints the timing above.
