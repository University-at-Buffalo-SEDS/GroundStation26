//! Upgrading a bundle in place: after a run completes, tiles outside the
//! coverage plan are removed from that layer's database, unused images are
//! dropped and the space is given back, so one database per layer per region
//! holds the current coverage and nothing else.
//!
//! What is kept (`MAP_PRUNE`, set by `download_map.py`):
//! - `default` (the default): the profile's default coverage (UB, URRG and
//!   Midland, plus North America at the coarse zooms) at the default depth,
//!   together with whatever this run planned. A run limited to a subset of
//!   regions or zooms therefore never removes default coverage; tiles from
//!   older, larger plans (the Buffalo-Rochester corridor, the old West Texas
//!   box, Midland city at zoom 17, deeper zooms than the default) go.
//! - `selected` (`--prune`): only this run's plan, e.g. `--regions urrg --prune`
//!   keeps URRG (and the base coverage) and drops the other regions.
//! - `off` (`--keep-outside`): nothing is removed.
//!
//! Pruning runs only after every planned tile is in place (a run that failed
//! or was stopped prunes nothing), never deletes the database itself and never
//! touches a tile inside the kept coverage. Deletes run in small transactions
//! with the disk reserve checked (and, for RRLS, a WAL TRUNCATE checkpoint)
//! around each, so the station keeps reading throughout.
//!
//! Space: bundles created by this downloader use `auto_vacuum=INCREMENTAL`, so
//! the freed pages are released with bounded `PRAGMA incremental_vacuum`
//! steps. Older bundles keep the freed pages for later downloads to reuse;
//! `--compact` (`MAP_COMPACT=1`) rewrites such a bundle into a new
//! incremental-vacuum file and swaps it in, after checking the free space (and
//! the RRLS dataset cap) for the copy. It refuses while any other process
//! (the station) has the bundle open, because swapping a file under an open
//! reader would leave that reader on the old copy.
use crate::budget::DatasetBudget;
use crate::profile::Bounds;
use anyhow::{Context, Result, bail, ensure};
use sqlx::{Connection, SqlitePool};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// Rows deleted per transaction.
const DELETE_BATCH: usize = 2000;
/// Pages released per incremental-vacuum transaction (16 MiB at 8 KiB pages).
const VACUUM_STEP_PAGES: u64 = 2048;
/// Headroom over the reserve for one delete/vacuum transaction's WAL.
const STEP_HEADROOM: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    Default,
    Selected,
}

impl Mode {
    pub(crate) fn parse(value: Option<&str>) -> Result<Self> {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("default") => Ok(Self::Default),
            Some("selected") => Ok(Self::Selected),
            Some("off") | Some("keep") | Some("0") | Some("no") => Ok(Self::Off),
            Some(other) => bail!("MAP_PRUNE must be default, selected or off (got {other:?})"),
        }
    }
    pub(crate) fn configured() -> Result<Self> {
        Self::parse(std::env::var("MAP_PRUNE").ok().as_deref())
    }
}

