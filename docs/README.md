# Documentation

This directory is split by runtime concern so frontend, backend, shared-contract, and whole-system docs can evolve
independently.

## Structure

- [Station command repeats](station-command-repeats.md): every place the station resends a
  board command, with trigger, interval, stop and the msg219 repeat rules.
- [Launch gate](testing/launch-gate.md): compares the station's Launch behaviour (commands,
  timing, acceptance and denial, after Launch) between versions; run it before a branch lands.
- [Build progress](build-progress.md): the live view of `build.py`, plain output, logs and
  time estimates.
- [Private motor data files](motor-data.md): the folder the hybrid motor model
  reads, how to install it on a station, and what works without it.
- [FlightForge worker adapter](flightforge-worker.md): the worker the station starts for the
  Simulator's Refine page, the calls it passes on, the worker API each feature needs and when the
  worker may compute.
- [Motor provider and grain](motor-provider.md): FlightForge as a separate program or the
  built-in model, the explicit grain setting, and the setup stamped into captures and reports.
- [Dashboard and media API contract](frontend/api.md): primary model view,
  backend-owned statistics, permissions and live/delayed data boundaries.
- [Broadcast studio](backend/broadcast-studio.md): stream roles, viewing modes,
  audience delay, API behavior and integration checks.
- [Mission Live trajectory](backend/program-trajectory.md): the flight track,
  events, stages and prediction the programme page draws beside the camera.
- [Video and stage models](backend/video-and-models.md): receiver/sender deployment
  and model administration.
- [Camera recordings](backend/video-recordings.md): original MP4 storage, review, and downloads.
- [Voice chat](backend/crew-voice.md): browser calls, push-to-talk, and microphone controls.
- [Model animations](backend/model-animations.md): single-stage default and backend
  binding configuration; custom multi-stage profiles remain supported.
- [Calibration re-zero](backend/calibration-rezero.md): a new zero for one channel from the
  live stream, fit kept; guards, undo, tare interaction.
- [GSE sequences](backend/gse-sequences.md): grouped control and equipment scene.
- [Per-account client settings](backend/client-settings.md): watch companion preferences
  synced to the signed-in account.
- [Radio slot grid](backend/radio-slot-grid.md): RF's network-time turns, the GS
  window and the RRLS slot with their guard arithmetic, RF's beacon frame, Abort
  repetition on the radio until the rocket confirms Aborted, the
  radio-independent MAC policy and link metric, and which Wi-Fi mesh practices
  apply (slot rules on by default; `GS_RADIO_SLOTS=0` turns them off).
- [Station parameters](backend/station-parameters.md): equipment values set ahead of time
  (N2 and N2O regulator set pressures, N2 bottle pressure), served as a generic list for
  Settings > Ground Station; API, permissions, audit and storage.
- [Settings access](backend/settings-access.md): which Ground Station settings each account may
  change; the UI shows only those
- [Watch direct link](backend/watch-direct.md): watch tokens, the compact watch status and
  watch-eligible page actions.
- [Vehicle attitude](vehicle-attitude.md): the FC's attitude as an ENU quaternion and compass heading
  (`VEHICLE_ATTITUDE`), which the maps and watches point the rocket by.
- [Vehicle geometry](vehicle-geometry.md): the airframe the dashboard draws, generated
  from the station's OpenRocket design and served at `GET /api/vehicle/geometry`.
- [Live diagrams](live-diagrams.md): one declarative view per station mode (flight,
  test fire, ground test) plus the network overview, the mode mapping, full screen,
  the valve/flow rules and the programme scenes.
- [Stream manager](media/stream-manager.md): studio layouts, scenes and sources (cameras,
  live diagrams, telemetry views, overlays), cut/fade takes and the programme page.
- [Raw stream feed](backend/raw-stream-feed.md): read-only WebSocket/NDJSON feed of every
  telemetry stream for overlays and external scripts; stream viewer tokens.
- [Load-cell FFT analysis](loadcell-oscillation.md): the spectrum of the stand load cells over a
  window of a recorded fire or flight, peaks and likely stand resonances, spectrogram, the recommended
  zero-phase filter (on by default) with its effect on the burn values, custom FFT runs and the
  export ZIP; recorded data only.
