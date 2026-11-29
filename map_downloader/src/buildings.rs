//! `--buildings`: OpenStreetMap building footprints with heights for the
//! selected high-detail regions only (never the continental/low-zoom coverage),
//! for the 3D map. Source: the public Overpass API (keyless), queried one small
//! chunk at a time with a generic project User-Agent, a pause between requests
//! and backoff on 429/503. Data © OpenStreetMap contributors, ODbL 1.0
//! (https://www.openstreetmap.org/copyright); the attribution is stored in the
//! bundle and served by the station.
//!
//! Bundle: `backend/data/maps/<region>/buildings.sqlite3`
//! (`MAP_BUILDINGS_BUNDLE_PATH` overrides):
//! - `building_tiles(z, x, y, count, data)`: one row per non-empty z15 tile;
//!   `data` is zlib-compressed `gs26-bldg-v1` (see [`encode_tile`]);
//! - `building_chunks(z, x, y, buildings, fetched_at)`: completed fetch chunks
//!   (z12, split down to z14 when Overpass times out or a reply is too large),
//!   so a stopped run resumes where it left off;
//! - `metadata(key, value)`: format, tile zoom, extent, source, attribution, licence.
//!
//! Each building is stored once, in the z15 tile holding its centroid (a fetch
//! chunk is aligned to z15 tiles, so a building straddling two chunks is kept
//! by exactly one). Heights: `height`, else `building:levels` (+ `roof:levels`)
//! at 3 m per level, else 3 m for small outbuildings and 6 m otherwise; the
//! base is `min_height`, else `building:min_level` x 3 m. A `building` outline
//! that contains `building:part`s is dropped in favour of its parts.
use crate::budget::DatasetBudget;
use crate::profile::{Bounds, Profile};
use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, write::ZlibEncoder};
use serde_json::{Map, Value};
use sqlx::SqlitePool;
use std::collections::{BTreeMap, HashSet};
use std::f64::consts::PI;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Storage tile zoom (about 0.9 x 0.9 km at 42 deg N).
pub(crate) const TILE_ZOOM: u32 = 15;
/// First fetch chunk zoom (about 7 x 10 km at 42 deg N).
pub(crate) const CHUNK_ZOOM: u32 = 12;
/// A chunk that times out or is too large splits into its four children down to this zoom.
pub(crate) const MAX_SPLIT_ZOOM: u32 = 14;
/// Tile-local coordinate units across one z15 tile (about 0.2 m at 42 deg N).
pub(crate) const EXTENT: f64 = 4096.0;
pub(crate) const FORMAT: &str = "gs26.buildings";
pub(crate) const ENCODING: &str = "gs26-bldg-v1";
pub(crate) const MAGIC: &[u8; 4] = b"GSB1";
pub(crate) const DEFAULT_OVERPASS_URL: &str = "https://overpass-api.de/api/interpreter";
pub(crate) const USER_AGENT: &str = "SEDS-GroundStation-map-downloader/0.1 (+https://github.com/University-at-Buffalo-SEDS/GroundStation26)";
pub(crate) const SOURCE_NAME: &str = "OpenStreetMap (Overpass API)";
pub(crate) const ATTRIBUTION: &str = "Buildings: © OpenStreetMap contributors";
pub(crate) const LICENSE: &str =
    "Open Database License (ODbL) 1.0: https://www.openstreetmap.org/copyright";
pub(crate) const BUNDLE_FILE: &str = "buildings.sqlite3";
pub(crate) const BUNDLE_PATH_ENV: &str = "MAP_BUILDINGS_BUNDLE_PATH";
/// Largest Overpass reply read for one chunk; a larger one splits the chunk.
pub(crate) const MAX_RESPONSE_BYTES: usize = 96 * 1024 * 1024;
/// Largest stored (compressed) z15 tile.
pub(crate) const MAX_TILE_BLOB_BYTES: usize = 4 * 1024 * 1024;
/// SQLite main-file cap for the buildings bundle inside the RRLS dataset budget.
pub(crate) const MAX_DATABASE_BYTES: u64 = 2_000_000_000;
pub(crate) const LEVEL_M: f32 = 3.0;
pub(crate) const DEFAULT_HEIGHT_M: f32 = 6.0;
pub(crate) const SMALL_HEIGHT_M: f32 = 3.0;
const MAX_HEIGHT_M: f32 = 830.0;
const MAX_POINTS: usize = 512;
const SIMPLIFY_M: f64 = 0.3;
const MIN_AREA_M2: f64 = 2.0;
const REQUEST_GAP: Duration = Duration::from_millis(1500);
const MAX_ATTEMPTS: u32 = 8;
const SMALL_TYPES: &[&str] = &[
    "garage",
    "garages",
    "shed",
    "carport",
    "hut",
    "kiosk",
    "cabin",
    "roof",
    "toilets",
    "service",
    "greenhouse",
    "container",
];

// ---------------------------------------------------------------- coverage

/// The high-detail regions buildings cover: the profile's (MAP_REGIONS-aware)
/// detail boxes, never the continental base coverage.
pub(crate) fn regions(profile: Profile) -> &'static [Bounds] {
    // The first detail zoom has every region (the Midland city box ends
    // before the deepest imagery zoom).
    profile.bounds(crate::BASE_COVERAGE_MAX_ZOOM + 1)
}

/// Tile bounds as (lon_min, lat_min, lon_max, lat_max).
pub(crate) fn tile_bounds(z: u32, x: u32, y: u32) -> Bounds {
    let n = f64::from(1u32 << z);
    let lon = |x: f64| x / n * 360.0 - 180.0;
    let lat = |y: f64| (PI * (1.0 - 2.0 * y / n)).sinh().atan().to_degrees();
    (
        lon(f64::from(x)),
        lat(f64::from(y + 1)),
        lon(f64::from(x + 1)),
        lat(f64::from(y)),
    )
}

fn intersect(a: Bounds, b: Bounds) -> Option<Bounds> {
    let r = (a.0.max(b.0), a.1.max(b.1), a.2.min(b.2), a.3.min(b.3));
    (r.0 < r.2 && r.1 < r.3).then_some(r)
}

fn contains(b: Bounds, lon: f64, lat: f64) -> bool {
    lon >= b.0 && lon <= b.2 && lat >= b.1 && lat <= b.3
}

/// The z12 fetch chunks covering the regions (distinct, in order).
pub(crate) fn chunks(regions: &[Bounds]) -> Vec<(u32, u32, u32)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for &b in regions {
        let (x0, x1, y0, y1) = crate::tile_range_for_bounds(b, CHUNK_ZOOM);
        for y in y0..=y1 {
            for x in x0..=x1 {
                if seen.insert((x, y)) {
                    out.push((CHUNK_ZOOM, x, y));
                }
            }
        }
    }
    out
}

/// What a chunk asks Overpass for: the chunk clipped to the regions it touches.
pub(crate) fn query_bounds(chunk: (u32, u32, u32), regions: &[Bounds]) -> Option<Bounds> {
    let cell = tile_bounds(chunk.0, chunk.1, chunk.2);
    regions
        .iter()
        .filter_map(|&r| intersect(cell, r))
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))
}

/// The Overpass QL for one bbox: building ways, parts and multipolygon buildings, tags and geometry only.
pub(crate) fn overpass_query(b: Bounds) -> String {
    let bbox = format!("{:.7},{:.7},{:.7},{:.7}", b.1, b.0, b.3, b.2);
    format!(
        "[out:json][timeout:180][maxsize:536870912];(way[\"building\"]({bbox});way[\"building:part\"]({bbox});relation[\"type\"=\"multipolygon\"][\"building\"]({bbox});relation[\"type\"=\"multipolygon\"][\"building:part\"]({bbox}););out tags geom qt;"
    )
}

// ---------------------------------------------------------------- tags

/// A length tag in metres: "12", "12.5", "12,5", "12 m", "40 ft", "40'", "12'6\"".
pub(crate) fn parse_length_m(raw: &str) -> Option<f32> {
    let s = raw
        .split(';')
        .next()?
        .trim()
        .to_ascii_lowercase()
        .replace(',', ".");
    let value = if let Some((feet, rest)) = s.split_once('\'') {
        let inches = rest.trim().trim_end_matches('"').trim();
        let inches: f64 = if inches.is_empty() {
            0.0
        } else {
            inches.parse().ok()?
        };
        (feet.trim().parse::<f64>().ok()? * 12.0 + inches) * 0.0254
    } else if let Some(feet) = s.strip_suffix("ft").or_else(|| s.strip_suffix("feet")) {
        feet.trim().parse::<f64>().ok()? * 0.3048
    } else {
        s.strip_suffix('m')
            .unwrap_or(&s)
            .trim()
            .parse::<f64>()
            .ok()?
    };
    (value.is_finite() && (0.0..10_000.0).contains(&value)).then_some(value as f32)
}

fn parse_levels(raw: &str) -> Option<f32> {
    let v: f32 = raw
        .split(';')
        .next()?
        .trim()
        .replace(',', ".")
        .parse()
        .ok()?;
    (v.is_finite() && (0.0..=300.0).contains(&v)).then_some(v)
}

fn tag<'a>(tags: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    tags.get(key).and_then(Value::as_str)
}