pub(crate) fn compact_requested() -> bool {
    std::env::var("MAP_COMPACT")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Tiles per zoom a plan covers.
pub(crate) type Coverage = BTreeMap<u32, HashSet<(u32, u32)>>;

pub(crate) fn coverage(bounds: impl Fn(u32) -> &'static [Bounds], max_zoom: u32) -> Coverage {
    (crate::MIN_ZOOM..=max_zoom)
        .map(|z| (z, crate::plan::coords_for(bounds(z), z)))
        .collect()
}

pub(crate) fn union(mut a: Coverage, b: Coverage) -> Coverage {
    for (z, tiles) in b {
        a.entry(z).or_default().extend(tiles);
    }
    a
}

/// What a run keeps, or None when pruning is off.
pub(crate) fn keep(
    mode: Mode,
    configured: Coverage,
    default: impl FnOnce() -> Coverage,
) -> Option<Coverage> {
    match mode {
        Mode::Off => None,
        Mode::Selected => Some(configured),
        Mode::Default => Some(union(configured, default())),
    }
}

pub(crate) fn outside(keep: &Coverage, z: u32, x: u32, y: u32) -> bool {
    keep.get(&z).is_none_or(|tiles| !tiles.contains(&(x, y)))
}

/// Tiles a prune would remove.
#[derive(Debug, Default)]
pub(crate) struct Selection {
    pub tiles: Vec<(u32, u32, u32)>,
    pub by_zoom: BTreeMap<u32, u64>,
    /// Image bytes those tiles reference (shared images counted per tile).
    pub bytes: u64,
}

impl Selection {
    pub(crate) fn describe(&self) -> String {
        let zooms: Vec<String> = self
            .by_zoom
            .iter()
            .map(|(z, n)| format!("z{z}: {}", crate::progress::count_text(*n)))
            .collect();
        format!(
            "{} tile(s) outside the coverage plan ({}), referencing {}",
            crate::progress::count_text(self.tiles.len() as u64),
            zooms.join(", "),
            crate::progress::bytes_text(self.bytes)
        )
    }
}

pub(crate) async fn select_outside(pool: &SqlitePool, keep: &Coverage) -> Result<Selection> {
    use futures::TryStreamExt;
    use sqlx::Row;
    let mut rows = sqlx::query("SELECT t.z, t.x, t.y, length(b.image) AS bytes FROM tiles t LEFT JOIN tile_blobs b ON b.id = t.blob_id").fetch(pool);
    let mut out = Selection::default();
    while let Some(row) = rows.try_next().await? {
        let (z, x, y): (i64, i64, i64) = (row.try_get("z")?, row.try_get("x")?, row.try_get("y")?);
        let (Ok(z), Ok(x), Ok(y)) = (u32::try_from(z), u32::try_from(x), u32::try_from(y)) else {
            continue;
        };
        if outside(keep, z, x, y) {
            out.tiles.push((z, x, y));
            *out.by_zoom.entry(z).or_default() += 1;
            out.bytes += row.try_get::<Option<i64>, _>("bytes")?.unwrap_or(0).max(0) as u64;
        }
    }
    Ok(out)
}

/// Guards one small write transaction: reserve plus headroom, and the RRLS
/// WAL bound.
pub(crate) async fn before_step(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    reserve: u64,
) -> Result<()> {
    crate::storage::ensure_space(directory, reserve.saturating_add(STEP_HEADROOM))?;
    if let Some(budget) = budget {
        budget.checkpoint(pool).await?;
    }
    Ok(())
}

pub(crate) async fn after_step(pool: &SqlitePool, budget: Option<&DatasetBudget>) -> Result<()> {
    match budget {
        Some(budget) => budget.checkpoint(pool).await,
        None => {
            // Keep the WAL small without waiting on station readers.
            sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
                .execute(pool)
                .await?;
            Ok(())
        }
    }
}

pub(crate) async fn delete_tiles(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    reserve: u64,
    tiles: &[(u32, u32, u32)],
) -> Result<()> {
    for batch in tiles.chunks(DELETE_BATCH) {
        before_step(pool, budget, directory, reserve).await?;
        let mut tx = pool.begin().await?;
        for &(z, x, y) in batch {
            sqlx::query("DELETE FROM tiles WHERE z = ? AND x = ? AND y = ?")
                .bind(i64::from(z))
                .bind(i64::from(x))
                .bind(i64::from(y))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        after_step(pool, budget).await?;
    }
    Ok(())
}

/// Removes images no tile refers to (left by pruning, or by tiles replaced
/// with newer images). Returns (images, bytes).
pub(crate) async fn delete_orphan_blobs(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    reserve: u64,
) -> Result<(u64, u64)> {
    let orphans: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT id, length(image) FROM tile_blobs WHERE id NOT IN (SELECT blob_id FROM tiles)",
    )
    .fetch_all(pool)
    .await?;
    let bytes = orphans.iter().map(|(_, n)| (*n).max(0) as u64).sum();
    for batch in orphans.chunks(DELETE_BATCH) {
        before_step(pool, budget, directory, reserve).await?;
        let mut tx = pool.begin().await?;
        for (id, _) in batch {
            // Re-checked inside the transaction: never drop an image in use.
            sqlx::query("DELETE FROM tile_blobs WHERE id = ? AND NOT EXISTS (SELECT 1 FROM tiles WHERE blob_id = ?)").bind(id).bind(id).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        after_step(pool, budget).await?;
    }
    Ok((orphans.len() as u64, bytes))
}

/// Page counts of a database: (page_size, page_count, freelist_count, auto_vacuum).
pub(crate) async fn pages(pool: &SqlitePool) -> Result<(u64, u64, u64, i64)> {
    let size: i64 = sqlx::query_scalar("PRAGMA page_size")
        .fetch_one(pool)
        .await?;
    let count: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(pool)
        .await?;
    let free: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(pool)
        .await?;
    let auto: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
        .fetch_one(pool)
        .await?;
    Ok((
        size.max(0) as u64,
        count.max(0) as u64,
        free.max(0) as u64,
        auto,
    ))
}

/// What reclaiming did.
#[derive(Debug, PartialEq)]
pub(crate) enum Reclaimed {
    /// Released this many bytes back to the filesystem.
    Released(u64),
    /// No incremental vacuum on this (older) bundle: this many bytes stay
    /// inside the file for later downloads to reuse.
    Reusable(u64),
}

/// Gives free pages back in bounded steps when the bundle supports it.
pub(crate) async fn reclaim(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    reserve: u64,
) -> Result<Reclaimed> {
    let (size, _, free, auto) = pages(pool).await?;
    if auto != 2 {
        return Ok(Reclaimed::Reusable(free * size));
    }
    let mut released = 0;
    let mut left = free;
    while left > 0 {
        before_step(pool, budget, directory, reserve).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA incremental_vacuum({VACUUM_STEP_PAGES})"
        )))
        .execute(pool)
        .await?;
        after_step(pool, budget).await?;
        let (_, _, now_free, _) = pages(pool).await?;
        ensure!(now_free < left, "incremental vacuum made no progress");
        released += (left - now_free) * size;
        left = now_free;
    }
    if budget.is_none() {
        // Truncate the WAL the vacuum steps wrote (best effort while the station reads).
        let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(pool)
            .await;
    }
    Ok(Reclaimed::Released(released))
}

