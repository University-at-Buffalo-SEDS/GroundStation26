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

    /// One decoded tile; None when absent, malformed or there is no bundle.
    pub(crate) async fn tile(&self, x: u32, y: u32) -> Option<(u32, Vec<u8>)> {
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
        Some((u32::try_from(count).ok()?, decode_blob(&blob)?))
    }

    /// Tiles inside an inclusive tile range: (x, y, count, compressed blob).
    async fn range(
        &self,
        x0: u32,
        x1: u32,
        y0: u32,
        y1: u32,
    ) -> Option<Vec<(u32, u32, u32, Vec<u8>)>> {
        let pool = self.pool().await?;
        let rows: Vec<(i64, i64, i64, Vec<u8>)> =
            sqlx::query_as("SELECT x, y, count, data FROM building_tiles WHERE z = ? AND x BETWEEN ? AND ? AND y BETWEEN ? AND ?")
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
                .filter_map(|(x, y, c, d)| {
                    Some((
                        u32::try_from(x).ok()?,
                        u32::try_from(y).ok()?,
                        u32::try_from(c).ok()?,
                        d,
                    ))
                })
                .collect(),
        )
    }

    /// (tiles, buildings) stored, or None with no bundle.
    pub(crate) async fn totals(&self) -> Option<(u64, u64)> {
        let pool = self.pool().await?;
        let (tiles, buildings): (i64, Option<i64>) =
            sqlx::query_as("SELECT COUNT(*), SUM(count) FROM building_tiles")
                .fetch_one(&pool)
                .await
                .ok()?;
        Some((tiles.max(0) as u64, buildings.unwrap_or(0).max(0) as u64))
    }
}

/// zlib -> `gs26-bldg-v1`, checked for its magic and bounded.
pub(crate) fn decode_blob(blob: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(blob)
        .take(MAX_TILE_BYTES + 1)
        .read_to_end(&mut out)
        .ok()?;
    (out.len() as u64 <= MAX_TILE_BYTES && out.len() >= 5 && &out[..4] == b"GSB1").then_some(out)
}

/// `buildings` block of `GET /api/terrain/status`.
pub(crate) async fn status(store: &BuildingStore) -> Value {
    let totals = store.totals().await;
    json!({
        "available": totals.is_some_and(|(tiles, _)| tiles > 0),
        "tiles": totals.map(|t| t.0).unwrap_or(0),
        "buildings": totals.map(|t| t.1).unwrap_or(0),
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

/// The tiles within `radius_m` of a point, nearest first, until `max_buildings`.
pub(crate) async fn area(
    store: &BuildingStore,
    lat: f64,
    lon: f64,
    radius_m: f64,
    max_buildings: u32,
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
        .range(x0 as u32, x1 as u32, y0 as u32, y1 as u32)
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
    for (x, y, count, blob) in rows {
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
        if bytes + raw.len() > MAX_REPLY_BYTES {
            truncated = true;
            break;
        }
        bytes += raw.len();
        buildings += u64::from(count);
        tiles.push(json!({"x": x, "y": y, "count": count, "data": base64::engine::general_purpose::STANDARD.encode(raw)}));
    }
    json!({
        "available": true,
        "format": FORMAT,
        "version": 1,
        "encoding": format!("{ENCODING}-base64"),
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
    })
}

async fn get_tile(Path((z, x, y_raw)): Path<(u32, u32, String)>) -> Response {
    let Ok(y) = y_raw.trim_end_matches(".bin").parse::<u32>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if z != TILE_ZOOM || u64::from(x) >= 1u64 << z || u64::from(y) >= 1u64 << z {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match BuildingStore::selected().tile(x, y).await {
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

    pub(crate) async fn temp_bundle(name: &str, tiles: &[((u32, u32), u32)]) -> TempBundle {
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
        for &((x, y), n) in tiles {
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            z.write_all(&synthetic_tile(n, 120)).unwrap();
            sqlx::query("INSERT INTO building_tiles VALUES (15, ?, ?, ?, ?)")
                .bind(i64::from(x))
                .bind(i64::from(y))
                .bind(i64::from(n))
                .bind(z.finish().unwrap())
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
        let reply = area(&temp.store, 42.7004, -77.1941, 2_000.0, 1_000).await;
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
        let capped = area(&temp.store, 42.7004, -77.1941, 2_000.0, 4).await;
        assert_eq!(
            (capped["buildings"].as_u64(), capped["truncated"].as_bool()),
            (Some(3), Some(true))
        );
        assert_eq!(status(&temp.store).await["buildings"], 10);
        assert_eq!(temp.store.tile(x, y).await.map(|t| t.0), Some(3));
        assert!(temp.store.tile(x + 2, y).await.is_none());
    }

    #[tokio::test]
    async fn no_bundle_answers_cleanly() {
        let missing = BuildingStore {
            sqlite: PathBuf::from("/nonexistent/buildings.sqlite3"),
        };
        let reply = area(&missing, 42.7, -77.19, 3_000.0, 100).await;
        assert_eq!(reply["available"], false);
        assert!(
            reply["reason"]
                .as_str()
                .unwrap()
                .contains("download_map.py")
        );
        assert_eq!(
            area(&missing, f64::NAN, 0.0, 1.0, 1).await["available"],
            false
        );
        let s = status(&missing).await;
        assert_eq!(
            (s["available"].as_bool(), s["tiles"].as_u64()),
            (Some(false), Some(0))
        );
        assert!(missing.tile(1, 1).await.is_none());
        assert!(decode_blob(b"not zlib").is_none());
    }
}