/// (top, base) heights in metres above ground from OSM tags.
pub(crate) fn heights(tags: &Map<String, Value>) -> (f32, f32) {
    let base = tag(tags, "min_height")
        .and_then(parse_length_m)
        .or_else(|| {
            tag(tags, "building:min_level")
                .and_then(parse_levels)
                .map(|l| l * LEVEL_M)
        })
        .unwrap_or(0.0)
        .min(MAX_HEIGHT_M - 1.0);
    let levels = tag(tags, "building:levels").and_then(parse_levels);
    let roof = tag(tags, "roof:levels")
        .and_then(parse_levels)
        .unwrap_or(0.0);
    let kind = tag(tags, "building")
        .or_else(|| tag(tags, "building:part"))
        .unwrap_or("yes");
    let top = tag(tags, "height")
        .and_then(parse_length_m)
        .filter(|h| *h > 0.0)
        .or_else(|| levels.filter(|l| *l > 0.0).map(|l| (l + roof) * LEVEL_M))
        .unwrap_or_else(|| {
            let default = if SMALL_TYPES.contains(&kind) {
                SMALL_HEIGHT_M
            } else {
                DEFAULT_HEIGHT_M
            };
            if base > 0.0 {
                base + SMALL_HEIGHT_M
            } else {
                default
            }
        });
    (top.max(base + 0.5).min(MAX_HEIGHT_M), base)
}

// ---------------------------------------------------------------- footprints

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Footprint {
    /// Outer ring (lon, lat), not closed, at least three points.
    pub ring: Vec<(f64, f64)>,
    pub height_m: f32,
    pub min_height_m: f32,
    pub part: bool,
}

impl Footprint {
    pub(crate) fn centroid(&self) -> (f64, f64) {
        let n = self.ring.len() as f64;
        let (sx, sy) = self
            .ring
            .iter()
            .fold((0.0, 0.0), |a, p| (a.0 + p.0, a.1 + p.1));
        (sx / n, sy / n)
    }
}

fn geometry(value: &Value) -> Vec<(f64, f64)> {
    value
        .as_array()
        .map(|points| {
            points
                .iter()
                .filter_map(|p| Some((p.get("lon")?.as_f64()?, p.get("lat")?.as_f64()?)))
                .filter(|(lon, lat)| lon.is_finite() && lat.is_finite())
                .collect()
        })
        .unwrap_or_default()
}

/// Joins open member ways end to end into closed rings (multipolygon outers).
fn stitch(mut parts: Vec<Vec<(f64, f64)>>) -> Vec<Vec<(f64, f64)>> {
    let same = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() < 1e-9;
    let mut rings = Vec::new();
    while let Some(mut ring) = parts.pop() {
        loop {
            if ring.len() >= 4 && same(ring[0], *ring.last().unwrap()) {
                rings.push(ring);
                break;
            }
            let end = *ring.last().unwrap();
            let Some(i) = parts
                .iter()
                .position(|p| same(p[0], end) || same(*p.last().unwrap(), end))
            else {
                break;
            };
            let mut next = parts.swap_remove(i);
            if !same(next[0], end) {
                next.reverse();
            }
            ring.extend(next.into_iter().skip(1));
        }
    }
    rings
}

/// Local metres around a reference point (enough for simplification/areas).
fn to_metres(ring: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let (lon0, lat0) = ring[0];
    let k = 6_371_008.8 * PI / 180.0;
    let c = lat0.to_radians().cos();
    ring.iter()
        .map(|&(lon, lat)| ((lon - lon0) * k * c, (lat - lat0) * k))
        .collect()
}

fn area_m2(m: &[(f64, f64)]) -> f64 {
    let mut a = 0.0;
    for i in 0..m.len() {
        let (p, q) = (m[i], m[(i + 1) % m.len()]);
        a += p.0 * q.1 - q.0 * p.1;
    }
    a.abs() / 2.0
}

/// Drops the closing duplicate, near-duplicate and nearly collinear vertices.
pub(crate) fn simplify(ring: &[(f64, f64)]) -> Option<Vec<(f64, f64)>> {
    let mut ring: Vec<(f64, f64)> = ring.to_vec();
    if ring.len() > 1 && ring[0] == *ring.last().unwrap() {
        ring.pop();
    }
    if ring.len() < 3 {
        return None;
    }
    let metres = to_metres(&ring);
    let mut keep: Vec<usize> = (0..ring.len()).collect();
    let mut changed = true;
    while changed && keep.len() > 3 {
        changed = false;
        let mut i = 0;
        while i < keep.len() && keep.len() > 3 {
            let a = metres[keep[(i + keep.len() - 1) % keep.len()]];
            let b = metres[keep[i]];
            let c = metres[keep[(i + 1) % keep.len()]];
            let (dx, dy) = (c.0 - a.0, c.1 - a.1);
            let len = dx.hypot(dy);
            let off = if len < 1e-9 {
                (b.0 - a.0).hypot(b.1 - a.1)
            } else {
                ((b.0 - a.0) * dy - (b.1 - a.1) * dx).abs() / len
            };
            if off < SIMPLIFY_M || (b.0 - a.0).hypot(b.1 - a.1) < SIMPLIFY_M {
                keep.remove(i);
                changed = true;
            } else {
                i += 1;
            }
        }
    }
    let kept: Vec<(f64, f64)> = keep.iter().map(|&i| metres[i]).collect();
    if kept.len() < 3 || area_m2(&kept) < MIN_AREA_M2 {
        return None;
    }
    let mut out: Vec<(f64, f64)> = keep.into_iter().map(|i| ring[i]).collect();
    out.truncate(MAX_POINTS);
    Some(out)
}

fn point_in_ring(ring: &[(f64, f64)], p: (f64, f64)) -> bool {
    let mut inside = false;
    let mut j = ring.len() - 1;
    for i in 0..ring.len() {
        let (a, b) = (ring[i], ring[j]);
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// An Overpass reply that asks the caller to split the chunk (timeout/memory).
#[derive(Debug)]
pub(crate) struct SplitNeeded(pub String);
impl std::fmt::Display for SplitNeeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Overpass could not answer this chunk whole: {}", self.0)
    }
}
impl std::error::Error for SplitNeeded {}

/// Parses an Overpass JSON reply into footprints (outlines with parts removed).
pub(crate) fn parse_overpass(body: &[u8]) -> Result<Vec<Footprint>> {
    let doc: Value = serde_json::from_slice(body).context("Overpass reply is not JSON")?;
    if let Some(remark) = doc.get("remark").and_then(Value::as_str)
        && remark.contains("runtime error")
    {
        return Err(SplitNeeded(remark.chars().take(200).collect()).into());
    }
    let elements = doc
        .get("elements")
        .and_then(Value::as_array)
        .context("Overpass reply has no elements")?;
    let empty = Map::new();
    let mut out = Vec::new();
    for element in elements {
        let tags = element
            .get("tags")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let part = tags.contains_key("building:part") && !tags.contains_key("building");
        if !part && !tags.contains_key("building") {
            continue;
        }
        if matches!(tag(tags, "building"), Some("no"))
            || matches!(tag(tags, "building:part"), Some("no")) && part
        {
            continue;
        }
        let rings = match element.get("type").and_then(Value::as_str) {
            Some("way") => vec![geometry(element.get("geometry").unwrap_or(&Value::Null))],
            Some("relation") => {
                let outers: Vec<Vec<(f64, f64)>> = element
                    .get("members")
                    .and_then(Value::as_array)
                    .map(|m| {
                        m.iter()
                            .filter(|m| {
                                matches!(
                                    m.get("role").and_then(Value::as_str),
                                    Some("outer") | Some("")
                                )
                            })
                            .map(|m| geometry(m.get("geometry").unwrap_or(&Value::Null)))
                            .filter(|g| g.len() >= 2)
                            .collect()
                    })
                    .unwrap_or_default();
                stitch(outers)
            }
            _ => continue,
        };
        let (height_m, min_height_m) = heights(tags);
        for ring in rings {
            if let Some(ring) = simplify(&ring) {
                out.push(Footprint {
                    ring,
                    height_m,
                    min_height_m,
                    part,
                });
            }
        }
    }
    // Simple 3D Buildings: an outline drawn with parts is replaced by its parts.
    let centroids: Vec<(f64, f64)> = out
        .iter()
        .filter(|f| f.part)
        .map(Footprint::centroid)
        .collect();
    if !centroids.is_empty() {
        out.retain(|f| {
            if f.part {
                return true;
            }
            let (mut w, mut s, mut e, mut n) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for &(x, y) in &f.ring {
                (w, s, e, n) = (w.min(x), s.min(y), e.max(x), n.max(y));
            }
            !centroids
                .iter()
                .any(|&c| c.0 >= w && c.0 <= e && c.1 >= s && c.1 <= n && point_in_ring(&f.ring, c))
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------- encoding

/// Fractional tile coordinates at zoom z.
pub(crate) fn tile_xy(lon: f64, lat: f64, z: u32) -> (f64, f64) {
    let n = f64::from(1u32 << z);
    let rad = lat.clamp(-85.05, 85.05).to_radians();
    (
        (lon + 180.0) / 360.0 * n,
        (1.0 - (rad.tan() + 1.0 / rad.cos()).ln() / PI) / 2.0 * n,
    )
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

/// `gs26-bldg-v1`, one z15 tile: `GSB1`, varint count, then per building
/// varint top (decimetres), varint base (decimetres), varint point count and
/// zigzag-varint (dx, dy) deltas in tile units (0..4096 across the tile, x east,
/// y south; the first delta is from the tile's north-west corner; points of a
/// building straddling the edge may fall outside 0..4096). Rings are not closed.
pub(crate) fn encode_tile(z: u32, x: u32, y: u32, buildings: &[Footprint]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    put_varint(&mut out, buildings.len() as u64);
    for b in buildings {
        put_varint(&mut out, (b.height_m * 10.0).round().max(0.0) as u64);
        put_varint(&mut out, (b.min_height_m * 10.0).round().max(0.0) as u64);
        put_varint(&mut out, b.ring.len() as u64);
        let (mut px, mut py) = (0i64, 0i64);
        for &(lon, lat) in &b.ring {
            let (fx, fy) = tile_xy(lon, lat, z);
            let qx = ((fx - f64::from(x)) * EXTENT).round() as i64;
            let qy = ((fy - f64::from(y)) * EXTENT).round() as i64;
            put_varint(&mut out, zigzag(qx - px));
            put_varint(&mut out, zigzag(qy - py));
            (px, py) = (qx, qy);
        }
    }
    out
}

/// A decoded building: heights in metres, ring in tile units.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Decoded {
    pub height_m: f32,
    pub min_height_m: f32,
    pub ring: Vec<(i64, i64)>,
}

/// Validates and decodes a `gs26-bldg-v1` tile.
pub(crate) fn decode_tile(bytes: &[u8]) -> Result<Vec<Decoded>> {
    ensure!(
        bytes.len() >= 5 && &bytes[..4] == MAGIC,
        "not a gs26-bldg-v1 tile"
    );
    let mut at = 4usize;
    let mut varint = || -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = *bytes.get(at).context("truncated buildings tile")?;
            at += 1;
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Ok(v);
            }
        }
        bail!("bad varint in buildings tile")
    };
    let unzig = |v: u64| ((v >> 1) as i64) ^ -((v & 1) as i64);
    let count = varint()?;
    ensure!(count <= 1_000_000, "implausible building count");
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let top = varint()? as f32 / 10.0;
        let base = varint()? as f32 / 10.0;
        let n = varint()?;
        ensure!(
            (3..=MAX_POINTS as u64).contains(&n),
            "bad building ring length"
        );
        let (mut x, mut y) = (0i64, 0i64);
        let mut ring = Vec::with_capacity(n as usize);
        for _ in 0..n {
            x += unzig(varint()?);
            y += unzig(varint()?);
            ring.push((x, y));
        }
        out.push(Decoded {
            height_m: top,
            min_height_m: base,
            ring,
        });
    }
    ensure!(at == bytes.len(), "trailing bytes in buildings tile");
    Ok(out)
}

