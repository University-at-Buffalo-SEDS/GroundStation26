# Offline maps

Run `./download_map.py` normally. Existing bundle tiles are retained and skipped on
restart; do **not** delete the database to use these fixes. Parallel HTTP downloads
feed one bounded SQLite batch writer, while resume scans run once per zoom before
writing starts. A failed read or commit stops the run with an error.

To send the downloader's traffic out one interface (for example a second
Ethernet or Wi-Fi link while the station's VPN stays up for everything else):

```sh
./download_map.py --direct-interface        # auto-detect physical default
./download_map.py --direct-interface en0    # explicit macOS interface
./download_map.py --direct-interface eth1   # explicit Linux interface
```

Every downloader socket (imagery, terrain and the buildings' Overpass
requests) is bound to that interface: `SO_BINDTODEVICE` on Linux, `IP_BOUND_IF`
on macOS, and HTTP proxies are bypassed for them. This is per socket of this
process only: no routes, policy rules, firewall rules, interface settings,
Wi-Fi settings or DNS configuration change, and no other traffic on the
machine is affected. Host name lookups (a few per run, cached) still use the
system resolver.

What the interface needs:
- Linux 5.7 or newer lets an ordinary user bind a socket to a device (the Pi 5
  kernels are 6.x); older kernels need `CAP_NET_RAW`
  (`sudo setcap cap_net_raw+ep target/release/map_downloader`).
- A route to the internet through that interface in the main routing table,
  e.g. the default route its DHCP lease installs (any metric; a VPN's higher
  priority does not matter, because a bound socket only considers routes
  through its own device). `ip route show dev eth1` should list a `default`.
- If the VPN itself runs over the same physical link, the download shares that
  link; keep `--max-concurrent`/`--max-bandwidth-mibps` modest.

A startup probe (three tries) checks the interface. If it fails, the run stops
with the reason and what to check (no such interface, no route through it,
binding refused) instead of downloading anything another way. During a run,
three consecutive direct failures pause direct requests for thirty seconds;
the progress display shows `route direct via eth1: <reason>, retrying in N s`,
tiles keep their retry allowance, and the next request tries the same
interface again. The normal route is never used unless you pass
`--direct-fallback` (`MAP_DIRECT_FALLBACK=1`), which restores the old
behaviour of switching to the normal route while the interface is paused.

HTTP concurrency defaults to 64 when bound to an interface (1024 otherwise):
a single uplink given 1024 parallel requests times them out, which looked like
an unusable interface and caused route flapping. `--max-concurrent N`
(`MAP_MAX_CONCURRENT`) overrides either default.

The default disk reserve is 2048 MiB. Override with `--min-free-mib N` or
`MAP_MIN_FREE_MIB=N`. Low space pauses the download with a terminal error, retaining
committed tiles for a later run. Both direct downloads and directory-to-bundle packaging checkpoint their WAL
rather than making a full-database VACUUM copy. Packaging also checks the reserve
and commits at most 16 MiB of image data at a time; a disk-space failure keeps
both committed bundle data and input tiles, then exits unsuccessfully. Legacy
unbundled/via-tiles downloads also check the reserve before atomic writes, with
at most 32 file writes and 32 MiB aggregate headroom independent of HTTP concurrency.
That headroom covers all 32 maximum-size bodies plus 16 MiB for allocation/metadata;
each permit remains held until the atomic rename. Existing tile space is already
included in available disk calculations and is released only after replacement.

Each tile body is limited to 512 KiB, sufficient for the source's 256-pixel JPEG/PNG
raster tiles. Oversized responses are terminal for that tile. HTTP response buffers
can retain up to configured concurrency × 512 KiB; queued/batched payload copies
add at most 32 MiB. New successful HTTP responses must fully decode as PNG/JPEG
with valid bounded dimensions and image trailers before storage; HTML error pages
and truncated images use the same quiet bounded retries as network failures.
At most four image decoders run concurrently on blocking workers, retaining the
original body without an extra copy. Normal HTTP requests have a ten-second
connection deadline and sixty-second total deadline; direct requests have
six-second connection and thirty-second total deadlines. SQLite cache, coordinate sets, HTTP/TLS buffers and runtime
state consume additional memory. HTTP concurrency and existing bandwidth limits
remain configurable as before.

