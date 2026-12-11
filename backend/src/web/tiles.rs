//! Map tile serving from the tile bundle, with ancestor-zoom fallback.

use super::*;

#[derive(Clone, Copy)]
pub(super) enum TileDbMode {
    LegacyInline,
    Deduped,
}
/// Serves a map tile or a synthesized ancestor fallback when the exact tile is missing.
pub(super) async fn get_tile_jpg(
    Path((z, x, y_raw)): Path<(u32, u32, String)>,
) -> impl IntoResponse {
    let y_trimmed = y_raw.trim_end_matches(".jpg");
    let y: u32 = match y_trimmed.parse() {
        Ok(v) => v,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };

    if let Some(tile) = read_tile_with_fallback(z, x, y).await {
        let source_value = match tile.source {
            TileResponseSource::Exact => "exact".to_string(),
            TileResponseSource::Fallback { ancestor_z } => format!("fallback:{ancestor_z}"),
        };
        return (
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (
                    header::HeaderName::from_static("x-gs26-tile-source"),
                    source_value.as_str(),
                ),
            ],
            tile.bytes,
        )
            .into_response();
    }

    StatusCode::NO_CONTENT.into_response()
}
/// Builds the legacy on-disk tile path for a map tile.
pub(super) fn tile_path(z: u32, x: u32, y: u32) -> PathBuf {
    crate::map::map_region_base_dir(&selected_map_region()).join(format!("tiles/{z}/{x}/{y}.jpg"))
}
/// Cache successful opens only: downloading map data after startup must work
/// without restarting the service or permanently caching an absent database.
pub(super) async fn tile_db_pool() -> Option<sqlx::SqlitePool> {
    open_tile_bundle(&TILE_DB_POOL, &tile_bundle_path(&selected_map_region())).await
}
pub(super) async fn open_tile_bundle(
    cell: &OnceCell<sqlx::SqlitePool>,
    path: &std::path::Path,
) -> Option<sqlx::SqlitePool> {
    if let Some(pool) = cell.get() {
        return Some(pool.clone());
    }
    if !tokio::fs::try_exists(path).await.unwrap_or(false) {
        return None;
    }
    cell.get_or_try_init(|| async {
        let result = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(path)
                    .read_only(true),
            )
            .await;
        if let Err(error) = &result {
            log::warn!("failed to open tile bundle {}: {error}", path.display());
        }
        result
    })
    .await
    .ok()
    .cloned()
}
/// An empty or partially initialized download must not freeze the schema mode.
pub(super) async fn tile_db_mode(
    pool: &sqlx::SqlitePool,
    cell: &OnceCell<TileDbMode>,
) -> Option<TileDbMode> {
    cell.get_or_try_init(|| async {
        let rows = sqlx::query("PRAGMA table_info(tiles)")
            .fetch_all(pool)
            .await
            .map_err(|_| ())?;
        let has = |name: &str| {
            rows.iter().any(|row| {
                row.try_get::<String, _>("name")
                    .is_ok_and(|column| column == name)
            })
        };
        if has("blob_id") {
            Ok(TileDbMode::Deduped)
        } else if has("image") {
            Ok(TileDbMode::LegacyInline)
        } else {
            Err(())
        }
    })
    .await
    .ok()
    .copied()
}
/// Loads the exact tile from the bundle first and falls back to the legacy filesystem layout.
pub(super) async fn read_exact_tile(z: u32, x: u32, y: u32) -> Option<Vec<u8>> {
    if let Some(pool) = tile_db_pool().await
        && let Some(mode) = tile_db_mode(&pool, &TILE_DB_MODE).await
    {
        match mode {
            TileDbMode::LegacyInline => {
                match sqlx::query_scalar::<_, Vec<u8>>(
                    "SELECT image FROM tiles WHERE z = ? AND x = ? AND y = ? LIMIT 1",
                )
                .bind(i64::from(z))
                .bind(i64::from(x))
                .bind(i64::from(y))
                .fetch_optional(&pool)
                .await
                {
                    Ok(Some(bytes)) => return Some(bytes),
                    Ok(None) => {}
                    Err(e) => eprintln!("WARNING: failed reading tile from bundle: {e}"),
                }
            }
            TileDbMode::Deduped => {
                match sqlx::query_scalar::<_, Vec<u8>>(
                    "SELECT b.image
                     FROM tiles t
                     JOIN tile_blobs b ON b.id = t.blob_id
                     WHERE t.z = ? AND t.x = ? AND t.y = ?
                     LIMIT 1",
                )
                .bind(i64::from(z))
                .bind(i64::from(x))
                .bind(i64::from(y))
                .fetch_optional(&pool)
                .await
                {
                    Ok(Some(bytes)) => return Some(bytes),
                    Ok(None) => {}
                    Err(e) => eprintln!("WARNING: failed reading deduped tile from bundle: {e}"),
                }
            }
        }
    }

    let exact_path = tile_path(z, x, y);
    match tokio::fs::read(&exact_path).await {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() != ErrorKind::NotFound => {
            eprintln!("WARNING: failed reading tile {}: {e}", exact_path.display());
            None
        }
        Err(_) => None,
    }
}
#[derive(Clone, Debug)]
pub(super) enum TileResponseSource {
    Exact,
    Fallback { ancestor_z: u32 },
}
#[derive(Clone, Debug)]
pub(super) struct TileResponse {
    pub(super) bytes: Vec<u8>,
    pub(super) source: TileResponseSource,
}
/// Walks up the tile pyramid until it can synthesize a usable child tile.
pub(super) async fn read_tile_with_fallback(z: u32, x: u32, y: u32) -> Option<TileResponse> {
    if let Some(bytes) = read_exact_tile(z, x, y).await {
        return Some(TileResponse {
            bytes,
            source: TileResponseSource::Exact,
        });
    }

    let mut az = z;
    let mut ax = x;
    let mut ay = y;
    while az > 0 {
        az -= 1;
        ax /= 2;
        ay /= 2;
        let Some(parent_bytes) = read_exact_tile(az, ax, ay).await else {
            continue;
        };
        match synthesize_zoom_tile_from_ancestor(&parent_bytes, az, ax, ay, z, x, y) {
            Ok(bytes) => {
                return Some(TileResponse {
                    bytes,
                    source: TileResponseSource::Fallback { ancestor_z: az },
                });
            }
            Err(err) => {
                eprintln!(
                    "WARNING: failed synthesizing fallback tile z={z} x={x} y={y} from ancestor z={az} x={ax} y={ay}: {err}"
                );
            }
        }
    }
    None
}
/// Crops and rescales an ancestor tile to approximate a missing descendant tile.
pub(super) fn synthesize_zoom_tile_from_ancestor(
    ancestor_jpg: &[u8],
    ancestor_z: u32,
    ancestor_x: u32,
    ancestor_y: u32,
    target_z: u32,
    target_x: u32,
    target_y: u32,
) -> Result<Vec<u8>, String> {
    if target_z < ancestor_z {
        return Err("target zoom is lower than ancestor zoom".to_string());
    }
    let depth = target_z - ancestor_z;
    if depth == 0 {
        return Ok(ancestor_jpg.to_vec());
    }

    let rel_x = target_x.saturating_sub(ancestor_x << depth);
    let rel_y = target_y.saturating_sub(ancestor_y << depth);

    let mut img = image::load_from_memory(ancestor_jpg).map_err(|e| e.to_string())?;
    for bit in (0..depth).rev() {
        let qx = (rel_x >> bit) & 1;
        let qy = (rel_y >> bit) & 1;
        let (w, h) = img.dimensions();
        if w < 2 || h < 2 {
            break;
        }
        let cw = w / 2;
        let ch = h / 2;
        let ox = if qx == 1 { cw } else { 0 };
        let oy = if qy == 1 { ch } else { 0 };

        let cropped = img.crop_imm(ox, oy, cw.max(1), ch.max(1)).to_rgb8();
        let resized = image::imageops::resize(&cropped, 256, 256, FilterType::CatmullRom);
        img = DynamicImage::ImageRgb8(resized);
    }

    let mut out = Vec::new();
    let rgb = img.to_rgb8();
    let mut enc = JpegEncoder::new_with_quality(&mut out, 85);
    enc.encode(
        &rgb,
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .map_err(|e| e.to_string())?;
    Ok(out)
}
