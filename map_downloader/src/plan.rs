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

/// A layer's planned tiles per zoom, for crate::scan.
pub(crate) fn job(
    layer: Layer,
    profile: Profile,
    max_zoom: u32,
    bundle: Option<PathBuf>,
) -> crate::scan::Job {
    crate::scan::Job {
        name: layer::phase_name(layer),
        levels: (crate::MIN_ZOOM..=max_zoom)
            .map(|z| (z, coords_for(layer::bounds_for(layer, profile, z), z)))
            .collect(),
        bundle,
        cutoff: 0,
    }
}

/// A scanned level for the progress display.
pub(crate) fn progress_level(level: &crate::scan::Level) -> crate::progress::Level {
    crate::progress::Level {
        label: format!("z{}", level.z),
        planned: level.planned,
        pending: level.pending.len() as u64,
    }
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

fn totals(levels: &[crate::scan::Level]) -> (u64, u64) {
    (
        levels.iter().map(|l| l.planned).sum(),
        levels.iter().map(|l| l.pending.len() as u64).sum(),
    )
}

async fn buildings_phase(profile: Profile, data_dir: &Path) -> Result<(u64, u64)> {
    let regions = crate::buildings::regions(profile);
    let planned = crate::buildings::chunks(regions);
    let pool = open_existing(&crate::buildings::bundle_path(data_dir)).await;
    let done = match &pool {
        Some(pool) => crate::buildings::fresh_chunks(
            pool,
            regions,
            crate::upgrade::configured_refresh_cutoff()?,
        )
        .await
        .unwrap_or_default(),
        None => HashSet::new(),
    };
    if let Some(pool) = pool {
        pool.close().await;
    }
    let pending = planned
        .iter()
        .filter(|c| !crate::buildings::chunk_done(&done, **c))
        .count();
    eprintln!(
        "  buildings: {}",
        crate::scan::layer_text((planned.len() - pending) as u64, planned.len() as u64)
            .replace("needed", "chunks needed")
    );
    Ok((planned.len() as u64, pending as u64))
}

/// `--plan`: scans the imagery and terrain bundles' tile keys in parallel
/// (live on stderr; never images, never writes, no network) and prints one
/// `MAP_PLAN_JSON {...}` line on stdout with every phase's planned and
/// pending units.
pub(crate) async fn print(
    profile: Profile,
    imagery_max_zoom: u32,
    terrain_max_zoom: u32,
    data_dir: &Path,
) -> Result<()> {
    let refresh = crate::upgrade::configured_refresh_cutoff()?;
    let mut jobs = Vec::new();
    for (layer, max_zoom) in [
        (Layer::Imagery, imagery_max_zoom),
        (Layer::Terrain, terrain_max_zoom),
    ] {
        let path = layer_bundle(layer, data_dir);
        let mut j = job(layer, profile, max_zoom, Some(path.clone()));
        // Stale tiles (changed source, --refresh-older-than) count as needed.
        if let Some(pool) = open_existing(&path).await {
            j.cutoff = crate::upgrade::read_cutoff(&pool, layer::base_url_for(layer), refresh)
                .await
                .unwrap_or(refresh);
            pool.close().await;
        }
        jobs.push(j);
    }
    let scanned = crate::scan::scan(jobs, crate::scan::Depth::Keys).await?;
    let (ip, ii) = totals(&scanned[0]);
    let (tp, ti) = totals(&scanned[1]);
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
    async fn jobs_cover_every_planned_tile_and_scans_take_out_saved_ones() {
        let root = std::env::temp_dir().join(format!("gs-plan-{}", std::process::id()));
        let path = root.join("tiles.sqlite3");
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        crate::upsert_tile_to_bundle(&pool, 0, 0, 0, &crate::raster::image())
            .await
            .unwrap();
        // A saved tile outside the plan is not counted.
        crate::upsert_tile_to_bundle(&pool, 2, 3, 3, &crate::raster::image())
            .await
            .unwrap();
        pool.close().await;
        let j = job(Layer::Imagery, Profile::Rrls, 2, Some(path.clone()));
        assert_eq!(j.levels.len(), 3);
        assert!(!j.levels[2].1.contains(&(3, 3)));
        let total: u64 = j.levels.iter().map(|(_, p)| p.len() as u64).sum();
        let scanned = crate::scan::scan(vec![j], crate::scan::Depth::Keys)
            .await
            .unwrap();
        assert_eq!(totals(&scanned[0]), (total, total - 1));
        assert_eq!(progress_level(&scanned[0][0]).label, "z0");
        assert_eq!(progress_level(&scanned[0][0]).pending, 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn scans_count_stale_rows_as_needed() {
        let root = std::env::temp_dir().join(format!("gs-plan-stale-{}", std::process::id()));
        let path = root.join("tiles.sqlite3");
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        crate::upsert_tile_to_bundle(&pool, 0, 0, 0, &crate::raster::image())
            .await
            .unwrap();
        sqlx::query("UPDATE tiles SET fetched_at = 100")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        for (cutoff, pending) in [(0, 0), (100, 0), (200, 1)] {
            for depth in [crate::scan::Depth::Keys, crate::scan::Depth::Images] {
                let mut j = job(Layer::Imagery, Profile::Rrls, 0, Some(path.clone()));
                j.cutoff = cutoff;
                assert_eq!(
                    crate::scan::scan(vec![j], depth).await.unwrap()[0][0]
                        .pending
                        .len(),
                    pending,
                    "{cutoff} {depth:?}"
                );
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
