//! Offline 3D buildings for the 3D map (docs/backend/buildings.md).
//!
//! The map downloader (`--buildings`) stores OpenStreetMap building footprints
//! with heights for the selected high-detail regions in
//! `backend/data/maps/<region>/buildings.sqlite3`: one zlib-compressed
//! `gs26-bldg-v1` blob per non-empty z15 tile. The station serves them offline
//! and never contacts OpenStreetMap; with no bundle every route answers
//! cleanly (204 / `available: false`).
//!
//! Routes:
//! - `GET /buildings/{z}/{x}/{y}.bin`: one raw decoded tile, 204 when none;
//! - `GET /api/buildings?lat=&lon=&radius_m=&max_buildings=`: the tiles around
//!   a point, nearest first, base64 in JSON (what the UI's 3D map loads).
//!
//! Appearance (building type, levels, wall and roof material, roof shape and
//! colours) is optional and negotiated: a client that asks for
//! `encoding=gs26-bldg-v2` gets each tile that has an appearance row
//! (`building_appearance`, written by newer downloads) as `GSB2` (the v1
//! tile followed by one appearance record per building), the others as
//! `GSB1`. Without it every reply is `gs26-bldg-v1` exactly as before, and a
//! bundle saved before appearance existed is served unchanged.
//!
//! Data © OpenStreetMap contributors, ODbL 1.0; the attribution is returned
//! with every reply and listed in `GET /api/credits`.
use crate::{auth::Permission, state::AppState};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const FORMAT: &str = "gs26.buildings";
pub const ENCODING: &str = "gs26-bldg-v1";
/// The v1 tile plus appearance records (negotiated with `encoding=`).
pub const ENCODING_V2: &str = "gs26-bldg-v2";
pub const TILE_ZOOM: u32 = 15;
pub const EXTENT: u32 = 4096;
pub const SOURCE_NAME: &str = "OpenStreetMap (via the Overpass API)";
pub const SOURCE_URL: &str = "https://www.openstreetmap.org/copyright";
pub const ATTRIBUTION: &str = "Buildings: © OpenStreetMap contributors";
pub const LICENSE: &str = "Open Database License (ODbL) 1.0";
pub const MIN_RADIUS_M: f64 = 100.0;
pub const MAX_RADIUS_M: f64 = 8_000.0;
pub const DEFAULT_RADIUS_M: f64 = 6_000.0;
pub const MAX_BUILDINGS: u32 = 100_000;
pub const DEFAULT_MAX_BUILDINGS: u32 = 40_000;
/// Largest decoded tile served (the downloader stores at most 4 MiB compressed).
const MAX_TILE_BYTES: u64 = 16 * 1024 * 1024;
/// Largest total of decoded tile bytes in one `/api/buildings` reply.
const MAX_REPLY_BYTES: usize = 12 * 1024 * 1024;

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/buildings/{z}/{x}/{y}", get(get_tile))
        .route("/api/buildings", get(get_area))
}

/// The read-only buildings bundle.
#[derive(Clone, Debug)]
pub(crate) struct BuildingStore {
    pub sqlite: PathBuf,
}

impl BuildingStore {
    pub(crate) fn selected() -> Self {
        let base = crate::map::map_region_base_dir(&crate::map::selected_map_region());
        Self {
            sqlite: base.join("buildings.sqlite3"),
        }
    }