Default coverage caches North America at zooms 0–8 and the three high-detail
regions at zooms 9–17: UB, the URRG launch/recovery area near Potter, NY, and
Midland, TX (city and airport to zoom 16, plus the West Texas launch site with
about 10 km of recovery area to zoom 17). These are the same regions as the
RRLS profile below; `--regions` picks a subset. The URRG
bounds are longitude -77.30 to -77.05, latitude 42.60 to 42.80 (about 20 × 22 km),
around the [official URRG field map](https://www.urrg.us/content.aspx) at
4270 NY-364. Both download modes use the same coverage, de-duplicate overlapping
tiles, and retain the existing bundle on resume. `--test` includes one URRG tile
at the configured high zoom and remains a small read-only connection probe.

## Terrain (DEM)

`./download_map.py` downloads the imagery and then, with `map_downloader
--terrain`, the open AWS Terrain Tiles DEM in Terrarium PNG encoding
(`https://s3.amazonaws.com/elevation-tiles-prod/terrarium/{z}/{x}/{y}.png`,
keyless; attribution: Mapzen/Tilezen terrain sources, SRTM, USGS 3DEP,
GMTED2010, ETOPO1 and others, see
<https://github.com/tilezen/joerd/blob/master/docs/attribution.md>). It covers
North America at zooms 0–6 and the selected high-detail regions (`MAP_REGIONS`)
from zoom 7 to `MAP_TERRAIN_MAX_ZOOM` (default 12, at most 15), about 5,000
tiles for the default regions. Tiles go to their own bundle,
`terrain.sqlite3` beside `tiles.sqlite3` (`MAP_TERRAIN_BUNDLE_PATH`
overrides), direct-to-DB only, with the same resume, validation, body cap,
reserve and bandwidth rules. `--no-terrain` skips it, `--terrain-only` runs
only it, and `--test` probes one terrain tile per region as well.
The station serves it offline (`docs/backend/terrain.md`).

## 3D buildings (OpenStreetMap)

After the DEM, `./download_map.py` runs `map_downloader --buildings`: OpenStreetMap
building footprints with heights (`height`, else `building:levels` at 3 m per
level, else 3–6 m by type; `min_height` / `building:min_level` for raised
parts) for the selected high-detail regions **only** (`MAP_REGIONS`, the
GroundStation defaults, or the RRLS boxes; never the North America base
coverage). Data © OpenStreetMap contributors, ODbL 1.0; the attribution is
stored in the bundle and served by the station (`GET /api/credits`).

They come from the public Overpass API (`MAP_BUILDINGS_OVERPASS_URL` selects
another instance) one z12 chunk at a time, 1.5 s apart, with backoff on
429/502/503 and a split into smaller chunks when a chunk times out or its reply
exceeds 96 MiB. They go to `buildings.sqlite3` beside `tiles.sqlite3`
(`MAP_BUILDINGS_BUNDLE_PATH` overrides): one zlib-compressed tile per non-empty
z15 tile (quantized, delta-encoded rings) and a record of completed chunks, so
a stopped run resumes. The disk reserve applies; in the RRLS profile the
bundle is capped at 2 GB, shares the dataset lock and WAL checkpoint rules and
counts toward the 50 GB dataset cap. `--no-buildings` skips it,
`--buildings-only` runs only it, and `--test` sends one tiny query per region.

| Region | Buildings | Bundle | Overpass replies |
| --- | --- | --- | --- |
| URRG | ~9,900 | ~0.3 MB | ~13 MB |
| UB | ~87,000 | ~3 MB | ~115 MB |
| Midland (city and launch area) | ~60,000 (estimate) | ~2 MB | ~80 MB |

Both profiles' default regions take a few dozen requests to the public Overpass
servers. `MAP_BUILDINGS_OVERPASS_URL` points at another instance. Details:
`docs/backend/buildings.md`.

```sh
python3 download_map.py --profile rrls --buildings-only --test   # tiny read-only probe
python3 download_map.py --profile rrls --buildings-only           # UB, URRG, Midland
python3 download_map.py --regions urrg,ub --buildings-only        # GroundStation, chosen regions
```

## Compact RRLS dataset

```sh
python3 download_map.py --profile rrls --test  # read-only, four small probes at most
python3 download_map.py --profile rrls --min-free-mib 30720
python3 run_rrls.py --frontend-dev
```

The RRLS profile writes `backend/data/maps/rrls/tiles.sqlite3`, independently of
GroundStation's `north_america` dataset. At every zoom 0–17 it selects only:

| Area | Longitude bounds | Latitude bounds |
| --- | --- | --- |
| UB North, South and Downtown campuses | -78.91 to -78.74 | 42.87 to 43.04 |
| URRG Potter launch and recovery vicinity | -77.30 to -77.05 | 42.60 to 42.80 |
| Midland city and airport (zooms 0–16) | -102.30 to -101.95 | 31.85 to 32.10 |
| West Texas launch site and ~10 km recovery area | -102.15 to -101.94 | 31.67 to 31.85 |

UB locations follow the university's official [North](https://www.buffalo.edu/admissions/visit.to-north-campus.html),
[South](https://www.buffalo.edu/admissions/visit.to-south-campus.html), and
[Downtown](https://www.buffalo.edu/home/visiting-ub.to-downtown-campus.html)
campus directions. The Midland airport is near 31°57'N, 102°12'W on the
[FAA airport diagram](https://aeronav.faa.gov/afd/22JAN2026/SC_rear_22JAN2026.pdf).
The launch site is at 31.758 N, 102.046 W. The city box stops at zoom 16 so the
launch and recovery area fits the worst-case plan at zoom 17. Outside the boxes,
coarse boundary tiles may still cover adjacent land; the profile never requests
the bulk continental coverage.

The default plan has 32,552 distinct tiles across all zooms. Each image is capped
at 512 KiB; even allowing 64 KiB per tile for SQLite pages/indexes plus 64 MiB setup,
the conservative plan is about 19.27 GB. Actual imagery is usually much smaller.
`MAP_MAX_ZOOM` can reduce coverage resolution; RRLS rejects values above 17.
HTTP concurrency and bandwidth settings are unchanged. `MAP_PROFILE=rrls` is
also supported. An explicit `--profile` overrides that environment variable.

RRLS requires resumable direct-to-DB mode. It rejects `--via-tiles`,
`--no-bundle`, and `--no-bundle-resume`, rather than creating duplicate copies or
deleting a previous bundle. The dataset has a **50,000,000,000-byte cap** (decimal
50 GB, stricter than 50 GiB), counting the main database, WAL, sidecars, nested
files and temporary/legacy files in its directory. An exclusive OS file lock
prevents two RRLS downloaders writing the same dataset. Symlink entries are
rejected. The lock is released automatically on process exit, including crashes.

SQLite's main file is capped at 23 GB via `max_page_count` on every connection.
The single writer admits at most 32 tiles/16 MiB of image data per transaction,
disables dirty-page spills, and requires a successful WAL TRUNCATE checkpoint
before and after each batch. One transaction can therefore emit at most one WAL
frame per database page. Admission reserves the full 23 GB main-file cap, a full
main-file-sized WAL with frame headers, 128 MiB for transient/index/allocation
overhead, and the measured size of every other dataset file. SQLite temporary
storage stays in memory; initialization uses one schema transaction, and RRLS
finalization only checkpoints (it skips optional ANALYZE/optimize writes). No
VACUUM copy or legacy tile copy is made. These
bounds protect the peak size, rather than checking only after a large commit.
Do not use an unrelated process to write into the dataset during download.

A pinned backend reader can prevent WAL truncation: the downloader stops with
an actionable error and retains committed tiles. Run it again once those reads
finish. A page cap, disk reserve, existing oversized database, extra files, or
budget failure likewise stops without deleting data. Preexisting data already
over the cap is refused; it is never silently removed to make room. Existing
tiles are checked individually on every run, so changed bounds queue missing
tiles even after an older run completed a zoom.

`run_rrls.py` and `run_groundstation.py --rrls` automatically serve the `rrls`
dataset and initially center the map at UB. Normal GroundStation continues to
serve `north_america`. Explicit `MAP_REGION` selects another dataset for either
role and for the downloader; use the same value on both sides. For example:

```sh
MAP_REGION=my_rrls python3 download_map.py --profile rrls
MAP_REGION=my_rrls python3 run_rrls.py --frontend-dev
```

`MAP_BUNDLE_PATH`/`--bundle-path` still selects a custom download output; its
parent directory becomes the budgeted dataset. Serving a custom filename still
requires placing it as `tiles.sqlite3` in the selected backend dataset. Avoid
placing an unrelated large dataset in that same directory. `--test` does not
create or lock a dataset, and samples only the configured local regions plus
the shared zoom 0 tile. The default GroundStation profile and its download paths
remain unchanged.


## Corrupt cached tiles and read-only checks

Resume reads only each saved tile's 32-byte header, 12-byte trailer and length.
HTML responses, missing blobs, invalid PNG dimensions and obvious truncated
JPEG/PNG bodies stay in the pending coordinate set. Valid cached headers remain
skipped. Only a successful, fully decoded new image replaces the affected tile;
old cached data is not deleted before the replacement commits. This bounded
header check is not a full integrity scan of multi-gigabyte map imagery, so damage
inside an otherwise well-formed compressed image requires the explicit targeted repair below.
The legacy directory path uses the same cheap resume check.

`--test` additionally decodes only its few selected cached coordinates and reports
invalid samples clearly, alongside the public endpoint connection results. It
opens an existing bundle in immutable read-only mode and creates no directories,
databases or sidecars. A nonempty WAL prevents a consistent immutable cache check:
stop the downloader after its checkpoint, then repeat the test. The cache is left unchanged.
A successful connection probe alone does not certify every existing cached tile.


To replace a known bad tile without scanning/deleting the map dataset or starting
a region download, repeat your profile/interface/storage options and add:

```sh
python3 download_map.py --profile rrls --repair-tile 17/37437/48311
# Multiple known coordinates, maximum 32 distinct tiles:
python3 download_map.py --repair-tile 17/37437/48311 --repair-tile 17/36836/48184
```

Repair fetches only those coordinates, including when a corrupt old image retains
a valid header and trailer. A failed request, invalid HTTP200 body or unavailable
tile leaves its old row/file intact and exits unsuccessfully. Unselected tiles
are unchanged. Replacement images still require full bounded raster decoding,
HTTP retries/bandwidth limits, disk reserve and the RRLS database/WAL budget.
Coordinates must fit the selected profile and configured maximum zoom. Repair
requires resume; `--test`, `--no-bundle-resume`, and `--via-tiles` bundle rebuilds
cannot be combined with it. Legacy unbundled image files can be repaired using
`--no-bundle`. A successful targeted repair is not a whole-dataset integrity scan.
