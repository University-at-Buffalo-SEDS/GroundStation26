# Saved flight in the audience program

The `recorded-replay` scene is selected explicitly by a stream manager through
`POST /api/media-assets/recorded-vehicle/control`. Its `recorded_replay` plan contains the saved recording
name, frozen `upper_id`, timestamp bounds, relative position, server anchor,
speed, paused flag, loop flag and opt-in `follow_saved` flag. Broadcast revisions prevent concurrent operator
writes from silently replacing newer selections. The scene and plan persist in
`_presentation.json`. Camera clip replay remains a separate field and scene.

The stream manager picks the flight from `GET /api/recordings/flights`
(`docs/saved-data-replay.md`, "Best data for a flight"), which offers each
flight's best data first: the capture merged with the FC SD card once its file
has been pulled after landing, else the station's recording. The scene state
(`/api/media-assets/recorded-vehicle/state`) carries the selection's
`data_source`, and the audience page shows its label under
**RECORDED FLIGHT · REPLAY**, so viewers never take it for live and know what
data it shows. The live programme, operators' dashboards and the station's
safety, abort and flight-state logic are untouched: the scene reads saved files
only.

The operator can use `GET /api/recordings/{id}/replay/flight` to select the latest
saved launch/ascent through recovery, plus five seconds when available. This
freezes the current upper row ID. A recording without flight states uses its full
range. Overlapping wall-clock epochs fail explicitly rather than mixing flights.
By default refresh is an explicit new snapshot. Opt-in Follow newly saved data
expands the saved snapshot at most once per five seconds across all viewers,
preserves pause/playback position, and refuses a changed flight start. Its setting
persists on the server and works without an operator device remaining connected.
Playback never reads live telemetry.

Automatic expansion advances playback state without changing the operator
configuration revision. Ordinary `POST /api/live_streams/control` scene/rundown/
audio saves preserve the latest replay state under the write lock. Explicit replay
edits use `POST /api/media-assets/recorded-vehicle/control`, with the same stream-
manager authorization and configuration revision checks. A growth race preserves
newer snapshot bounds while applying the requested seek/pause controls. Genuine
intervening operator edits still return 409.

The audience iframe is `/api/media-assets/recorded-vehicle?ticket=...`. Its state,
window and trajectory endpoints share that prefix. A program ticket authorizes
only the configured selection; recording/row identities in queries are assertions,
not selectors. Windows are limited to thirty seconds, thirty-two authoritative
configured types and 512 rows per page. Authentication and ticket revocation are
checked on every request. Model assets use separate model-scoped tickets; an
ordinary program ticket cannot read arbitrary model or recording endpoints.

Only one trajectory is cached, limited to 8192 sampled points. GPS sender selection
and discontinuities follow the saved trajectory API. The client fetches bounded
windows and renders saved timestamps at twenty frames per second; paused identical
frames do not redraw. Trail clipping uses one geometry and binary-search draw
ranges rather than reallocating trajectory buffers for each frame. Missing or
stale GPS shows reference artwork instead of claiming a current location.

Regression coverage includes persisted operator selection and restart, revision
conflicts, viewer write denial, saved snapshot isolation, bounds/path checks,
capability revocation and uploaded-model capability separation. Renderer/browser
checks are in the frontend repository. No endpoint dispatches output commands.
