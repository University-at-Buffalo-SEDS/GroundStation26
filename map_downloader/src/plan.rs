//! What a run will fetch, counted before it starts: every planned tile per
//! zoom, minus the tiles already saved in the bundle. The progress display's
//! totals and `--plan` (the wrapper's overall view across phases) come from here.
use crate::layer::{self, Layer};
use crate::profile::{Bounds, Profile};
use anyhow::Result;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Distinct tile coordinates the boxes cover at zoom `z`.
pub(crate) fn coords_for(bounds: &[Bounds], z: u32) -> HashSet<(u32, u32)> {
    let mut coords = HashSet::new();
    for &b in bounds {
        let (x0, x1, y0, y1) = crate::tile_range_for_bounds(b, z);
        for x in x0..=x1 {
            for y in y0..=y1 {
                coords.insert((x, y));
            }
        }
    }
    coords
}

/// A rectangle of tiles at one zoom: x0, x1, y0, y1 (inclusive).
pub(crate) type TileRange = (u32, u32, u32, u32);

/// Every tile at a zoom.
#[cfg(test)]
pub(crate) const ALL: TileRange = (0, u32::MAX, 0, u32::MAX);

/// The tile rectangles a layer plans at zoom `z` (one per coverage box).
pub(crate) fn ranges(layer: Layer, profile: Profile, z: u32) -> Vec<TileRange> {
    layer::bounds_for(layer, profile, z).iter().map(|&b| crate::tile_range_for_bounds(b, z)).collect()
}

/// One zoom level of a tile phase.
pub(crate) struct LevelPlan {
    pub z: u32,
    pub planned: u64,
    /// Planned tiles with no saved row (saved rows are checked properly by
    /// pending_coords when the level starts).
    pub pending: u64,
}

impl LevelPlan {
    pub(crate) fn progress_level(&self) -> crate::progress::Level {
        crate::progress::Level { label: format!("z{}", self.z), planned: self.planned, pending: self.pending }
    }
}

/// Saved tile keys inside the planned rectangles: primary-key range reads
/// only, no image is touched, so this is fast on any bundle size.
pub(crate) async fn saved_keys(pool: &SqlitePool, z: u32, ranges: &[TileRange]) -> Result<HashSet<(u32, u32)>> {
    let mut keys = HashSet::new();
    for &(x0, x1, y0, y1) in ranges {
        let rows: Vec<(i64, i64)> = sqlx::query_as("SELECT x, y FROM tiles WHERE z = ? AND x BETWEEN ? AND ? AND y BETWEEN ? AND ?")
            .bind(i64::from(z))
            .bind(i64::from(x0))
            .bind(i64::from(x1))
            .bind(i64::from(y0))
            .bind(i64::from(y1))
            .fetch_all(pool)
            .await?;
        keys.extend(rows.into_iter().filter_map(|(x, y)| Some((u32::try_from(x).ok()?, u32::try_from(y).ok()?))));
    }
    Ok(keys)
}

/// Every zoom of a tile phase with planned and not-yet-saved counts, from
/// keys alone (fast: the totals for the progress display and `--plan`).
pub(crate) async fn tile_levels(
    layer: Layer,
    profile: Profile,
    max_zoom: u32,
    pool: Option<&SqlitePool>,
) -> Result<Vec<LevelPlan>> {
    let mut levels = Vec::new();
    for z in crate::MIN_ZOOM..=max_zoom {
        let planned = coords_for(layer::bounds_for(layer, profile, z), z);
        let saved = match pool {
            Some(pool) => saved_keys(pool, z, &ranges(layer, profile, z)).await?.intersection(&planned).count() as u64,
            None => 0,
        };
        levels.push(LevelPlan { z, planned: planned.len() as u64, pending: planned.len() as u64 - saved });
    }
    Ok(levels)
}

/// The tiles a level must fetch: planned minus saved tiles whose image header
/// and trailer check out (as on resume), sorted. Run when the level starts.
pub(crate) async fn pending_coords(layer: Layer, profile: Profile, z: u32, pool: Option<&SqlitePool>) -> Result<Vec<(u32, u32)>> {
    let mut pending = coords_for(layer::bounds_for(layer, profile, z), z);
    if let Some(pool) = pool {
        crate::remove_saved_coords(pool, z, &ranges(layer, profile, z), &mut pending).await?;
    }
    let mut pending: Vec<(u32, u32)> = pending.into_iter().collect();
    pending.sort_unstable();
    Ok(pending)
}

fn layer_bundle(layer: Layer, data_dir: &Path) -> PathBuf {
    match std::env::var(layer::bundle_path_env_for(layer)) {
        Ok(raw) if !raw.trim().is_empty() => PathBuf::from(raw),
        _ => data_dir.join(layer::bundle_file_for(layer)),
    }
}

/// A read-only view of an existing bundle (never creates one).
async fn open_existing(path: &Path) -> Option<SqlitePool> {
    if !path.is_file() {
        return None;
    }
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(path).read_only(true))
        .await
        .ok()
}