pub(crate) fn describe_reclaim(reclaimed: &Reclaimed) -> String {
    match reclaimed {
        Reclaimed::Released(bytes) => format!(
            "released {} back to the disk",
            crate::progress::bytes_text(*bytes)
        ),
        Reclaimed::Reusable(0) => "no free space inside the file".to_owned(),
        Reclaimed::Reusable(bytes) => format!(
            "{} free inside the file for later downloads to reuse (this older bundle has no incremental vacuum; stop the station and rerun with --compact to shrink the file)",
            crate::progress::bytes_text(*bytes)
        ),
    }
}

/// The full upgrade of a tile bundle after a completed run.
pub(crate) async fn prune_tiles(
    pool: &SqlitePool,
    budget: Option<&DatasetBudget>,
    directory: &Path,
    keep: Option<&Coverage>,
    label: &str,
) -> Result<()> {
    let reserve = crate::storage::minimum_free_bytes()?;
    let Some(keep) = keep else {
        println!(
            "{label}: pruning skipped (--keep-outside); tiles outside the coverage plan are kept."
        );
        return Ok(());
    };
    let selection = select_outside(pool, keep).await?;
    if selection.tiles.is_empty() {
        println!("{label}: every saved tile is inside the coverage plan.");
    } else if crate::events::ask(
        &format!("Prune {label}?"),
        &format!("{label}: {} lie outside the coverage plan. Remove them now (the default), or keep them this time?", selection.describe()),
        &["Remove them", "Keep them this run"],
        0,
    )
    .await
        == 1
    {
        println!("{label}: tiles outside the coverage plan kept this run ({}).", selection.describe());
    } else {
        println!(
            "{label}: pruning {} (pass --keep-outside to keep them).",
            selection.describe()
        );
        delete_tiles(pool, budget, directory, reserve, &selection.tiles).await?;
    }
    let (images, bytes) = delete_orphan_blobs(pool, budget, directory, reserve).await?;
    if images > 0 {
        println!(
            "{label}: removed {} unused image(s) ({}).",
            crate::progress::count_text(images),
            crate::progress::bytes_text(bytes)
        );
    }
    let reclaimed = reclaim(pool, budget, directory, reserve).await?;
    println!("{label}: {}.", describe_reclaim(&reclaimed));
    Ok(())
}