- [FFT analysis: the station's spectral code](fft-analysis.md): windows and their corrections,
  periodogram / Welch / multitaper scaling, confidence bands, cross-spectrum, zoom FFT, noise floors,
  filters, and what to align with FlightForge.
- [Replay bundles](backend/replay-bundle.md): `.gsreplay` export of one recording for replay with no station.
- [Flight predictor](flight-predictor.md): the standalone prediction crate (`shared/flight_predictor`),
  its versioned model, inputs/outputs, in-flight path, post-landing drift and the `flight-predict` CLI.
- [Live prediction](live-prediction.md): the station's background predictor, its stages, run history,
  API and map layers (the UI's Simulator page), its weather sources and precedence (Settings › Ground
  Station › Weather, permission `simulator_settings`) and the in-flight barometer/GPS fusion.
- [Launch weather](launch-weather.md): the weather for a launch date, time and place (Open-Meteo
  forecast or archive, cached, typed values win) for the apogee planner, Simulator runs and the
  launch-day predictions; advisory only; `/api/launch_weather`.
- [Simulator runs](simulator-runs.md): flight and ground-test simulations started from the Simulator
  page on a simulated station (the station's own engines, the radio loss and cut), their results,
  run management and retention; `/api/sim/...`.
- [Flight plans and loss-of-signal prediction](flight-plans.md): manual flight/burn simulations kept
  as predicted flights, and the drift prediction that guides recovery when the rocket goes quiet.
- [Flight validation](flight-validation.md): the end-to-end harness (planner, plan, an
  "actual" flight with injected weather and motor variations), its error statistics, and
  the replay of recorded flights and test fires; `scripts/validate_flight_plan.py`.
- [Model learning](model-learning.md): versioned, reviewed refits of the motor's condition
  dependence, the drag against Mach, the recovery and the landing dispersion from test fires
  and flown flights.
- [Frontend contract fixtures](backend/contract-fixtures.md): real replies the UI decodes;
  how to regenerate and run them.
- [Station mode switch](backend/station-modes.md): switch build and simulation
  from the UI by a controlled restart, on the primary and the RRLS.
- [Always-on recording](backend/rolling-recording.md): the rolling ring, protected
  event captures, disk policy and the recordings API.
- [External board SD files](integration/external-board-sd-format.md): the file format an
  external board (the HTFP) writes, uploading any board's SD files without a recording id
  (`/api/board_sd/uploads`, board data upload tokens, permission `upload_board_data`),
  matching to the fire, and the one-tank-PT-per-fire rule.
- [Pair extra hardware](integration/device-pairing.md): a code shown in the app and
  entered on the device (the HTFP UI first) gives the device its own upload token
  (`/api/pairing/device-kinds`, `/api/pairing/device-codes`, `/api/pairing/claim`).
- [HTFP live ingest](integration/htfp-live-ingest.md): the 1000 kg load with the KG50
  unloading, streaming HTFP samples (`/api/ingest/live/HTFP`, the same tokens), the
  tank pressure source per fire and the launch clock for the HTFP launch file.
- [Station power](backend/host-power.md): admin power off / reboot and the one-time
  host helper setup.

- `docs/frontend/api.md`
  Frontend-facing API contract, endpoint details, websocket message shapes, bootstrap flow, and backend expectations.
- `docs/frontend/architecture.md`
  Frontend runtime architecture and file-by-file ownership for the sibling UI repository's `src`.
- `docs/backend/architecture.md`
  Backend runtime architecture and file-by-file ownership for `backend/src`.
- `docs/backend/i2c.md`
  Backend-facing I2C transport contract for the Pico bridge link.
- `docs/shared/contracts.md`
  Shared Rust types and the contracts they create between frontend, backend, and devices.
- `docs/system/overview.md`
  End-to-end runtime flow, build boundaries, packaging, and operational notes.

## Recommended Reading Order

1. Start with `docs/system/overview.md`.
2. Read `docs/shared/contracts.md`.
3. Read the frontend or backend architecture doc depending on which side you are changing.
4. Use `docs/frontend/api.md` when changing HTTP or WebSocket behavior.
5. Use `docs/backend/i2c.md` when changing the Linux-to-Pico I2C transport.

- [Application administration](application-administration.md): account roles, permissions and session revocation.
- [Personnel proximity lock](proximity-lock.md): opt-in lock on arming and filling while people are near the rocket; on-device geofencing, stale policy, override, RRLS.
- [Recovery search coverage](backend/recovery-search.md): opt-in searcher tracks, swath coverage of the predicted landing area, uncovered spots.
- [Optional RRLS radio voice](rrls-radio-voice.md): opt-in push-to-talk and radio budget.
- [Pico-Fi over Ethernet](picofi-ethernet.md): TCP client/server setup.
- [Planned link outage hold](backend/link-hold.md): before a Pico-Fi Install restarts the bridge, the Valve and Actuator Boards confirm they are at rest.

- [Flight command controls](flight-command-controls.md): the FC operator command set, wire bytes and retired bytes.

- [Software acceptance](software-acceptance-2026-10-16.md): tested paths, platform results and device-validation limits.
