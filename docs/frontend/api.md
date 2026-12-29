# Frontend API Contract

The UI repository's `docs/backend-contract.md` and `docs/building-a-backend.md`
are the authoritative description of what the frontend calls and expects:
every route and WebSocket message, the minimum backend, degradation rules, the
hard-coding audit, the offline replay file format and the on-device demo
station. Its `tests/test_backend_contract_docs.py` fails when the UI requests an
undocumented route. Where this page and those documents disagree, they win;
this page only adds backend-side detail.

## Active alert causes

The condition journal keeps every occurrence in `records`. A producer can attach a stable `cause_id` to identify the condition that raised it. The pair of issuing `authority` and `cause_id` identifies a cause. Board absence, a board-reported abort and degraded pressure protection have independent IDs even on the same board.

GET /api/alerts/conditions and its WebSocket snapshot include `active_display_occurrence_ids` in record order. A warning whose exact cause also has an active error stays in the journal while the active display uses the higher severity. If the error clears and the warning still exists, the same warning occurrence returns. Acknowledgments, resolved history and unconfirmed conditions retain their own records. A missing cause cannot suppress another alert. Legacy clients and archives can omit both new fields.

## Camera archives and voice chat

Mission links to `/media#recordings-heading` for original camera recordings and
`/radio` for browser voice. Both pages are served by the backend and sign in
independently. Voice opens separately so it can remain connected during dashboard
navigation. No radio hardware commands are involved.

`GET /api/video/recordings?offset=0&limit=50` returns a paginated original MP4 list
with scoped download/playback URLs; it requires live-preview access. See
[recordings](../backend/video-recordings.md). `/api/voice/ws` authenticates a signed-in
session with explicit `permissions.voice_transmit` and view access in its first
message, relays bounded PCM/Opus frames from the talkers on air (at most
`GS_VOICE_MAX_TALKERS`, default 4, of up to `GS_VOICE_MAX_PARTICIPANTS`, default 32),
and provides a participant roster and `floor` state. A client may wait for a place in a
full call (`"wait": true`) and marks automatic rejoins (`"rejoin": true`).
`POST /api/voice/moderation` lets an application administrator kick, mute, deafen or
disable (time-boxed) another participant; the station enforces each one. See
[voice protocol and controls](../backend/crew-voice.md).

Broadcast settings now include `comms_audio_enabled` (default false). Stream
managers can include delayed voice chat audio in the audience program; viewers get only
playback/mute/volume controls. `/api/media-assets/program/audio` accepts a program
ticket and an `after` cursor and releases audio only after the server's broadcast
delay. It cannot be used to transmit. `/api/voice/status` reports current transmit
permission and whether the voice chat audio is included in the broadcast, plus
`stream_deafened` and `can_deafen_stream`.

Broadcast settings also hold `comms_audio_gain_db` and `commentary_audio_gain_db`
(default 0, -24 to +12 dB, 400 outside): the voice chat and commentary levels in the
programme mix, set by stream managers, audited when they change, and applied as the
audio is released (a frame whose peak would clip is limited to full scale). The crew's
call is unchanged. `GET /api/voice/stream-deafen` (stream managers, administrators)
and `POST /api/voice/stream-deafen` `{"deafened": bool}` (administrators) show and
set "Deafen the stream"; see [crew-voice.md](../backend/crew-voice.md), "Deafen the
stream".

## Stream manager

