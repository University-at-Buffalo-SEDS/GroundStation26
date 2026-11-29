# 3D buildings

The 3D map draws extruded building footprints on the terrain in the station's
**high-detail regions only** (the regions `download_map.py --regions` / the
picker / the RRLS profile selects). Everywhere else the 3D view shows terrain
and imagery alone. Like the imagery and the DEM, buildings are prefetched
before the trip and served offline; the station never contacts OpenStreetMap.

## Source, attribution and licence

| | |
| --- | --- |
| Data | OpenStreetMap building footprints and heights |
| Fetched from | the public Overpass API (`https://overpass-api.de/api/interpreter`, keyless; `MAP_BUILDINGS_OVERPASS_URL` selects another instance) by `map_downloader --buildings` |
| Attribution | "Buildings: © OpenStreetMap contributors" |
| Licence | Open Database License (ODbL) 1.0, <https://www.openstreetmap.org/copyright> |

The attribution is stored in the bundle (`metadata`), returned with every
reply and listed in `GET /api/credits` (shown on the UI's About page with the
imagery and terrain credits; nothing is drawn on the map itself).

## Heights

| Tags | Height used |
| --- | --- |
| `height` (`12`, `12.5 m`, `12,5`, `40 ft`, `12'6"`) | as given |
| `building:levels` (+ `roof:levels`) | 3 m per level |
| neither | 3 m for garages, sheds, carports, huts, kiosks, cabins, roofs, toilets, service buildings, greenhouses and containers; 6 m otherwise; a raised part 3 m above its base |
| base: `min_height`, else `building:min_level` × 3 m | 0 otherwise |

Building ways, `building:part` ways and building multipolygons (outer rings,
stitched from their member ways; inner courtyards are filled) are kept. An
outline that contains `building:part`s is dropped in favour of the parts
(the Simple 3D Buildings convention). Footprints are simplified (near-duplicate
and nearly collinear points closer than 0.3 m removed; under 2 m² dropped; at
most 512 points). The UI stands each building on the lowest terrain under its
footprint.

## Download

