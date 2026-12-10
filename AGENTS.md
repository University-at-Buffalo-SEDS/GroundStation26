# Repository Guidelines

## Project Structure & Module Organization

- `backend/` is the Axum backend (`backend/src`). Runtime data lives under `backend/data`, and calibration files live
  under `backend/calibration`.
- The Dioxus UI lives in its own repository (Seds-Ground-Station-Frontend); `build.py` checks it out or uses
  `GS_FRONTEND_SOURCE_DIR`, and bundled output goes to `frontend/dist` (ignored).
- Large backend modules are directories: `foo.rs` holds the shared types and `foo/` holds focused submodules and
  tests (for example `gse/`, `comms/`, `web/`, `telemetry_task/`, `rrls/`, `board_recovery/`). Functions cited by
  `safety_catalog_rules.rs` and `safety_catalog_rules_boards.rs` stay in the file the catalog names.
- `shared/` contains Rust crates shared by the backend and other tools.
- No source file may exceed 1500 lines (`tests/test_source_file_size.py`); split it instead.
- `map_downloader/` holds the Rust crate for map-related utilities; `download_map.py` fetches map data into `data/`.
- Root tooling includes `build.py`, `run_groundstation.py`, and `docker-compose.yml` for orchestration.

## Build, Test, and Development Commands

- `python3 build.py` builds the frontend web bundle and backend in parallel.
- A live progress view runs on a terminal; `--plain` (and CI, pipes, `NO_COLOR`) gives plain lines. See
  `docs/build-progress.md`; new build steps are named in `scripts/station_view.py`.
- `python3 build.py debug|backend_only|frontend_web` selects common local builds. One backend binary holds every station
  mode; `testing|hitl-mode|test-fire-mode` are still accepted and build the same binary.
- `python3 build.py docker` builds Docker images; add `pi_build` for Raspberry Pi (`python3 build.py docker pi_build`).
- `python3 build.py ios|ios_sim|macos|windows|android|linux` builds a platform-specific frontend bundle.
- `python3 run_groundstation.py [testing|hitl-mode]` builds the frontend and runs the backend in that station mode.
- `python3 run_groundstation.py --testing|--hitl-mode|--test-fire-mode` is the preferred explicit form (sets
  `GS_STATION_MODE`; modes can also be switched from the UI while idle).
- `python3 download_map.py` downloads map data needed by the UI.
- `cargo build -p groundstation_backend --release` builds the backend only.
- `cargo test` runs workspace tests (add `-p <crate>` for a single crate).

## Coding Style & Naming Conventions

- Rust uses 4-space indentation; format with `cargo fmt --all` (rustfmt defaults). CI checks `cargo fmt --all --check`.
- Naming: `snake_case` for modules/functions, `CamelCase` for types, `SCREAMING_SNAKE_CASE` for constants.
- Keep feature flags explicit in `Cargo.toml` and avoid platform-specific code paths outside guarded modules.

## Testing Guidelines

- Use `cargo test` from the repo root or a crate directory.
- Tests read the station mode from `GS_TEST_STATION_MODE` (unset: normal), and the `firmware_sim` and
  `raspberry_pi` features compile different code and tests. `python3 scripts/test_matrix.py` runs the
  backend suite in every feature set (default, firmware_sim, raspberry_pi, both) x every mode (normal,
  testing, test_fire, hitl, integrated_ground_test), the other workspace crates once, and with
  `--fmt --python` rustfmt and the Python tests. Org GitHub Actions are disabled, so run it locally
  before pushing backend changes; `-f`/`-m` narrow it, `--release` uses the release profile.
- Place unit tests in `#[cfg(test)]` modules or add integration tests under `tests/`.
- There is no stated coverage target; add tests alongside new logic when feasible.

## Commit & Pull Request Guidelines

- Commit history favors short, imperative, lower-case messages (e.g., "fix build script").
- PRs should include a concise description, any linked issues, and screenshots for UI changes.
- Call out new data files or config changes explicitly.

## Configuration & Runtime Notes

- Set the device identifier in `.cargo/config.toml`.
- The Rust backend serves HTTP on 3000 and HTTPS on 443 with persistent self-signed certificates.
  Docker publishes 80/443 directly. This applies to GroundStation and RRLS; see `docs/backend/https.md`.