pub(crate) fn compress(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

#[cfg(test)]
pub(crate) fn decompress(bytes: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(bytes)
        .take(64 * 1024 * 1024)
        .read_to_end(&mut out)?;
    Ok(out)
}

/// Groups a chunk's footprints into the z15 tiles holding their centroids,
/// keeping only buildings inside the chunk and inside a selected region.
pub(crate) fn tiles_for_chunk(
    chunk: (u32, u32, u32),
    regions: &[Bounds],
    footprints: Vec<Footprint>,
) -> BTreeMap<(u32, u32), Vec<Footprint>> {
    let shift = TILE_ZOOM - chunk.0;
    let (x0, y0) = (chunk.1 << shift, chunk.2 << shift);
    let side = 1u32 << shift;
    let mut tiles: BTreeMap<(u32, u32), Vec<Footprint>> = BTreeMap::new();
    for f in footprints {
        let (lon, lat) = f.centroid();
        if !regions.iter().any(|&r| contains(r, lon, lat)) {
            continue;
        }
        let (fx, fy) = tile_xy(lon, lat, TILE_ZOOM);
        let (tx, ty) = (fx.floor() as u32, fy.floor() as u32);
        if tx < x0 || tx >= x0 + side || ty < y0 || ty >= y0 + side {
            continue;
        }
        tiles.entry((tx, ty)).or_default().push(f);
    }
    tiles
}

// ---------------------------------------------------------------- storage

pub(crate) fn bundle_path(data_dir: &Path) -> PathBuf {
    match std::env::var(BUNDLE_PATH_ENV) {
        Ok(raw) if !raw.trim().is_empty() => PathBuf::from(raw),
        _ => data_dir.join(BUNDLE_FILE),
    }
}

pub(crate) async fn init_bundle(
    path: &Path,
    budget: Option<Arc<DatasetBudget>>,
) -> Result<SqlitePool> {
    let pool = crate::open_bundle_database_with_budget(path, budget.clone()).await?;
    if let Some(budget) = &budget {
        budget.checkpoint(&pool).await?;
    }
    // auto_vacuum only takes on a new file; an existing bundle keeps its mode.
    for pragma in [
        "PRAGMA auto_vacuum = INCREMENTAL;",
        "PRAGMA journal_mode = WAL;",
        "PRAGMA synchronous = NORMAL;",
        "PRAGMA temp_store = MEMORY;",
    ] {
        sqlx::query(pragma).execute(&pool).await?;
    }
    if let Some(budget) = &budget {
        budget.checkpoint(&pool).await?;
    }
    let mut tx = pool.begin().await?;
    for sql in [
        "CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        "CREATE TABLE IF NOT EXISTS building_tiles (z INTEGER NOT NULL, x INTEGER NOT NULL, y INTEGER NOT NULL, count INTEGER NOT NULL, data BLOB NOT NULL, PRIMARY KEY (z, x, y)) WITHOUT ROWID",
        "CREATE TABLE IF NOT EXISTS building_chunks (z INTEGER NOT NULL, x INTEGER NOT NULL, y INTEGER NOT NULL, buildings INTEGER NOT NULL, fetched_at INTEGER NOT NULL, PRIMARY KEY (z, x, y)) WITHOUT ROWID",
    ] {
        sqlx::query(sql).execute(&mut *tx).await?;
    }
    // Older bundles: record what each chunk asked Overpass for (NULL there,
    // so those chunks are refetched once and replaced).
    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('building_chunks')")
            .fetch_all(&mut *tx)
            .await?;
    if !columns.iter().any(|c| c == "query") {
        sqlx::query("ALTER TABLE building_chunks ADD COLUMN query TEXT")
            .execute(&mut *tx)
            .await?;
    }
    for (key, value) in [
        ("format", FORMAT.to_string()),
        ("version", "1".to_string()),
        ("encoding", format!("zlib({ENCODING})")),
        ("tile_zoom", TILE_ZOOM.to_string()),
        ("extent", (EXTENT as u32).to_string()),
        ("source", SOURCE_NAME.to_string()),
        ("attribution", ATTRIBUTION.to_string()),
        ("license", LICENSE.to_string()),
    ] {
        sqlx::query("INSERT OR REPLACE INTO metadata (key, value) VALUES (?, ?)")
            .bind(key)
            .bind(value)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if let Some(budget) = &budget {
        budget.checkpoint(&pool).await?;
    }
    Ok(pool)
}

/// What a chunk asks for, recorded with it: the encoding and the clipped
/// bounds. A chunk saved under a different value (older encoding, or regions
/// that clipped it differently) is refetched and replaced.
pub(crate) fn chunk_query(chunk: (u32, u32, u32), regions: &[Bounds]) -> String {
    match query_bounds(chunk, regions) {
        Some(b) => format!("{ENCODING}:{:.7},{:.7},{:.7},{:.7}", b.0, b.1, b.2, b.3),
        None => format!("{ENCODING}:none"),
    }
}

/// A `building_chunks` row: z, x, y, fetched_at, query.
type ChunkRow = (i64, i64, i64, Option<i64>, Option<String>);

/// Every recorded chunk, current or not.
pub(crate) async fn done_chunks(pool: &SqlitePool) -> Result<HashSet<(u32, u32, u32)>> {
    let rows: Vec<(i64, i64, i64)> = sqlx::query_as("SELECT z, x, y FROM building_chunks")
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(z, x, y)| (z as u32, x as u32, y as u32))
        .collect())
}

/// The recorded chunks that are current: saved with this query and not
/// older than `cutoff` (crate::upgrade::is_stale).
pub(crate) async fn fresh_chunks(
    pool: &SqlitePool,
    regions: &[Bounds],
    cutoff: i64,
) -> Result<HashSet<(u32, u32, u32)>> {
    let has_query: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM pragma_table_info('building_chunks') WHERE name = 'query'",
    )
    .fetch_optional(pool)
    .await?;
    let sql = if has_query.is_some() {
        "SELECT z, x, y, fetched_at, query FROM building_chunks"
    } else {
        "SELECT z, x, y, fetched_at, NULL FROM building_chunks"
    };
    let rows: Vec<ChunkRow> = sqlx::query_as(sql).fetch_all(pool).await?;
    Ok(rows
        .into_iter()
        .map(|(z, x, y, at, query)| ((z as u32, x as u32, y as u32), at, query))
        .filter(|(c, at, query)| {
            query.as_deref() == Some(chunk_query(*c, regions).as_str())
                && !crate::upgrade::is_stale(*at, cutoff)
        })
        .map(|(c, _, _)| c)
        .collect())
}