`/api/studio` and `/api/studio/{layouts,scenes,take}` hold the stream
manager's layouts, scenes and Program scene, and list the sources (cameras,
live diagrams, telemetry views, overlays, graphics). The programme page draws
a studio scene in the browser; `scene=` and `source=` on its state route draw
an unaired scene or one source for stream managers.
`/api/studio/obs-key` (`GET`, `POST`) and `DELETE /api/studio/obs-key/{key_id}`
manage the clean OBS source address; only creation and replacement return it
([contract](../backend-contract.md#clean-obs-source)). See
[stream manager](../media/stream-manager.md).

## Live dashboard cadence

Each `/api/dashboard_status` stat now includes backend-owned `binding` metadata
(`data_type`, optional `sender_id`, `index`, `scale`, `offset`). The operator UI
uses these bindings with live WebSocket telemetry, not the slower HTTP snapshot,
to update numerical values. Missing/stale bound data must show unavailable rather
than falling back to an old snapshot. Older backends without bindings retain the
HTTP-value fallback. Bindings are not user-editable controls.

The backend's default telemetry flush is 20 ms; live frontend renders are coalesced
at 16 ms, including Mission/Vehicle views. Neither imposes a 1 Hz FC cap; a 200 ms
source cadence can update values at 5 Hz. Actual arrival rates still depend on board
configuration, radio transport, connection and device load. Delayed streamer views
continue using delayed program values, never live operator telemetry.

## Mission video and vehicle models

The Actions tab retains its manual controls and presents GSE sequence commands in
the same main button area. Ground setup is shown in both Dashboard/state and Mission
before Launch, then removed for flight/recovery. Its only numeric settings are
nitrogen maximum pressure (`nitrogen_target_psi`) and pressure step (`pressure_step_psi`,
default 50). Safety ceiling, zero-offset allowance and hardware panel mapping remain
backend configuration. A local checkable/resettable checklist is informational only.

`POST /api/gse/self-test-confirmation` accepts/returns `{confirmed:bool}`; it requires
SendCommands plus ValveSelfTest authorization. It returns 409 during an active
sequence or when requesting unlock after nitrogen testing begins. The explicit
Actions checkbox and all backend interlocks must permit self-test. Confirmation is
consumed by testing and is not persisted across backend restart.

Streamer mode renders no header/tab navigation. Without playable video it displays
the full-size backend model; with video it displays a corner 2D rocket. Program state
now contains static `model` configuration and delayed `telemetry.model_state`
(`motions`, `attitude`, `orbit`, `clip`). No live phase/binding data is substituted.

Dashboard is the primary single-stage model view; the separate Vehicle tab has been
removed. Settings → General → Viewing mode → Ground Station view restores instruments
and controls on that device. Streamer is available to any viewer from the same settings
section; **Exit streamer** returns to Dashboard. Neither mode grants command access.

`GET /api/dashboard_status` requires `ViewData`, returns `{phase,t_clock,stats}`, and
is polled approximately every 500 ms. Each stat is `{label,value,unit,precision}`;
backend bindings resolve the value, with missing/stale (>5 s) samples represented by
null. Three fields cycle about every five seconds beside state and T clock. Defaults
are RF GPS altitude/latitude/longitude, calibrated tank pressure, fill mass and fill
percentage. Configure them in backend `_presentation.json`, not in a user-facing editor.
Streamer uses the same fields from delayed snapshots, never this live endpoint.

The media endpoints follow the sibling frontend's `docs/backend-api.md`:
`GET /api/live_streams`, `POST /api/live_streams/control`, and
`GET /api/vehicle_visualization`. Streams use `kind: "webrtc"` and a backend-hosted
iframe player. Stream and model asset URLs carry scoped, expiring tickets so
HTML elements do not need bearer headers. Broadcast control requires an
authenticated `stream_master`/`stream_admin` account role or explicit `StreamControl` permission,
persists its revision, and rejects stale updates. Existing telemetry payloads and
bindings are unchanged. See [setup and API details](../backend/video-and-models.md).

Roles are returned in session `roles`, not `session_type`, and never imply hardware
command permission. `/api/live_streams` includes authoritative `can_manage_stream`,
`can_preview_live`, and a scoped `program_url`. Viewers and streamer mode embed the
delayed program; managers/operators retain separate live previews. Broadcast state
adds `delay_seconds` (3–60, default 10). Stream admins assign/revoke existing accounts
through `GET`/`POST /api/stream-roles`. See [broadcast contract and setup](../backend/broadcast-studio.md).

Vehicle configuration adds `motions` for named GLB nodes, phase states and telemetry
bindings. The bundled offline renderer implements rotation, translation, scale and
visibility with interpolation. `POST /api/vehicle_visualization` saves configuration
with hardware/configuration permission, returning `{ "saved": true }`; the existing
PUT returns 204. See [model mappings](../backend/model-animations.md).

Machine-readable examples are in [examples](examples/README.md), mirrored in the
sibling frontend's `docs/api-examples/`. Backend binding/profile configuration is
illustrated by [presentation.example.json](../backend/presentation.example.json).
Its custom settings must be merged into an existing profile, not blindly copied
over broadcast revisions, model selection or operator labels.

This document describes the backend surface the Dioxus frontend depends on to boot, seed state, remain connected, and
render the dashboard correctly.

The goal is not just to list routes. It is to describe what the frontend expects each route to mean, how often it is
used, and what failures degrade the UI.

## Transport Model

The frontend uses two transport paths:

- HTTP for bootstrap, point-in-time reads, layout/config, map config, calibration, and recovery.
- WebSocket for live telemetry, alerts, board state, topology, notifications/messages, action policy, and clock updates.

The frontend is designed to survive reconnects and partial data loss, but a fully working dashboard assumes the backend
exposes the same host for HTTP and WebSocket.

## Base URL and Connection Expectations

- Web builds default to the current browser origin unless overridden by the connection UI.
- Native builds default to `http://localhost:3000` unless overridden.
- The frontend assumes `/ws` is reachable at the same base host as the HTTP API.
- Native builds may intentionally skip TLS verification for local/self-signed deployments.
- Browser geolocation and some secure-browser behaviors work best with HTTPS.

## Startup Flow

On first connection or reconnect, the frontend does roughly the following:

1. Probe the configured base URL.
2. Fetch layout and point-in-time state over HTTP.
3. Seed recent telemetry history and alerts.
4. Seed board status, flight state, network time, topology, notifications/messages, action policy, and GPS.
5. Open the WebSocket.
6. Switch to incremental live updates.

The frontend can tolerate these returning in a slightly different order, but it assumes they all describe the same
backend instance and same mission state.

## Required HTTP Endpoints

### `GET /api/recent`

Purpose:

- Seed recent telemetry rows used by charts, latest-value widgets, and reconnect recovery.

Expected response:

- UI bootstrap: `/api/recent?display=true&max_rows=12000` returns a JSON array
  bounded to 12,000 rows (requested limits clamp to 512–20,000). Each sender/type
  retains its first/latest samples and bucket extrema; sparse pressure streams
  are not displaced by dense load-cell history. This is display sampling only.
- Default/fallback without `display=true`: JSON array of `TelemetryRow`.
- Preferred when the client sends `Accept: application/x-ndjson`: NDJSON stream with one `TelemetryRow` JSON object per line.

Shape:

```json
[
  {
    "timestamp_ms": 1742400000000,
    "data_type": "VALVE_STATE",
    "sender_id": "VB",
    "values": [1.0, 0.0, 0.0]
  }
]
```

NDJSON shape:

```text
{"timestamp_ms":1742400000000,"data_type":"VALVE_STATE","sender_id":"VB","values":[1.0,0.0,0.0]}
{"timestamp_ms":1742400000020,"data_type":"PT","sender_id":"FC","values":[512.4]}
```

Frontend expectations:

- `timestamp_ms` is milliseconds since Unix epoch.
- `data_type` is the primary routing key for widgets and charts.
- `sender_id` must stay stable across frontend/backend/device builds.
- `values` ordering must remain stable for a given `data_type`.
- NDJSON mode uses `Content-Type: application/x-ndjson; charset=utf-8`.
- Each NDJSON line is one complete `TelemetryRow` object followed by `\n`.
- Streamed rows are not wrapped in `[` or `]`.
- Empty history is either an empty NDJSON body or `[]` in array mode.

Failure impact:

- The dashboard still connects live, but charts and latest-value views start cold and reconnects produce visible gaps.

### `GET /api/alerts?minutes=20`

Purpose:

- Seed warning/error history shown in warning and error tabs.

Expected response:

```json
[
  {
    "timestamp_ms": 1742400000000,
    "severity": "warning",
    "message": "GPS fix lost"
  }
]
```

Frontend expectations:

- `severity` is `"warning"` or `"error"`.
- Timestamps must be comparable to telemetry timestamps.

Failure impact:

- Historical alerts are missing until live websocket alerts arrive.

### `GET /api/boards`

Purpose:

- Seed per-board seen/freshness state for connection and diagnostics views.

Expected response:

- `BoardStatusMsg`.

Shape:

```json
{
  "boards": [
    {
      "board": "ValveBoard",
      "sender_id": "VB",
      "seen": true,
      "last_seen_ms": 1742400000000,
      "age_ms": 120
    }
  ]
}
```

Frontend expectations:

- `board` is a board name string; the UI does not restrict it to a fixed set.
- `age_ms` is already backend-computed freshness, not frontend-local RTT.

### `GET /api/layout`

Purpose:

- Provide the top-level tab list and the layout for state/data/network/calibration views.
- Provide the backend-defined action ordering and action presentation hints.

Expected response:

- JSON matching the UI repository's `src/telemetry_dashboard/layout.rs`.

Critical expectations:

- `main_tabs` may only contain IDs the UI knows (any other ID fails layout validation):
    - `state`
    - `connection-status`
    - `map`
    - `actions`
    - `firmware-update`
    - `calibration`
    - `mission`
    - `crew-voice`
    - `stream-manager`
    - `my-dashboard`
    - `media`
    - `live-stream`
    - `vehicle`
    - `messages`
    - `notifications`
    - `warnings`
    - `errors`
    - `data`
    - `detailed`
    - `network-topology`
- Do not list `checklists` or `data-export`: the UI adds those tabs itself and rejects them in `main_tabs`.
- Tab IDs must be unique.
- `launch_capture_window_ms` (set for the served mode, `layout/normalize.rs`): how long after
  the launch-clock anchor the dashboard keeps its launch capture, 30 000 in a test fire and
  600 000 otherwise. Display only. A layout without it (older station, saved file): the app
  uses the same values from `test_fire_mode`.
- `actions_tab.actions` order is authoritative and must be rendered in-order by the frontend.
- Action layout entries may include:
  - `illuminated: bool` to request backend-driven default illumination for that action.
  - `spacer_before: bool` and `spacer_after: bool` to request a visual separator around that action.
- Action layout entries may also include row-flow hints:
  - `new_row_before: bool` and `new_row_after: bool` to force the next action(s) onto a new row.
  - `spacer_row_before: bool` and `spacer_row_after: bool` to insert a blank spacer row before or after an action group.
- Frontend-specific action highlighting should not be hardcoded for particular commands; it should follow backend layout plus live `ActionPolicyMsg` updates.
- Data tab channel labels and boolean label sets must line up with actual telemetry value ordering.
- State widgets must reference valid data types and valid per-value indexes.
- Optional vehicle bindings (`backend/src/layout.rs`; each is omitted when empty and the UI then
  keeps its built-in SEDS value, which the shipped layouts name exactly):
  - `gps: {data_types[], lat_index, lon_index, alt_index}`: the rows that are GPS fixes.
  - `watch_items: [{id, channels:[{data_type, sender_id?, index}]}]`: watch item channels by id;
    `/api/watch/status` reads the same list.
  - `channel_statuses: [{data_type, sender_id?, index, status:{data_type, sender_id?, index},
    labels:{"<integer>": "<text>"}}]`: a status channel that stands in for a reading. Wherever the
    UI shows the reading (dashboard cards, Data readouts, the watch), a status row received with
    the reading (not more than 500 ms before it) whose value is a key of `labels` shows that label
    (e.g. "No sensor") instead of the number. Shipped: `COMBUSTION_CHAMBER_SENSOR_STATUS` 1 = "No
    sensor" for the DAQ chamber pressure (docs/data-pipeline.md "Chamber PT").
  - `live_summary: [{label, unit, decimals, channels:[{data_type, sender_id?, index}]}]`: the
    readings (at most 4, in order) the phone app shows on its lock-screen live status (iOS Live
    Activity, Android ongoing notification) beside the flight state, T-clock and abort state. Each
    shows the newest finite value of its channels as `label value unit` with `decimals` (default 1;
    no unit conversion). The station chooses them; the UI has no built-in list, so a layout
    without it shows no readings there. Loading trims labels and units, drops entries without a
    label or a named channel, keeps the first 4 and caps `decimals` at 6.
  - `stand_ins: [{channel:{data_type, sender_id?, index}, source:{data_type, sender_id?, index}, after_ms?}]`:
    while `channel` has had no finite value for `after_ms` (default 2000), the UI shows `source`'s
    value there, labelled with the source's sender (display only; e.g. the DAQ load cells and
    chamber PT from `HTFP_LIVE`).
  - `actions_tab.controls: [{cmd, label}]`: names of controls that are not layout buttons (the
    HITL interlock toggles, named in `layout_hitl.json` only, since only HITL has those commands).
  - `actions_tab.fill_target_fluids: [{id, label}]`: the `/api/fill_targets` fluids the UI edits,
    in order, with their names.

Failure impact:

- Invalid layouts are rejected or cause degraded UI behavior.
- Layout cache version changes on the frontend can force a reload of default layout ordering.

### `GET /api/calibration_config`

Purpose:

- Provide the calibration-tab UI schema.

Expected response:

- Calibration layout JSON loaded by the backend from `backend/config/calibration_config.json`, or
  from `GS_CALIBRATION_CONFIG_PATH` when set.
- The response includes `capture_target_samples`, top-level backend-supported `fit_modes`, and
  `sensors`.
- Each sensor provides `id`, `label`, `data_type`, `channel`, `fit_color`, `raw_label`,
  `expected_label`, optional `formatter`, optional per-sensor `fit_modes`, and optional
  `sender_id`: the board the calibration tab reads the sensor from (only fresh rows from it).
  The shipped config names `DAQ` for `KG1000` and `KG50` and none for the ox tank PT; without it
  the UI reads a load cell from `DAQ` and any other sensor from any sender.
- `raw_label` is the reading's unit (`V`, `mV`: volts on the wire, shown as V or mV; else raw).
- Optional `store: {id, endpoint}`: the sensor's calibration is in another document than
  `/api/calibration`, loaded with `GET endpoint` and saved with `POST endpoint` in the same shapes
  (the HTFP's channels `htfp_kg1000`, `htfp_kg50`, `htfp_pt` use `/api/calibration/htfp`, its own
  store and revision: docs/integration/htfp-live-ingest.md section 2.6).
- `requires_paired` (a `device_pairing` kind, e.g. `HTFP`) and `pressure_role_labels` are applied
  by the station: a sensor of hardware not paired now is left out of the reply (not disabled), and
  `htfp_pt` is labelled for the HTFP PT's current `pressure_role` ("HTFP Tank PT",
  "HTFP Chamber PT", "HTFP PT (off)").
- `rezero: true` (omitted: false): the tab offers Re-zero for the sensor,
  `POST {store endpoint}/rezero` (load-cell store: `/api/calibration/rezero`). The shipped config
  marks every sensor (docs/backend/calibration-rezero.md).
- `recalibrate_offset` (kg sensors; served from the station parameter `recalibrate_offset_kg`,
  default 2): the tab suggests recalibrating when the channel's drift (how far its zero is from the
  zeros its points were captured against, on the current fit) is larger. Omitted: no suggestion
  (docs/backend/calibration-rezero.md).
- `repeat_points: true` (omitted: false): every capture is kept, also several at the same known
  value, each with `direction` (`up`/`down`) and `at_ms`. Omitted: a known value has one point.
- `capture_limits: {rail_low, rail_high, max_spread, max_settle, outlier_floor, refuse_unsteady}`
  (stored units, volts; omitted: no limits): a sample at or beyond a rail refuses the capture
  (an omitted rail is not checked); a spread (median absolute deviation) or a first-to-last-third
  change over its limit, or more than 10 % outliers (outside `outlier_floor` or 3.5 MAD around the
  median; omitted floor: 1e-6), keeps the point and warns, or refuses it with
  `refuse_unsteady: true`. The shipped config has warning limits for the three HTFP channels; the
  station fills the DAQ load cells' limits (refusing) for their selected input.
- `input: {id, label, connector, needs_calibration}` (DAQ load cells only, served, never read from
  the file): the input selected now and whether it still needs a zero and span. The station also
  sets `raw_label` for it (`mV` on P5 and P6). Values per input: docs/backend-contract.md,
  "Calibration capture limits of the selected input".
