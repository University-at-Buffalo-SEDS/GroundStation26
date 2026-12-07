# Offline maps

Run `./download_map.py` normally. Existing bundle tiles are retained and skipped on
restart; do **not** delete the database to use these fixes. Parallel HTTP downloads
feed one bounded SQLite batch writer. A failed read or commit stops the run with
an error.

## Terminal UI

`./download_map.py` checks its options and replaces itself with one
`map_downloader --session` process that runs the whole download: planning,
imagery, terrain and buildings. On a terminal (including SSH to the station
Pi) that process draws one full-screen UI on the terminal's alternate screen
for the whole run and gives the terminal back clean when it ends (normal exit,
Ctrl-C, SIGTERM/SIGHUP or a crash), followed by a short plain summary. Nothing
scrolls past or wraps into the rest of the terminal: warnings such as
`overpass-api.de: HTTP 502 Bad Gateway; trying lz4.overpass-api.de now` go to
the log panel.

Each phase runs as a headless worker (the same binary with `MAP_EVENTS=1`)
that reports progress and log lines to the session and takes its answers and
live settings on stdin, so per-phase state (layer, regions, sockets bound to
an interface) stays separate and a failing phase cannot leave the terminal in
raw mode. The screen redraws only when something changed, at most every
150 ms, and adapts to resizes down to 80x24.

Without `--regions` the run starts with the region picker (counts are zoom
9-17 imagery tiles):

```
 GroundStation map download · groundstation · default regions          00:00:00
 dataset backend/data/maps/north_america  route normal (configured)
 disk free - (reserve 2048 MiB)  concurrency 1024 · cap 2.5 MiB/s
┌ High-detail map regions ─────────────────────────────────────────────────────┐
│ Pick the high-detail regions (zoom 9-17); other coverage is unchanged.       │
│                                                                              │
│ [x] URRG launch field (Potter, NY)             12,474 tiles  ~311-498 MB     │
│ [ ] UB campus (Buffalo, NY)                     7,246 tiles  ~181-289 MB     │
│ [ ] Midland, TX (city, airport, launch site)   12,807 tiles  ~320-512 MB     │
│                                                                              │
│ Total: 12,474 tiles, ~311-498 MB of imagery                                  │
│                                                                              │
│                                                                              │
│                                                                              │
│                                                                              │
│                                                                              │
│                                                                              │
│                                                                              │
│                                                                              │
│                                                                              │
│                                                                              │
│                                                                              │
└──────────────────────────────────────────────────────────────────────────────┘
 ↑↓  move  space  toggle  a  all  enter  download  q  cancel
```

While it runs (captured at 80x24, part way through buildings):

```
 GroundStation map download · groundstation · regions urrg,ub          01:12:09
 dataset backend/data/maps/north_america  route direct via eth1
 disk 52.0 GiB free (reserve 2.0 GiB)  concurrency 64 · cap 2.5 MiB/s
┌ Overall (all phases) ────────────────────────────────────────────────────────┐
│████████████████████████████████████████████░░░░░░░░░░░░  79.3%  ETA 0h29m04s │
│ ✓ imagery     1,204,311/1,204,311   tiles  done                              │
│ ✓ terrain        45,120/45,120      tiles  done                              │
│ ▶ buildings         241/320         chunks ETA 0h29m04s                      │
└──────────────────────────────────────────────────────────────────────────────┘
┌ Phase 3/3: buildings · z12 · from lz4.overpass-api.de ───────────────────────┐
│████████████████████████████████████░░░░░░░░░░░░ 241/320  75.3%  ETA 0h29m04s │
│ 2.7 chunks/min · 0.23 MiB/s · written 96.0 MiB                               │
│ fetched 41  saved before 200  failed 0  retrying 1                           │
└──────────────────────────────────────────────────────────────────────────────┘
┌ Log ─────────────────────────────────────────────────────────────────────────┐
│ 01:12:09 Counting what each phase still needs (scanning saved map data)...   │
│ 01:12:09 Plan: imagery 1,204,311 tiles (1,152,311 saved); terrain 45,120 tile│
│ 01:12:09 imagery complete.                                                   │
│ 01:12:09 terrain complete.                                                   │
│ 01:12:09 Buildings chunk 12/1150/1504: 1843 building(s) in 9 tile(s) from lz4│
│ 01:12:09 Buildings chunk 12/1150/1505: overpass-api.de: HTTP 502 Bad Gateway;│
│ 01:12:09 Buildings chunk 12/1150/1505: lz4.overpass-api.de: no reply within 9│
└──────────────────────────────────────────────────────────────────────────────┘
 q  stop  s  settings  ↑↓ pgup/pgdn  log  end  follow  ?  help
```