`python3 download_map.py` runs `map_downloader --buildings` after the imagery
and the DEM, for the same high-detail regions. `--no-buildings` skips it,
`--buildings-only` runs only it, and `--test` sends one tiny query (about
400 × 450 m) at each region's centre without writing anything. Queries go one
at a time in z12 chunks (about 7 × 10 km at 42° N, clipped to the regions),
with a 1.5 s pause between requests and backoff (15 s doubling to 5 min, at
most 8 attempts) on HTTP 429/502/503 and network errors. A chunk that Overpass
cannot answer whole (HTTP 504, a "runtime error" remark, or a reply over
96 MiB) splits into its four children, down to z14. Completed chunks are
recorded, so a stopped run resumes. A recorded chunk whose `query` differs
from what the current regions would ask (older bundles, a region box that
changed its clipping) or that is older than `--refresh-older-than DAYS` is
fetched again, and its new data replaces the chunk's tiles and split records
wholesale in one transaction. After a completed run, tiles and chunk records
outside the kept regions are pruned (the default regions plus this run's;
`--prune` keeps only this run's, `--keep-outside` keeps everything) and the
space is given back (see `map_downloader/README.md`). `--no-bundle-resume`, `--no-bundle` and
`--via-tiles` are refused for buildings. The User-Agent names the project
only: `SEDS-GroundStation-map-downloader/0.1 (+https://github.com/University-at-Buffalo-SEDS/GroundStation26)`.

The public Overpass servers ask heavy automated users to run their own
instance. Both profiles default to UB, URRG and Midland: a few dozen chunks.
`MAP_BUILDINGS_OVERPASS_URL` points at a self-hosted or another public
instance.

## Storage

`backend/data/maps/<region>/buildings.sqlite3` (`MAP_BUILDINGS_BUNDLE_PATH`
overrides):

- `building_tiles(z, x, y, count, data)`: one row per non-empty z15 tile
  (about 0.9 km square at 42° N). `data` is zlib-compressed `gs26-bldg-v1`.
- `building_chunks(z, x, y, buildings, fetched_at, query)`: completed fetch
  chunks; `query` records the encoding and the clipped bounds asked for.
- `metadata(key, value)`: `format`, `version`, `encoding`, `tile_zoom`,
  `extent`, `source`, `attribution`, `license`.

Each building is stored once, in the z15 tile holding its centroid; fetch
chunks align with z15 tiles, so one straddling two chunks is never stored
twice. Every tile is round-trip decoded before it is written, and is at most
4 MiB compressed. Writes go one chunk per transaction, after the disk-reserve
check (`--min-free-mib`, default 2048 MiB). In the RRLS profile the bundle
sits in the budgeted dataset directory: its SQLite file is capped at 2 GB,
the dataset lock and WAL checkpoints apply as for the other bundles, and it
counts toward the 50 GB dataset cap.

`gs26-bldg-v1` (one tile): `GSB1`, varint building count, then per building
varint top and varint base (decimetres above ground), varint point count and
zigzag-varint `(dx, dy)` deltas in tile units (0–4096 across the tile, x east,
y south; the first from the tile's north-west corner; rings are not closed,
and points of a building straddling the edge may fall outside 0–4096).

Sizes measured on real data: about 25–30 bytes per building compressed, plus
SQLite pages. OpenStreetMap building counts (November 2026) and estimates:

| Region | Buildings | Bundle | Overpass replies |
| --- | --- | --- | --- |
| URRG (Potter, NY) | ~9,900 | ~0.3 MB | ~13 MB |
| UB (Buffalo, NY) | ~87,000 | ~3 MB | ~115 MB |
| Midland, TX (city and launch area) | ~60,000 (estimate) | ~2 MB | ~80 MB |

## Routes

| Route | Permission | |
| --- | --- | --- |
| `GET /buildings/15/{x}/{y}.bin` | none (like `/tiles`) | one decoded `gs26-bldg-v1` tile (`application/octet-stream`, `X-Building-Count`); 204 when there is no bundle or no building in the tile; 400 for another zoom or out-of-range indices |
| `GET /api/buildings?lat=&lon=&radius_m=&max_buildings=` | view_data | the tiles around a point, nearest first |
| `GET /api/credits` | none | every credit the station supplies (map data and station software) |

`GET /api/buildings`: `radius_m` 100–8,000 (default 6,000), `max_buildings`
1–100,000 (default 40,000). Tiles within the radius are added nearest first
until the next would exceed `max_buildings` or 12 MiB of decoded tiles
(`truncated: true`).

```json
{"available": true, "format": "gs26.buildings", "version": 1, "encoding": "gs26-bldg-v1-base64",
 "tile_zoom": 15, "extent": 4096, "lat_deg": 42.7004, "lon_deg": -77.1941, "radius_m": 1500.0,
 "buildings": 3, "truncated": false,
 "tiles": [{"x": 9357, "y": 12077, "count": 2, "data": "R1NCMQ…"}],
 "source": "OpenStreetMap (via the Overpass API)", "attribution": "Buildings: © OpenStreetMap contributors",
 "license": "Open Database License (ODbL) 1.0"}
```

With no bundle the reply is still 200:
`{"available": false, "format": "gs26.buildings", "version": 1, "reason", "source", "attribution", "license"}`.

`GET /api/terrain/status` carries a `buildings` block: `available`, `tiles`,
`buildings`, `tile_zoom`, `source`, `source_url`, `attribution`, `license`.

`GET /api/credits`:

```json
{"version": 1, "credits": [
  {"id": "imagery", "kind": "map_data", "name": "Esri World Imagery", "text": "Imagery: Esri, …", "url": "https://…", "license": "Esri terms of use"},
  {"id": "buildings", "kind": "map_data", "name": "OpenStreetMap (via the Overpass API)", "text": "Buildings: © OpenStreetMap contributors", "url": "https://www.openstreetmap.org/copyright", "license": "Open Database License (ODbL) 1.0"},
  {"id": "tokio", "kind": "software", "name": "Tokio", "text": "Tokio asynchronous runtime", "url": "https://tokio.rs", "license": "MIT"}]}
```

`kind` is `map_data` or `software`; `url` and `license` are optional. The UI
renders the list as given in the About page's station credits section.

Tests: `map_downloader` `buildings::tests` (height/level parsing, Overpass
parsing with parts and multipolygons, simplification, encoding round trip,
region selection never including the continental coverage, chunk assignment
and split tracking, resume and the RRLS budget) and `options::tests`;
`backend` `buildings::tests`, `credits::tests` and `contract_fixtures`
(`buildings/area`, `buildings/area-unavailable`, `credits/station`,
`terrain/status-empty`); `tests/test_download_map.py`. No test touches the
network.
