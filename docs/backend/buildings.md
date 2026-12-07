# 3D buildings

The 3D map and the 3D flight replay draw extruded building footprints on the
terrain in the station's **high-detail regions only** (the regions `download_map.py --regions` / the
picker / the RRLS profile selects). Everywhere else the 3D view shows terrain
and imagery alone. Like the imagery and the DEM, buildings are prefetched
before the trip and served offline; the station never contacts OpenStreetMap.

## Source, attribution and licence

| | |
| --- | --- |
| Data | OpenStreetMap building footprints and heights |
| Fetched from | the public Overpass API (keyless; `https://overpass-api.de/api/interpreter`, then `https://lz4.overpass-api.de/api/interpreter`; `--overpass-url` / `MAP_BUILDINGS_OVERPASS_URLS` sets the ordered list) by `map_downloader --buildings` |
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

## Appearance

Besides the geometry, newer downloads keep what a building looks like, so the UI can give its
walls a facade (material, colour, a row of windows per level) and its roof a shape and colour
(the UI drapes the station's satellite imagery on roofs and uses these where it has none):

| Tag | Kept as |
| --- | --- |
| `building` (or `building:part`) | its type, one of 11 codes (house, residential, commercial, industrial, civic, religious, outbuilding, farm, parking, greenhouse, roof); `yes` and unknown values: none |
| `building:levels`, `roof:levels` | rounded, 1–255 |
| `building:material` (`building:facade:material`) | brick, concrete, glass, metal, wood (also vinyl siding), plaster, stone |
| `roof:material` | tiles, concrete, metal, asphalt (shingles, tar paper, membranes), slate, glass, grass, wood, gravel, stone, thatch |
| `roof:shape` | flat, gabled, hipped, pyramidal, skillion, dome, gambrel, mansard, half-hipped, round, onion, cone, saltbox, sawtooth |
| `building:colour`, `roof:colour` (`…:color`) | RGB, from `#rgb`, `#rrggbb` or a colour name (`light grey`, `lightgrey` and `light_grey` alike) |

The code tables are `map_downloader/src/buildings/appearance.rs` (the UI's `buildings.js` keeps
the same). In OpenStreetMap around UB North (November 2026, 1,134 buildings) 55 % have a type
other than `yes`, 24 % a level count, 13 % a roof shape, about 5 % a colour and 2–5 % a
material; around URRG none do. Untagged buildings are drawn from their type and size by the UI.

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
400 × 450 m) at each region's centre without writing anything (failing over
like the download). Queries go one at a time in z12 chunks (about 7 × 10 km at
42° N, clipped to the regions) to an ordered list of Overpass hosts. HTTP
429/502/503/504 or another error status, a reply that is not Overpass JSON, a
network error or no reply within 90 s (`MAP_BUILDINGS_REQUEST_TIMEOUT_S`) move
the chunk to the next host at once; only when every host has failed it in a
round does it wait (5 s doubling, capped at 60 s, at least the shortest
`Retry-After`; at most 8 rounds). A host failing 3 times in a row, or sending
`Retry-After`, is passed over for a cool-down (300 s,
`MAP_BUILDINGS_HOST_COOLDOWN_S`). Two requests to the same host are at least
1.5 s apart. Each saved chunk's log line names the host that served it and the
terminal UI shows the host being asked. A chunk that Overpass cannot answer
whole (a reply over 96 MiB or a "runtime error" remark, or 504/timeouts from
every host) splits into its four children, down to z14. The host list, the
hosts checked and left out, and the details are in `map_downloader/README.md`
("Overpass hosts and failover"). Completed chunks are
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
`--overpass-url URL` (repeatable) or `MAP_BUILDINGS_OVERPASS_URLS=URL,URL`
puts a self-hosted or another public instance in the list, in order of
preference.

## Storage

`backend/data/maps/<region>/buildings.sqlite3` (`MAP_BUILDINGS_BUNDLE_PATH`
overrides):

- `building_tiles(z, x, y, count, data)`: one row per non-empty z15 tile
  (about 0.9 km square at 42° N). `data` is zlib-compressed `gs26-bldg-v1`.
- `building_chunks(z, x, y, buildings, fetched_at, query)`: completed fetch
  chunks; `query` records the encoding and the clipped bounds asked for.
- `building_appearance(z, x, y, tile_crc, data)`: optional, one row per tile
  that has any appearance tag. `data` is zlib-compressed `gs26-bldg-look-v1`;
  `tile_crc` is the CRC-32 of the `building_tiles` blob it was written with.
- `metadata(key, value)`: `format`, `version`, `encoding`, `appearance_encoding`,
  `tile_zoom`, `extent`, `source`, `attribution`, `license`.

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