    /// Successful opens only are cached, so a download made after startup is seen.
    async fn pool(&self) -> Option<sqlx::SqlitePool> {
        static POOLS: Mutex<Option<HashMap<PathBuf, sqlx::SqlitePool>>> = Mutex::new(None);
        if let Some(pool) = POOLS
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|m| m.get(&self.sqlite))
        {
            return Some(pool.clone());
        }
        if !tokio::fs::try_exists(&self.sqlite).await.unwrap_or(false) {
            return None;
        }
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&self.sqlite)
                    .read_only(true),
            )
            .await
            .map_err(|e| {
                log::warn!(
                    "failed to open buildings bundle {}: {e}",
                    self.sqlite.display()
                )
            })
            .ok()?;
        sqlx::query("SELECT 1 FROM building_tiles LIMIT 1")
            .fetch_optional(&pool)
            .await
            .ok()?;
        POOLS
            .lock()
            .unwrap()
            .get_or_insert_with(HashMap::new)
            .insert(self.sqlite.clone(), pool.clone());
        Some(pool)
    }

    /// One decoded tile (v2 with its appearance when asked and stored);
    /// None when absent, malformed or there is no bundle.
    pub(crate) async fn tile(&self, x: u32, y: u32, v2: bool) -> Option<(u32, Vec<u8>)> {
        let pool = self.pool().await?;
        let (count, blob): (i64, Vec<u8>) = sqlx::query_as(
            "SELECT count, data FROM building_tiles WHERE z = ? AND x = ? AND y = ?",
        )
        .bind(i64::from(TILE_ZOOM))
        .bind(i64::from(x))
        .bind(i64::from(y))
        .fetch_optional(&pool)
        .await
        .ok()??;
        let raw = decode_blob(&blob)?;
        let look = if v2 && has_appearance(&pool).await {
            sqlx::query_as::<_, (i64, Vec<u8>)>(
                "SELECT tile_crc, data FROM building_appearance WHERE z = ? AND x = ? AND y = ?",
            )
            .bind(i64::from(TILE_ZOOM))
            .bind(i64::from(x))
            .bind(i64::from(y))
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten()
        } else {
            None
        };
        Some((
            u32::try_from(count).ok()?,
            with_appearance(raw, &blob, look),
        ))
    }

    /// Tiles inside an inclusive tile range: (x, y, count, compressed blob,
    /// appearance row (tile CRC, compressed records) when `v2` and stored).
    async fn range(&self, x0: u32, x1: u32, y0: u32, y1: u32, v2: bool) -> Option<Vec<TileRow>> {
        let pool = self.pool().await?;
        let sql = if v2 && has_appearance(&pool).await {
            "SELECT t.x, t.y, t.count, t.data, a.tile_crc, a.data FROM building_tiles t LEFT JOIN building_appearance a ON a.z = t.z AND a.x = t.x AND a.y = t.y WHERE t.z = ? AND t.x BETWEEN ? AND ? AND t.y BETWEEN ? AND ?"
        } else {
            "SELECT x, y, count, data, NULL, NULL FROM building_tiles WHERE z = ? AND x BETWEEN ? AND ? AND y BETWEEN ? AND ?"
        };
        type Row = (i64, i64, i64, Vec<u8>, Option<i64>, Option<Vec<u8>>);
        let rows: Vec<Row> = sqlx::query_as(sql)
            .bind(i64::from(TILE_ZOOM))
            .bind(i64::from(x0))
            .bind(i64::from(x1))
            .bind(i64::from(y0))
            .bind(i64::from(y1))
            .fetch_all(&pool)
            .await
            .ok()?;
        Some(
            rows.into_iter()
                .filter_map(|(x, y, c, d, crc, look)| {
                    Some((
                        u32::try_from(x).ok()?,
                        u32::try_from(y).ok()?,
                        u32::try_from(c).ok()?,
                        d,
                        crc.zip(look),
                    ))
                })
                .collect(),
        )
    }

    /// (tiles, buildings, tiles with appearance) stored, or None with no bundle.
    pub(crate) async fn totals(&self) -> Option<(u64, u64, u64)> {
        let pool = self.pool().await?;
        let (tiles, buildings): (i64, Option<i64>) =
            sqlx::query_as("SELECT COUNT(*), SUM(count) FROM building_tiles")
                .fetch_one(&pool)
                .await
                .ok()?;
        let looks: i64 = if has_appearance(&pool).await {
            sqlx::query_scalar("SELECT COUNT(*) FROM building_appearance")
                .fetch_one(&pool)
                .await
                .unwrap_or(0)
        } else {
            0
        };
        Some((
            tiles.max(0) as u64,
            buildings.unwrap_or(0).max(0) as u64,
            looks.max(0) as u64,
        ))
    }
}