// ------------------------------------------------------------ compact (swap)

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

async fn connect(path: &Path) -> Result<sqlx::SqliteConnection> {
    Ok(sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true),
    )
    .await?)
}

/// Rewrites `path` into a new file with incremental vacuum and swaps it in.
/// Needs exclusive access (no station reading it), free space for the live
/// data plus the reserve, and room in the RRLS dataset cap. On any failure the
/// original bundle is left as it was.
pub(crate) async fn compact(path: &Path, budget: Option<&DatasetBudget>) -> Result<()> {
    let reserve = crate::storage::minimum_free_bytes()?;
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let mut old = connect(path).await?;
    // Leaving WAL needs every other connection closed: the station check.
    let mode: Result<String, _> = sqlx::query_scalar("PRAGMA journal_mode = DELETE")
        .fetch_one(&mut old)
        .await;
    if !matches!(mode.as_deref(), Ok("delete")) {
        let _ = old.close().await;
        bail!(
            "--compact needs {} to itself: stop the station (or anything else reading it) and run again; nothing was changed",
            path.display()
        );
    }
    let result = compact_into(&mut old, path, &directory, reserve, budget).await;
    match result {
        Ok(tmp) => {
            old.close().await?;
            std::fs::rename(&tmp, path)
                .with_context(|| format!("swap compacted bundle into {}", path.display()))?;
            // Back to WAL so the station can read while later runs write.
            let mut new = connect(path).await?;
            sqlx::query("PRAGMA journal_mode = WAL")
                .execute(&mut new)
                .await?;
            new.close().await?;
            Ok(())
        }
        Err(error) => {
            let tmp = sidecar(path, ".compact");
            if tmp.exists() {
                let _ = std::fs::remove_file(&tmp);
            }
            let _ = sqlx::query("PRAGMA journal_mode = WAL")
                .execute(&mut old)
                .await;
            let _ = old.close().await;
            Err(error.context("compaction failed; the original bundle is unchanged"))
        }
    }
}