`gs26-bldg-look-v1` (the appearance of one tile): `GSA1`, varint building
count (the tile's), then one record per building in the tile's order: a flags
byte, then one byte for each field whose bit is set (bit 0 type, 1 levels,
2 roof levels, 3 wall material, 4 roof material, 5 roof shape; codes are
1-based positions in the tables above) and three bytes R, G, B for bit 6
(wall colour) and bit 7 (roof colour). An untagged building is the byte 0,
a typical house two bytes.

`gs26-bldg-v2` (what the station serves to a client that asks for it):
`GSB2`, the v1 tile's body unchanged (everything after `GSB1`), then the
appearance records (everything after the look blob's count). A tile without
an appearance row, or whose row does not match it (its `tile_crc` differs, its
count differs or a record is malformed), is served as `GSB1`, so a v2 reply
can hold both kinds.

Sizes measured on real data: about 25–30 bytes per building compressed, plus
SQLite pages. Appearance adds about 2 bytes per building around UB North
(32.2 kB of raw v1 tiles to 34.6 kB with the records, +7 %) and nothing where
no building is tagged.

### Bundles saved before appearance existed

They stay valid and are never fetched again because of it: a chunk's `query`
still names `gs26-bldg-v1` (the tiles' encoding did not change), so it stays
current; opening the bundle only adds the empty `building_appearance` table.
The station serves their tiles as v1 to every client. Appearance arrives with
the next fetch of a chunk: a new region, or a chunk past
`--refresh-older-than DAYS` (`python3 download_map.py --buildings-only
--refresh-older-than 1` refreshes every chunk saved before today, replacing
its tiles and adding their appearance in one transaction per chunk). Pruning
removes a tile's appearance row with the tile. OpenStreetMap building counts (November 2026) and estimates:

| Region | Buildings | Bundle | Overpass replies |
| --- | --- | --- | --- |
| URRG (Potter, NY) | ~9,900 | ~0.3 MB | ~13 MB |
| UB (Buffalo, NY) | ~87,000 | ~3 MB | ~115 MB |
| Midland, TX (city and launch area) | ~60,000 (estimate) | ~2 MB | ~80 MB |

## Routes

| Route | Permission | |
| --- | --- | --- |
| `GET /buildings/15/{x}/{y}.bin[?encoding=gs26-bldg-v2]` | none (like `/tiles`) | one decoded tile, `gs26-bldg-v1`, or `-v2` when asked and stored (`application/octet-stream`, `X-Building-Count`); 204 when there is no bundle or no building in the tile; 400 for another zoom or out-of-range indices |
| `GET /api/buildings?lat=&lon=&radius_m=&max_buildings=&encoding=` | view_data | the tiles around a point, nearest first |
| `GET /api/credits` | none | every credit the station supplies (map data and station software) |

`GET /api/buildings`: `radius_m` 100–8,000 (default 6,000), `max_buildings`
1–100,000 (default 40,000). Tiles within the radius are added nearest first
until the next would exceed `max_buildings` or 12 MiB of decoded tiles
(`truncated: true`). `encoding=gs26-bldg-v2` (also with `-base64`, or in a
comma-separated list) asks for appearance: the reply's `encoding` is then
`gs26-bldg-v2-base64`, each tile is `GSB2` or `GSB1` (see above) and
`appearance_tiles` counts the `GSB2` ones. Without it, or with any other
value, the reply is exactly the v1 reply below; an older station ignores the
parameter and answers v1, which a v2 client also reads.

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

A v2 reply (`buildings/area-v2` contract fixture) differs only in `encoding`,
the tiles' bytes and the extra field:

```json
{"available": true, "format": "gs26.buildings", "version": 1, "encoding": "gs26-bldg-v2-base64", "appearance_tiles": 2, …,
 "tiles": [{"x": 9357, "y": 12077, "count": 2, "data": "R1NCMgJ4…"}], …}
```

`GET /api/terrain/status` carries a `buildings` block: `available`, `tiles`,
`buildings`, `appearance_tiles` (tiles with an appearance row), `tile_zoom`,
`source`, `source_url`, `attribution`, `license`.

`GET /api/credits`:

```json
{"version": 1, "credits": [
  {"id": "imagery", "kind": "map_data", "name": "Esri World Imagery", "text": "Imagery: Esri, …", "url": "https://…", "license": "Esri terms of use"},
  {"id": "buildings", "kind": "map_data", "name": "OpenStreetMap (via the Overpass API)", "text": "Buildings: © OpenStreetMap contributors", "url": "https://www.openstreetmap.org/copyright", "license": "Open Database License (ODbL) 1.0"},
  {"id": "tokio", "kind": "software", "name": "Tokio", "text": "Tokio asynchronous runtime", "url": "https://tokio.rs", "license": "MIT"}]}
```

`kind` is `map_data` or `software`; `url` and `license` are optional. The UI
renders the list as given in the About page's station credits section.

Tests: `map_downloader` `buildings::failover::tests` (fake local Overpass
hosts: 502 then the next host, a hung host timing out, every host failing with
the capped backoff, Retry-After, the unhealthy cool-down, splitting when every
host is too slow), `buildings::tests` (height/level parsing, Overpass
parsing with parts and multipolygons, simplification, encoding round trip,
region selection never including the continental coverage, chunk assignment
and split tracking, resume and the RRLS budget), `buildings::appearance::tests`
(tags to codes and colours, record round trip, rows written, replaced and
pruned with their tiles, a bundle saved before appearance staying current) and
`options::tests`; `backend` `buildings::tests` (v1 unchanged, v2 only when
asked and stored, v1 tiles to v2 clients, a row of another tile ignored),
`credits::tests` and `contract_fixtures` (`buildings/area`, `buildings/area-v2`,
`buildings/area-unavailable`, `credits/station`, `terrain/status-empty`);
`tests/test_download_map.py`. No test touches the network.