/// (x, y, count, compressed v1 tile, (tile CRC, compressed appearance)).
type TileRow = (u32, u32, u32, Vec<u8>, Option<(i64, Vec<u8>)>);

/// Whether the bundle has the appearance side table (bundles saved before it do not).
async fn has_appearance(pool: &sqlx::SqlitePool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'building_appearance'",
    )
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .is_some()
}

/// Whether `encoding=` asks for appearance.
pub(crate) fn wants_v2(encoding: Option<&str>) -> bool {
    encoding.is_some_and(|e| {
        e.split(',')
            .any(|e| e.trim().trim_end_matches("-base64") == ENCODING_V2)
    })
}

fn varint_at(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let b = *bytes.get(*at)?;
        *at += 1;
        v |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Some(v);
        }
    }
    None
}

/// The appearance records of a side-table blob (`gs26-bldg-look-v1`: `GSA1`,
/// varint count, records), after its count,
/// when they are well formed and there are exactly `count`.
fn look_records(look: &[u8], count: u64) -> Option<&[u8]> {
    if look.len() < 5 || &look[..4] != b"GSA1" {
        return None;
    }
    let mut at = 4;
    if varint_at(look, &mut at)? != count {
        return None;
    }
    let start = at;
    for _ in 0..count {
        let flags = *look.get(at)?;
        at += 1
            + (flags & 0x3f).count_ones() as usize
            + 3 * ((flags >> 6) & 1) as usize
            + 3 * (flags >> 7) as usize;
    }
    (at == look.len()).then(|| &look[start..])
}

/// A decoded v1 tile as `gs26-bldg-v2` when its appearance row was written
/// with this very tile (CRC of the stored blob) and matches it building for
/// building; otherwise the v1 tile unchanged.
pub(crate) fn with_appearance(raw: Vec<u8>, blob: &[u8], look: Option<(i64, Vec<u8>)>) -> Vec<u8> {
    let Some((crc, packed)) = look else {
        return raw;
    };
    let mut sum = flate2::Crc::new();
    sum.update(blob);
    if i64::from(sum.sum()) != crc {
        return raw;
    }
    let Some(look) = decode_zlib(&packed) else {
        return raw;
    };
    let mut at = 4;
    let Some(records) = varint_at(&raw, &mut at).and_then(|count| look_records(&look, count))
    else {
        return raw;
    };
    let mut out = Vec::with_capacity(raw.len() + records.len());
    out.extend_from_slice(b"GSB2");
    out.extend_from_slice(&raw[4..]);
    out.extend_from_slice(records);
    out
}

fn decode_zlib(blob: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(blob)
        .take(MAX_TILE_BYTES + 1)
        .read_to_end(&mut out)
        .ok()?;
    (out.len() as u64 <= MAX_TILE_BYTES).then_some(out)
}

/// zlib -> `gs26-bldg-v1`, checked for its magic and bounded.
pub(crate) fn decode_blob(blob: &[u8]) -> Option<Vec<u8>> {
    let out = decode_zlib(blob)?;
    (out.len() >= 5 && &out[..4] == b"GSB1").then_some(out)
}

/// `buildings` block of `GET /api/terrain/status`.
pub(crate) async fn status(store: &BuildingStore) -> Value {
    let totals = store.totals().await;
    json!({
        "available": totals.is_some_and(|(tiles, _, _)| tiles > 0),
        "tiles": totals.map(|t| t.0).unwrap_or(0),
        "buildings": totals.map(|t| t.1).unwrap_or(0),
        "appearance_tiles": totals.map(|t| t.2).unwrap_or(0),
        "tile_zoom": TILE_ZOOM,
        "source": SOURCE_NAME,
        "source_url": SOURCE_URL,
        "attribution": ATTRIBUTION,
        "license": LICENSE,
    })
}

