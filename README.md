# Ground Station 2026

The frontend State tab includes a locally saved, per-user dashboard with Fill
System and Avionics groups. Voice and recording tools stay embedded in the
native client. Live viewing uses 2D artwork alongside camera feeds. The 3D rocket
viewer is reserved for replay of recorded telemetry, with a Canvas2D wireframe
fallback for devices without WebGL2. Verify both bundled GLB models with
`(cd ui && node --test tests/station-software_model_renderer.mjs)`. This software test does not
replace checking performance in the Raspberry Pi native app.

Recorded telemetry can be downloaded in every operating mode from **Data → Data capture · CSV downloads**;
see [Data capture](docs/backend/data-capture.md).

The backend listens on `0.0.0.0:3000` by default. Set `GS_BIND_ADDRESS` (for example `127.0.0.1:13000`) to run an
independent test instance. The same Rust binary also serves HTTPS on `0.0.0.0:443`,
including in RRLS mode. Docker publishes HTTP on **80** and HTTPS on **443**.
Certificates are generated and persisted automatically. See [HTTP and HTTPS](docs/backend/https.md)
for certificate trust, LAN names/IPs, custom certificates and listener configuration.
For concurrent host-network simulations, also set a distinct `GS_HTTPS_BIND_ADDRESS`, or `off`.

Live multi-camera video, the Raspberry Pi sender daemon, and rocket stage model storage are documented
in [Video and stage models](docs/backend/video-and-models.md). For macOS/Linux test publishers, webcams, secret lookup,
and end-to-end playback checks, see [macOS and Linux video setup](docs/backend/mac-video-setup.md). Grouped valve
actions, nitrogen testing, pressure calibration and the fill-equipment scene are documented
in [GSE sequences](docs/backend/gse-sequences.md). Stream-manager roles and delayed audience video are covered
in [Broadcast studio](docs/backend/broadcast-studio.md); named-part animation is covered
in [Model animations](docs/backend/model-animations.md).

The default Dashboard is the single-stage model with cycling backend-defined data. Settings → General → Viewing mode
selects Ground Station view or delayed Streamer mode. Deploy matching frontend/backend `dev` builds (`--frontend-dev`);
see the
[contract examples](docs/frontend/examples/README.md) and
[backend presentation profile](docs/backend/presentation.example.json).

## Dependencies

- Rust: install from https://rustup.rs/
- `dioxus-cli` 0.7.12 (the frontend's pinned CLI; the dioxus crates stay 0.7.10): install with
  `cargo install dioxus-cli --version 0.7.12`
- SEDSnet 11.0.0, pinned from crates.io. The untracked workspace lockfile is local build state; this release uses the
  same networking version as the firmware.

The frontend uses Dioxus. No separate WASM toolchain workflow is needed beyond the Rust targets used by `build.py`.

## Configuration

- Set the device name in `.cargo/config.toml`.
- Backend runtime data lives under `backend/data/`.
- Loadcell calibration files live under `backend/calibration/`.
- Radio link selection lives in `backend/comms/coms.json` by default and can be overridden with `GS_RADIO_LINK_CONFIG`.
- Link interfaces can be configured as serial/UART, SPI, or CAN. The Linux backend supports all three; this covers
  Ubuntu and Raspberry Pi OS.
- Set `GS_DEBUG_PRINTS=1` to enable backend debug/status prints that are muted by default.
- Use `python3 backend/tools/radio_link_config_gui.py` to detect serial, SPI, and CAN candidates, assign the AV bay and
  fill box links, and save the JSON config.
- If no display is available, the same script falls back to a terminal UI automatically. You can also force modes with
  `--gui`, `--tui`, or `--cli`.

## Build

Build the default web frontend plus backend:

```bash
python3 build.py
```

Common local builds:

```bash
python3 build.py backend_only
python3 build.py frontend_web
python3 build.py debug
python3 build.py --frontend-dev
```

A live view shows the steps of both builds, crates, copies and the connection to
a remote build host. `l` shows a log, `v` more output, `q` stops. `--plain`
prints plain lines instead, as in CI. Logs and details:
[docs/build-progress.md](docs/build-progress.md).

One backend binary holds every station mode (normal, HITL, test fire and
testing); the mode is chosen when the backend starts and can be switched from
the UI while the station is idle (`docs/backend/station-modes.md`). The old
`testing`, `hitl-mode` and `test-fire-mode` build arguments are still accepted
and build the same binary.

`--frontend-dev` selects the frontend's `dev` branch; the default selects `main`.
The branch cache is fast-forwarded, then both builds use a detached copy of that
exact commit. Concurrent builds cannot switch each other's source. Revisions
share one compiler cache, and WebUI generation is serialized. With dx 0.7.12 each revision's
dx output sits in its own `target/dx/<revision>-<8 hex>/` folder of that shared cache;
a source change clears the frontend package's output in all of them.

`--backend-only` reuses existing WebUI assets. Adding `--frontend-dev` explicitly
requests a fresh development WebUI, including with `run_rrls.py`.

Scoped build entry points:

```bash
python3 backend/build.py
python3 backend/build.py pi_build
```

Compile on a faster computer and copy the result back (run on the Raspberry Pi
station; HOST needs SSH, rsync and Docker):

```bash
python3 build.py --remote HOST --frontend-dev
```

The builder image on HOST installs the pinned Dioxus CLI (`DX_VERSION` in
`scripts/remote_build.py`, 0.7.12), not the local `dx` version. The station never
runs `dx` itself: the frontend's `build.py` does, locally and in the image, and turns
dx's "versions are incompatible" notice for this CLI-only skew (dx 0.7.12, dioxus
0.7.10) into one Info line.