- **Header**: profile, regions, dataset directory, route (interface, paused
  or fallback state) and free disk against the reserve, concurrency and
  bandwidth cap.
- **Overall**: every phase of the run with its own counts and ETA. Each
  phase's ETA comes from its own measured rate; a phase not started yet uses
  the rate of an earlier phase with the same unit (terrain borrows the
  imagery tile rate, buildings never do: they start at 6 s per chunk, marked
  `est.`). The overall ETA is their sum, and the overall bar is weighted by
  each phase's expected time, so a million quick tiles no longer read 99.9 %
  while 300 slow buildings chunks remain. The bar never moves back.
- **Phase**: the current phase and level (zoom, or the buildings chunk set)
  with its ETA, rate (slow units per minute), MiB/s and bytes written, and
  `fetched`, `saved before` (already in the bundle), `failed`, `retrying`
  (waiting out a backoff) and decisions waiting for you. Before downloading
  it shows the scan of saved tiles (`Planning: scanning saved map data`).
- **Log**: everything the phases print, warnings highlighted; scroll it.

### Keys

| Key | Where | Does |
|-----|-------|------|
| `q` | main | stop cleanly (asks first) |
| `Ctrl-C` | anywhere | stop cleanly at once: no new work, everything in flight commits, exit 130; again quits immediately (committed data is kept) |
| `s` | main, prompts | settings screen (`Esc`/`s` back) |
| `?` | main | key help |
| `↑ ↓ PgUp PgDn Home End` | main | scroll the log (`End` follows the newest line) |
| `1`-`6`, `↑ ↓ Enter` | failure prompt | choose an answer |
| `a` | failure prompt | give the next answer to every waiting item |
| `↑ ↓`, `← →`/space, `Enter`, `R` | settings | select, change, type a value, restart the run |
| `↑ ↓`, space, `a`, `Enter`, `q` | region picker | move, toggle, all, start, cancel |
| `q`/`Enter` | finished | exit |

### When a tile or chunk keeps failing

