# Backend Architecture

This document describes how the backend is structured and what each source file in `backend/src` is responsible for.

## Runtime Shape

The backend is an Axum-based service plus a set of long-running async/background tasks. It owns:

- radio/device transport
- packet routing and telemetry ingest
- SQLite persistence
- sequence and command policy logic
- HTTP/WebSocket API
- static frontend serving

Most backend subsystems coordinate through `AppState`.

## File-by-File Ownership

### Media and presentation

- `backend/src/media.rs`: authenticated camera discovery, WebRTC signaling, tracked
  preview sessions and per-stage GLB storage.
- `backend/src/media/contract.rs`: backend-owned presentation/profile schema,
  single-stage defaults, real telemetry stat bindings, scoped asset tickets and
  revision-checked broadcast edits.
- `backend/src/media/program.rs`: server-resolved live dashboard snapshots, delayed
  audience history, HLS release enforcement and stream-admin role assignment.
- Frontend [`station_ui/pages/program.html`](https://github.com/Rylan-Meilutis/Seds-Ground-Station-Frontend/blob/main/station_ui/pages/program.html): audience player, 550 ms camera fades, cycling
  delayed telemetry and T clock; unavailable timing fails closed.
- `backend/src/auth.rs`: `roles` on account/session principals, independent of
  hardware command permission. Roles are rechecked when authorizing existing sessions.
- `backend/config/mediamtx.yml` / `docker-compose.video.yml`: RTSP ingest and internal
  HLS/WebRTC relay. No camera transcoding is performed by the backend.

Profiles persist in `backend/data/stage_models/_presentation.json` (or the directory
selected by `GS_STAGE_MODELS_DIR`). End users do not edit bindings in the UI.
See [media deployment](video-and-models.md) and [broadcast contracts](broadcast-studio.md).

### `backend/src/main.rs`

Role:

- backend composition root

Responsibilities:

- load environment/config
- initialize SQLite and shared app state
- load radio link configuration and open links
- start telemetry, safety, sequence, and other background tasks
- configure and launch the Axum server

Why it matters:

- this file is where the backend process is wired together

SEDSnet 11.0.0 (the boards' release; the whole stack is rebuilt together).
The backend builds SEDSnet with its default features (`std`, `timesync`,
`compact-bundle`, `fec`), without `batch-delta`, so it sends no delta batches;
`network_delivery_tuning` fills `RuntimeTuningConfig` with
`..Default::default()`, which keeps the 11.0.0 batch fields at their defaults.
Since SEDSnet 10, every application frame a router originates carries its origin
(boot epoch and sequence) and one per-source anti-replay window judges all of
a source's frames, so a copy of a best-effort frame is dropped too. The host
draws its boot epoch from the operating system; nothing is called at start.
An application that re-sends an identical `Packet` sends a new frame with its
own origin, which the receiver delivers again: the recovery coordinator sends
a request once and polls with fresh envelopes (`board_recovery::exchange`).

SEDSnet sides:

| Side | Packet FEC | Declared link estimate | Derivation |
| --- | --- | --- | --- |
| `rocket_comms` (RFD900x radio) | `FecParams::RADIO` (`startup_config::rocket_router_side_options`); the radio writer protects and repairs ([radio-slot-grid.md](radio-slot-grid.md#fec-in-the-window-budget)) | from the window plan: 1070 B/s, 120 ms one way with an RRLS heard; 1570 B/s, 97 ms with none (rate / ETX, + one turn per expected retransmission) | What one write into an idle modem at the station window's opening carries per 200 ms turn (214 B to the 173 ms air end; 339 B to 209 ms in four of five turns without an RRLS), and the mean wait for a check at which a 100 B write still fits plus its span (`slot_grid::window_link_estimate`). Re-declared when the plan changes (RRLS heard or gone) or RF's beacon ETX moves by more than 10 %. |
| `umbilical_comms` (Pico-Fi UART) | `FecParams::AUTO` (the default) | 100 000 B/s, 2 ms one way | 1 Mbaud 8N1 = 10 bits per byte |

The link estimates feed SEDSnet's per-frame path scheduling (earliest expected
delivery) when a board is reachable both over the umbilical and the radio;
measurement refines them. A transport that reports peer presence
(`CommsDevice::peer_connected`, the Pico-Fi umbilical) gets no write attempts
while the peer is away; its queued frames wait and, on its return, drain with
the same priority order as before, with one journal line per change. Commands
queued for it while away are dropped: no copy queued then is written (the
router may still retry within its retry span, about 5 s), launch-class
and automatic overpressure commands included (the Valve Board handles
overpressure onboard). Heartbeats, time sync and discovery announcements
queued then expire, so a long absence cannot fill the side's 4,096-owner
list; that limit never refuses ABORT or a safing command. ABORT and
read-only queries are kept; a newer ABORT (operator or automatic, each its
own kind) or Abort FLIGHT_STATE=15 queued while away replaces the held one of
its kind from the same sender; an automatic ABORT never replaces an operator
one, and the station's own copy never replaces a relayed board's. At most
16 unknown senders are held per kind (the oldest dropped first); the
station's and the boards' own senders are never dropped and do not count,
and each cap drop is journaled and raises a rate-limited operator warning. The
station caps an ABORT's text at 96 bytes (cut on a character boundary), so
every ABORT fits one 192-byte radio frame and is never chunked; a chunked
frame would not be exempt from the owner limit. One
journal line per drop event, and an operator notification for actuating
commands
([picofi-ethernet.md](../picofi-ethernet.md)). On a side that offers compact bundles the router
protects nothing itself: the station's radio writer protects each ordinary
write and sends the repairs at the end of its window
(`comms::radio_fec`, [radio-slot-grid.md](radio-slot-grid.md#fec-in-the-window-budget)).
Off the locked grid (heard-gap rules, relaying, `GS_RADIO_SLOTS=0`) the GS
sends no repairs on the radio; received repairs are always decoded. The RRLS
process sends none; its listener's
shadow side is receive-only and needs no estimate.

### `backend/src/state.rs`

Layout: `state.rs` defines `AppState`; its methods are grouped by concern under `state/` (`boards.rs`, `launch_clock.rs`, `umbilical_and_flight.rs`, `notifications_and_policy.rs`, `recording_and_caches.rs`) and its tests under `state/tests/`.

Role:

- shared runtime state and cross-task coordination hub

Responsibilities:

- own the database pool handle
- track current flight state
- track board status/freshness
- hold recent telemetry cache
- hold notifications and action policy
- hold network topology snapshot state
- hold the launch-clock snapshot and enforce monotonic T-minus/T-plus transitions
- provide broadcast channels used by websocket and tasks

Why it matters:

- almost every backend subsystem touches `AppState`
- launch-clock updates are normalized here so stale packets or repeated commands cannot reset an active countdown or T-plus anchor

### `backend/src/telemetry_task.rs`

Layout: `telemetry_task.rs` holds shared constants and helpers; the main loop is `telemetry_task/main_loop.rs`, packet handling `telemetry_task/packet.rs`, launch dispatch `telemetry_task/launch.rs`, network time `telemetry_task/network_time.rs`, database batches `telemetry_task/db_batch.rs`, and the radio worker threads `telemetry_task/radio_io/`.

Role:

- live telemetry ingest and state update engine

Responsibilities:

- consume decoded telemetry from the router
- write telemetry and alerts into SQLite
- update in-memory recent telemetry cache
- update board status and topology-related state
- publish websocket-facing updates
- maintain the current network timestamp source

Why it matters:

- this is the main bridge from device/network traffic into backend state and UI-visible outputs

### `backend/src/web.rs`

Layout: `web.rs` builds the router; handlers live by area under `web/` (`auth_routes.rs`, `config_routes.rs`, `calibration_routes.rs`, `status_routes.rs`, `firmware_routes.rs`, `commands.rs`, `alerts.rs`, `tiles.rs`, `recent.rs`) and the WebSocket in `web/ws.rs`, `web/ws_session.rs` and `web/ws_control.rs`.

Role:

- external API boundary

Responsibilities:

- define the HTTP router
- expose bootstrap endpoints such as `/api/recent`, `/api/layout`, `/api/boards`, `/flightstate`
- support `/api/recent` as either the legacy JSON array response or an opt-in NDJSON stream for faster reseed startup
- expose calibration and diagnostics endpoints
- expose `/ws` for live websocket updates
- serve tiles, favicon, and static frontend assets

Why it matters:

- this file defines the contract the frontend and external tools see

### `backend/src/sequences.rs`

Role:

- groundstation-side sequence/state-machine logic

Responsibilities:

- drive prelaunch/fill progression
- update action policy based on state and sequence phase
- emit operator notifications
- coordinate valve-related command timing and sequence rules

Why it matters:

- this is where the groundstation makes operational decisions before fully flight-owned states take over

### `backend/src/rocket_commands.rs`

Role:

- command translation/routing support

Responsibilities:

- build and route outbound command traffic toward the flight-side network

### `backend/src/safety_task.rs`

Role:

- background safety logic

Responsibilities:

- run safety-specific monitoring and enforcement tasks outside the main telemetry ingest path

### `backend/src/radio.rs`

Role:

- physical transport abstraction

Responsibilities:

- define the `RadioDevice` abstraction
- open and manage serial/UART, SPI, and CAN radio devices
- provide transport-specific error hints

Why it matters:

- this file isolates transport differences from the rest of the router/telemetry stack

### `backend/src/radio_config.rs`

Role:

- transport configuration model

Responsibilities:

- load and validate JSON radio-link configuration
- describe per-link transport choice and parameters

Why it matters:

- backend startup and the config GUI/TUI/CLI all converge on this schema

### `backend/src/gpio.rs`

Role:

- direct GPIO integration layer

Responsibilities:

- platform GPIO setup/control used by the backend for local hardware features

### `backend/src/gpio_panel.rs`

Role:

- GPIO-oriented control surface/task

Responsibilities:

- connect runtime state and action policy to a local GPIO control panel or hardware interface

### `backend/src/loadcell.rs`

Role:

- loadcell calibration model and persistence

Responsibilities:

- define calibration JSON format
- load/save calibration files
- implement capture-zero, capture-span, and refit logic
- expose calibration tab layout config used by the frontend
- load calibration UI sensor/channel metadata from `backend/config/calibration_config.json` or
  `GS_CALIBRATION_CONFIG_PATH`
- support backend-declared regression modes, including linear, parabolic, cubic, and quartic fits

### `backend/src/layout.rs`

Role:

- backend-side loader for dashboard layout JSON

Responsibilities:

- define the backend copy of the layout schema
- load default layout files from `backend/layout`

Why it matters:

- the frontend consumes this schema through `/api/layout`

### `backend/src/map.rs`

Role:

- offline map/tile bundle helpers

Responsibilities:

- locate map bundles
- detect max native zoom
- support tile serving behavior in `web.rs`

### `backend/src/ring_buffer.rs`

Role:

- shared low-overhead buffering utility

Responsibilities:

- hold recent bounded data where a grow-forever vector would be wrong

### `backend/src/flight_sim.rs`

Role:

- simulation/HITL support

Responsibilities:

- provide backend-side flight simulation helpers for non-flight hardware testing modes
- place the simulated rocket at the configured FC launch site, else the saved
  pad, else a built-in default (`flight_sim/origin.rs`; see
  `docs/backend/station-modes.md` Simulation)

### `backend/src/dummy_packets.rs`

Role:

- test or development packet generation helpers

Responsibilities:

- provide dummy packet sources for testing, development, or simulation paths

## Data and Control Flow

Typical live flow:

1. A radio transport or simulation source produces decoded packet data.
2. `telemetry_task.rs` updates caches, state, and persistence.
3. `state.rs` broadcasts relevant changes.
4. `web.rs` pushes those updates to websocket clients.
5. Operator commands come back from the frontend.
6. `rocket_commands.rs` and sequence/policy code decide whether and how to forward them.

## Persistence Model

SQLite is used for:

- telemetry history
- alert history
- flight state history
- reconnect reseeding

The backend keeps recent data in memory as well so the frontend can recover quickly without relying only on cold DB
queries.

## Static Assets and Layout Inputs

The backend also depends on:

- `backend/layout/layout.json`
- `backend/layout/layout_hitl.json`
- `backend/data/...`
- `backend/calibration/...`

It serves the built web frontend from `frontend/dist/public`.

## Host network memory and diagnostics

The hosted router uses a 2 GiB queue/state ceiling instead of the embedded
library's 100 KiB default. `GS_NETWORK_MEMORY_BUDGET_BYTES` can set a ceiling
between 1 MiB and 2 GiB. Storage grows on demand; the ceiling is not allocated
at startup. This covers retained routing, replay and packet queue state, not all
backend process memory. Physical radio TX buffering remains short and bounded.
More RAM does not increase radio bandwidth or recover packets lost upstream.

`GET /api/network_diagnostics` uses the same ViewData permission as the topology
API and reports announcer ages/variables, per-type RX/TX counts, transport
retries, dictionary evictions, shared queue bytes and pending reliable delivery.
Use this to separate missing discovery from downstream delivery pressure.