HOST keeps one copy of each checkout under `~/.cache/gs-remote-build/ws`. Before
a build, that copy is made equal to the checkout: new and changed files are sent,
and files that are no longer in the checkout are deleted there, so a commit that
does not build from a fresh clone does not build remotely either. Build output
stays: everything under `target/`, `dist/`, `node_modules/` and `.git/`, and
files that the checkout's `.gitignore` names and that it never sent. The build refuses to
start, and deletes nothing, when the checkout's file list is empty or more than
half of its tracked files are missing.

Docker images:

```bash
python3 build.py docker
python3 build.py docker pi_build
python3 build.py docker testing          # image starts in testing mode
python3 build.py docker --frontend-dev
```

## Documentation

- Documentation index: `docs/README.md`
- Frontend/backend API contract: `docs/frontend/api.md`
- Frontend contract fixtures (regenerate and run): `docs/backend/contract-fixtures.md`
- Frontend architecture: `docs/frontend/architecture.md`
- Backend architecture: `docs/backend/architecture.md`
- Backend I2C transport: `docs/backend/i2c.md`
- Shared contracts: `docs/shared/contracts.md`
- System overview: `docs/system/overview.md`

## Frontend contract tests

`backend/tests/contract-fixtures/` holds real backend replies and websocket
frames that the UI repository decodes with its own types. Check them with
`cargo test -p groundstation_backend contract_fixtures`; after an intended
shape change, regenerate with
`GS_UPDATE_CONTRACT_FIXTURES=1 cargo test -p groundstation_backend contract_fixtures`,
commit the files and refresh the UI's copy (`docs/backend/contract-fixtures.md`).

## Test matrix

Backend tests depend on the station mode (`GS_TEST_STATION_MODE`) and on the
`firmware_sim` and `raspberry_pi` features, so a plain `cargo test` covers one
cell only. Run every cell (four feature sets x five modes, plus the other
workspace crates, rustfmt and the Python tests) locally with

```bash
python3 scripts/test_matrix.py --fmt --python
python3 scripts/test_matrix.py -f raspberry_pi -m hitl   # one cell
```

Logs go to `target/test-matrix/`; `python3 scripts/check_warnings.py` covers
warnings for the same feature sets.

Tests must not leave files in the temporary directory: make test paths with
`crate::test_tmp::dir` (removed when the test ends, also after a failure or a
panic) and check with `python3 scripts/check_tmp_leaks.py` (a sample of tests,
`--all` for every backend test), which runs them with `TMPDIR` pointed at an
empty directory and lists whatever is left.

## Run

Build the frontend, then run the backend:

```bash
python3 run_groundstation.py
```

Start in simulator/testing mode (sets `GS_STATION_MODE=testing`):

```bash
python3 run_groundstation.py --testing
```

Start in HITL mode (`--test-fire-mode` starts in test fire):

```bash
python3 run_groundstation.py --hitl-mode
```

Without a flag the backend starts in normal mode. The backend itself reads
`GS_STATION_MODE` (`normal`, `hitl`, `test_fire`, `testing`); a mode switched
from the UI is saved in `data/station-mode/selection.json` and is used on the
next start instead.

Legacy positional forms still work:

```bash
python3 run_groundstation.py testing
python3 run_groundstation.py hitl-mode
```

Mode notes:

- `testing` enables the flight simulator (unless `GS_SIM_MODE=0`; fixed at start) and uses
  `backend/calibration/loadcell_calibration_testing.json`.
- `hitl-mode` is for hardware-in-the-loop testing. It uses the HITL layout, ignores the key interlock, starts in
  `Startup`, and does not run the normal fill sequence state machine.

The backend is a normal SEDSNet endpoint and discovers subscribers and routes by schema data type. It does not broadcast
every value to both physical links. Managed underglow, startup-buzzer, flight-state, and DAQ calibration values are
cached on disk; their last authoritative values are restored when GroundStation restarts and are resynchronized when
boards join or reboot.

Networking uses the published crates.io SEDSnet 11.0.0 release, the same release the boards build from SEDSnet main, with its default features (`std`, `timesync`, `compact-bundle`, `fec`); delta batching (`batch-delta`) is not enabled, so the station sends no batches. The C runtime tuning struct and the Rust `RuntimeTuningConfig` grew in 11.0.0: the whole stack moves together. Firmware send rates are configured with the board
repositories' compile-time macros. Shutdown is latched: workers starting after the initial shutdown request still
receive it, so a fast service stop cannot leave a late router or database worker waiting indefinitely. Backend tests
cover the late-subscriber case in normal, HITL, and test-fire modes.

## Frontend / Backend Notes

- For geolocation to work correctly in browsers, the backend should be behind HTTPS.
- `docker-compose.yml` is set up for local TLS testing with a self-signed certificate.
- The three bundled layouts (`layout.json`, `layout_hitl.json`, and `layout_test_fire.json`) define UI-only data display
  filter defaults. The frontend presents these as groundstation defaults and lets operators override filter kinds and
  tuning values locally. Loadcell display data is time-averaged while GPS and valve-state telemetry stay raw so saved
  telemetry remains unmodified.

## Map Data

Download map data with:

```bash
python3 download_map.py
```

This uses the `map_downloader/` crate. Test connectivity before a large download:

```bash
./download_map.py --test
./download_map.py --test --direct-interface       # choose a physical default interface
./download_map.py --test --direct-interface eth0  # choose an interface explicitly
```

The test checks one to four representative tiles using the configured region
and maximum zoom, checks HTTP status and decodes bounded PNG/JPEG images.
The direct-interface option also performs its existing single startup
connectivity probe. It creates no map database or tile files and performs no
resume scan. Each result
reports direct, normal or fallback routing. An explicitly requested direct
interface fails the test if any sample needs normal fallback, even if
normal fallback can download images.

Normal downloads retain their concurrency and retry policy. A single transient
direct failure falls back for that tile; repeated failures pause direct routing
for 30 seconds, after which one requested tile tests recovery. No recovery probe
tiles are downloaded. Socket binding does not change system routes, Wi-Fi or
interface configuration. Downloads resume committed tiles in the map bundle
under `backend/data/maps/<region>/tiles.sqlite3`.

RRLS recovery receiver/mesh relay: [setup and radio firmware requirements](docs/backend/rrls.md).


Browser pages, scripts, rendering assets and their licenses live in the
[frontend repository](https://github.com/Rylan-Meilutis/Seds-Ground-Station-Frontend)
under `station_ui`. GroundStation fetches that repository at build time into
an external cache; it contains no frontend submodule or pinned frontend commit.

`build.py` fetches `main` by default; `--frontend-dev` selects `dev`. One immutable
checkout supplies both the WebUI and backend assets for that build. Updating
the UI only requires rebuilding, without a GroundStation source commit.
Launchers reuse the source recorded by the successful WebUI build and reject
changed station-asset bytes. Direct Cargo builds reuse that receipt, or fetch
`main` when no WebUI has been built yet. Use `python3 build.py` to refresh and
build both halves together.

`python3 build.py docker` also resolves the selected frontend branch before
building, so a newer UI invalidates Docker's cached application build layer.
When invoking Docker directly, pass a current `FRONTEND_SOURCE_REVISION` build
argument or use `--no-cache` to refresh that layer.

Set `GS26_FRONTEND_CHECKOUT_DIR` to move the managed cache, or
`GS_FRONTEND_SOURCE_DIR` to use an explicit local checkout (including offline
or source-archive builds). The frontend's `tests/station-*` files contain its
browser and artwork checks.

Camera permissions, mobile sharing, broadcast layouts and clean OBS output are documented in [Camera access and broadcast operation](docs/media/access-and-broadcast.md). Remote encoding uses the separate [native Video Transcoder](video_transcoder/README.md).