async fn tile_phase(layer: Layer, profile: Profile, max_zoom: u32, data_dir: &Path) -> Result<(u64, u64)> {
    let path = layer_bundle(layer, data_dir);
    let pool = open_existing(&path).await;
    // A bundle without the tiles table yet counts as empty.
    let usable = match &pool {
        Some(pool) => sqlx::query("SELECT 1 FROM tiles LIMIT 1").fetch_optional(pool).await.is_ok(),
        None => false,
    };
    let started = std::time::Instant::now();
    eprintln!("Planning {} z0-{max_zoom}: counting saved tiles in {} ...", layer::phase_name(layer), if usable { path.display().to_string() } else { "(no bundle yet)".to_owned() });
    let levels = tile_levels(layer, profile, max_zoom, pool.as_ref().filter(|_| usable)).await?;
    if let Some(pool) = pool {
        pool.close().await;
    }
    let planned: u64 = levels.iter().map(|l| l.planned).sum();
    let pending: u64 = levels.iter().map(|l| l.pending).sum();
    eprintln!(
        "  {}: {} planned, {} saved, {} to fetch ({:.1} s)",
        layer::phase_name(layer),
        crate::progress::count_text(planned),
        crate::progress::count_text(planned - pending),
        crate::progress::count_text(pending),
        started.elapsed().as_secs_f64()
    );
    Ok((planned, pending))
}

async fn buildings_phase(profile: Profile, data_dir: &Path) -> Result<(u64, u64)> {
    let regions = crate::buildings::regions(profile);
    let planned = crate::buildings::chunks(regions);
    let pool = open_existing(&crate::buildings::bundle_path(data_dir)).await;
    let done = match &pool {
        Some(pool) => crate::buildings::done_chunks(pool).await.unwrap_or_default(),
        None => HashSet::new(),
    };
    if let Some(pool) = pool {
        pool.close().await;
    }
    let pending = planned.iter().filter(|c| !crate::buildings::chunk_done(&done, **c)).count();
    eprintln!("  buildings: {} chunk(s) planned, {} to fetch", planned.len(), pending);
    Ok((planned.len() as u64, pending as u64))
}

/// `--plan`: one `MAP_PLAN_JSON {...}` line with every phase's planned and
/// pending units, without network access or writes.
pub(crate) async fn print(profile: Profile, imagery_max_zoom: u32, terrain_max_zoom: u32, data_dir: &Path) -> Result<()> {
    let (ip, ii) = tile_phase(Layer::Imagery, profile, imagery_max_zoom, data_dir).await?;
    let (tp, ti) = tile_phase(Layer::Terrain, profile, terrain_max_zoom, data_dir).await?;
    let (bp, bi) = buildings_phase(profile, data_dir).await?;
    let doc = serde_json::json!({
        "imagery": {"unit": "tiles", "planned": ip, "pending": ii},
        "terrain": {"unit": "tiles", "planned": tp, "pending": ti},
        "buildings": {"unit": "chunks", "planned": bp, "pending": bi},
    });
    println!("MAP_PLAN_JSON {doc}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn levels_count_every_planned_tile_and_take_out_saved_ones() {
        let root = std::env::temp_dir().join(format!("gs-plan-{}", std::process::id()));
        let path = root.join("tiles.sqlite3");
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        let levels = tile_levels(Layer::Imagery, Profile::Rrls, 2, Some(&pool)).await.unwrap();
        assert_eq!(levels.len(), 3);
        assert_eq!(levels[0].planned, 1);
        assert_eq!(levels[0].pending, 1);
        assert_eq!(pending_coords(Layer::Imagery, Profile::Rrls, 0, Some(&pool)).await.unwrap(), vec![(0, 0)]);
        // A saved valid tile drops out of pending but stays planned.
        let jpeg = crate::raster::image();
        crate::upsert_tile_to_bundle(&pool, 0, 0, 0, &jpeg).await.unwrap();
        let levels = tile_levels(Layer::Imagery, Profile::Rrls, 2, Some(&pool)).await.unwrap();
        assert_eq!((levels[0].planned, levels[0].pending), (1, 0));
        assert!(pending_coords(Layer::Imagery, Profile::Rrls, 0, Some(&pool)).await.unwrap().is_empty());
        // A saved row with a broken image counts as saved for the quick totals
        // but is fetched again when its level starts.
        crate::upsert_tile_to_bundle(&pool, 1, 0, 0, b"<html>error page</html>").await.unwrap();
        let quick = tile_levels(Layer::Imagery, Profile::Rrls, 1, Some(&pool)).await.unwrap();
        assert_eq!(quick[1].pending, quick[1].planned - 1);
        assert!(pending_coords(Layer::Imagery, Profile::Rrls, 1, Some(&pool)).await.unwrap().contains(&(0, 0)));
        // Saved tiles outside the plan are not counted.
        crate::upsert_tile_to_bundle(&pool, 2, 3, 3, &jpeg).await.unwrap();
        let levels = tile_levels(Layer::Imagery, Profile::Rrls, 2, Some(&pool)).await.unwrap();
        assert!(!coords_for(Profile::Rrls.bounds(2), 2).contains(&(3, 3)));
        assert_eq!(levels[2].pending, levels[2].planned);
        assert_eq!(levels[0].progress_level().label, "z0");
        let total: u64 = levels.iter().map(|l| l.planned).sum();
        assert_eq!(total, levels.iter().map(|l| coords_for(Profile::Rrls.bounds(l.z), l.z).len() as u64).sum::<u64>());
        pool.close().await;
        let (planned, pending) = tile_phase(Layer::Imagery, Profile::Rrls, 2, &root).await.unwrap();
        assert_eq!((planned, pending), (total, total - 2));
        // No bundle yet: everything is pending, nothing is created.
        let empty = root.join("absent");
        assert_eq!(tile_phase(Layer::Terrain, Profile::Rrls, 1, &empty).await.unwrap().1, 1 + coords_for(Profile::Rrls.bounds(1), 1).len() as u64);
        assert!(!empty.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