A tile gets 40 attempts with backoff, a buildings chunk 8 rounds over every
Overpass host (it moves to the next host at once; only after every host failed
it waits 5 s doubling, capped at 60 s, Retry-After included;
`MAP_BUILDINGS_RETRY_BASE_S` changes the 5 s base; see
[Overpass hosts and failover](#overpass-hosts-and-failover)). When
an item uses them up it pauses, the rest of the work carries on, and the UI
asks:

```
 GroundStation map download · groundstation · regions urrg,ub          01:12:09
 dataset backend/data/maps/north_america  route direct via eth1
 disk 52.0 GiB free (reserve 2.0 GiB)  concurrency 64 · cap 2.5 MiB/s
┌ Overall (all phases) ────────────────────────────────────────────────────────┐
│████████████████████████████████████████████░░░░░░░░░░░░  79.3%  ETA 0h29m04s │
│ ✓ imagery     1,204,311/1,204,311   tiles  done                              │
│ ✓ terrain        45,120/45,120      tiles  done                              │
│ ▶ buildings         241/320         chunks ETA 0h29m04s                      │
└──────────────────────────────────────────────────────────────────────────────┘
┌ Phase 3/3: buildings · z12 · from lz4.overpass-api.de ───────────────────────┐
│████████████████████████████████████░░░░░░░░░░░░ 241/320  75.3%  ETA 0h29m04s │
│ 2.7 chunks/min · 0.23 MiB/s · written 96.0 MiB                               │
│┌ buildings chunk 12/1150/1505 needs a decision ─────────────────────────────┐│
└│ Reason: HTTP 502 Bad Gateway                                               │┘
┌│ Failed 8 attempts. Other work continues; this chunk waits.                 │┐
││                                                                            ││
││ ▶ 1 Retry now                                                              ││
││   2 Retry later (requeue at the end)                                       ││
││   3 Try a different interface...                                           ││
││   4 Skip this item                                                         ││
││   5 Skip all similar failures this run (buildings: HTTP 502)               ││
││   6 Quit (clean stop, everything committed)                                ││
└└────────────────────────────────────────────────────────────────────────────┘┘
 1-6/↑↓  choose  enter  decide  s  settings  ctrl-c  stop
```

1. **Retry now** with a fresh budget.
2. **Retry later**: requeued at the end of its level.
3. **Try a different interface**: switches the run's downloads (tiles and
   Overpass) to the normal route, `auto` or a detected physical interface,
   then retries now. This is an explicit choice, so it may use the normal
   route even without `--direct-fallback`; later phases keep it.

   ```
   ┌ buildings chunk 12/1150/1505 needs a decision ─────────────────────────────┐
   │ Reason: HTTP 502 Bad Gateway                                               │
   │ Failed 8 attempts. Other work continues; this chunk waits.                 │
   │                                                                            │
   │ Send the run's downloads through:                                          │
   │ ▶ normal route (no interface binding)                                      │
   │   auto (default-route interface, now eth1)                                 │
   │   eth0                                                                     │
   │   eth1                                                                     │
   │   wlan0                                                                    │
   │ enter: switch and retry now · esc: back                                    │
   └────────────────────────────────────────────────────────────────────────────┘
   ```
4. **Skip this item**: the phase finishes without it.
5. **Skip all similar failures this run**: same phase and class (`HTTP 502`,
   `timeout`, `connection`, `DNS`, ...); later ones are skipped without asking.
6. **Quit**: a clean stop, everything committed (exit 130).

The prompt shows the reason and how many times the item failed; several
waiting items queue (`1 of 3`). A phase that skipped anything finishes its
other work, leaves pruning for a complete run and the run exits with status 3;
run again to fetch what was skipped.

Without the UI (no terminal, `CI` set, `--non-interactive`, `--test`,
`--repair-tile`) the run prints plain lines and `--on-failure`
(`MAP_ON_FAILURE`) decides:

- `quit` (default, the downloader's long-standing behaviour): requeue the item
  once at the end of its level; if it fails again the phase fails after that
  level and the run stops (exit 1; committed data is kept);
- `skip`: requeue once, then skip it (exit 3 at the end, no pruning);
- `retry`: requeue it up to 5 times, then as `quit`.

```
buildings chunk 12/1150/1504 failed 8 attempts (HTTP 502 Bad Gateway): requeued at the end of this level (--on-failure skip).
buildings chunk 12/1150/1504 failed 8 attempts for the 2nd time (HTTP 502 Bad Gateway): skipped for this run (--on-failure skip).
buildings: 1 item(s) skipped this run; everything else is saved. Pruning is left for a complete run; run again to fetch them.
```

### Settings

`s` opens the settings screen. Each entry says when a change takes effect:
`live` (the running phase takes it at once), `next phase`, or `restart` (`R`
stops the current phase cleanly and restarts the run with the new settings).
Changes that alter the plan (regions, terrain zoom, refresh age, profile)
recount it before the next phase. The list scrolls with the selection on a
short terminal (Profile is below Disk reserve here).

```
 GroundStation map download · groundstation · regions urrg,ub          01:12:09
 dataset backend/data/maps/north_america  route direct via eth1
 disk 52.0 GiB free (reserve 2.0 GiB)  concurrency 64 · cap 2.5 MiB/s
┌ Settings ────────────────────────────────────────────────────────────────────┐
│ Concurrency                 64                 ◀▶ ⏎  [live]                  │
│ Bandwidth cap (MiB/s)       2.5                ◀▶ ⏎  [live]                  │
│ Interface                   eth1               ◀▶    [live]                  │
│ Normal-route fallback       off                ◀▶    [next phase]            │
│ Regions                     urrg,ub            ⏎     [next phase]            │
│ Layer: imagery              on                 ◀▶    [next phase]            │
│ Layer: terrain              on                 ◀▶    [next phase]            │
│ Layer: buildings            on                 ◀▶    [next phase]            │
│ Overpass hosts              (default)          ⏎     [next phase]            │
│ Terrain max zoom            13                 ◀▶ ⏎  [next phase]            │
│ Refresh older than (days)   0                  ◀▶ ⏎  [next phase]            │
│ Prune when complete         default            ◀▶    [next phase]            │
│ Disk reserve (MiB)          2048               ◀▶ ⏎  [next phase]            │
└──────────────────────────────────────────────────────────────────────────────┘
┌ Interface ───────────────────────────────────────────────────────────────────┐
│ Where requests go: normal (the system route, e.g. a VPN), auto (the          │
│default-route physical interface) or a named interface (MAP_DIRECT_INTERFACE).│
│Switching applies live.                                                       │
└──────────────────────────────────────────────────────────────────────────────┘
 ↑↓  select  ←→  change  enter  edit  R  restart run  esc  back
```

Concurrency can be lowered live; raising it above the value the phase started
with applies from the next phase (that value sized the file-descriptor limit).
Every setting is one entry in `src/session/settings.rs` (`DEFS`: key, label,
description, type, scope, environment variable); adding a setting is adding an
entry there, plus a key in `src/live.rs` if it should apply live.

Questions the phases have also become dialogs: importing older map data found
beside a bundle (`--migrate-legacy` without asking) and, when a completed
phase would prune data outside the coverage, whether to remove it now
(the default) or keep it this run.

### Plain output

Off a terminal the session runs the same phases one after another, as
`download_map.py` used to: `map_downloader --plan` first (keys-only scan of
every phase), then each phase with the overall numbers. The scan prints

```
Scanning existing map data: 45,450 planned tiles, checking saved tile keys with 8 parallel readers
scanning: 23,034/45,450  50.7% ... | imagery found 23,034 of 45,450 needed
```

and the download one line every `MAP_PROGRESS_INTERVAL_S` seconds (default
15) and at the end of each level, overall first:

```
progress: overall 132/913  14.5%  ETA 0h01m48s | 1/1 imagery z5 66/180  36.7%  ETA 0h00m16s | 7.3 tiles/s ...
```

Ctrl-C reaches the running phase, which stops admitting tiles, lets the
batches in flight commit and exits with status 130 (the session waits for it);
a second Ctrl-C exits at once. Committed tiles are always kept: each batch is
its own transaction, and the next run resumes.

### How the scan works

Each zoom's planned tiles are cut into column chunks that never span the gap
between two coverage boxes, and a pool of read-only connections (one per CPU,
2 to 8; WAL readers, so the station keeps reading) runs one primary-key range
query per chunk in parallel. Saved tiles outside the plan (older, wider
coverage) are never read. The plan scans keys only (instant) for every phase;
each phase also checks each found image's header and trailer, as resume
always has, and then counts every found tile as done.

## Upgrading existing data

A run upgrades the bundles it writes instead of adding to them:

- **Pruning.** After every planned tile is in place, tiles outside the coverage
  plan are removed from that layer's database (imagery, terrain; buildings
  tiles and chunk records). By default the kept coverage is the profile's
  default plan (UB, URRG and Midland, North America at zooms 0-8, at the
  default depth: imagery 17, terrain 12) plus whatever this run planned, so
  `--regions ub` or a lower `MAP_MAX_ZOOM` never removes default coverage,
  while data from older plans (the Buffalo-Rochester corridor, the old West
  Texas box, Midland city at zoom 17, deeper zooms) goes. `--prune`
  (`MAP_PRUNE=selected`) keeps only this run's selection, e.g.
  `--regions urrg --prune`. `--keep-outside` (`MAP_PRUNE=off`) keeps everything.
  The run prints what it removes per zoom before removing it. A run that fails
  or is stopped prunes nothing; the database itself is never deleted.
- **Unused images** (left by pruned or replaced tiles) are removed as well.
- **Space.** Bundles created by this downloader use `auto_vacuum=INCREMENTAL`
  and release freed pages in 16 MiB `incremental_vacuum` steps. Older bundles
  keep the freed pages for later downloads to reuse (the run says how much);
  `--compact` (`MAP_COMPACT=1`) rewrites such a bundle into a new
  incremental-vacuum file and swaps it in. It checks free space for a copy of
  the live data plus the reserve (and the RRLS 50 GB dataset cap), and
  refuses, changing nothing, while anything else has the bundle open: stop the
  station first. No full-database `VACUUM` is ever run in place.
- **Stale tiles.** Each bundle records its tile source and each new tile its
  fetch time. When the source differs from the downloader's, or with
  `--refresh-older-than DAYS` (`MAP_REFRESH_OLDER_THAN_DAYS`), older tiles are
  queued with the missing ones and replaced in place; the old image stays
  served until its replacement commits. Tiles from older downloaders have no
  fetch time and count as old for `--refresh-older-than` only.
- **Buildings.** Each chunk records what it asked Overpass for (encoding and
  clipped bounds). A chunk from an older fetch (older bundles, different
  region clipping such as Midland's new launch box, or past
  `--refresh-older-than`) is fetched again and replaces that chunk's tiles and
  split records wholesale; nothing is appended beside the old data.
- **Leftovers from older installs.** A via-tiles directory (`tiles/`,
  `terrain/`) or half-built bundle (`*.sqlite.tmp`, `*.sqlite3.tmp`) beside a
  bundle is reported. `--migrate-legacy` (or "Import" in the terminal UI's
  dialog) imports every valid tile the bundle lacks, reads each back and
  compares it, and only then deletes the leftover; invalid files stay and are
  counted. The result is one database per layer per region.

Deletes, imports and vacuum steps are small transactions, each after the
disk-reserve check (and, for RRLS, a WAL TRUNCATE checkpoint).

## Running while the station is up

The station opens the bundles read-only and SQLite WAL lets it read committed
tiles while the downloader writes; it picks up new tiles as they commit and
loses pruned ones once the prune commits. Every write transaction is short
(at most 32 tiles or 2,000 deletions), so the station is never locked out for
long. In the RRLS profile, a station read that is still open when the
downloader needs a WAL TRUNCATE checkpoint stops the run with an error
(committed data kept); run it again when the reads finish. `--compact` is the
one step that needs the station stopped, and it refuses rather than swapping a
file under an open reader.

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
the header (or the plain progress line) shows `route direct via eth1: <reason>, retrying in N s`,
tiles keep their retry allowance, and the next request tries the same
interface again. The normal route is never used unless you pass
`--direct-fallback` (`MAP_DIRECT_FALLBACK=1`), which restores the old
behaviour of switching to the normal route while the interface is paused. In
the terminal UI you can also switch the run to another interface or the
normal route yourself: from a failure prompt ("Try a different interface") or
the Interface setting; that explicit choice is the only other way the normal
route gets used.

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
from zoom 7 to `MAP_TERRAIN_MAX_ZOOM` (default 13, at most 15), about 5,200
tiles for the default regions (zoom 13 adds 183 tiles, about 14 MB, for the 3D
map's finer grid near its centre; a resumed run fetches only those). Tiles go to their own bundle,
`terrain.sqlite3` beside `tiles.sqlite3` (`MAP_TERRAIN_BUNDLE_PATH`
overrides), direct-to-DB only, with the same resume, validation, body cap,
reserve and bandwidth rules. `--no-terrain` skips it, `--terrain-only` runs
only it, and `--test` probes one terrain tile per region as well.
The station serves it offline (`docs/backend/terrain.md`).

## 3D buildings (OpenStreetMap)

After the DEM, `./download_map.py` runs `map_downloader --buildings`: OpenStreetMap
building footprints with heights (`height`, else `building:levels` at 3 m per
level, else 3–6 m by type; `min_height` / `building:min_level` for raised
parts) and their appearance (type, levels, wall and roof material, roof shape
and colours, in the optional `building_appearance` table; bundles saved
without it stay valid and gain it chunk by chunk as chunks are refetched,
`--refresh-older-than DAYS`) for the selected high-detail regions **only** (`MAP_REGIONS`, the
GroundStation defaults, or the RRLS boxes; never the North America base
coverage). Data © OpenStreetMap contributors, ODbL 1.0; the attribution is
stored in the bundle and served by the station (`GET /api/credits`).

They come from the public Overpass API one z12 chunk at a time, failing over
across an ordered list of hosts, and split into smaller chunks when a chunk is
too slow for every host or its reply exceeds 96 MiB. They go to `buildings.sqlite3` beside `tiles.sqlite3`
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
servers. Details: `docs/backend/buildings.md`.

### Overpass hosts and failover

The hosts are tried in order; the defaults (checked 2026-12-07 with a tiny
building query, both answering the same Overpass JSON from two machines) are:

1. `https://overpass-api.de/api/interpreter`
2. `https://lz4.overpass-api.de/api/interpreter`

Set them with `download_map.py --overpass-url URL` (repeat it, or give a
comma-separated list), the **Overpass hosts** entry on the settings screen
(next phase) or `MAP_BUILDINGS_OVERPASS_URLS=URL,URL` (the older single-host
`MAP_BUILDINGS_OVERPASS_URL` still works when that is unset). Instances that
were checked and left out: `overpass.private.coffee` and its alias
`overpass.kumi.systems` (HTTP 200 with an HTML "runtime error" page instead of
JSON), `maps.mail.ru/osm/tools/overpass` and `overpass.openstreetmap.ru` (no
connection within 110 s), `overpass.openstreetmap.fr` (403, white-listed users
only), `z.overpass-api.de` (the same machine as `overpass-api.de`). Add one
back with `--overpass-url` once it answers JSON again.

- **Failover.** HTTP 429/502/503/504 (or any other error status), a reply that
  is not Overpass JSON, a connection error or no complete reply within the
  per-request timeout (90 s, `MAP_BUILDINGS_REQUEST_TIMEOUT_S`) moves the chunk
  to the next host at once.
- **Backoff only when every host failed** the chunk in a round: 5 s doubling,
  capped at 60 s (`MAP_BUILDINGS_RETRY_BASE_S` sets the base), at least the
  shortest `Retry-After` (seconds) a host sent, still capped at 60 s. After 8
  rounds the chunk waits for its decision like any failed item. A chunk that
  every host answered only with 504 or a timeout (or an Overpass timeout
  remark) splits into its four children instead, down to z14.
- **Health.** A host that fails 3 times in a row rests for a cool-down (300 s,
  `MAP_BUILDINGS_HOST_COOLDOWN_S`) and a host that sent `Retry-After` rests
  that long (at most the cool-down); resting hosts are passed over while
  another host is available, and a success clears a host's record.
- **Politeness.** One request is in flight for the whole phase (so at most one
  per host), two requests to the same host are at least 1.5 s apart, and the
  User-Agent names the project and its repository only:
  `SEDS-GroundStation-map-downloader/0.1 (+https://github.com/University-at-Buffalo-SEDS/GroundStation26)`.
- **Visibility.** Every saved chunk's log line names the host that served it
  (`... in 9 tile(s) from lz4.overpass-api.de`), each failover is logged with
  its reason, and the phase box title shows the host being asked now.
  Resuming is unchanged: saved chunks are skipped whichever host served them.

```sh
python3 download_map.py --buildings-only \
  --overpass-url https://lz4.overpass-api.de/api/interpreter \
  --overpass-url https://overpass-api.de/api/interpreter
```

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