/// A chunk is complete when marked, or when all four children are (it was split).
pub(crate) fn chunk_done(done: &HashSet<(u32, u32, u32)>, c: (u32, u32, u32)) -> bool {
    done.contains(&c)
        || (c.0 < MAX_SPLIT_ZOOM
            && (0..4).all(|i| chunk_done(done, (c.0 + 1, c.1 * 2 + (i & 1), c.2 * 2 + (i >> 1)))))
}

/// Writes one chunk's tiles and its completion mark in one transaction.
pub(crate) async fn save_chunk(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    chunk: (u32, u32, u32),
    query: &str,
    tiles: &BTreeMap<(u32, u32), Vec<Footprint>>,
) -> Result<u64> {
    let mut rows = Vec::with_capacity(tiles.len());
    let mut bytes = 0usize;
    let mut buildings = 0u64;
    for (&(x, y), list) in tiles {
        let raw = encode_tile(TILE_ZOOM, x, y, list);
        ensure!(
            decode_tile(&raw)?.len() == list.len(),
            "buildings tile failed its round trip"
        );
        let blob = compress(&raw)?;
        ensure!(
            blob.len() <= MAX_TILE_BLOB_BYTES,
            "buildings tile {TILE_ZOOM}/{x}/{y} exceeds the 4 MiB storage limit"
        );
        bytes += blob.len();
        buildings += list.len() as u64;
        rows.push((x, y, list.len(), blob));
    }
    crate::storage::ensure_space(
        directory,
        crate::storage::minimum_free_bytes()?.saturating_add(bytes as u64 * 2 + 16 * 1024 * 1024),
    )?;
    let written = bytes;
    if let Some(budget) = budget {
        budget.checkpoint(pool).await?;
    }
    let mut tx = pool.begin().await?;
    // The chunk's new data replaces everything it held before, wholesale:
    // its z15 tiles and the records of it, its split children and its parents.
    let shift = TILE_ZOOM - chunk.0;
    let (x0, y0, side) = (chunk.1 << shift, chunk.2 << shift, 1u32 << shift);
    sqlx::query(
        "DELETE FROM building_tiles WHERE z = ? AND x BETWEEN ? AND ? AND y BETWEEN ? AND ?",
    )
    .bind(i64::from(TILE_ZOOM))
    .bind(i64::from(x0))
    .bind(i64::from(x0 + side - 1))
    .bind(i64::from(y0))
    .bind(i64::from(y0 + side - 1))
    .execute(&mut *tx)
    .await?;
    for z in CHUNK_ZOOM.min(chunk.0)..=MAX_SPLIT_ZOOM.max(chunk.0) {
        let (lo_x, hi_x, lo_y, hi_y) = if z >= chunk.0 {
            let k = z - chunk.0;
            (
                chunk.1 << k,
                ((chunk.1 + 1) << k) - 1,
                chunk.2 << k,
                ((chunk.2 + 1) << k) - 1,
            )
        } else {
            let k = chunk.0 - z;
            (chunk.1 >> k, chunk.1 >> k, chunk.2 >> k, chunk.2 >> k)
        };
        sqlx::query(
            "DELETE FROM building_chunks WHERE z = ? AND x BETWEEN ? AND ? AND y BETWEEN ? AND ?",
        )
        .bind(i64::from(z))
        .bind(i64::from(lo_x))
        .bind(i64::from(hi_x))
        .bind(i64::from(lo_y))
        .bind(i64::from(hi_y))
        .execute(&mut *tx)
        .await?;
    }
    for (x, y, count, blob) in rows {
        sqlx::query(
            "INSERT OR REPLACE INTO building_tiles (z, x, y, count, data) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(i64::from(TILE_ZOOM))
        .bind(i64::from(x))
        .bind(i64::from(y))
        .bind(count as i64)
        .bind(blob)
        .execute(&mut *tx)
        .await?;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    sqlx::query("INSERT OR REPLACE INTO building_chunks (z, x, y, buildings, fetched_at, query) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(i64::from(chunk.0))
        .bind(i64::from(chunk.1))
        .bind(i64::from(chunk.2))
        .bind(buildings as i64)
        .bind(now)
        .bind(query)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    crate::progress::counters().add_written(written);
    if let Some(budget) = budget {
        budget.checkpoint(pool).await?;
    }
    Ok(buildings)
}

// ---------------------------------------------------------------- network

pub(crate) fn overpass_url() -> String {
    std::env::var("MAP_BUILDINGS_OVERPASS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_OVERPASS_URL.to_string())
}

/// The Overpass client; with --direct-interface its sockets use that
/// interface like the tile downloads (crate::network::configured_builder).
pub(crate) fn client() -> Result<reqwest::Client> {
    Ok(crate::network::configured_builder(client_builder())?.build()?)
}

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(240))
        .user_agent(USER_AGENT)
}

/// The Overpass client for the operator's route override, rebuilt when the
/// override changes (crate::network::set_route_override).
fn routed_client(
    cache: &mut Option<(u64, reqwest::Client)>,
    fallback: &reqwest::Client,
) -> Result<reqwest::Client> {
    let Some((generation, choice)) = crate::network::route_override() else {
        return Ok(fallback.clone());
    };
    if let Some((g, client)) = cache.as_ref()
        && *g == generation
    {
        return Ok(client.clone());
    }
    let client = crate::network::route_builder(client_builder(), &choice)?.build()?;
    *cache = Some((generation, client.clone()));
    Ok(client)
}

fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 3);
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// What one request produced.
pub(crate) enum Reply {
    Body(Vec<u8>),
    /// The server is busy or rate limiting: wait and retry the same chunk.
    Busy(String),
    /// The chunk is too big for one answer: split it.
    Split(String),
}

pub(crate) async fn request(client: &reqwest::Client, url: &str, bounds: Bounds) -> Result<Reply> {
    let mut response = client
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("data={}", form_encode(&overpass_query(bounds))))
        .send()
        .await?;
    let status = response.status();
    if matches!(status.as_u16(), 429 | 502 | 503) {
        return Ok(Reply::Busy(format!("HTTP {status}")));
    }
    if status.as_u16() == 504 {
        return Ok(Reply::Split(format!("HTTP {status}")));
    }
    ensure!(status.is_success(), "Overpass HTTP {status}");
    if response
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
    {
        return Ok(Reply::Split("reply larger than 96 MiB".into()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Ok(Reply::Split("reply larger than 96 MiB".into()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Reply::Body(body))
}

/// Waits between attempts on one chunk: 30 s doubling to 4 min (base 15 s;
/// `MAP_BUILDINGS_RETRY_BASE_S` changes the base, e.g. 0 for tests).
fn backoff(attempt: u32) -> Duration {
    let base = std::env::var("MAP_BUILDINGS_RETRY_BASE_S")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(15)
        .min(300);
    Duration::from_secs((base << attempt.min(4)).min(300))
}

/// Sleeps unless the operator stops the run first (then returns false).
async fn pause(wait: Duration) -> bool {
    tokio::select! {
        biased;
        () = crate::progress::stopped() => false,
        () = tokio::time::sleep(wait) => true,
    }
}

/// Downloads every pending chunk (resumable). Returns (chunks fetched, buildings saved).
pub(crate) async fn download(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    regions: &[Bounds],
    client: &reqwest::Client,
    url: &str,
    cutoff: i64,
) -> Result<(u64, u64)> {
    let recorded = done_chunks(pool).await?;
    let done = fresh_chunks(pool, regions, cutoff).await?;
    let stale = recorded.difference(&done).count();
    if stale > 0 {
        println!(
            "Buildings: {stale} saved chunk record(s) are from an older fetch (older parameters or past --refresh-older-than); refetching replaces each chunk wholesale."
        );
    }
    let planned = chunks(regions);
    let mut stack: Vec<(u32, u32, u32)> = planned
        .iter()
        .rev()
        .copied()
        .filter(|c| !chunk_done(&done, *c))
        .collect();
    let total = stack.len();
    println!(
        "Buildings: {total} chunk(s) to fetch ({} already complete)",
        planned.len() - total
    );
    let progress = crate::progress::Progress::start(crate::progress::Phase {
        name: "buildings",
        unit: "chunks",
        levels: vec![crate::progress::Level {
            label: format!("z{CHUNK_ZOOM}"),
            planned: planned.len() as u64,
            pending: total as u64,
        }],
        disk: Some(directory.to_path_buf()),
        reserve: crate::storage::minimum_free_bytes()?,
    });
    let result = download_chunks(
        pool, budget, directory, regions, client, url, &done, &mut stack, &progress,
    )
    .await;
    let last = progress.finish().await;
    if !crate::events::enabled() {
        println!("{}", last.plain_line());
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn download_chunks(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    regions: &[Bounds],
    client: &reqwest::Client,
    url: &str,
    done: &HashSet<(u32, u32, u32)>,
    stack: &mut Vec<(u32, u32, u32)>,
    progress: &crate::progress::Progress,
) -> Result<(u64, u64)> {
    let counters = crate::progress::counters();
    let (mut fetched, mut saved) = (0u64, 0u64);
    let mut first = true;
    let mut routed = None;
    // Budgets each requeued chunk has used up (crate::failures).
    let mut rounds: std::collections::HashMap<(u32, u32, u32), u32> =
        std::collections::HashMap::new();
    let mut waiting: Vec<Waiting> = Vec::new();
    loop {
        settle(&mut waiting, stack, &mut rounds, progress, false).await?;
        let Some(chunk) = stack.pop() else {
            if waiting.is_empty() {
                break;
            }
            // Nothing else to fetch: wait for the operator's decision.
            settle(&mut waiting, stack, &mut rounds, progress, true).await?;
            continue;
        };
        if crate::progress::stop_requested() {
            return Err(crate::progress::Stopped.into());
        }
        if chunk_done(done, chunk) {
            continue;
        }
        let Some(bounds) = query_bounds(chunk, regions) else {
            save_chunk(
                pool,
                budget,
                directory,
                chunk,
                &chunk_query(chunk, regions),
                &BTreeMap::new(),
            )
            .await?;
            progress.unit_done();
            continue;
        };
        let mut attempt = 0u32;
        let outcome = loop {
            if !first && !pause(REQUEST_GAP).await {
                return Err(crate::progress::Stopped.into());
            }
            first = false;
            let client = routed_client(&mut routed, client)?;
            let requested = tokio::select! {
                biased;
                () = crate::progress::stopped() => return Err(crate::progress::Stopped.into()),
                requested = request(&client, url, bounds) => requested,
            };
            let reply = match requested {
                Ok(Reply::Body(body)) => {
                    counters.add_downloaded(body.len());
                    match parse_overpass(&body) {
                        Ok(list) => break Outcome::Fetched(list),
                        Err(e) if e.is::<SplitNeeded>() => Reply::Split(e.to_string()),
                        Err(e) => Reply::Busy(format!("{e:#}")),
                    }
                }
                Ok(other) => other,
                Err(e) => Reply::Busy(format!("{e:#}")),
            };
            match reply {
                Reply::Split(reason) if chunk.0 < MAX_SPLIT_ZOOM => {
                    progress.println(format!(
                        "Buildings chunk {}/{}/{}: {reason}; splitting into four",
                        chunk.0, chunk.1, chunk.2
                    ));
                    break Outcome::Split;
                }
                Reply::Split(reason) | Reply::Busy(reason) => {
                    attempt += 1;
                    if attempt >= MAX_ATTEMPTS {
                        // The chunk waits for its decision (crate::failures)
                        // while the other chunks go on.
                        let item = format!("chunk {}/{}/{}", chunk.0, chunk.1, chunk.2);
                        crate::failures::note_reason(&item, &reason);
                        let round = *rounds.entry(chunk).or_insert(1);
                        waiting.push((
                            chunk,
                            tokio::spawn(async move {
                                crate::failures::after_exhausted(
                                    "buildings",
                                    &item,
                                    MAX_ATTEMPTS,
                                    round,
                                )
                                .await
                            }),
                        ));
                        break Outcome::Later;
                    }
                    let wait = backoff(attempt);
                    progress.println(format!(
                        "Buildings chunk {}/{}/{}: {reason}; retrying in {} s",
                        chunk.0,
                        chunk.1,
                        chunk.2,
                        wait.as_secs()
                    ));
                    let _retrying = counters.retrying();
                    if !pause(wait).await {
                        return Err(crate::progress::Stopped.into());
                    }
                }
                Reply::Body(_) => unreachable!(),
            }
        };
        match outcome {
            Outcome::Later => {}
            Outcome::Fetched(list) => {
                let tiles = tiles_for_chunk(chunk, regions, list);
                let n = save_chunk(
                    pool,
                    budget,
                    directory,
                    chunk,
                    &chunk_query(chunk, regions),
                    &tiles,
                )
                .await?;
                fetched += 1;
                saved += n;
                progress.unit_done();
                progress.println(format!(
                    "Buildings chunk {}/{}/{}: {n} building(s) in {} tile(s); {} chunk(s) left",
                    chunk.0,
                    chunk.1,
                    chunk.2,
                    tiles.len(),
                    stack.len()
                ));
            }
            Outcome::Split => {
                // The parent counts as one done unit; its four children are new work.
                progress.unit_done();
                progress.add_pending(4);
                for i in (0..4).rev() {
                    stack.push((chunk.0 + 1, chunk.1 * 2 + (i & 1), chunk.2 * 2 + (i >> 1)));
                }
            }
        }
    }
    Ok((fetched, saved))
}

/// A chunk that used up its attempts, waiting for its decision.
type Waiting = (
    (u32, u32, u32),
    tokio::task::JoinHandle<crate::failures::After>,
);

/// Applies the decisions made for waiting chunks (all of them, or with
/// `block` at least the oldest one).
async fn settle(
    waiting: &mut Vec<Waiting>,
    stack: &mut Vec<(u32, u32, u32)>,
    rounds: &mut std::collections::HashMap<(u32, u32, u32), u32>,
    progress: &crate::progress::Progress,
    block: bool,
) -> Result<()> {
    let mut i = 0;
    let mut block = block;
    while i < waiting.len() {
        if !(waiting[i].1.is_finished() || block) {
            i += 1;
            continue;
        }
        block = false;
        let (chunk, handle) = waiting.remove(i);
        let after = handle.await.unwrap_or(crate::failures::After::Quit);
        let round = rounds.entry(chunk).or_insert(1);
        match after {
            crate::failures::After::Retry => {
                *round += 1;
                stack.push(chunk);
            }
            crate::failures::After::Requeue => {
                *round += 1;
                // Popped last: after every other chunk.
                stack.insert(0, chunk);
            }
            crate::failures::After::Skip => progress.failed(1),
            crate::failures::After::Quit => return Err(crate::progress::Stopped.into()),
            crate::failures::After::Fail => {
                progress.failed(1);
                bail!(
                    "buildings chunk {}/{}/{} used up {MAX_ATTEMPTS} attempts {} times; saved chunks are kept, run again later to resume",
                    chunk.0,
                    chunk.1,
                    chunk.2,
                    round
                );
            }
        }
    }
    Ok(())
}

/// What happened to one chunk in download_chunks.
enum Outcome {
    Fetched(Vec<Footprint>),
    Split,
    /// Requeued or skipped (crate::failures).
    Later,
}

/// Buildings tiles and chunk records outside the kept regions:
/// (tiles, chunks, compressed bytes).
pub(crate) async fn select_outside(
    pool: &SqlitePool,
    keep: &[Bounds],
) -> Result<(Vec<(u32, u32)>, Vec<(u32, u32, u32)>, u64)> {
    let touches = |z: u32, x: u32, y: u32| {
        keep.iter()
            .any(|&r| intersect(tile_bounds(z, x, y), r).is_some())
    };
    let tiles: Vec<(i64, i64, i64, i64)> =
        sqlx::query_as("SELECT z, x, y, length(data) FROM building_tiles")
            .fetch_all(pool)
            .await?;
    let mut bytes = 0u64;
    let tiles: Vec<(u32, u32)> = tiles
        .into_iter()
        .filter(|&(z, x, y, _)| !touches(z as u32, x as u32, y as u32))
        .map(|(_, x, y, n)| {
            bytes += n.max(0) as u64;
            (x as u32, y as u32)
        })
        .collect();
    let chunks: Vec<(i64, i64, i64)> = sqlx::query_as("SELECT z, x, y FROM building_chunks")
        .fetch_all(pool)
        .await?;
    let chunks = chunks
        .into_iter()
        .map(|(z, x, y)| (z as u32, x as u32, y as u32))
        .filter(|&(z, x, y)| !touches(z, x, y))
        .collect();
    Ok((tiles, chunks, bytes))
}

/// Removes buildings outside `keep` (None: pruning off) in small
/// transactions, then gives the space back (crate::prune).
pub(crate) async fn prune(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    keep: Option<&[Bounds]>,
) -> Result<()> {
    let Some(keep) = keep else {
        println!(
            "buildings: pruning skipped (--keep-outside); buildings outside the coverage are kept."
        );
        return Ok(());
    };
    let reserve = crate::storage::minimum_free_bytes()?;
    let (tiles, chunks, bytes) = select_outside(pool, keep).await?;
    if tiles.is_empty() && chunks.is_empty() {
        println!("buildings: every saved chunk is inside the coverage.");
    } else if crate::events::ask(
        "Prune buildings?",
        &format!(
            "buildings: {} tile(s) and {} chunk record(s) ({}) lie outside the coverage. Remove them now (the default), or keep them this time?",
            crate::progress::count_text(tiles.len() as u64),
            crate::progress::count_text(chunks.len() as u64),
            crate::progress::bytes_text(bytes)
        ),
        &["Remove them", "Keep them this run"],
        0,
    )
    .await
        == 1
    {
        println!("buildings: buildings outside the coverage kept this run.");
    } else {
        println!(
            "buildings: pruning {} tile(s) and {} chunk record(s) outside the coverage ({}) (pass --keep-outside to keep them).",
            crate::progress::count_text(tiles.len() as u64),
            crate::progress::count_text(chunks.len() as u64),
            crate::progress::bytes_text(bytes)
        );
        for batch in tiles.chunks(2000) {
            crate::prune::before_step(pool, budget, directory, reserve).await?;
            let mut tx = pool.begin().await?;
            for &(x, y) in batch {
                sqlx::query("DELETE FROM building_tiles WHERE z = ? AND x = ? AND y = ?")
                    .bind(i64::from(TILE_ZOOM))
                    .bind(i64::from(x))
                    .bind(i64::from(y))
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            crate::prune::after_step(pool, budget).await?;
        }
        for batch in chunks.chunks(2000) {
            crate::prune::before_step(pool, budget, directory, reserve).await?;
            let mut tx = pool.begin().await?;
            for &(z, x, y) in batch {
                sqlx::query("DELETE FROM building_chunks WHERE z = ? AND x = ? AND y = ?")
                    .bind(i64::from(z))
                    .bind(i64::from(x))
                    .bind(i64::from(y))
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            crate::prune::after_step(pool, budget).await?;
        }
    }
    let reclaimed = crate::prune::reclaim(pool, budget, directory, reserve).await?;
    println!("buildings: {}.", crate::prune::describe_reclaim(&reclaimed));
    Ok(())
}

/// `--test --buildings`: one tiny read-only query at each region's centre.
pub(crate) async fn probe(regions: &[Bounds], client: &reqwest::Client, url: &str) -> Result<()> {
    let mut failed = 0;
    for (i, &r) in regions.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(REQUEST_GAP).await;
        }
        let (lon, lat) = ((r.0 + r.2) / 2.0, (r.1 + r.3) / 2.0);
        let bounds = (lon - 0.002, lat - 0.002, lon + 0.002, lat + 0.002);
        let mut reply = request(client, url, bounds).await;
        if matches!(reply, Ok(Reply::Busy(_)) | Err(_)) {
            // One polite retry: the public servers answer 429/502 under load.
            tokio::time::sleep(Duration::from_secs(10)).await;
            reply = request(client, url, bounds).await;
        }
        match reply {
            Ok(Reply::Body(body)) => match parse_overpass(&body) {
                Ok(list) => println!(
                    "buildings probe {lat:.4},{lon:.4}: OK, {} building(s), {} bytes",
                    list.len(),
                    body.len()
                ),
                Err(e) => {
                    failed += 1;
                    println!("buildings probe {lat:.4},{lon:.4}: FAILED {e:#}");
                }
            },
            Ok(Reply::Busy(r)) | Ok(Reply::Split(r)) => {
                failed += 1;
                println!("buildings probe {lat:.4},{lon:.4}: FAILED {r}");
            }
            Err(e) => {
                failed += 1;
                println!("buildings probe {lat:.4},{lon:.4}: FAILED {e:#}");
            }
        }
    }
    ensure!(failed == 0, "{failed} buildings probe(s) failed");
    println!("Buildings source reachable: {url} ({ATTRIBUTION}, {LICENSE})");
    Ok(())
}

/// The `--buildings` run.
pub(crate) async fn run(profile: Profile, data_dir: &Path, test: bool) -> Result<()> {
    let regions = regions(profile);
    let url = overpass_url();
    let client = client()?;
    if let Some(interface) = std::env::var_os("MAP_DIRECT_INTERFACE") {
        println!(
            "Buildings: Overpass requests bound to interface {}",
            interface.to_string_lossy()
        );
    }
    println!(
        "Buildings: {} high-detail region(s), {} z{CHUNK_ZOOM} chunk(s); source {url} ({ATTRIBUTION}; {LICENSE})",
        regions.len(),
        chunks(regions).len()
    );
    if test {
        return probe(regions, &client, &url).await;
    }
    ensure!(
        crate::should_resume_bundle(),
        "--buildings always resumes; remove --no-bundle-resume (delete buildings.sqlite3 by hand to start over)"
    );
    let path = bundle_path(data_dir);
    let budget = if profile == Profile::Rrls {
        Some(DatasetBudget::open_with_database_cap(
            &path,
            MAX_DATABASE_BYTES,
        )?)
    } else {
        None
    };
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    std::fs::create_dir_all(&directory)?;
    let pool = init_bundle(&path, budget.clone()).await?;
    let prune_mode = crate::prune::Mode::configured()?;
    let cutoff = crate::upgrade::configured_refresh_cutoff()?;
    let result = download(
        &pool,
        budget.as_deref(),
        &directory,
        regions,
        &client,
        &url,
        cutoff,
    )
    .await;
    let finalized = match budget.as_deref() {
        Some(b) => b.checkpoint(&pool).await,
        None => sqlx::query("PRAGMA wal_checkpoint(TRUNCATE);")
            .execute(&pool)
            .await
            .map(|_| ())
            .map_err(Into::into),
    };
    if result
        .as_ref()
        .is_err_and(|e| e.is::<crate::progress::Stopped>())
    {
        pool.close().await;
        eprintln!("{}", crate::progress::Stopped);
        std::process::exit(130);
    }
    let (fetched, saved) = result?;
    finalized.context("buildings bundle finalization failed; saved chunks retained")?;
    if crate::failures::skipped() > 0 {
        pool.close().await;
        crate::failures::exit_if_incomplete("buildings");
    }
    // Every chunk is current: drop what the coverage no longer includes.
    let keep: Option<Vec<Bounds>> = match prune_mode {
        crate::prune::Mode::Off => None,
        crate::prune::Mode::Selected => Some(regions.to_vec()),
        crate::prune::Mode::Default => {
            let mut keep = regions.to_vec();
            keep.extend(
                profile
                    .default_bounds(crate::BASE_COVERAGE_MAX_ZOOM + 1)
                    .iter()
                    .filter(|b| !regions.contains(b)),
            );
            Some(keep)
        }
    };
    prune(&pool, budget.as_deref(), &directory, keep.as_deref()).await.context("buildings pruning failed part way; remaining buildings are intact, run again to finish")?;
    let auto_vacuum = crate::prune::pages(&pool).await?.3;
    let (tiles, buildings): (i64, Option<i64>) =
        sqlx::query_as("SELECT COUNT(*), SUM(count) FROM building_tiles")
            .fetch_one(&pool)
            .await?;
    pool.close().await;
    if crate::prune::compact_requested() && auto_vacuum != 2 {
        println!(
            "--compact: rewriting {} with incremental vacuum",
            path.display()
        );
        crate::prune::compact(&path, budget.as_deref()).await?;
    }
    println!(
        "buildings bundle ready: {} ({tiles} tiles, {} buildings; this run fetched {fetched} chunk(s), {saved} building(s))",
        path.display(),
        buildings.unwrap_or(0)
    );
    Ok(())
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn decided_chunks_go_back_on_the_stack_or_out_of_the_run() {
        use crate::failures::After;
        let progress = crate::progress::Progress::start_with(
            crate::progress::Phase {
                name: "buildings",
                unit: "chunks",
                levels: vec![crate::progress::Level {
                    label: "z12".into(),
                    planned: 9,
                    pending: 9,
                }],
                disk: None,
                reserve: 0,
            },
            false,
            None,
        );
        let decided = |after: After| tokio::spawn(async move { after });
        let mut stack = vec![(12, 9, 9)];
        let mut rounds = std::collections::HashMap::new();
        let mut waiting = vec![
            ((12, 1, 1), decided(After::Retry)),
            ((12, 2, 2), decided(After::Requeue)),
            ((12, 3, 3), decided(After::Skip)),
        ];
        // Blocking waits for the oldest; the others are applied once decided.
        settle(&mut waiting, &mut stack, &mut rounds, &progress, true)
            .await
            .unwrap();
        tokio::task::yield_now().await;
        settle(&mut waiting, &mut stack, &mut rounds, &progress, false)
            .await
            .unwrap();
        assert!(waiting.is_empty());
        // Retry: next to pop; later: popped last; skipped: counted as failed.
        assert_eq!(stack, vec![(12, 2, 2), (12, 9, 9), (12, 1, 1)]);
        assert_eq!(rounds[&(12, 1, 1)], 2);
        assert_eq!(progress.snapshot().failed, 1);
        let mut waiting = vec![((12, 4, 4), decided(After::Fail))];
        assert!(
            settle(&mut waiting, &mut stack, &mut rounds, &progress, true)
                .await
                .unwrap_err()
                .to_string()
                .contains("12/4/4")
        );
        let mut waiting = vec![((12, 5, 5), decided(After::Quit))];
        assert!(
            settle(&mut waiting, &mut stack, &mut rounds, &progress, true)
                .await
                .unwrap_err()
                .is::<crate::progress::Stopped>()
        );
        progress.finish().await;
    }

    fn tags(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn lengths_parse_metres_feet_and_decimal_commas() {
        assert_eq!(parse_length_m("12"), Some(12.0));
        assert_eq!(parse_length_m("12.5 m"), Some(12.5));
        assert_eq!(parse_length_m("12,5"), Some(12.5));
        assert_eq!(parse_length_m("7m"), Some(7.0));
        assert!((parse_length_m("40 ft").unwrap() - 12.192).abs() < 1e-3);
        assert!((parse_length_m("12'6\"").unwrap() - 3.81).abs() < 1e-3);
        assert_eq!(parse_length_m("10;12"), Some(10.0));
        assert_eq!(parse_length_m("tall"), None);
        assert_eq!(parse_length_m("-3"), None);
    }

    #[test]
    fn heights_follow_height_levels_parts_and_defaults() {
        assert_eq!(
            heights(&tags(json!({"building": "yes", "height": "24"}))),
            (24.0, 0.0)
        );
        assert_eq!(
            heights(&tags(json!({"building": "yes", "building:levels": "4"}))),
            (12.0, 0.0)
        );
        assert_eq!(
            heights(&tags(
                json!({"building": "house", "building:levels": "2", "roof:levels": "1"})
            )),
            (9.0, 0.0)
        );
        // Parts: min_height, else building:min_level x 3 m.
        assert_eq!(
            heights(&tags(
                json!({"building:part": "yes", "height": "30", "min_height": "10"})
            )),
            (30.0, 10.0)
        );
        assert_eq!(
            heights(&tags(
                json!({"building:part": "yes", "building:levels": "8", "building:min_level": "5"})
            )),
            (24.0, 15.0)
        );
        // Defaults: small outbuildings 3 m, others 6 m, a raised part 3 m above its base.
        assert_eq!(
            heights(&tags(json!({"building": "garage"}))),
            (SMALL_HEIGHT_M, 0.0)
        );
        assert_eq!(
            heights(&tags(json!({"building": "yes"}))),
            (DEFAULT_HEIGHT_M, 0.0)
        );
        assert_eq!(
            heights(&tags(json!({"building:part": "yes", "min_height": "20"}))),
            (23.0, 20.0)
        );
        // The top always clears the base; absurd values are capped.
        assert_eq!(
            heights(&tags(
                json!({"building": "yes", "height": "5", "min_height": "8"})
            )),
            (8.5, 8.0)
        );
        assert_eq!(
            heights(&tags(json!({"building": "yes", "height": "5000"}))).0,
            MAX_HEIGHT_M
        );
    }

    fn square(lon: f64, lat: f64, d: f64) -> Value {
        json!([{"lat": lat, "lon": lon}, {"lat": lat, "lon": lon + d}, {"lat": lat + d, "lon": lon + d}, {"lat": lat + d, "lon": lon}, {"lat": lat, "lon": lon}])
    }

    #[test]
    fn overpass_reply_parses_ways_relations_and_drops_outlines_with_parts() {
        let reply = json!({"elements": [
            {"type": "way", "id": 1, "tags": {"building": "yes", "building:levels": "3"}, "geometry": square(-78.79, 43.0, 0.0002)},
            // An outline (2) with a part (3) inside: the outline is dropped.
            {"type": "way", "id": 2, "tags": {"building": "yes", "height": "40"}, "geometry": square(-78.78, 43.0, 0.0004)},
            {"type": "way", "id": 3, "tags": {"building:part": "yes", "height": "40", "min_height": "12"}, "geometry": square(-78.7799, 43.0001, 0.0001)},
            // A multipolygon whose outer ring is split over two member ways.
            {"type": "relation", "id": 4, "tags": {"type": "multipolygon", "building": "school"}, "members": [
                {"type": "way", "role": "outer", "geometry": [{"lat": 43.01, "lon": -78.80}, {"lat": 43.01, "lon": -78.799}, {"lat": 43.011, "lon": -78.799}]},
                {"type": "way", "role": "outer", "geometry": [{"lat": 43.01, "lon": -78.80}, {"lat": 43.011, "lon": -78.80}, {"lat": 43.011, "lon": -78.799}]},
                {"type": "way", "role": "inner", "geometry": square(-78.7996, 43.0104, 0.0001)}
            ]},
            {"type": "way", "id": 5, "tags": {"building": "no"}, "geometry": square(-78.77, 43.0, 0.0002)},
            {"type": "way", "id": 6, "tags": {"amenity": "parking"}, "geometry": square(-78.76, 43.0, 0.0002)},
            // Degenerate: too small after simplification.
            {"type": "way", "id": 7, "tags": {"building": "yes"}, "geometry": square(-78.75, 43.0, 0.000001)}
        ]});
        let list = parse_overpass(reply.to_string().as_bytes()).unwrap();
        assert_eq!(list.len(), 3, "{list:?}");
        assert_eq!((list[0].height_m, list[0].ring.len()), (9.0, 4));
        assert!(list[1].part && list[1].min_height_m == 12.0);
        assert_eq!(
            (list[2].height_m, list[2].ring.len()),
            (DEFAULT_HEIGHT_M, 4)
        );
        let timeout = json!({"elements": [], "remark": "runtime error: Query timed out in \"query\" at line 1 after 181 seconds."});
        assert!(
            parse_overpass(timeout.to_string().as_bytes())
                .unwrap_err()
                .is::<SplitNeeded>()
        );
        assert!(parse_overpass(b"<html>busy</html>").is_err());
    }

    #[test]
    fn simplification_removes_collinear_and_duplicate_points() {
        let ring = vec![
            (-78.79, 43.0),
            (-78.7895, 43.0),
            (-78.7895, 43.0),
            (-78.789, 43.0),
            (-78.789, 43.0005),
            (-78.79, 43.0005),
            (-78.79, 43.0),
        ];
        assert_eq!(simplify(&ring).unwrap().len(), 4);
        assert!(simplify(&[(-78.79, 43.0), (-78.789, 43.0)]).is_none());
    }

    #[test]
    fn tiles_round_trip_compactly() {
        let (lon, lat) = (-78.7890, 43.0008);
        let (fx, fy) = tile_xy(lon, lat, TILE_ZOOM);
        let (x, y) = (fx as u32, fy as u32);
        let b = Footprint {
            ring: vec![
                (lon, lat),
                (lon + 0.0003, lat),
                (lon + 0.0003, lat + 0.0002),
                (lon, lat + 0.0002),
            ],
            height_m: 12.3,
            min_height_m: 1.5,
            part: false,
        };
        let raw = encode_tile(TILE_ZOOM, x, y, &[b.clone(), b.clone()]);
        assert!(raw.len() < 40, "{}", raw.len());
        let decoded = decode_tile(&raw).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!((decoded[0].height_m, decoded[0].min_height_m), (12.3, 1.5));
        let (qx, qy) = decoded[0].ring[0];
        assert!(((qx as f64) / EXTENT - (fx - f64::from(x))).abs() < 1.0 / EXTENT);
        assert!(((qy as f64) / EXTENT - (fy - f64::from(y))).abs() < 1.0 / EXTENT);
        // North of the first point: smaller y.
        assert!(decoded[0].ring[3].1 < qy);
        assert_eq!(decompress(&compress(&raw).unwrap()).unwrap(), raw);
        assert!(decode_tile(&raw[..raw.len() - 1]).is_err());
        assert!(decode_tile(b"PNG\x00\x01").is_err());
    }

    #[test]
    fn regions_are_the_high_detail_boxes_only() {
        let gs = regions(Profile::GroundStation);
        assert!(!gs.contains(&crate::NA_BOUNDS));
        assert!(gs.contains(&crate::URRG_BOUNDS) && gs.contains(&crate::profile::UB_BOUNDS));
        assert_eq!(regions(Profile::Rrls), crate::profile::RRLS_BOUNDS);
        // A continental point far from every box gets no chunk.
        let all = chunks(gs);
        let (fx, fy) = tile_xy(-100.0, 45.0, CHUNK_ZOOM);
        assert!(!all.contains(&(CHUNK_ZOOM, fx as u32, fy as u32)));
        let rrls = chunks(regions(Profile::Rrls));
        assert!(rrls.len() < 60, "{}", rrls.len());
        // Every chunk is clipped to the boxes it touches.
        for &c in &rrls {
            let q = query_bounds(c, regions(Profile::Rrls)).unwrap();
            assert!(
                regions(Profile::Rrls)
                    .iter()
                    .any(|r| intersect(q, *r).is_some())
            );
            let cell = tile_bounds(c.0, c.1, c.2);
            assert!(
                q.0 >= cell.0 - 1e-9
                    && q.2 <= cell.2 + 1e-9
                    && q.1 >= cell.1 - 1e-9
                    && q.3 <= cell.3 + 1e-9
            );
        }
    }

    #[test]
    fn chunking_assigns_each_building_once_and_tracks_splits() {
        let regions = [crate::URRG_BOUNDS];
        let chunk = chunks(&regions)[0];
        let cell = tile_bounds(chunk.0, chunk.1, chunk.2);
        let inside = Footprint {
            ring: vec![
                (cell.0 + 0.001, cell.3 - 0.001),
                (cell.0 + 0.0012, cell.3 - 0.001),
                (cell.0 + 0.0012, cell.3 - 0.0012),
            ],
            height_m: 6.0,
            min_height_m: 0.0,
            part: false,
        };
        let mut outside = inside.clone();
        for p in &mut outside.ring {
            p.0 -= 0.01;
        }
        let tiles = tiles_for_chunk(chunk, &[cell], vec![inside.clone(), outside]);
        assert_eq!(tiles.values().map(Vec::len).sum::<usize>(), 1);
        // A building outside every region is dropped even inside the chunk.
        assert!(tiles_for_chunk(chunk, &[(0.0, 0.0, 1.0, 1.0)], vec![inside]).is_empty());
        let mut done = HashSet::new();
        assert!(!chunk_done(&done, (12, 10, 10)));
        for i in 0..4 {
            done.insert((13, 20 + (i & 1), 20 + (i >> 1)));
        }
        assert!(chunk_done(&done, (12, 10, 10)));
        assert!(!chunk_done(&done, (12, 11, 10)));
        assert!(
            overpass_query((-77.3, 42.6, -77.05, 42.8))
                .contains("(42.6000000,-77.3000000,42.8000000,-77.0500000)")
        );
        assert_eq!(form_encode("a b=\"c\""), "a%20b%3D%22c%22");
    }

    fn scratch(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "gs-buildings-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[tokio::test]
    async fn saved_chunks_resume_and_count_toward_the_rrls_budget() {
        let root = scratch("save");
        let path = root.join(BUNDLE_FILE);
        let budget = DatasetBudget::open_with_database_cap(&path, MAX_DATABASE_BYTES).unwrap();
        let pool = init_bundle(&path, Some(budget.clone())).await.unwrap();
        let regions = [crate::URRG_BOUNDS];
        let chunk = chunks(&regions)[0];
        let cell = tile_bounds(chunk.0, chunk.1, chunk.2);
        let (lon, lat) = ((cell.0 + cell.2) / 2.0, (cell.1 + cell.3) / 2.0);
        let b = Footprint {
            ring: vec![
                (lon, lat),
                (lon + 0.0003, lat),
                (lon + 0.0003, lat + 0.0002),
            ],
            height_m: 9.0,
            min_height_m: 0.0,
            part: false,
        };
        let tiles = tiles_for_chunk(chunk, &[cell], vec![b]);
        assert_eq!(
            save_chunk(
                &pool,
                Some(&budget),
                &root,
                chunk,
                &chunk_query(chunk, &regions),
                &tiles
            )
            .await
            .unwrap(),
            1
        );
        let done = done_chunks(&pool).await.unwrap();
        assert!(chunk_done(&done, chunk));
        let blob: Vec<u8> = sqlx::query_scalar("SELECT data FROM building_tiles")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(decode_tile(&decompress(&blob).unwrap()).unwrap().len(), 1);
        let attribution: String =
            sqlx::query_scalar("SELECT value FROM metadata WHERE key = 'attribution'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(attribution.contains("OpenStreetMap"));
        pool.close().await;
        drop(budget);
        // A full dataset refuses the buildings writer before it starts.
        let tight = DatasetBudget::open_limits(&path, 1024 * 1024 * 1024, MAX_DATABASE_BYTES);
        assert!(tight.is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn building_at(lon: f64, lat: f64) -> Footprint {
        Footprint {
            ring: vec![
                (lon, lat),
                (lon + 0.0003, lat),
                (lon + 0.0003, lat + 0.0002),
            ],
            height_m: 9.0,
            min_height_m: 0.0,
            part: false,
        }
    }

    async fn tile_rows(pool: &SqlitePool) -> Vec<(i64, i64, i64)> {
        sqlx::query_as("SELECT x, y, count FROM building_tiles ORDER BY x, y")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_newer_fetch_replaces_the_chunk_wholesale_and_its_split_records() {
        let root = scratch("replace");
        let path = root.join(BUNDLE_FILE);
        let pool = init_bundle(&path, None).await.unwrap();
        let regions = [crate::URRG_BOUNDS];
        let chunk = chunks(&regions)[0];
        let cell = tile_bounds(chunk.0, chunk.1, chunk.2);
        let q = chunk_query(chunk, &regions);
        // An older fetch: two buildings in two different z15 tiles.
        let a = building_at(cell.0 + 0.001, cell.3 - 0.001);
        let b = building_at(cell.2 - 0.002, cell.1 + 0.002);
        save_chunk(
            &pool,
            None,
            &root,
            chunk,
            &q,
            &tiles_for_chunk(chunk, &[cell], vec![a.clone(), b]),
        )
        .await
        .unwrap();
        assert_eq!(tile_rows(&pool).await.len(), 2);
        // A split record from a still older run inside the same chunk.
        sqlx::query("INSERT INTO building_chunks (z, x, y, buildings, fetched_at, query) VALUES (?, ?, ?, 0, 1, NULL)")
            .bind(i64::from(chunk.0 + 1))
            .bind(i64::from(chunk.1 * 2))
            .bind(i64::from(chunk.2 * 2))
            .execute(&pool)
            .await
            .unwrap();
        // The newer fetch has only building `a`: `b`'s tile must go, not linger.
        save_chunk(
            &pool,
            None,
            &root,
            chunk,
            &q,
            &tiles_for_chunk(chunk, &[cell], vec![a]),
        )
        .await
        .unwrap();
        let rows = tile_rows(&pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2, 1);
        assert_eq!(done_chunks(&pool).await.unwrap(), HashSet::from([chunk]));
        // Saving a split child replaces its parent's record and only its own tiles.
        let child = (chunk.0 + 1, chunk.1 * 2 + 1, chunk.2 * 2 + 1);
        save_chunk(
            &pool,
            None,
            &root,
            child,
            &chunk_query(child, &regions),
            &BTreeMap::new(),
        )
        .await
        .unwrap();
        assert_eq!(done_chunks(&pool).await.unwrap(), HashSet::from([child]));
        assert_eq!(
            tile_rows(&pool).await.len(),
            1,
            "the parent's other tiles stay until their own chunk is refetched"
        );
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn chunks_from_older_fetches_or_other_clipping_are_stale() {
        let root = scratch("stale");
        let path = root.join(BUNDLE_FILE);
        let pool = init_bundle(&path, None).await.unwrap();
        let regions = [
            crate::profile::MIDLAND_BOUNDS,
            crate::profile::MIDLAND_LAUNCH_BOUNDS,
        ];
        let all = chunks(&regions);
        let (current, legacy, clipped, old) = (all[0], all[1], all[2], all[3]);
        for (c, at, q) in [
            (current, 500, Some(chunk_query(current, &regions))),
            (legacy, 500, None),
            // Saved when only the city box existed: clipped differently.
            (
                clipped,
                500,
                Some(chunk_query(clipped, &[crate::profile::MIDLAND_BOUNDS])),
            ),
            (old, 50, Some(chunk_query(old, &regions))),
        ] {
            sqlx::query("INSERT INTO building_chunks (z, x, y, buildings, fetched_at, query) VALUES (?, ?, ?, 0, ?, ?)")
                .bind(i64::from(c.0))
                .bind(i64::from(c.1))
                .bind(i64::from(c.2))
                .bind(at)
                .bind(q)
                .execute(&pool)
                .await
                .unwrap();
        }
        let differs = chunk_query(clipped, &regions)
            != chunk_query(clipped, &[crate::profile::MIDLAND_BOUNDS]);
        let fresh = fresh_chunks(&pool, &regions, 0).await.unwrap();
        assert!(fresh.contains(&current) && fresh.contains(&old));
        assert!(!fresh.contains(&legacy));
        assert_eq!(fresh.contains(&clipped), !differs);
        // --refresh-older-than: the chunk fetched at 50 is due.
        let fresh = fresh_chunks(&pool, &regions, 100).await.unwrap();
        assert!(fresh.contains(&current) && !fresh.contains(&old));
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn pruning_drops_buildings_outside_the_kept_regions_only() {
        let root = scratch("prune");
        let path = root.join(BUNDLE_FILE);
        let pool = init_bundle(&path, None).await.unwrap();
        // One chunk in URRG, one in the old Buffalo-Rochester corridor (Batavia).
        let batavia = (-78.30, 42.95, -78.10, 43.05);
        for region in [crate::URRG_BOUNDS, batavia] {
            let chunk = chunks(&[region])[0];
            let cell = tile_bounds(chunk.0, chunk.1, chunk.2);
            let r = intersect(cell, region).unwrap();
            let f = building_at((r.0 + r.2) / 2.0, (r.1 + r.3) / 2.0);
            save_chunk(
                &pool,
                None,
                &root,
                chunk,
                &chunk_query(chunk, &[region]),
                &tiles_for_chunk(chunk, &[region], vec![f]),
            )
            .await
            .unwrap();
        }
        assert_eq!(tile_rows(&pool).await.len(), 2);
        let keep = [crate::URRG_BOUNDS, crate::profile::UB_BOUNDS];
        let (tiles, chunk_rows, _) = select_outside(&pool, &keep).await.unwrap();
        assert_eq!((tiles.len(), chunk_rows.len()), (1, 1));
        prune(&pool, None, &root, Some(&keep)).await.unwrap();
        assert_eq!(tile_rows(&pool).await.len(), 1);
        assert_eq!(
            done_chunks(&pool).await.unwrap(),
            HashSet::from([chunks(&[crate::URRG_BOUNDS])[0]])
        );
        // Off keeps everything.
        prune(&pool, None, &root, None).await.unwrap();
        prune(&pool, None, &root, Some(&[])).await.unwrap();
        assert!(tile_rows(&pool).await.is_empty());
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }
}
