# Terrain, the 3D map and flight phases

The 3D map (UI map tab, 3D mode) and the 3D replay drape the station's map
imagery over a terrain mesh. Both come from this station, offline: the map
downloader prefetches the imagery and a digital elevation model (DEM) for the
configured regions before the trip, and the station serves them from its
cache. The station never fetches imagery or terrain from the internet while
serving; a tile that was not prefetched is simply absent and clients fall
back (DEM, then flat imagery at pad altitude, then the plain reference ground).

## Sources, attribution and licence

| Layer | Source | Licence / attribution |
| --- | --- | --- |
| Imagery | Esri World Imagery (`services.arcgisonline.com/.../World_Imagery/MapServer/tile/{z}/{y}/{x}`) | "Imagery: Esri, Maxar, Earthstar Geographics and the GIS User Community"; Esri's terms of use apply. |
| DEM | AWS Terrain Tiles, Terrarium PNG (`https://s3.amazonaws.com/elevation-tiles-prod/terrarium/{z}/{x}/{y}.png`), keyless open data (<https://registry.opendata.aws/terrain-tiles/>) | Mapzen/Tilezen terrain sources: SRTM, USGS 3DEP (NED), GMTED2010, ETOPO1 and others. Attribution is required; see <https://github.com/tilezen/joerd/blob/master/docs/attribution.md>. |

Terrarium encodes height as `metres = R * 256 + G + B / 256 - 32768`. The
deepest native zoom is 15. The attribution lines are listed in `GET
/api/credits` (with the 3D buildings' OpenStreetMap credit, see
[buildings.md](buildings.md)) and shown on the UI's About page, not on the map.

## Prefetching

`python3 download_map.py` downloads the imagery and then the DEM for the same
regions (`--regions` / the picker). `--no-terrain` skips the DEM,
`--terrain-only` refreshes only the DEM, `--terrain-max-zoom Z` (default 13,
at most 15; `MAP_TERRAIN_MAX_ZOOM`) sets its depth. The DEM covers North
America at zooms 0–6 and the high-detail regions below that, about 5,200
tiles at the default depth for the default regions (a few hundred MB at
most).

### Depth near the station

The UI draws its 12 km ground from a 129-sample grid (about 94 m between
samples), and the inner 3 km around the ground's centre from a second request
of that square (`extent_m` = 3,000: about 23 m, 47 m on phones), so hills
close to the camera keep their shape. The station picks the zoom that matches
each grid's spacing, but never coarser than zoom 12 where zoom 12 is cached
and fits the tile budget (see "Zoom 11 is offset" below): zoom 12 for the
outer grid (11 before December 2026) and zoom 13 (about 14 m a pixel at 43° N,
16 m at 32° N) for the inner one, which in the US is USGS 3DEP data. The default depth was 12 until December 2026 and is 13 now: a
resumed download adds the zoom 13 tiles over the high-detail regions and keeps
every tile it already has (nothing is fetched again); a station without them
fills the inner grid from zoom 12 (`exact_fraction` 0), as before.

### Zoom 11 is offset; heights checked in the mountains

Terrarium's zoom 11 (and coarser) tiles are offset by about half a pixel
against zoom 12 and finer. Checked in December 2026 at two mountain sites
against the zoom 15 surface (bilinear on pixel centres): zoom 11 matches it
only when sampled 20–23 m further west (Mount Washington also about 20 m
north), and a zoom 11 tile matches the 2×2 means of its zoom 12 children only
with those shifted one zoom 12 pixel; zooms 12 and 13 match with no shift. On
flat ground that is invisible; on a cliff it is tens of metres of height, and
a step where the UI's zoom 13 block meets the outer grid. So grids sample at
least zoom 12 (`MIN_ALIGNED_ZOOM`) when the station has it and the grid stays
within 64 source tiles (a 12 km grid needs about 13 tiles at zoom 12; a
60 km grid still uses zoom 11 or coarser).

The 12 km grid, station value minus the zoom 15 surface at each of its
16,641 samples:

| Site | Zoom 11 (before) rms / p99 / max | Zoom 12 (now) rms / p99 / max |
| --- | --- | --- |
| Yosemite Valley (37.745, -119.54; 1,205–2,992 m) | 13.4 / 51.0 / 274 m | 2.6 / 10.4 / 64 m |
| Mount Washington (44.27, -71.29; 377–1,912 m) | 7.8 / 21.5 / 39 m | 0.7 / 2.8 / 8.9 m |

The mean difference is under 0.1 m everywhere (no datum offset: Terrarium
heights are orthometric, metres above mean sea level). Named points, documented
height against the drawn ground (zoom 13 inner grid where it covers the point,
else the 12 km grid; a 94 m grid rounds summits off by tens of metres, which the
inner grid restores once the camera is over them):

| Point | Documented | Zoom 15 source | Drawn |
| --- | --- | --- | --- |
| Half Dome summit | 2,694.1 m | 2,696.1 m | 2,686.0 m (inner, z13) |
| Mirror Lake, valley floor | 1,247.8 m | 1,243.3 m | 1,243.9 m (inner) |
| Curry Village, valley floor | 1,219.2 m | 1,218.2 m | 1,218.3 m |
| Mount Washington summit | 1,916.6 m | 1,916.4 m | 1,915.3 m (inner, z13) |
| Pinkham Notch visitor center | 619.4 m | 618.2 m | 618.4 m |
| Lakes of the Clouds hut (col) | 1,527.7 m | 1,533.4 m | 1,531.7 m |

Measured on Terrarium tiles (December 2026; per km² of ground, PNG as stored):

| Zoom | m / pixel (43° N) | URRG (hilly) | UB North (flat) | Midland launch |
| --- | --- | --- | --- | --- |
| 12 | 28 | 2.1 KiB | 1.6 KiB | 1.2 KiB |
| 13 | 14 | 7.7 KiB | 5.2 KiB | 4.2 KiB |
| 14 | 7 | 27 KiB | 17 KiB | 12 KiB |
| 15 | 3.5 | 85 KiB | 48 KiB | 30 KiB |

Zoom 13 over the default regions (UB, URRG, Midland city and launch, about
2,000 km²) is 183 tiles, about 14 MB; zoom 14 would be 638 tiles, about
40 MB. How far each mesh is from the zoom 14 surface (bilinear between its
samples):

| Grid spacing | URRG rms / p99 / max | UB North | Midland |
| --- | --- | --- | --- |
| 94 m (outer grid) | 1.5 / 6.3 / 25.5 m | 0.3 / 1.5 / 6.4 m | 0.1 / 0.5 / 1.9 m |
| 47 m (inner grid, phones) | 0.8 / 3.4 / 14.2 m | 0.2 / 0.8 / 4.3 m | 0.1 / 0.2 / 1.0 m |
| 23 m (inner grid) | 0.4 / 1.8 / 8.3 m | 0.1 / 0.4 / 3.4 m | 0.0 / 0.1 / 0.5 m |

Zoom 12 resampled to zoom 14 is within 0.6 m rms (2.5 m p99, 6.3 m max) at
URRG and under 0.1 m rms at UB North and Midland, so zoom 13 is enough for a
23 m grid and zoom 14 would add size without changing what the UI can draw.
The flat sites (UB North, Midland) look the same; hilly ground (URRG's creek
valleys, slopes up to 47°) keeps ridges and gullies a 94 m grid smooths away. It goes to `backend/data/maps/<region>/terrain.sqlite3`
(`MAP_TERRAIN_BUNDLE_PATH` overrides), same schema as `tiles.sqlite3`, with
the same resume, reserve and validation rules (map_downloader/README.md).
The RRLS profile downloads its three boxes and shares the dataset budget.

## Routes

| Route | Permission | |
| --- | --- | --- |
| `GET /terrain/{z}/{x}/{y}.png` | none (like `/tiles`) | a raw cached Terrarium tile; 404 when not cached, 400 outside zoom 0–15 |
| `GET /api/terrain/heightmap?lat=&lon=&extent_m=&size=` | view_data | a decoded square grid around a point |
| `GET /api/terrain/status?lat=&lon=&radius_m=` | view_data | what is cached and how much of an area it covers |
| `GET /api/flight_phases` | view_data | the live flight's phases, events and rocket track |

`GET /api/terrain/heightmap`: `extent_m` 200–60,000 (default 12,000), `size`
2–257 (default 129). The UI asks twice around the same point: 12,000 m and,
for the inner quarter, 3,000 m (size 129, 65 on phones). The station picks the zoom whose pixels match the
sample spacing, at least zoom 12 (at most 64 source tiles, zoom ≤ the deepest cached),
fills a missing tile from its nearest cached ancestor (up to 6 levels) and
samples bilinearly. Rows run north to south, columns west to east, samples
evenly over `[-extent/2, +extent/2]` metres east and north of the point
(equirectangular, mean Earth radius 6,371,008.8 m, as the UI's gpsToLocal).

```json
{"available": true, "format": "gs26.heightmap", "version": 1,
 "lat_deg": 31.758, "lon_deg": -102.046, "extent_m": 12000.0, "size": 129, "spacing_m": 93.75, "zoom": 12,
 "min_m": 861.3, "max_m": 905.8, "encoding": "u16le-base64", "base_m": 861.0, "scale_m": 0.1, "values": "…",
 "exact_fraction": 1.0, "coverage": 1.0, "source": "AWS Terrain Tiles (Terrarium)", "attribution": "Terrain: …"}
```

Height of sample `i` (row-major) = `base_m + u16le(values)[i] * scale_m`.
`exact_fraction` is the share of samples from tiles at `zoom` (the rest came
from ancestors); `coverage` is the share with any DEM (the rest copy their
nearest neighbour). With no DEM for the area the reply is still 200:
`{"available": false, "format": "gs26.heightmap", "version": 1, "reason": "…", "source", "attribution"}`.

`GET /api/terrain/status` (default point: the configured launch site,
radius 6 km): `dem` (`available`, `tiles`, `zooms: [{z, tiles}]`,
`max_zoom`, `source`, `source_url`, `attribution`, `license`), `imagery`
(`available`, `max_zoom`, `source`, `attribution`) and `check`: per zoom
`{z, present, checked, total, fraction}` for the DEM (its deepest five zooms
from 8) and the imagery (zooms 12, 14, 16 and its deepest), with
`dem_complete` / `imagery_complete`. At most 256 tiles per zoom are checked
(strided over larger areas).

## Flight phases

`backend/src/flight_phases.rs` maps the station's flight states and the FC's
detailed phase (its FLIGHT_STATE, the station's `GS_FC_PHASE` rows and the
`flight_state` table) onto the shared vocabulary `pad`, `boost`, `coast`,
`drogue`, `main`, `landed` (apogee is an event):

| FlightState | phase |
| --- | --- |
| Startup … Armed (0–6) | pad |
| Launch, Ascent (7, 8) | boost |
| Coast (9) | coast (burnout event) |
| Apogee (10) | coast, plus the apogee event |
| Descent (11) | drogue |
| Reefing (12) | main |
| Landed, Recovery (13, 14) | landed |
| InFlight (16) | boost until a detailed phase is seen; never hides one |
| Aborted (15) | keeps the previous phase |

Segments are `[start_ms, end_ms)`; a point exactly on a boundary belongs to
the phase that starts there. Events: `liftoff`, `burnout`, `apogee` (at the
Apogee report, else at the drogue edge), `drogue`, `main`, `landing`, each
with the track position interpolated at that time when the track covers it.

- `GET /api/recordings/{id}/replay/trajectory` gains `phases:
  [{phase, start_ms, end_ms}]`, `events: [{kind, t_ms, latitude?,
  longitude?, altitude_m?}]` and `phase` on each point (absent before the
  first state). The last segment ends at the recording's last row.
- `GET /api/flight_phases` is the live equivalent for the current flight (the
  latest launch/HITL capture window, else the station's 20-minute recent
  cache): `{source: "live", window_start_ms, current_phase, phases, events,
  source_sender_id, points: [{timestamp_ms, latitude, longitude, altitude_m,
  phase}], sampled}`. The last segment is open (`end_ms: null`). The rocket
  track uses RF fixes when present, else FC fixes, at most 2,000 points.

Tests: `terrain::tests` (Terrarium decode, grid sampling and ancestor
fallback, zoom 12 over the offset zoom 11, no-DEM fallback, coverage checks), `flight_phases::tests`
(segmentation, boundaries, InFlight/Aborted rules, event placement, live
route), `recording_bundle::tests` and `contract_fixtures` (`terrain/*`,
`flight-phases/live`, `replay-trajectory/flight`), `map_downloader`
`layer::tests` and `tests/test_download_map.py`. No test touches the network;
DEM fixtures are synthetic tiles.