- The first of `fit_modes` is the default for a sensor without a saved fit. The HTFP load cells
  offer only `linear` (default) and `linear_zero`: they are read far above their calibration
  weights, where a curve fitted to the low end can be wrong by any amount.
- The frontend must render calibration channels, labels, colors, and regression choices from this
  response. These values are intentionally not hard-coded in the frontend so future sensors can be
  added by backend config.
- When present, `formatter` uses the same shape as the data-tab formatter payload so calibration
  raw values can match the backend-defined display precision.

Supported regression ids:

- `best`
- `linear`
- `linear_zero`
- `parabolic` / `poly2`
- `parabolic_zero` / `poly2_zero`
- `cubic` / `poly3`
- `cubic_zero` / `poly3_zero`
- `quartic` / `poly4`
- `quartic_zero` / `poly4_zero`

Failure impact:

- Calibration UI cannot render correctly even if calibration endpoints exist.

### `GET /api/map_config`

Purpose:

- Tell the map tab the highest native tile zoom level available.

Expected response:

```json
{
  "max_native_zoom": 12
}
```

Failure impact:

- The map still renders, but zoom behavior may be wrong or conservative.

### `GET /api/flight_phases`, `GET /api/terrain/heightmap`, `GET /api/terrain/status`

Purpose:

- The map tab's rocket track coloured by flight phase (2D and 3D), and the 3D
  view's offline terrain and coverage line.

Shapes, sources, attribution and fallbacks: `docs/backend/terrain.md` (and the
UI's `docs/backend-contract.md` section 12).

`GET /api/buildings?lat=&lon=&radius_m=&max_buildings=&encoding=gs26-bldg-v2` (view_data) returns the
offline OpenStreetMap buildings around a point for the 3D view (high-detail
regions only; `available: false` with no bundle), `GET /buildings/15/{x}/{y}.bin`
one raw tile (204 when none; `?encoding=gs26-bldg-v2` too), and `GET /api/credits` (no permission) the
station's credits list for the About page: `docs/backend/buildings.md`. With
`encoding=gs26-bldg-v2` each tile saved with appearance (type, levels, materials,
roof shape, colours) comes as `GSB2`, the rest as `GSB1`; without it the reply is
v1 as before. The recorded equivalent of the
phases is `GET /api/recordings/{id}/replay/trajectory` (`phases`, `events`,
per-point `phase`).

Both documents' `events` hold the phase edges (`liftoff`, `burnout`,
`apogee`, `drogue`, `main`, `landing`, no `label`) and, each with a `label`
for the timeline and the station's message as `detail`:

| `kind` | `label` | From |
| --- | --- | --- |
| `abort` | Abort | a FLIGHT_STATE Aborted report (station or FC; one event per 5 s) |
| `igniter_attempt` | Igniter fire sent | the station's "Igniter fire attempt: …" message |
| `igniter_current` | Igniter current seen | "Igniter fired: current rose to …" |
| `igniter_no_current` | Igniter: no current / Igniter: current not checked | "Igniter fire attempted, …" |
| `fallback` | Thrust fallback: predicted curve | "Thrust stream fallback: …", sent when the FC's GT_THRUST_STATUS turns to Fallback (integrated ground test) |

The live document reads the station's flight log since the latest launch
capture; a recording's reads its `messages` table up to the snapshot. A
client draws any kind that has a `label` (fixture
`flight-phases/live-events`).