#[derive(Debug, Deserialize)]
pub(crate) struct AreaQuery {
    pub lat: f64,
    pub lon: f64,
    pub radius_m: Option<f64>,
    pub max_buildings: Option<u32>,
    /// `gs26-bldg-v2` asks for appearance (anything else: v1).
    pub encoding: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TileQuery {
    pub encoding: Option<String>,
}

pub(crate) fn unavailable(reason: &str) -> Value {
    json!({
        "available": false,
        "format": FORMAT,
        "version": 1,
        "reason": reason,
        "source": SOURCE_NAME,
        "attribution": ATTRIBUTION,
        "license": LICENSE,
    })
}

/// The tiles within `radius_m` of a point, nearest first, until
/// `max_buildings`; with `v2` each tile carries its appearance when stored.
pub(crate) async fn area(
    store: &BuildingStore,
    lat: f64,
    lon: f64,
    radius_m: f64,
    max_buildings: u32,
    v2: bool,
) -> Value {
    if !(lat.is_finite() && lon.is_finite() && lat.abs() <= 85.0 && lon.abs() <= 180.0) {
        return unavailable("invalid coordinates");
    }
    let radius_m = if radius_m.is_finite() {
        radius_m.clamp(MIN_RADIUS_M, MAX_RADIUS_M)
    } else {
        DEFAULT_RADIUS_M
    };
    let max_buildings = max_buildings.clamp(1, MAX_BUILDINGS);
    let (n_lat, _) = crate::terrain::local_to_gps(lat, lon, 0.0, radius_m);
    let (s_lat, _) = crate::terrain::local_to_gps(lat, lon, 0.0, -radius_m);
    let (_, w_lon) = crate::terrain::local_to_gps(lat, lon, -radius_m, 0.0);
    let (_, e_lon) = crate::terrain::local_to_gps(lat, lon, radius_m, 0.0);
    let (x0, y0) = crate::terrain::tile_xy(n_lat, w_lon, TILE_ZOOM);
    let (x1, y1) = crate::terrain::tile_xy(s_lat, e_lon, TILE_ZOOM);
    let Some(mut rows) = store
        .range(x0 as u32, x1 as u32, y0 as u32, y1 as u32, v2)
        .await
    else {
        return unavailable(
            "no buildings are cached on this station (python3 download_map.py downloads them for the high-detail regions)",
        );
    };
    let (cx, cy) = crate::terrain::tile_xy(lat, lon, TILE_ZOOM);
    let dist = |x: u32, y: u32| (f64::from(x) + 0.5 - cx).hypot(f64::from(y) + 0.5 - cy);
    rows.sort_by(|a, b| dist(a.0, a.1).total_cmp(&dist(b.0, b.1)));
    let (mut tiles, mut buildings, mut bytes, mut truncated) = (Vec::new(), 0u64, 0usize, false);
    let mut looks = 0u64;
    for (x, y, count, blob, look) in rows {
        // Corner tiles of the square outside the circle are skipped.
        if dist(x, y) - std::f64::consts::FRAC_1_SQRT_2
            > (cx - x0).max(x1 - cx).max(cy - y0).max(y1 - cy)
        {
            continue;
        }
        if buildings + u64::from(count) > u64::from(max_buildings) {
            truncated = true;
            break;
        }
        let Some(raw) = decode_blob(&blob) else {
            continue;
        };
        let raw = with_appearance(raw, &blob, look);
        if bytes + raw.len() > MAX_REPLY_BYTES {
            truncated = true;
            break;
        }
        bytes += raw.len();
        buildings += u64::from(count);
        looks += u64::from(&raw[..4] == b"GSB2");
        tiles.push(json!({"x": x, "y": y, "count": count, "data": base64::engine::general_purpose::STANDARD.encode(raw)}));
    }
    let mut reply = json!({
        "available": true,
        "format": FORMAT,
        "version": 1,
        "encoding": format!("{}-base64", if v2 { ENCODING_V2 } else { ENCODING }),
        "tile_zoom": TILE_ZOOM,
        "extent": EXTENT,
        "lat_deg": lat,
        "lon_deg": lon,
        "radius_m": radius_m,
        "buildings": buildings,
        "truncated": truncated,
        "tiles": tiles,
        "source": SOURCE_NAME,
        "attribution": ATTRIBUTION,
        "license": LICENSE,
    });
    if v2 {
        reply["appearance_tiles"] = json!(looks);
    }
    reply
}

async fn get_tile(
    Path((z, x, y_raw)): Path<(u32, u32, String)>,
    Query(query): Query<TileQuery>,
) -> Response {
    let Ok(y) = y_raw.trim_end_matches(".bin").parse::<u32>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if z != TILE_ZOOM || u64::from(x) >= 1u64 << z || u64::from(y) >= 1u64 << z {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match BuildingStore::selected()
        .tile(x, y, wants_v2(query.encoding.as_deref()))
        .await
    {
        Some((count, bytes)) => (
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                (header::CACHE_CONTROL, "public, max-age=86400".to_string()),
                (
                    header::HeaderName::from_static("x-building-count"),
                    count.to_string(),
                ),
                (
                    header::HeaderName::from_static("x-attribution"),
                    "Buildings: (c) OpenStreetMap contributors, ODbL".to_string(),
                ),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn get_area(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<AreaQuery>,
) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    let body = area(
        &BuildingStore::selected(),
        query.lat,
        query.lon,
        query.radius_m.unwrap_or(DEFAULT_RADIUS_M),
        query.max_buildings.unwrap_or(DEFAULT_MAX_BUILDINGS),
        wants_v2(query.encoding.as_deref()),
    )
    .await;
    (
        [(header::CACHE_CONTROL, "private, max-age=300")],
        Json(body),
    )
        .into_response()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    pub(crate) struct TempBundle {
        pub root: PathBuf,
        pub store: BuildingStore,
    }
    impl Drop for TempBundle {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn varint(out: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    /// A `gs26-bldg-v1` tile of `n` 40 x 40-unit squares (synthetic).
    pub(crate) fn synthetic_tile(n: u32, height_dm: u64) -> Vec<u8> {
        let mut out = b"GSB1".to_vec();
        varint(&mut out, u64::from(n));
        for i in 0..n {
            varint(&mut out, height_dm);
            varint(&mut out, 0);
            varint(&mut out, 4);
            let (x, y) = (100 + i64::from(i % 50) * 80, 100 + i64::from(i / 50) * 80);
            let zig = |v: i64| ((v << 1) ^ (v >> 63)) as u64;
            for (dx, dy) in [(x, y), (40, 0), (0, 40), (-40, 0)] {
                varint(&mut out, zig(dx));
                varint(&mut out, zig(dy));
            }
        }
        out
    }

    /// Synthetic `gs26-bldg-look-v1` records for `n` buildings: a brick
    /// house, a tinted glass office, an untagged building, repeating.
    pub(crate) fn synthetic_looks(n: u32) -> Vec<u8> {
        let mut out = b"GSA1".to_vec();
        varint(&mut out, u64::from(n));
        for i in 0..n {
            match i % 3 {
                0 => out.extend([0b0000_1011, 1, 2, 1]),
                1 => out.extend([0b0110_1001, 3, 3, 1, 0x8a, 0xa4, 0xb8]),
                _ => out.push(0),
            }
        }
        out
    }

    pub(crate) async fn temp_bundle(name: &str, tiles: &[((u32, u32), u32)]) -> TempBundle {
        temp_bundle_with(name, tiles, false).await
    }

    /// With `looks`, the bundle has the appearance table and a row per tile
    /// (as a newer download writes it); without, an older bundle's schema.
    pub(crate) async fn temp_bundle_with(
        name: &str,
        tiles: &[((u32, u32), u32)],
        looks: bool,
    ) -> TempBundle {
        let root = std::env::temp_dir().join(format!(
            "gs-buildings-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let sqlite = root.join("buildings.sqlite3");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&sqlite)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::query("CREATE TABLE building_tiles (z INTEGER, x INTEGER, y INTEGER, count INTEGER, data BLOB, PRIMARY KEY (z, x, y))").execute(&pool).await.unwrap();
        if looks {
            sqlx::query("CREATE TABLE building_appearance (z INTEGER, x INTEGER, y INTEGER, tile_crc INTEGER, data BLOB, PRIMARY KEY (z, x, y))").execute(&pool).await.unwrap();
        }
        let zlib = |raw: &[u8]| {
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            z.write_all(raw).unwrap();
            z.finish().unwrap()
        };
        for &((x, y), n) in tiles {
            let blob = zlib(&synthetic_tile(n, 120));
            if looks {
                let mut crc = flate2::Crc::new();
                crc.update(&blob);
                sqlx::query("INSERT INTO building_appearance VALUES (15, ?, ?, ?, ?)")
                    .bind(i64::from(x))
                    .bind(i64::from(y))
                    .bind(i64::from(crc.sum()))
                    .bind(zlib(&synthetic_looks(n)))
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            sqlx::query("INSERT INTO building_tiles VALUES (15, ?, ?, ?, ?)")
                .bind(i64::from(x))
                .bind(i64::from(y))
                .bind(i64::from(n))
                .bind(blob)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;
        TempBundle {
            root,
            store: BuildingStore { sqlite },
        }
    }

    pub(crate) fn site_tile(lat: f64, lon: f64) -> (u32, u32) {
        let (x, y) = crate::terrain::tile_xy(lat, lon, TILE_ZOOM);
        (x as u32, y as u32)
    }

    #[tokio::test]
    async fn area_returns_nearest_tiles_first_with_attribution() {
        let (x, y) = site_tile(42.7004, -77.1941);
        let temp = temp_bundle("area", &[((x, y), 3), ((x + 1, y), 2), ((x + 30, y), 5)]).await;
        let reply = area(&temp.store, 42.7004, -77.1941, 2_000.0, 1_000, false).await;
        assert_eq!(reply["available"], true);
        assert_eq!(reply["format"], FORMAT);
        assert_eq!(reply["encoding"], "gs26-bldg-v1-base64");
        assert!(
            reply["attribution"]
                .as_str()
                .unwrap()
                .contains("OpenStreetMap contributors")
        );
        let tiles = reply["tiles"].as_array().unwrap();
        // The tile 30 columns (~27 km) away is outside the 2 km radius.
        assert_eq!(tiles.len(), 2);
        assert_eq!(
            (tiles[0]["x"].as_u64(), tiles[0]["count"].as_u64()),
            (Some(u64::from(x)), Some(3))
        );
        assert_eq!(reply["buildings"], 5);
        let raw = base64::engine::general_purpose::STANDARD
            .decode(tiles[0]["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(&raw[..4], b"GSB1");
        // A building cap truncates (nearest kept).
        let capped = area(&temp.store, 42.7004, -77.1941, 2_000.0, 4, false).await;
        assert_eq!(
            (capped["buildings"].as_u64(), capped["truncated"].as_bool()),
            (Some(3), Some(true))
        );
        assert_eq!(status(&temp.store).await["buildings"], 10);
        assert_eq!(temp.store.tile(x, y, false).await.map(|t| t.0), Some(3));
        assert!(temp.store.tile(x + 2, y, false).await.is_none());
    }

    #[tokio::test]
    async fn no_bundle_answers_cleanly() {
        let missing = BuildingStore {
            sqlite: PathBuf::from("/nonexistent/buildings.sqlite3"),
        };
        let reply = area(&missing, 42.7, -77.19, 3_000.0, 100, true).await;
        assert_eq!(reply["available"], false);
        assert!(
            reply["reason"]
                .as_str()
                .unwrap()
                .contains("download_map.py")
        );
        assert_eq!(
            area(&missing, f64::NAN, 0.0, 1.0, 1, false).await["available"],
            false
        );
        let s = status(&missing).await;
        assert_eq!(
            (s["available"].as_bool(), s["tiles"].as_u64()),
            (Some(false), Some(0))
        );
        assert!(missing.tile(1, 1, true).await.is_none());
        assert!(decode_blob(b"not zlib").is_none());
    }

    fn tile_bytes(reply: &Value, i: usize) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(reply["tiles"][i]["data"].as_str().unwrap())
            .unwrap()
    }

    #[tokio::test]
    async fn v2_appends_appearance_only_when_asked_and_stored() {
        let (x, y) = site_tile(42.7004, -77.1941);
        let temp = temp_bundle_with("v2", &[((x, y), 3), ((x + 1, y), 2)], true).await;
        // v1 clients get exactly the v1 tiles.
        let v1 = area(&temp.store, 42.7004, -77.1941, 2_000.0, 1_000, false).await;
        assert_eq!(v1["encoding"], "gs26-bldg-v1-base64");
        assert!(v1.get("appearance_tiles").is_none());
        assert_eq!(tile_bytes(&v1, 0), synthetic_tile(3, 120));
        // v2: the same geometry followed by one record per building.
        let v2 = area(&temp.store, 42.7004, -77.1941, 2_000.0, 1_000, true).await;
        assert_eq!(v2["encoding"], "gs26-bldg-v2-base64");
        assert_eq!(v2["appearance_tiles"], 2);
        let raw = tile_bytes(&v2, 0);
        let plain = synthetic_tile(3, 120);
        assert_eq!(&raw[..4], b"GSB2");
        assert_eq!(&raw[4..plain.len()], &plain[4..]);
        assert_eq!(&raw[plain.len()..], &synthetic_looks(3)[5..]);
        let (count, single) = temp.store.tile(x, y, true).await.unwrap();
        assert_eq!((count, single), (3, raw));
        assert_eq!(&temp.store.tile(x, y, false).await.unwrap().1[..4], b"GSB1");
        assert_eq!(status(&temp.store).await["appearance_tiles"], 2);
        assert!(
            wants_v2(Some("gs26-bldg-v2")) && wants_v2(Some("gs26-bldg-v1,gs26-bldg-v2-base64"))
        );
        assert!(!wants_v2(Some("gs26-bldg-v1")) && !wants_v2(None));
    }

    #[tokio::test]
    async fn bundles_without_appearance_serve_v1_tiles_to_v2_clients() {
        let (x, y) = site_tile(42.7004, -77.1941);
        let old = temp_bundle("v2-old", &[((x, y), 3)]).await;
        let reply = area(&old.store, 42.7004, -77.1941, 2_000.0, 1_000, true).await;
        assert_eq!(reply["encoding"], "gs26-bldg-v2-base64");
        assert_eq!(reply["appearance_tiles"], 0);
        assert_eq!(tile_bytes(&reply, 0), synthetic_tile(3, 120));
        assert_eq!(status(&old.store).await["appearance_tiles"], 0);
        // A row written for another tile (its CRC differs) or with the wrong count is ignored.
        let tile = synthetic_tile(3, 120);
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&tile).unwrap();
        let blob = z.finish().unwrap();
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&synthetic_looks(3)).unwrap();
        let looks = z.finish().unwrap();
        let mut crc = flate2::Crc::new();
        crc.update(&blob);
        let good = i64::from(crc.sum());
        assert_eq!(
            &with_appearance(tile.clone(), &blob, Some((good, looks.clone())))[..4],
            b"GSB2"
        );
        assert_eq!(
            with_appearance(tile.clone(), &blob, Some((good + 1, looks))),
            tile
        );
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&synthetic_looks(2)).unwrap();
        assert_eq!(
            with_appearance(tile.clone(), &blob, Some((good, z.finish().unwrap()))),
            tile
        );
        assert_eq!(
            with_appearance(tile.clone(), &blob, Some((good, b"junk".to_vec()))),
            tile
        );
    }
}
