# Offline map data

The terrain database is runtime data, excluded from Git by the `data/` ignore
rule. Pulling the repository or rebuilding does not install or restore it.

From the GroundStation repository root, run `python3 download_map.py` to populate
`backend/data/maps/north_america/tiles.sqlite3`. The downloader resumes existing
work. First use creates the output database and any missing parent directories;
paths are handled as filenames rather than SQLite URLs. Committed tiles are
available to the running station during download using SQLite WAL mode. If an
open fails, the error includes the exact output path for checking write access.
Its default coverage includes North America and higher-detail launch and
local regions. Do not delete the database to rebuild the application.

GroundStation and RRLS serve their own local map data to all connected web and
native clients. Docker mounts `./backend/data` into `/app/backend/data`; native
systemd installations must use the repository root as their working directory.

The backend detects a database downloaded after startup. An absent or unfinished
bundle is retried rather than permanently cached as missing or as the wrong
SQLite schema. Legacy JPEG directories remain supported. Clients retry visible
missing tiles at a bounded interval without disabling zoom-out; already loaded
tiles reuse their caches. Initial maps still require the actual downloaded data.

To diagnose a blank map, request an expected tile such as
`/tiles/5/8/11.jpg` (southern Ontario). A missing tile returns HTTP204; an available
exact or ancestor-derived tile returns a JPEG and an `X-GS26-Tile-Source` header.
Check the service's startup log and working directory if no terrain is available.

Temporary request/body/write failures retry quietly. A tile that exhausts its
retry allowance reports its final underlying error once. The default concurrency
is 1024 requests (64 with `--direct-interface`); `--max-concurrent` remains
available for explicit local tuning. Existing downloaded tiles are retained
across restarts.

On a terminal the whole run is one full-screen terminal UI (also over SSH):
region picker, an overall bar and ETA across every phase (each phase at its
own rate, weighted by expected time), the current phase and level, rates and
counters, a log panel for warnings and retries, and a settings screen (`s`:
concurrency, bandwidth and interface live; layers, regions, terrain zoom,
refresh, pruning and disk reserve from the next phase). A tile or buildings
chunk that uses up its retries pauses while the rest continues and asks: retry
now, retry later, try another interface or the normal route, skip, skip all
similar, or quit cleanly. Off a terminal or with `--non-interactive` the same
numbers print as plain lines and `--on-failure quit|skip|retry` decides
(default `quit`, the old behaviour; `skip` finishes without the item and exits
3). Ctrl-C commits what is in flight and exits 130. Keys, captures and
details: `map_downloader/README.md` ("Terminal UI").

A completed run upgrades the bundles in place: tiles outside the coverage plan
(by default the default regions plus this run's selection) are pruned and the
space given back, stale tiles (changed source, `--refresh-older-than DAYS`) are
replaced in place, buildings chunks from older fetches are replaced wholesale,
and `--migrate-legacy` folds old tile directories and half-built bundles into
the bundle. `--keep-outside`, `--prune` and `--compact` adjust this; the
station can keep running throughout (except for `--compact`). Details:
`map_downloader/README.md` ("Upgrading existing data").

The downloader reserves file descriptors for its configured concurrency before
opening network/database work. On Unix it raises only its own soft limit to
`2 * concurrency + 256` when necessary, preserving the existing hard limit. If
the hard limit is too low, it stops with an actionable error rather than silently
reducing concurrency or exhausting sockets during the download. At the default
1024 requests this requires2304 descriptors.

DNS results are shared per hostname for60 seconds, with one system lookup in
flight per host. A failed refresh can reuse a previously successful address for
at most five minutes, retrying DNS at most once per second; certificate/hostname
verification remains enabled. No DNS servers, interfaces or system-wide limits
are changed. Exhausted tile retries still report the final error, and restarting
the downloader retains completed tiles.

## Terrain (DEM)

`python3 download_map.py` also downloads the open AWS Terrain Tiles DEM
(Terrarium PNG) for the same regions into
`backend/data/maps/<region>/terrain.sqlite3`, for the 3D map and 3D replay.
`--no-terrain` skips it and `--terrain-only` refreshes only it. Request
`/terrain/12/{x}/{y}.png` or `/api/terrain/status` to check what is cached.
Sources, licences, routes and fallbacks: [terrain.md](terrain.md).

## 3D buildings

It then downloads OpenStreetMap building footprints with heights for the
high-detail regions only into `backend/data/maps/<region>/buildings.sqlite3`
(`--no-buildings` skips, `--buildings-only` runs only it). Request
`/api/buildings?lat=…&lon=…` or `/api/terrain/status` (`buildings`) to check
what is cached. Source, licence (ODbL), sizes and routes:
[buildings.md](buildings.md).