`GET /api/recordings/flights` (view_data, stream managers included) lists saved
flights with the replay id of the best data for each (the capture merged with
the FC SD card once it was pulled, else the station's recording), its
`data_source` label, the alternatives, and `can_broadcast` (stream-manager
access). `…/replay/flight`, `…/replay/context` and the programme's recorded
scene state carry the same `data_source`: `docs/saved-data-replay.md`.

Failure impact:

- No phase-coloured track; the 3D view falls back to flat ground with imagery,
  then to the plain reference ground. 2D stays available.

### `GET /flightstate`

Returns the authoritative live state used by command gating and WebSocket
snapshots, with `Cache-Control: no-store`. Recording history is not a live-state
source; an empty recording must not invent Startup. GSE status also includes
`request_gate: {hitl_mode, flight_state, prelaunch, button_interlock_satisfied}`
for diagnosing why a request is unavailable. Diagnostics do not bypass checks.

Purpose:

- Seed current flight state before websocket updates arrive.

Expected response:

- A JSON-serialized `FlightState` enum value, for example:

```json
"NitrousFill"
```

Failure impact:

- The state tab boots in a stale/default state until the backend pushes a live state update.

### `GET /api/launch_clock`

Purpose:

- Seed the launch-clock state used by the top bar on connect and reconnect.

Expected response:

```json
{
  "kind": "t_minus",
  "anchor_timestamp_ms": 1742400000000,
  "duration_ms": 10000
}
```

Clock kinds:

- `idle`: no backend-started countdown is active; `anchor_timestamp_ms` is null and `duration_ms` is the countdown length the next Launch runs (the header shows it, `T- 00:10`). A display value only: the station's stored idle clock has no duration.
- `t_minus`: `anchor_timestamp_ms` is the backend network time when countdown started and `duration_ms` is the countdown length.
- `t_plus`: `anchor_timestamp_ms` is T0 in backend network time and `duration_ms` is null.

Frontend expectations:

- Remaining T-minus time is `duration_ms - (network_now_ms - anchor_timestamp_ms)`, clamped at zero.
- Once `t_minus` starts, the backend preserves the first countdown anchor and ignores repeated launch commands or stale prelaunch state packets that would reset it.
- Once `t_plus` starts, the backend preserves the first T0 anchor and ignores all later attempts to reset it to idle, restart `t_minus`, or re-anchor `t_plus`.
- Clients should keep displaying `T- 00:00.00` at countdown completion until the backend sends `t_plus`.

External clients (the HTFP) read T0 as `anchor_timestamp_ms + duration_ms` for `t_minus` and `anchor_timestamp_ms` for `t_plus`; `duration_ms` is the countdown length, not the time left. Under the simulator's model clock the anchor is null and `duration_ms` is the remaining/elapsed time at the reply. See `docs/integration/htfp-live-ingest.md` section 4.

### `POST /api/ingest/live/HTFP`, `GET /api/ingest/live/HTFP`

Live HTFP load-cell and PT batches (Bearer, `upload_board_data`, a board data upload token works; status needs `view_data` or `upload_board_data`). The PT's `pressure_role` is `ox_tank` (`tank_psi`), `chamber` (`chamber_psi`) or `off`; replies and the status carry `tank_pressure_source` and `chamber_pressure_source`, the status also `pressure_role`. Samples are recorded as `HTFP_LIVE` (sender `HTFP`), their raw volts (feature `raw_volts`) as single-value `HTFP_KG1000_V`, `HTFP_KG50_V`, `HTFP_PT_V`, and both are shown as 20 ms means; they never feed any automatic decision. Replies and the status carry `htfp_calibration_revision` (the station-owned HTFP calibration, `GET /api/ingest/live/HTFP/calibration`), the status also the last batch's `calibration_revision`, `calibration_current` and `value_sources`. The station calibrates the raw volts itself with that calibration (falling back per value to the HTFP's calibrated field) and records the sources as `HTFP_LIVE_SOURCE`; the HTFP uploads its own calibration results with `POST /api/ingest/live/HTFP/calibration` (feature `htfp_calibration_upload`). The status also carries `chamber_stand_in` (TEMPORARY: the HTFP chamber PT is shown as the DAQ chamber pressure now). The UI polls the status once a second for its HTFP stream status card, on the data subtab whose layout `live_ingest_status` is `HTFP` (Data › Loadcell › HTFP in the shipped layouts). Payload, replies and limits: `docs/integration/htfp-live-ingest.md`.

### `GET /api/gps`

Purpose:

- Seed the current rocket GPS point for the map.

Expected response:

```json
{
  "rocket": {
    "lat": 42.9,
    "lon": -78.8
  }
}
```

Frontend expectations:

- `rocket` may be `null`: also when the newest rocket fix has no real position
  (0, 0, not a number, or a `GPS_NAV` fix type 0/1) — never `{lat: 0, lon: 0}`
  (`docs/backend/station-positions.md`).
- Latitude/longitude are decimal degrees.

### `GET /api/network_time`

Purpose:

- Seed backend clock time and feed periodic RTT/clock-delta estimation.

Expected response:

```json
{
  "timestamp_ms": 1742400000000
}
```

Frontend use:

- frontend-to-backend HTTP RTT estimate
- smoothed RTT estimate
- backend clock age
- frontend/backend wall-clock delta
- detailed diagnostics tab

### `GET /api/network_topology`

Purpose:

- Seed the current router/network topology graph and diagnostics tables.

Expected response:

- `NetworkTopologyMsg`.

Frontend expectations:

- `generated_ms` is the backend time the snapshot was created.
- Nodes and links come from SEDSnet discovery rather than a frontend or backend-assumed board topology.
- Node `kind`, `status`, `group`, `sender_id`, and `detail` are rendered directly.
- Node `stats` contains SEDSnet-reported `packets_sent`, `packets_received`, `bytes_sent`, and `bytes_received` counters.
- `link_health[]`: the station's links to the fill system, the AV bay and the RRLS (`{id, label, state, age_ms, stale_after_ms, lost_after_ms, summary, detail}`; `state` is `fresh`, `stale`, `lost`, `idle` or `unknown`; ids `fill`, `av_bay`, `rrls`, `rrls_relay`). Judged from board ages and the recovery radio (`link_health.rs`); the live diagrams bind them as `{"status": "link:<id>"}` and age them between messages with `age_ms` and the limits. See [live-diagrams.md](../live-diagrams.md#link-health). Missing from older stations. Fixture: `backend/tests/contract-fixtures/network-topology/link-health.json`.

### Firmware OTA endpoints

One flow updates every board with any of three kinds: `firmware`, `bootloader` or `full` (bootloader and firmware in
one bundle), or `auto`. Details, the receivers, the refusal rules and the single-bootloader risk:
[firmware-update.md](../backend/firmware-update.md). Writing routes (flash, probe, inspect) need a session with
`send_commands`; a restricted command allowlist must also include `FirmwareUpdate`. Read-only status endpoints require
`view_data`. Only one update or probe may be active at a time. Flash and probe are refused (409) while a sequence or
launch is under way (also when a board reports Abort or a launch phase), and a running transfer is stopped before its
next chunk when that happens; `ota_refusal` in the targets list says why. `auto` sends a bootloader only from a
`.seds` package naming the board; `bootloader` or `full` from a raw bundle is refused (400).

- `GET /api/firmware/targets` lists `FC`, `RF`, `PB`, `VB`, `GB`, `AB` and `DAQ` with discovery, live-OTA support,
  workflow, the reason an entry is unavailable, and:
  - `update_kinds`: `[{kind, state, reason}]` for `firmware`, `bootloader`, `full`; `state` is `available`,
    `needs_acknowledgement` (send the risk header below), `unavailable` or `unknown` (probe first);
  - `receiver`: the board's last STATUS answer, `{protocol: "delta", max_patch_size}` or `{protocol: "slots",
    max_chunk, active_slot, target_slot, target_slot_base, active_app_version, bootloader_version,
    bootloader_copies, bootloader_on_trial}` (`target_slot` null while the running image is an unconfirmed trial;
    `bootloader_copies` 0 or 2), null until asked; `receiver_seen_at_ms`;
  - `ota_refusal`: why every OTA is refused right now, or null.
- `POST /api/firmware/targets/{board}/probe` asks the board's receiver what it takes (STATUS only, nothing written) and
  returns `{board, receiver, receiver_seen_at_ms, update_kinds}`. Errors read `probe refused: …` (409) or
  `probe failed: …`: 409 when another update or probe is active, 503 when the board is not in the address book, 502
  when it does not answer.
- `POST /api/firmware/inspect[?board=VB]` takes a `.seds` body and returns what it holds without contacting a board:
  `{artifact, board, app_version, bootloader_version, bootloader_needs_two_copies, signed, slots: [{slot, slot_base,
  version}], offers_firmware, offers_bootloader, offers_full, bytes}`; `artifact` is `seds_package`,
  `launchcore_delta`, `launchcore_image` or `launchcore_bundle`. With `board`, also `target`, `file_refusal` (e.g. a
  package for another board) and `update_kinds` for this file on that board (from its last STATUS answer).
- `POST /api/firmware/flash/{board}` takes the `.seds` file as the body (`Content-Type: application/octet-stream`) and
  returns `202 Accepted` with a job. Headers: `X-Firmware-Filename` (required, ends in `.seds`);
  `X-Firmware-Update-Kind`: `auto` (default), `firmware`, `bootloader` or `full`;
  `X-Firmware-Accept-Bootloader-Risk: single-copy` to send a bootloader to a board with one bootloader (a power loss
  during that update needs an ST-Link to recover; without the header `auto` leaves the bootloader out and
  `bootloader`/`full` are refused). 400 for a file or kind that cannot work, 409 while refused or busy.
- `GET /api/firmware/updates` returns recent jobs.
- `GET /api/firmware/updates/{id}` returns progress for one job.
- `POST /api/firmware/updates/{id}/cancel` aborts an active transfer and resets its stream (never refused by the gate).
- While an update runs on the VB or AB, `POST /api/command` answers 409 for that board's valve/actuator commands and
  for sequence starts, naming the update; ABORT, Launch, flight-computer commands and the safe directions always pass,
  and a safe direction to that board or an ABORT cancels the update
  ([firmware-update.md](../backend/firmware-update.md#the-interlock-while-an-update-runs)).

Example:

```sh
curl -X POST \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/octet-stream" \
  -H "X-Firmware-Filename: ValveBoard26.seds" \
  -H "X-Firmware-Update-Kind: full" \
  --data-binary @ValveBoard26.seds \
  http://localhost:3000/api/firmware/flash/VB
```

#### Pico-Fi bridge (`PICOFI`)

The Pico-Fi bridge is a target of the same routes
([firmware-update.md](../backend/firmware-update.md#pico-fi-bridge-updates)). Upload, probe and Install are refused
(409) exactly when a board update is (the same check, same reason text); Abort, Confirm and Cancel never are.

- `GET /api/firmware/targets` ends, on a station with a Pico-Fi link, with `{board: "PICOFI", board_label: "Pico-Fi", workflow: "picofi_bridge",
  artifact_kind: "picofi_bundle", discovered, supported, update_kinds, ota_refusal, picofi: {link, connected, status,
  status_seen_at_ms, link_hold}}`. `link_hold`: the boards' last planned-outage hold reports, `[{board, state, code,
  reason, reported_at_ms, expires_at_ms, active}]` (`state` `held`, `ended`, `refused` or `none`;
  [link-hold.md](../backend/link-hold.md)). `status` is the Pico's last answer: `{request, code, result, phase, received, total, version,
  on_trial, reverted, no_bootloader, message}`, `phase` `idle`, `receiving`, `staged`, `failed` or `installing`.
  Without a Pico-Fi link the entry is not listed. With more than one open: `supported: false`,
  `workflow: "unavailable"`, `unavailable_reason` says why, `picofi` left out.
- `POST /api/firmware/flash/PICOFI`: the signed `.pfw` bundle as the body, `X-Firmware-Filename` ending in `.pfw`;
  `202` with a job that ends `staged` (nothing restarts). The same bundle again resumes where the Pico stopped. 400
  for a file that is not a Pico-Fi bundle, 503 when the Pico is not on the link.
- `POST /api/firmware/targets/PICOFI/install`: restarts the Pico into the staged update. Returns the job: `200` with
  `prepared_reboot_unverified`, `409` refused (gate, nothing staged, a Valve or Actuator Board in the topology did
  not confirm it is at rest or is not heard, the Pico refused), `502` no reply. The fill link is down while the Pico
  swaps (estimated 20 to 60 s); the boards' at-rest holds end when it returns, at most after 20 minutes. The job's
  `notes` list the holds.
- `POST /api/firmware/targets/PICOFI/abort`: discards the upload or the staged update (cancels a running Pico-Fi
  upload); `POST /api/firmware/targets/PICOFI/confirm`: confirms a firmware on trial. Both answer
  `{board, picofi}`. For any other board these three routes answer 400.
- `POST /api/firmware/targets/PICOFI/probe`: STATUS only, `{board, picofi, status_seen_at_ms}`.
- `POST /api/firmware/inspect?board=PICOFI`: `{artifact: "picofi_bundle", target, app_version, role, image_bytes,
  bytes, signed}`.

A job has `phase` `queued`, `connecting`, `beginning`, `transferring`, `finishing`, then `prepared_reboot_unverified`
(Pico-Fi uploads: `staged`),
or ends `refused` (nothing written; `message` says why), `failed` or `cancelled`. It also carries `update_kind` (asked
for), `selected_kind`, `protocol` (`delta`/`slots`), `artifact_kind` (`launchcore_delta`, `launchcore_image`,
`launchcore_bundle_bootloader`, `launchcore_bundle_full`), `app_version`, `bootloader_version`, `notes` (e.g. why the
bootloader was left out, or the accepted risk), `receiver`, `bytes_sent`, `total_bytes` (the bytes actually sent, set
once chosen), `progress_percent`, `board_max_bytes` and `message`. `prepared_reboot_unverified` means the board accepted
FINISH; the reboot and running image are not verified ([firmware-update-truth.md](../backend/firmware-update-truth.md)).

### `GET /api/notifications`

Purpose:

- Seed the latest 200 in-memory operator events into Notification Center. Never show these snapshot entries as popups.
- Every notification is information. Only the live `Notification` WebSocket frame pops up; the popup auto-dismisses
  (5 s, paused while the operator hovers, touches, focuses or presses it). Example: the igniter fire attempt notices
  (`docs/igniter-sense.md`): "Igniter fire attempt: Launch command sent; watching the igniter current for 16 s", then
  either "Igniter fired: current rose to X A (estimated)" or "Igniter fire attempted, no current seen: ..." (or
  "..., current not checked: ..."). The station also records each as a message in the recording.

Expected response:

- Array of notification objects.
- Entries render in the frontend Notifications tab.

Shape:

```json
[
  {
    "id": 17,
    "timestamp_ms": 1742400000000,
    "message": "Sequence entered ArmedReady",
    "persistent": true
  }
]
```

### `GET /api/messages`

Purpose:

- Seed the current telemetry/backend message set.

Expected response:

- Array of message objects.
- Entries render in the frontend Messages tab.

Shape:

```json
[
  {
    "id": 41,
    "timestamp_ms": 1742400000500,
    "message": "FC: Flight computer entered ArmedReady",
    "persistent": false
  }
]
```

### `GET /api/action_policy`

Purpose:

- Seed current UI command enable/disable policy.

Expected response:

- `ActionPolicyMsg`.

Frontend expectations:

- The frontend uses this to disable or allow action buttons, not merely to decorate the UI.
- `Abort` is always offered: its control is present with `enabled: true` and never carries
  `disabled_reason`, `attempt_message` or `confirm`, in every phase, mode, lock (launch lock,
  fill mass limit, launch sequence only, an active Valve Board sequence, the proximity lock),
  with keys or software controls off (`key_enabled`/`software_buttons_enabled` false), with
  boards reporting Abort or missing, the station Abort latched, the HITL interlocks off, and on
  an RRLS (primary observation fresh, stale or absent, and in takeover). The station admits a
  manual Abort from every account allowed to send it (`allowed_commands`); clients never grey
  it and hide it only for accounts that may never send it (Rylan, 2026-12-29;
  `sequences::offer_abort`, test `sequences/abort_offered_tests.rs`).
- `controls[].confirm` (absent when none): `{id, title, message, button}`. While
  present, a press shows that dialog first and, if confirmed, sends
  `{"cmd": cmd, "confirm": id}` over the WebSocket (or `{"command": cmd, "confirm": id}`
  to `POST /api/command`); the station refuses the plain press (a warning
  notification on the WebSocket, 409 over HTTP). Today: Nitrogen and Nitrous opens during a seeded FC post-launch hold
  ("Overpressure relief and automatic supply closes are off (FC post-launch hold from
  the recording). Open anyway?"), and `StartFill` while the zero warning applies
  (id `fill_zero_continue`, title "Zero not confirmed", the 50 kg cell's reading in the
  message, button "Continue with this zero"; Back sends nothing). The physical panel
  cannot answer it: its Start fill is ignored with the question as a warning.
- While the fill mass limit locks Nitrous (`fill_mass_limit.refuses_open` in
  `/api/gse/status`), `Nitrous` (when it would open), `StartFill`, `ValveSelfTest` and
  `StartFillDumpTest` are disabled with `disabled_reason` "Tank is at 8.9 kg or more:
  Nitrous is locked until the mass drops". `NitrousClose`, Nitrogen, Dump, Vent, Cancel
  and `Abort` are never affected. With the 1000 kg cell as fill source `StartFill` is
  disabled with the reason too.
- `hitl_launch_reset` (HITL only, absent otherwise): `{"message", "launch_seen_utc_ms", "commands": [..]}`.
  Present after the station saw a Launch in HITL (its "Launch was sent" latch rose, or
  the local flight state entered Launch or a flight state) until a Reset all boards
  completes; it survives a station restart (`backend/data/hitl-launch-not-reset.json`,
  `GS_HITL_LAUNCH_WATCH_STATE`). The boards may still be in the launch state. The app
  shows `message` while it is present and again, as an alert, when one of `commands`
  is pressed: the manual valves (both directions) and the fill and dump test's
  `StartFillDumpTest` and `OpenDumpForTest` (to-do 697; `EndFillDumpTest` is not listed). Presentation only: it never
  enables, refuses, holds or changes a command, and nothing in admission, Launch or
  ABORT reads it (`backend/src/hitl_launch_watch.rs`, to-do 413).
  On an RRLS it is the primary's warning, as the primary reports it in the mirrored
  observation (same `message` and `commands`, the primary's `launch_seen_utc_ms`); it
  stays while that observation is cached, even stale, and is absent with no primary
  observation and during RRLS takeover (to-do 714).
- `command_flags`: `{"<cmd>": {flags}}`, the station's per-command flags, in every
  policy (HTTP, the `ActionPolicy` frame, an RRLS's own policy, takeover). They let the
  clients' generic code decide without naming commands. Only set flags are written; a
  command without an entry has none:
  - `emergency`: the emergency stop (`Abort`). A client may send it even when `controls`
    does not list it, and it keeps the legacy emergency authority on a station that does
    not fence commands by policy epoch.
  - `bypass_proxy`: an RRLS sends it without the primary command link (`Abort`).
  - `blocked_by_board_abort`: disabled while the board-abort snapshot blocks Launch
    (`Launch`, `GroundStationLaunch`, `AdvanceFlightState`, `RewindFlightState`).
  - `phase_step`: that block does not apply while the policy sets `local_phase_controls`
    (`AdvanceFlightState`, `RewindFlightState`).
  - `permission_alias`: the `allowed_commands` entry that grants it (`NitrogenClose` →
    `Nitrogen`, `NitrousClose` → `Nitrous`).

  The same in every mode (`backend/src/sequences/control_flags.rs`). Presentation and
  client routing only: the station checks every command when it arrives, and no flag
  enables or admits anything.

### `GET /api/vehicle/geometry`

ViewData. The station's vehicle generated from its OpenRocket design (apogee
planner import, `GS_VEHICLE_ORK`, else the built-in `SWEET_V6.ork`):
`{"schema":"gs26.vehicle_geometry","version":1,"source":{…},"length_m","diameter_m",
"span_m","profile":[[x,r]…],"sections","nose","fins","internals","tanks","recovery",
"separations","rail_guides","motor","nozzle","parts","svg","warnings"}`, metres from the
nose tip. `ETag` is the source hash (304 on `If-None-Match`). Clients refuse other
schema/version values and draw a generic rocket; they cache the last good reply per
station. Full schema and the named parts: [vehicle geometry](../vehicle-geometry.md).
Fixture: `backend/tests/contract-fixtures/vehicle/geometry.json`. The programme reads it
from `/api/media-assets/program/vehicle-geometry?ticket=` when the state's
`vehicle_geometry_hash` changes; the saved-replay state carries `vehicle_geometry`.

### `GET /api/definitions/version`

ViewData, `Cache-Control: no-store`. `{"layout":"<16 hex>","diagrams":"<16 hex>"}`: a
content hash (FNV-1a 64) of what `GET /api/layout` (before the per-account action
filter) and `GET /api/diagrams` would serve now. An edited layout or diagram file, a
station mode switch or a Settings value the diagrams show (the regulator set
pressures) changes it. The dashboard polls it every 10 s while the page shows and
fetches only a definition whose version changed: the System overview rebuilds a view
only when its topology's content changed (unchanged views keep their SVG and update
values in place), and a changed layout is read again as after a mode switch. A
station without the route (404) is not polled again until the app reloads.
Fixture: `backend/tests/contract-fixtures/definitions/version.json` (hashes pinned to
their format).

### Web bundle caching

The station serves the web dashboard from `frontend/dist/public` with a cache
policy (`bundle_cache`): every HTML response (`/`, `/dashboard`, other SPA
routes) is `Cache-Control: no-cache`, so the browser revalidates the document
on each load and a new frontend build is used on the next load or Reload; files
under `/assets/` whose name carries the build's content hash (`-dxh<hash>`)
are `public, max-age=31536000, immutable`. Responses that set their own
`Cache-Control` (the API, tiles, reports) keep it.

## Optional or Feature-Specific HTTP Endpoints

Telemetry rates are compile-time board settings, not managed network variables.
There is no telemetry-rate HTTP endpoint.

### Simulator runs (`/api/sim/...`)

The Simulator page's runs: `GET /api/sim/catalog` (engines, the station's
motor models, radio-loss choices, defaults, presets, settings and whether
this station may run one, with the reason), `GET/POST /api/sim/runs`,
`GET/PATCH/DELETE /api/sim/runs/{id}`, `POST /api/sim/runs/{id}/stop`,
`POST /api/sim/runs/delete`, `GET /api/sim/runs/{id}/json|csv|bundle`,
`POST /api/sim/runs/import`, `GET/PUT /api/sim/settings`,
`POST /api/sim/presets`, `DELETE /api/sim/presets/{id}`. View needs
`view_data`; everything that starts or changes a run needs `send_commands`,
and a run starts only on a station whose data is simulated (409 with the
reason otherwise). Every document is labelled `SIMULATION`. Shapes, engines
and retention: `docs/simulator-runs.md`; fixtures `sim/catalog`,
`sim/catalog-refused`, `sim/runs`, `sim/run-flight`, `sim/run-ground-test`.

### Calibration source information

The 1000 kg input is selected like the 50 kg input: settings catalog id
`kg1000_input` ("1000 kg input", `calibration_edit`), `GET` and `POST
/api/calibration/kg1000_input` with `{"input":"amp1"|"p5_differential"}`
(409 during a zero capture or a recording). The reply is the calibration
file. Each input keeps its own KG1000 calibration: the active one is
`ch1`, the other is in `kg1000_profiles`. After a switch to an input never
calibrated, `ch1` is empty and KG1000 needs calibration.

`GET /api/calibration/inputs` lists both input settings (`kg50_input`,
`kg1000_input`) with their endpoint, label, choices (`value`, `label`,
`short_label`, optional `note`), a note and the current `status`, so the app
draws one control per setting from it (docs/backend-contract.md, "Load-cell
input settings").

New calibration files default to `kg50_input` `p6_differential` and
`kg1000_input` `p5_differential`, as the DAQ firmware does;
`input_defaults_revision` (integer) says which defaults a file was written
under. An older file still on untouched AMP2/AMP1 defaults is moved once at
load; one with a calibration or an explicit selection keeps it
(docs/backend-contract.md, "Default inputs").

`GET /api/calibration` includes `kg1000_input` and `kg1000_profile_status`.
`confirmed_input` is the selected input once the DAQ's reports agree with
it, else null; `needs_calibration` says the selected input has no
calibration yet.

```json
{"kg1000_input":"p5_differential","kg1000_profile_status":{"legacy_channel":"ch1","legacy_input":"amp1","selector_supported":true,"confirmed_input":"p5_differential","needs_calibration":true,"has_local_archive":false}}
```

The `has_local_archive` boolean indicates that this station's calibration
file contains a non-null source archive. Archive contents stay in the
local file and its backups. The calibration HTTP response, WebSocket
updates and recording metadata carry no archive field. A profile's
presence does not confirm a fit, establish a physical input or enable a
selector. The [calibration storage contract](../backend-contract.md)
describes compatibility with older files and clients.

### Calibration mutation endpoints

- `GET /api/calibration`
- `POST /api/calibration`
- `POST /api/calibration/capture_zero`
- `POST /api/calibration/capture_span`
- `POST /api/calibration/refit`

Legacy aliases still exposed:

- `GET /api/loadcell_calibration`
- `POST /api/loadcell_calibration`
- `POST /api/loadcell_calibration/capture_zero`
- `POST /api/loadcell_calibration/capture_span`
- `POST /api/loadcell_calibration/refit`

These are required for the calibration tab to be interactive.

`GET`/`POST /api/calibration/htfp`: the station-owned HTFP calibration in the editor's shape
(`{version: 2, revision, extra_channels}`; a save `{channel, calibration, revision}` needs
calibration edit access, 428 without `revision`, 409 stale or an unknown channel). Its revision
is its own: saving it never changes the load-cell revision or publishes anything to the DAQ.

`POST /api/calibration/rezero` and `POST /api/calibration/htfp/rezero`: re-zero one channel from
the live stream (`action` `preview`, `apply`, `undo`); only `zero_raw` changes (and
`zero_changed_ms`, the station time of the change; points and fit are kept, each point keeps the
`zero_raw_ref` it was captured against, so a refit maps it to the new zero), one new revision of
that store, one DAQ publish for the load-cell store. Calibration edit access; refused with a reason
while the channel is absent, faulted or not live, during the countdown and fire window, while fill
work runs or propellant is loaded, or while an automatic zero of that load cell runs. Each change is
recorded in `calibration_history` (sender `GS_CALIBRATION`, `change.kind` `zero`). Request and
reply shapes: docs/backend/calibration-rezero.md.

Successful load-cell calibration changes also publish the four linear
coefficients through the retained `DAQ_LOADCELL_CALIBRATION` network variable.
DAQ persists the value and starts a new SD log before recording samples with
the new calibration.

The combustion chamber PT is channel `chamber` (sensor `CHAMBER_PT`): psi = f(the DAQ's chamber
connector volts, `COMBUSTION_CHAMBER_VOLTAGE`, from `DAQ_LOADCELL_CHAMBER[2]`). Its volts come
through the DAQ MCP3564R, so a save names `fitted_mcp_vref_v` like the load cells and a reference
change converts it. The station publishes `COMBUSTION_CHAMBER_PRESSURE_CALIBRATED` (psi) beside the
DAQ's `COMBUSTION_CHAMBER_PRESSURE`; no automatic decision reads it.

Calibration documents keep legacy fields for `ch1` and `iadc`. Additional channels use
`extra_channels[channel_id]` with generic `linear`, `zero_raw`, `points`, and `fit` fields, and
`zero_changed_ms` (omitted unless a re-zero set the zero). Generic
points use `{ "expected": number, "raw": number, "zero_raw_ref"?: number }`: `zero_raw_ref` is the
channel's `zero_raw` when the point was captured (omitted on points from before it; their
reference is where the stored fit reads 0). A channel reads `base(raw) - base(zero_raw)`; a refit
and the calibration page use each point at `raw + (zero_raw - reference)`, so re-zeros and
automatic zeros, which move only `zero_raw`, keep a refit at the calibration's slope. Send
`zero_raw_ref` back unchanged on a save (a point sent without it keeps the station's reference
when it is otherwise unchanged) (docs/backend/calibration-rezero.md).

#### Calibration revisions and reference provenance

The calibration file carries `revision` (u64). `GET /api/calibration` and every
write's reply return it. Every write of the file adds one: an editor save,
`capture_zero`, `capture_span`, `capture_thermal_zero`, `long_zero/apply`, a
50 kg or 1000 kg input change (`POST /api/calibration/kg50_input`,
`/kg1000_input`) and its periodic re-stamp by the input sync, the MCP3564R reference (`/mcp_vref`), the chamber
PT setting, the automatic zero and a calibration document applied from the
paired station. A request that changes nothing (the same input or reference
again) and `POST /api/calibration/refit` (a stub that returns the current file)
write nothing and leave it. A file saved before the field existed loads as
revision 0; loading or migrating it on start-up is not a write.

`POST /api/calibration` names what it was edited from:

```json
{"channel": "ch1", "calibration": { ... }, "revision": 41, "fitted_mcp_vref_v": 2.2}
```

- `revision`: the revision the editor loaded. Missing: `428 Precondition
  Required` (a client from before revisions; it must reload). Not the
  station's: `409` "Calibration changed on the station since it was loaded
  (loaded revision 41, station revision 42). Nothing was saved: reload the
  calibration and re-apply your changes."
- `fitted_mcp_vref_v`: the MCP3564R reference (V) the points, zero, fit and
  thermal correction were captured and fitted at, i.e. the `mcp_vref_v` of the
  document loaded. Required for `ch1` and `kg50` (`422` when missing), ignored
  for `iadc`. Not the station's current reference: `409` naming both values.
  The station stamps the saved channel and thermal entry with this value; it
  never converts the save or substitutes the current setting. A per-channel
  `fitted_mcp_vref_v` inside `calibration` is ignored.
- A changed reference is itself a write, so an editor that loaded before the
  change is refused by its revision first.
- `kg50` saves are also refused (`409`) when the 50 kg input changed.
- Any write that changes how the 50 kg cell reads (an editor save, `capture_zero`
  or `capture_span` of `KG50`, `capture_thermal_zero`, `long_zero/apply`, the
  50 kg input, the DAQ reference) is refused (`409`, "The 50 kg cell's calibration
  cannot change while the tank may hold nitrous ...") while the tank may hold
  nitrous (Nitrous open or opening, a fill kept, the fill mass limit locked, tank
  pressure above 30 psi or not fresh): the 8.9 kg fill mass limit reads that cell
  ([gse-sequences](../backend/gse-sequences.md#fill-mass-limit-89-kg)). A paired
  station's `calibration/*` document that would change it waits until then.

`capture_zero` and `capture_span` take the same `revision` and `mcp_vref_v`
(the reference of the document the reading was taken against; required for
KG1000/KG50) with the same statuses, and are refused (`409`) when their
samples, from `capture_started_ms` or the default look-back window, began
before the reference last changed (`mcp_vref_changed_ms`, station ms).
`capture_thermal_zero` is refused the same way when the reference changed
inside its settling window, and `long_zero/apply` when the capture was taken
under another reference than the current one.

Not covered: the station cannot tell whether the DAQ has applied a new
reference yet. Its health report raises a warning while the DAQ's applied
reference differs from the setting; do not capture while it is shown.

Load-cell units (calibration `version` 2): for KG1000 (`ch1`) and the AMP2 KG50
input, KG1000/KG50 telemetry and every calibration input value (`zero_raw`,
`points[].raw`, `temperature_captures[].raw`, thermal `raw_per_c` and points,
noise `sigma_raw`) are ADC-pin volts, and fits are kg = f(volts): the linear
slope `m` is kg/V. The P6 KG50 input was already in volts; `iadc` is
unchanged. The field names are kept for compatibility. Capture requests accept
`volts` as an alias of `raw`. Version-1 files (DAQ legacy raw scale) are
migrated on load with the exact factor k = 16000/921 (volts = raw x k): inputs
are multiplied by k, slopes divided by k (an x^n term by k^n), intercepts kept,
so every ADC code gives the same kg. A save carrying `version` < 2 is refused
with a request to reload. Recordings without a `loadcell_units` table (and rows
before its `first_volts_id`) hold legacy raw values; replay, recent history and
the test-fire CSV convert them to volts. An SD-resolved recording converts its
legacy network rows and legacy-firmware SD load-cell rows when it is resolved
(provenance `converted_from`) and marks the view with `sd_replay_loadcell_units`;
the original `telemetry` table is never rewritten.

### `POST /api/notifications/{id}/dismiss`

Purpose:

- Explicitly remove a Notification Center history entry on the server. Closing or auto-expiring a popup must not call this endpoint.

Expected behavior:

- `204 No Content` on success.
- `404 Not Found` if the ID no longer exists.

### `GET /tiles/{z}/{x}/{y}`

Purpose:

- Serve JPEG map tiles to browser builds.

Frontend expectations:

- `204 No Content` is acceptable for missing tiles.
- The frontend also supports native custom-protocol tile fetches that proxy through this route.

### `GET /favicon` and `GET /favicon.ico`

Purpose:

- Browser asset convenience endpoints.

### `GET /valvestate`

Purpose:

- Point-in-time convenience endpoint for the latest `VALVE_STATE` row.

Current role:

- Not the primary live path. WebSocket telemetry remains the authoritative live feed.

## Command Submission

### `POST /api/command`

Purpose:

- Send a `TelemetryCommand` to the backend over HTTP.

Expected request body:

```json
"Abort"
```

or, after the operator confirmed a control's `confirm` dialog (action policy):

```json
{"command": "Nitrogen", "confirm": "fc_post_launch_hold_supply_open"}
```

Expected behavior:

- `200 OK` when accepted.
- `403 Forbidden` when action policy currently blocks the command.
- `409 Conflict` with the reason when the control carries `confirm` and the
  request does not send its `id` (a Nitrogen or Nitrous open during a seeded
  FC post-launch hold, or `StartFill` with the zero warning, id `fill_zero_continue`). Closes are never gated. Open or close is the direction
  dispatch picks (an open pending, else the confirmed state). On an RRLS such a
  control is mirrored disabled (the proxy carries no confirmation).

Current frontend use:

- The dashboard primarily sends commands over WebSocket.
- This endpoint still forms part of the documented API and is useful for tooling/tests.

## WebSocket Endpoint

### `GET /ws`

Purpose:

- Main live data path for the dashboard.

### Commands sent by frontend

Shape:

```json
{ "cmd": "Abort" }
```

The `cmd` value must deserialize into the backend command enum exposed by the API contract.

### Messages sent by backend

The backend sends tagged JSON objects:

```json
{ "ty": "TelemetryBatch", "data": [ ... ] }
{ "ty": "Warning", "data": { ... } }
{ "ty": "Error", "data": { ... } }
{ "ty": "FlightState", "data": { ... } }
{ "ty": "LaunchClock", "data": { ... } }
{ "ty": "BoardStatus", "data": { ... } }
{ "ty": "NetworkTopology", "data": { ... } }
{ "ty": "Notifications", "data": [ ... ] }
{ "ty": "Notification", "data": { ... } }
{ "ty": "Messages", "data": [ ... ] }
{ "ty": "ActionPolicy", "data": { ... } }
{ "ty": "NetworkTime", "data": { ... } }
{ "ty": "StationModeChanged", "data": { ... } }
{ "ty": "ResourceSnapshot", "data": { "version": 1, "paths": [ ... ], "resources": [ ... ] } }
{ "ty": "Resource", "data": { "path": "/api/gse/status", "status": 200, "body": { ... } } }
```

Notes:

- The exact `ty` casing matters.
- The frontend currently expects `TelemetryBatch`; it does not rely on a `Telemetry` single-row message from the
  backend.
- The backend sends initial snapshots for notifications, action policy, topology, and network time immediately after
  websocket connect.

### Live message semantics

- `TelemetryBatch`
  High-rate live display rows. A slow client retains each `(sender_id, data_type)`
  stream's newest unsent row in one bounded frame (up to 1024 streams), separate from
  ordered warnings, confirmations and state changes. Of an unsent frame older than
  250 ms only each stream's newest row is sent, and a frame older than two seconds is
  skipped; socket writes stalled for two seconds close the session for reconnect.
  This display coalescing does not change acquisition, database recording, exports or
  `/api/recent` history. Use recorded/history data for complete analysis.
- `Warning` and `Error`
  Append to the respective alert lists.
- `FlightState`
  Updates the current mission state signal.
- `LaunchClock`
  Replaces the current launch-clock snapshot. Semantics match `GET /api/launch_clock`.
- `BoardStatus`
  Replaces the board-freshness view.
- `NetworkTopology`
  Replaces the current topology snapshot.
- `Notifications`
  Restores Notification Center history. Initial connection, reconnect, HTTP bootstrap and
  lag recovery never create popups; this holds even for legacy `persistent: true` entries.
- `Notification`
  A single event received live after this connection began. Deduplicate by `(id, timestamp_ms)`
  and show a popup for five seconds. Keep it in Notification Center afterward. Closing or
  expiring the popup is client-local. A hidden/disconnected client sees missed notices only
  in Notification Center when it returns. Warnings/errors keep their own persistent semantics.
- `Messages`
  Replaces the current telemetry/backend message set. This is for telemetry-network text
  messages such as flight-computer or router status strings.
- `ActionPolicy`
  Replaces current command enable/disable policy.
- `NetworkTime`
  Updates backend clock reference.
- `StationModeChanged`
  `{"mode", "label", "policy_epoch", "layout_revision"}`: the backend switched station mode in
  process. A fresh `ActionPolicy` follows. Refetch `/api/layout` (it follows the mode in force) and
  the station mode status; keep the session and connection.

### Pushed status routes (`ResourceSnapshot`, `Resource`)

Status routes the UI used to poll are also pushed over `/ws`
(`backend/src/resource_push.rs`, list in `resource_push/registry.rs`):
`/api/gse/status`, `/api/station_mode`, `/api/station-modes`, `/api/rrls/control`,
`/api/recovery`, `/api/radio/reject-test`, `/api/rrls/status`, `/api/igt`, `/api/proximity`,
`/api/board-config/status`, `/api/radio/modem`, `/api/radio/link_stats`, `/api/antenna/status`, `/api/flight_phases`,
`/api/firmware-sim`, `/api/los_prediction` and `/api/recovery_search/searched_area` (the recovery search's
shared searched-area layer, `docs/backend/recovery-search.md`) and `/api/sim/progress` (the live
progress of the station's simulations and the Simulator's list change counts, every 250 ms when it
changes; `docs/backend-contract.md`, "Simulation progress"). The HTTP routes are unchanged.

- `ResourceSnapshot` is the **first frame of every connection**. `paths` lists every route
  this session will be pushed: it is the capability flag (an older station sends no snapshot,
  and its UI keeps polling). `resources` holds the current reply of each, sampled at connect,
  so a client is complete without HTTP. `version` is 1.
- `Resource` follows whenever one of them changes: `path`, the HTTP `status` the route would
  answer and its `body` (the route's JSON; a refusal's message text as a JSON string).
- **Change-driven.** A publisher samples each route's own body function (GSE status every
  200 ms, station mode and RRLS control 250 ms, the rest 0.5 to 1 s) only while a socket is
  connected, and sends a frame only when the reply differs from the last one sent. A station
  mode change samples every route at once. A frame is serialized once and shared by every
  client allowed to read it.
- **Permissions.** A route is listed and sent only to a session whose permissions pass that
  route's own check, evaluated with the session the socket authenticated. Routes whose body
  depends on the reader (`/api/station-modes`, `/api/radio/reject-test`) are sampled per
  distinct reader and never shared. `/api/board-recovery/status` (its body binds the caller's
  Authorization header) and query routes such as `/api/recovery_search?device_id=` are not
  pushed.
- A slow client that lags the broadcast receives the latest frame of every route it reads.

### Station mode API

`GET /api/station-modes`, `POST /api/station-modes/prepare` and `POST /api/station-modes/confirm`
(wire V2). Every option has `transition_kind: "restart"` (server-fenced) and `in_process: true` when
the switch keeps the Simulation flag and happens inside the running backend; Simulation changes
restart the backend. The status carries `policy_epoch` (`<boot>:epoch-<n>`, grows on every switch)
and `layout_revision`. Each `modes[]` entry carries `profile`, and `GET /api/station_mode` carries
`mode_profile` for the effective mode: label, Actions section order and defaults, every section's operator label (`section_labels`), where the ground-test
presentation applies, the ground-test settings offered, whether the primary enforces bench interlocks,
and the switch note (each option carries `switch_note`). Clients present a mode from these properties,
never from its id. See `docs/backend/station-modes.md` ("What each mode means to a client").

### Live prediction API

`GET /api/live_prediction` (ViewData, also pushed over `/ws`), `GET /api/live_prediction/history/{id}` and
`GET /api/live_prediction/model`: the station's background predictor (fill and pressure targets, the apogee
estimated from the loaded fill, the predicted path in flight, the landing area after landing), its run
history and the model it flies. Read-only; everything is labelled a prediction. Map layer ids:
`landing_area`, `predicted_path`. Fields and units: `docs/live-prediction.md` and `docs/flight-predictor.md`;
contract fixtures `live-prediction/status` and `live-prediction/record`. Each run's `inputs.weather_detail`
gives every weather value and winds-aloft layer with its source (`measured`, `estimated`, `forecast`,
`manual`, `assumed`), label and age, and the sources' states (`disabled` when off); in flight `in_flight.altitude`
gives the GPS, barometer and fused altitudes. `motor_prediction` is the motor prediction, always computed in every
mode: the predicted motor's curves with the liquid→vapour transition, liquid and vapour burn times, the impulse
needed for the target apogee with the margin and the fill that gives it, the motor and flight numbers, the
sensitivities, the run kind (display only) with its reason, the test-fire overlays (channel ids from the station)
and the measured thrust (`load_cell` / `trajectory_weather`, both when both exist, with the active one's label
and predicted against measured); `docs/live-prediction.md` ("Motor prediction").

`GET /api/simulator/settings` (ViewData), `PUT /api/simulator/settings` and `PUT /api/simulator/manual_weather`
(`simulator_settings`, or `send_commands` which implies it): the Weather section's generic settings list (the
station parameters' shape with `type` `bool`/`integer`/`select` and `options` with `disabled_reason`), the manual
weather entry (stamped by the station with the time and user), the provider's refresh state and the precedence in
words; the list also holds the Simulator's `run_kind` (`auto`/`flight`/`test_fire`, display only). Fields:
`docs/live-prediction.md` ("Weather sources", "Run kind", "API"); contract fixtures `simulator/settings-viewer`
and `simulator/settings-operator`. The session's `can_edit_simulator_settings` says whether the account may edit.

`GET /api/launch_weather` (ViewData), `PUT /api/launch_weather` (`simulator_settings`) and
`GET /api/launch_weather/places` (ViewData): the launch plan (date and time with offset, a saved place or typed
coordinates, typed values) and the weather the station fetched for it (Open-Meteo forecast or archive), every value
with its source, the wind profile, the status and a plain note when it is not the service's; the places the plan
and FlightForge can use (FC launch site, pad, station position, rocket's latest GPS fix). Advisory only. Fields:
`docs/backend-contract.md` ("Launch weather"), `docs/launch-weather.md`; contract fixtures `launch-weather/*`.

### Station parameters API

`GET /api/station/parameters` (ViewData) returns the generic list of equipment values set ahead of time
(regulator set pressures, N2 bottle pressure): each with `id`, `label`, `section` (a Settings > Ground
Station section key), `group` (one card per group), `unit`, `type` (`number`/`integer`), `min`/`max`/`step`,
`default`, `value`, `configured`, `help`, `edit_permission` (`send_commands`; `admin` reserved), `editable`
for this account, `updated_at_ms`/`updated_by`, on a row with named values also `control` (`boolean`: an
on/off switch) and `choices` (`[{value, label}]`; `stream_voice_levelling`, stream voice levelling in
`docs/backend/crew-voice.md`), plus the list's `revision` and `warnings` (each fill or GSE
pressure set point above its regulator's set pressure: `id`, `target`, `target_psi`, `regulator`,
`regulator_label`, `regulator_psi`, `sections`, `basis`, `message`; the nitrous tank target is checked
against the N2 regulator when the tank is supercharged (GSE Supercharge configured) or the state is not
known, else against the N2O regulator, and `basis` names that rule (`supercharge`, `no_supercharge`,
`supercharge_unknown`; `null` for nitrogen set points); a warning only, also posted on the warnings
channel when it appears, changes or clears). `PUT /api/station/parameters`
takes `{"expected_revision", "values": {id: number|null}}` (null = default), all or nothing: 400 malformed
or unknown id, 403 without the parameter's permission, 409 stale revision (with `current`), 422 out of
range; 200 returns the list. `GET /api/station/parameters/audit` lists the changes. The UI renders whatever
the list holds; no fill, vent, dump, abort or Launch decision reads these values. See
`docs/backend/station-parameters.md`.

### Settings access API

`GET /api/station/settings/access` (ViewData, `Cache-Control: no-store`) returns `{"version": 2, "settings":
[...]}`: every Settings > Ground Station setting with `id`, `section` (a Settings section key), `label`,
`requires` (any one inner list, all of its needs together: `signed_in`, `send_commands`, `command:<name>`,
`calibration_view`, `calibration_edit`, `set_system_time`, `admin`), `editable` for this account
(administrators: always), `confirm` (`required` or `none`: whether the UI asks for confirmation before saving a
change) and `affects` (what a change affects, the dialog's text). Station parameters are listed as
`parameter:<id>`. `app_settings` lists the app-local ids (`app:<section>.<name>`) the confirmations endpoint
accepts. The UI shows only editable settings and hides a section with none; it is a description only,
and every write handler keeps its own check. After a confirmed change the UI posts
`POST /api/station/settings/confirmations` `{"setting", "from", "to", "device"}` (204; an audit row in the
station messages, one line; 400 for an unknown id, 429 after 10 a minute per user, 503 when the database queue
is busy and the row was only logged). See `docs/backend/settings-access.md`.

### Radio link statistics API

`GET /api/radio/link_stats` (ViewData, also pushed) returns the AV-bay radio's link statistics:
`available`, `read_allowed`, `blocked_reason`, `running`, `poll_period_s`, `host_period_ms`,
`last_read`, `reads` (newest first), `host_recent` (10 s station intervals, newest first),
`host_last_5_min` and `mesh` (the radio MAC's turn plan, whether an RRLS is heard, and RF's
beacon delivery, ETX and airtime cost, the radio side's declared link estimate
`link_estimate_bytes_per_s` / `link_estimate_latency_us`, and `fec`, the packet FEC counters or
null; see docs/backend/radio-link-stats.md). Host counters (frames taken and rejected by CRC, SEDSnet radio-side packets and
reliable retries) are always on and never touch the modem. A read (`outcome`, `summary`, `identity`,
`counters`, `signal`, `modem_interval`, `host_interval`, `damaged_vs_lost`, `raw`, `radio_hold_ms`,
`data_mode`) is the modem's own `ATI7` report. `POST /api/radio/link_stats/read` (signed in,
`RadioModemCheck` command permission) starts one: 202 `{"accepted":true}` or 409
`{"accepted":false,"reason"}`. It pauses the radio about 3 s, runs only in Startup or Idle with
nothing running, no Abort and no RRLS relay, and any Abort cancels it at once. The UI shows what the
backend serves. See `docs/backend/radio-link-stats.md`.

## Frontend Data Model Assumptions

The frontend is intentionally simple about schema discovery. It assumes:

- `data_type` strings are stable.
- `sender_id` values are stable.
- `values` index meanings are stable for a given `data_type`.
- timestamps are in epoch milliseconds.

If any of those change without corresponding frontend changes, the UI may still render but show wrong labels, wrong
channels, or wrong state.

## Backend Behaviors the Frontend Relies On

- `/api/recent` should return enough history to make reconnects look continuous.
- WebSocket initial snapshots should arrive quickly after connect.
- `BoardStatus`, `ActionPolicy`, and `NetworkTopology` should be treated as full-state replacement messages, not deltas.
- `Messages` should be treated as a full-state replacement message, not a delta stream.
- Clock endpoints should use a single consistent backend clock source.
- Alerts, notifications, and telemetry timestamps should all be comparable.

## Failure and Degradation Notes

- If only WebSocket fails, the frontend can still show seeded data but becomes stale.
- If only `/api/recent` fails, charts start empty and reseed poorly after reconnect.
- If `/api/layout` fails, the dashboard cannot safely render its configured structure.
- If `/api/network_time` fails, the detailed diagnostics lose RTT and clock-delta visibility.
- If `/api/action_policy` and websocket policy updates fail, the frontend may show controls in the wrong enabled state.
# GSE sequence integration

`GET /api/gse/status` returns `phase`, `message`, `nitrogen_passed`,
`self_test_locked`, `current_step_psi`, nullable `pressure_psi`, nullable `baseline`
(average/min/max/noise in psi and sample count), and five nullable boolean `valves`
ordered pilot, vent, dump, nitrogen, nitrous. Poll every 500 ms while visible.

`fill_mass_limit` in `/api/gse/status` is the fixed fill mass limit
([gse-sequences](../backend/gse-sequences.md#fill-mass-limit-89-kg)): `limit_kg` (8.9),
`release_below_kg` (8.7), `release_hold_s` (3), `cell` ("KG50"), nullable `reading_kg`
(the 50 kg cell, fresh within 2 s), `watched` (live and not frozen), nullable `note` (why
the limit cannot be watched), `locked`, nullable `ignored` (`{by, at_ms, reading_kg}`
while the ignore switch is on), `refuses_open`, nullable `reason`, nullable
`ignored_notice` ("Fill mass limit ignored", to show in red everywhere while set),
nullable `storage_error`, and `switch`: `{label, on, path, permission, available,
unavailable_reason, confirm}` where `available` says whether a press is taken now (on
only while the limit locks Nitrous, during a fill, or while the limit cannot be watched;
switching off always; never on an RRLS, where `unavailable_reason` says to use the main
station),
`unavailable_reason` is the text when it is not, and `confirm` is null while the
switch is on, else `{title, message, button}` with the present reading (its message
says how long the switch lasts: for this fill, or, when switched on only because the
cell cannot be watched, until the cell is watched again, when it ends by itself). `note` is
shown whenever it is set (the limit cannot be watched), locked or not. `release_ready`
says the mass has been below 8.7 kg for 3 s and the cell is still watched; Nitrous
stays locked until an operator allows it again: `reopen` is `{label, path, permission,
shown, available, unavailable_reason, confirm}` (`shown` while locked, `available` once
the release holds while the cell is watched, never on an RRLS; `unavailable_reason`
says which; `confirm` `{title, message, button}`), and
`POST /api/gse/fill-mass-limit/reopen` (no body; SendCommands and the `Nitrous` command;
409 with the reason before the release or while the cell is not watched, 409 on an
RRLS) unlocks it and answers the new `fill_mass_limit`. It opens nothing. While the
limit cannot be watched and the switch is off, Start fill and a fill Resume are shown
disabled with the station's reason (the action policy and the run controls).
`POST /api/gse/fill-mass-limit/ignore` `{"ignore": true|false}` (SendCommands and the
`Nitrous` command, as opening Nitrous; 403 otherwise, 409 on an RRLS, and 409 with
`unavailable_reason` for a switch-on while not available) switches it and answers the
new `fill_mass_limit`. It opens and closes nothing.

`GET /api/fill_targets` also carries `fill_source_choices`: `[{value, label, disabled,
reason, note?}]`. `kg1000_absolute` is disabled with its reason while the tank may hold
nitrous; `POST /api/fill_targets` refuses that change with 409 and the same reason.

`GET /api/gse/config` and authenticated `POST`/`PUT` expose `nitrogen_target_psi`,
nullable `pressure_ceiling_psi`, nullable `maximum_zero_offset_psi`, `grouped_panel`,
and runtime-only `dry_self_test_confirmed`. Edits are rejected during sequencing.
A save outside a quiet ground phase (Startup, Idle or Landed, not aborted, no GSE work)
must carry `"actions_unlocked": true` (sent only while the app's Actions unlock is on),
else 409 with a plain reason; `POST /api/fill_targets` takes the same field for a target
change and then also needs the station's software buttons on when the layout's
`fill_targets_require_actions_enabled` asks (the Actions toggle itself is client-side, so
the station trusts the flag for it; docs/backend/settings-access.md).
`launch_mass_min_kg` / `launch_mass_max_kg` (default 4.0 / 9.0) are the inclusive nitrous
mass window for Launch, retraction and the first Supercharge, in the target's sign; a save
that omits them keeps the station's values. When the mass blocks them, the `Launch`,
`GroundStationLaunch` and `RetractPlumbing` controls carry a `disabled_reason` naming the
window and the mass.
New command names are `StartFill`, `PauseFill`, `CancelFill`, `ValveSelfTest`, and
`NitrogenTest` (and, in test fire, testing and HITL, `StartFillDumpTest`,
`OpenDumpForTest` and `EndFillDumpTest`: the
[fill and dump test](../backend/fill-dump-test.md), whose live state is
`fill_dump_test` in `/api/gse/status` and whose results are served at
`GET /api/gse/fill-dump-tests[/{id}]`; while a test runs, the other GSE sequence controls
carry the disabled reason "Fill and dump test running: ...", and a dump-phase sensor fault is
`fill_dump_test.sensor_fault` and the `prompt`; a result's `relief_opened` says the station
opened Dump and Vent once at Failed or Cancelled, and an Interrupted record's `prompt` asks the
operator to open them by hand); use existing action policy and command permissions, never direct
browser valve sequencing. Action layout entries accept an optional `group` string.
See [sequence behavior and limits](../backend/gse-sequences.md).
# Prelaunch model selection

`GET /api/vehicle_visualization` and delayed program `model` include
`ground_model_url`. The stock rocket defaults this to
`/assets/models/gse-site.glb` (tanks, manifold, plumbing, tower, and rocket).
Use this scene during Startup/Idle/PreFill/FillTest/NitrogenFill/NitrousFill/Armed;
use `model_url` at Launch and later. Unknown phases show the rocket only.
The delayed program selects using delayed telemetry, never current live phase.
Ground scenes remain upright and do not receive rocket-only node transforms.
Vehicle configuration writes currently accept the bundled ground URL or an empty
value; custom stored rocket models continue to use the existing model URL contract.
Empty stage component cards are not displayed; bindings remain backend-owned.

### Board disconnection acknowledgements

An administrator can record seeing a particular disconnection. The note identifies the administrator and when they acknowledged that occurrence. The active alert and the board's disconnected status persist until reconnection. A later disconnection has its own acknowledgement. [Route and examples](../backend-contract.md#disconnected-boards)

### Boards not connected and acknowledged counts

The served condition view leaves out rows that only say a board is not connected while nothing needs it (a board not heard since the station started, or a Valve Board gone while idle and unpressurised); the board views show such a board as not connected (grey). Needed again (a fill or other non-idle flight state, a running GSE sequence, a tank above `TRUST_ZERO_PSI`, 30 psi), the row is the normal error; a restored row that mattered before the restart (`while_needed`) stays listed until the Valve Board is heard. The status card counts only errors and warnings without a shared (station) acknowledgement and hides each block at 0; acknowledged items stay listed as acknowledged until their cause clears and do not hold "Attention". An acknowledgement kept on one device only stops the blinking. An acknowledgement names the record version (`change`) it was made at and covers only that version; a new state or reason needs a new one, and a request for an older version is refused (409 `occurrence_changed`). [Details](../backend-contract.md#boards-not-connected)

### Reviewing a related board outage

A current overlap can join a stale-input error to its independently reported board outage. `outage_ack_targets[]` supplies both authority/occurrence pairs and the board source. Use the existing disconnections GET for the named note and administrator grant. The existing POST accepts the exact board-outage pair. A journal can report one active error and one active warning while prioritizing the error alone. Saving the outage note leaves both raw totals, the prioritized error and its attention unchanged. The number of unreviewed board outages falls by one after a successful note. If the error clears, the still-active standalone board warning becomes visible again.

Older snapshots omit this list. An uncorrelated row, missing evidence, or a legacy event has no proven outage target. Independent PT notices and ordinary load-cell or clock events have no typed source association on this journal. The one supported stale-input readout links only under its own typed reason from the publisher and a current matching board warning. Identical wording, a shared source name, and a nearby timestamp do not establish a link.