async fn compact_into(
    old: &mut sqlx::SqliteConnection,
    path: &Path,
    directory: &Path,
    reserve: u64,
    budget: Option<&DatasetBudget>,
) -> Result<PathBuf> {
    let size: i64 = sqlx::query_scalar("PRAGMA page_size")
        .fetch_one(&mut *old)
        .await?;
    let count: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(&mut *old)
        .await?;
    let free: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(&mut *old)
        .await?;
    let live = (count - free).max(0) as u64 * size.max(0) as u64;
    let copy = live.saturating_add(STEP_HEADROOM);
    crate::storage::ensure_space(directory, reserve.saturating_add(copy))
        .context("not enough free space beside the reserve for the compacted copy")?;
    if let Some(budget) = budget {
        budget.admits_copy(copy)?;
    }
    let tmp = sidecar(path, ".compact");
    if tmp.exists() {
        std::fs::remove_file(&tmp)?;
    }
    let mut new = connect(&tmp).await?;
    for pragma in [
        "PRAGMA page_size = 8192",
        "PRAGMA auto_vacuum = INCREMENTAL",
        "PRAGMA journal_mode = DELETE",
    ] {
        sqlx::query(pragma).execute(&mut new).await?;
    }
    sqlx::query("ATTACH DATABASE ? AS src")
        .bind(path.to_string_lossy().into_owned())
        .execute(&mut new)
        .await?;
    let schema: Vec<(String, String, String)> = sqlx::query_as("SELECT type, name, sql FROM src.sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' ORDER BY type = 'index', rowid").fetch_all(&mut new).await?;
    let tables: Vec<&str> = schema
        .iter()
        .filter(|(t, _, _)| t == "table")
        .map(|(_, n, _)| n.as_str())
        .collect();
    for (kind, _, sql) in &schema {
        if kind == "table" {
            sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .execute(&mut new)
                .await?;
        }
    }
    for table in &tables {
        let quoted = table.replace('"', "\"\"");
        let mut tx = new.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO main.\"{quoted}\" SELECT * FROM src.\"{quoted}\""
        )))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let a: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM main.\"{quoted}\""
        )))
        .fetch_one(&mut new)
        .await?;
        let b: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM src.\"{quoted}\""
        )))
        .fetch_one(&mut new)
        .await?;
        ensure!(
            a == b,
            "compacted copy of {table} has {a} rows, the bundle {b}"
        );
    }
    for (kind, _, sql) in &schema {
        if kind != "table" {
            sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .execute(&mut new)
                .await?;
        }
    }
    sqlx::query("DETACH DATABASE src").execute(&mut new).await?;
    let check: String = sqlx::query_scalar("PRAGMA quick_check")
        .fetch_one(&mut new)
        .await?;
    ensure!(check == "ok", "compacted copy failed its check: {check}");
    new.close().await?;
    Ok(tmp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layer::{self, Layer};
    use crate::profile::{self, Profile};

    #[test]
    fn modes_parse_and_default_to_the_default_plan() {
        assert_eq!(Mode::parse(None).unwrap(), Mode::Default);
        assert_eq!(Mode::parse(Some("selected")).unwrap(), Mode::Selected);
        assert_eq!(Mode::parse(Some("OFF")).unwrap(), Mode::Off);
        assert!(Mode::parse(Some("everything")).is_err());
    }

    fn tile_at(lon: f64, lat: f64, z: u32) -> (u32, u32) {
        crate::lonlat_to_tile(lon, lat, z)
    }

    #[test]
    fn default_plan_drops_the_old_corridor_west_texas_box_and_midland_city_at_17() {
        let default = coverage(
            |z| layer::default_bounds_for(Layer::Imagery, Profile::GroundStation, z),
            17,
        );
        // Inside: UB, URRG, the Midland launch site at every detail zoom, North America coarse.
        for z in 9..=17 {
            for (lon, lat) in [(-78.79, 43.0), (-77.19, 42.70), (-102.046, 31.758)] {
                let (x, y) = tile_at(lon, lat, z);
                assert!(!outside(&default, z, x, y), "z{z} {lon},{lat}");
            }
        }
        let (x, y) = tile_at(-100.0, 40.0, 8);
        assert!(!outside(&default, 8, x, y));
        // Midland city: kept at 16, pruned at 17.
        let (x, y) = tile_at(-102.20, 32.05, 16);
        assert!(!outside(&default, 16, x, y));
        let (x, y) = tile_at(-102.20, 32.05, 17);
        assert!(outside(&default, 17, x, y));
        // The old Buffalo-Rochester corridor (Batavia) and the large West Texas box (Odessa).
        // (At zoom 9-12 these share a tile with UB or Midland, which keeps it.)
        for (lon, lat) in [(-78.19, 43.0), (-102.37, 31.85)] {
            for z in [13, 15, 17] {
                let (x, y) = tile_at(lon, lat, z);
                assert!(outside(&default, z, x, y), "z{z} {lon},{lat}");
            }
        }
        // Deeper than the default depth.
        assert!(outside(&default, 18, 0, 0));
    }

    #[test]
    fn a_subset_run_prunes_to_the_subset_only_when_asked() {
        let ub_only = coverage(
            |z| {
                if z <= crate::BASE_COVERAGE_MAX_ZOOM {
                    &[crate::NA_BOUNDS]
                } else {
                    std::slice::from_ref(&profile::UB_BOUNDS)
                }
            },
            17,
        );
        let default = || {
            coverage(
                |z| layer::default_bounds_for(Layer::Imagery, Profile::GroundStation, z),
                17,
            )
        };
        let urrg = tile_at(-77.19, 42.70, 15);
        // Default mode: URRG stays even though this run only fetched UB.
        let kept = keep(Mode::Default, ub_only.clone(), default).unwrap();
        assert!(!outside(&kept, 15, urrg.0, urrg.1));
        // --prune: only the selection stays.
        let kept = keep(Mode::Selected, ub_only.clone(), default).unwrap();
        assert!(outside(&kept, 15, urrg.0, urrg.1));
        let ub = tile_at(-78.79, 43.0, 15);
        assert!(!outside(&kept, 15, ub.0, ub.1));
        // --keep-outside: nothing is pruned.
        assert!(keep(Mode::Off, ub_only, default).is_none());
        // A deeper run than the default keeps its extra zoom in default mode.
        let deep = coverage(|z| Profile::Rrls.default_bounds(z), 18);
        let kept = keep(Mode::Default, deep, default).unwrap();
        let (x, y) = tile_at(-78.79, 43.0, 18);
        assert!(!outside(&kept, 18, x, y));
    }

    #[test]
    fn terrain_default_plan_stops_at_its_default_depth() {
        let default = coverage(
            |z| layer::default_bounds_for(Layer::Terrain, Profile::GroundStation, z),
            layer::default_max_zoom(Layer::Terrain),
        );
        let (x, y) = tile_at(-102.046, 31.758, 12);
        assert!(!outside(&default, 12, x, y));
        let (x, y) = tile_at(-102.046, 31.758, 13);
        assert!(outside(&default, 13, x, y));
        let (x, y) = tile_at(-90.0, 45.0, 6);
        assert!(!outside(&default, 6, x, y));
        let (x, y) = tile_at(-90.0, 45.0, 7);
        assert!(outside(&default, 7, x, y));
    }

    fn scratch(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "gs-prune-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    /// Distinct valid-looking JPEG bodies of `len` bytes.
    fn jpeg(seed: u32, len: usize) -> Vec<u8> {
        let mut out = vec![0xff, 0xd8, 0xff];
        out.extend(
            (0..len.saturating_sub(5)).map(|i| ((i as u32).wrapping_mul(2654435761) ^ seed) as u8),
        );
        out.extend([0xff, 0xd9]);
        out
    }

    #[tokio::test]
    async fn prune_removes_only_outside_tiles_and_releases_the_space() {
        let root = scratch("tiles");
        let path = root.join("tiles.sqlite3");
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        let (_, _, _, auto) = pages(&pool).await.unwrap();
        assert_eq!(auto, 2, "new bundles use incremental vacuum");
        let keep: Coverage = BTreeMap::from([(1, HashSet::from([(0, 0), (1, 0)]))]);
        for x in 0..2 {
            crate::upsert_tile_to_bundle(&pool, 1, x, 0, &jpeg(x, 40_000))
                .await
                .unwrap();
        }
        // Outside: a different tile at z1, and a zoom the plan does not have.
        for (i, (z, x, y)) in [(1, 1, 1), (2, 0, 0), (2, 3, 3)].into_iter().enumerate() {
            crate::upsert_tile_to_bundle(&pool, z, x, y, &jpeg(100 + i as u32, 200_000))
                .await
                .unwrap();
        }
        // An outside tile sharing its image with an inside one keeps the image.
        crate::upsert_tile_to_bundle(&pool, 3, 0, 0, &jpeg(0, 40_000))
            .await
            .unwrap();
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&pool)
            .await
            .unwrap();
        let file_before = std::fs::metadata(&path).unwrap().len();
        let selection = select_outside(&pool, &keep).await.unwrap();
        assert_eq!(selection.tiles.len(), 4);
        assert_eq!(selection.by_zoom, BTreeMap::from([(1, 1), (2, 2), (3, 1)]));
        assert!(
            selection
                .describe()
                .starts_with("4 tile(s) outside the coverage plan (z1: 1, z2: 2, z3: 1)"),
            "{}",
            selection.describe()
        );
        prune_tiles(&pool, None, &root, Some(&keep), "imagery")
            .await
            .unwrap();
        let left: Vec<(i64, i64, i64)> =
            sqlx::query_as("SELECT z, x, y FROM tiles ORDER BY z, x, y")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(left, vec![(1, 0, 0), (1, 1, 0)]);
        let blobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tile_blobs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(blobs, 2);
        let (_, _, free, _) = pages(&pool).await.unwrap();
        assert_eq!(free, 0);
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&pool)
            .await
            .unwrap();
        let file_after = std::fs::metadata(&path).unwrap().len();
        assert!(
            file_after + 500_000 < file_before,
            "{file_before} -> {file_after}"
        );
        // Off: nothing changes.
        crate::upsert_tile_to_bundle(&pool, 5, 0, 0, &jpeg(9, 1000))
            .await
            .unwrap();
        prune_tiles(&pool, None, &root, None, "imagery")
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tiles")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 3);
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prune_stops_before_touching_rows_when_the_reserve_is_short() {
        let root = scratch("space");
        let path = root.join("tiles.sqlite3");
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        crate::upsert_tile_to_bundle(&pool, 4, 0, 0, &jpeg(1, 100))
            .await
            .unwrap();
        let error = delete_tiles(&pool, None, &root, u64::MAX / 2, &[(4, 0, 0)])
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("disk space"), "{error:#}");
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tiles")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 1);
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// An older bundle: no incremental vacuum (tiles table made the old way).
    async fn legacy_bundle(path: &Path) -> SqlitePool {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        for sql in [
            "PRAGMA journal_mode = WAL",
            "CREATE TABLE tile_blobs (id INTEGER PRIMARY KEY, hash BLOB NOT NULL UNIQUE, image BLOB NOT NULL)",
            "CREATE TABLE tiles (z INTEGER NOT NULL, x INTEGER NOT NULL, y INTEGER NOT NULL, blob_id INTEGER NOT NULL, PRIMARY KEY (z, x, y)) WITHOUT ROWID",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        pool
    }

    #[tokio::test]
    async fn older_bundles_keep_freed_pages_until_compacted_and_compaction_needs_the_bundle_to_itself()
     {
        let root = scratch("compact");
        let path = root.join("tiles.sqlite3");
        legacy_bundle(&path).await.close().await;
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        assert_eq!(
            pages(&pool).await.unwrap().3,
            0,
            "an existing bundle keeps its vacuum mode"
        );
        for x in 0..8 {
            crate::upsert_tile_to_bundle(&pool, 3, x, 0, &jpeg(x, 100_000))
                .await
                .unwrap();
        }
        let keep: Coverage = BTreeMap::from([(3, HashSet::from([(0, 0)]))]);
        prune_tiles(&pool, None, &root, Some(&keep), "imagery")
            .await
            .unwrap();
        let (size, _, free, _) = pages(&pool).await.unwrap();
        assert!(free * size > 600_000);
        assert!(
            matches!(reclaim(&pool, None, &root, 0).await.unwrap(), Reclaimed::Reusable(n) if n == free * size)
        );
        // The downloader's own pool counts as another reader: refused, unchanged.
        let refused = compact(&path, None).await.unwrap_err();
        assert!(
            format!("{refused:#}").contains("stop the station"),
            "{refused:#}"
        );
        assert_eq!(pages(&pool).await.unwrap().2, free);
        pool.close().await;
        let before = std::fs::metadata(&path).unwrap().len();
        compact(&path, None).await.unwrap();
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(after + 600_000 < before, "{before} -> {after}");
        assert!(!sidecar(&path, ".compact").exists());
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        let (_, _, free, auto) = pages(&pool).await.unwrap();
        assert_eq!((free, auto), (0, 2));
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        let image: Vec<u8> = sqlx::query_scalar("SELECT b.image FROM tiles t JOIN tile_blobs b ON b.id = t.blob_id WHERE t.z = 3 AND t.x = 0").fetch_one(&pool).await.unwrap();
        assert_eq!(image, jpeg(0, 100_000));
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn compaction_refuses_without_space_for_the_copy() {
        let root = scratch("compact-space");
        let path = root.join("tiles.sqlite3");
        let pool = legacy_bundle(&path).await;
        pool.close().await;
        let reserve = crate::storage::free_bytes(&root).unwrap() / (1024 * 1024) + 1;
        let error = compact_with_reserve(&path, reserve).await.unwrap_err();
        assert!(format!("{error:#}").contains("free space"), "{error:#}");
        assert!(!sidecar(&path, ".compact").exists());
        // Still a WAL bundle, still readable.
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    async fn compact_with_reserve(path: &Path, reserve_mib: u64) -> Result<()> {
        let directory = path.parent().unwrap().to_path_buf();
        let mut old = connect(path).await?;
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode = DELETE")
            .fetch_one(&mut old)
            .await?;
        assert_eq!(mode, "delete");
        let result =
            compact_into(&mut old, path, &directory, reserve_mib * 1024 * 1024, None).await;
        sqlx::query("PRAGMA journal_mode = WAL")
            .execute(&mut old)
            .await?;
        old.close().await?;
        result.map(|_| ())
    }
}
