mod budget;
mod buildings;
mod bundle_build;
mod cache_probe;
mod connection_test;
mod dns;
mod events;
mod failures;
mod layer;
mod legacy;
mod limits;
mod live;
mod network;
mod options;
mod passes;
mod plan;
mod profile;
mod progress;
mod prune;
mod raster;
mod repair;
mod scan;
mod session;
mod storage;
mod upgrade;

use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::{env, fs};

use anyhow::{Context, Result};
use blake3::Hasher;
use bundle_build::build_tile_bundle_sqlite;
use futures::stream::{self, StreamExt};
use indicatif::ProgressBar;
use network::TileClient;
use passes::{LevelTally, TileQueues, run_tile_passes};
use profile::Profile;
#[cfg(test)]
use reqwest::Client;
use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};
use std::collections::HashSet;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::fs as async_fs;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Duration, Instant, sleep};

/// Region name (used for directory layout)
const REGION: &str = "north_america";

/// ArcGIS World Imagery (satellite) XYZ tile endpoint.
const SATELLITE_BASE_URL: &str =
    "https://services.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile";

/// File extension for tiles from this layer.
const TILE_EXT: &str = "jpg";

/// Zoom levels we want to cache.
const MIN_ZOOM: u32 = 0;
const DEFAULT_MAX_ZOOM: u32 = 17;

/// Full North America coverage up to this zoom.
const BASE_COVERAGE_MAX_ZOOM: u32 = 8;

/// Approximate North America bounds in lon/lat (WGS84)
/// lon_min, lat_min, lon_max, lat_max
const NA_BOUNDS: (f64, f64, f64, f64) = (-170.0, 5.0, -50.0, 83.0);

/// Higher-detail region: URRG launch field and recovery area near Potter, NY.
/// The official URRG field map is centered near 42.7004 N, 77.1941 W:
/// https://www.urrg.us/content.aspx (Field Map).
/// lon_min, lat_min, lon_max, lat_max; roughly 20 km east/west by 22 km north/south.
const URRG_BOUNDS: (f64, f64, f64, f64) = (-77.30, 42.60, -77.05, 42.80);

fn coverage_bounds(z: u32) -> &'static [(f64, f64, f64, f64)] {
    if z <= BASE_COVERAGE_MAX_ZOOM {
        &[NA_BOUNDS]
    } else {
        // UB, URRG and Midland by default; MAP_REGIONS (validated in main)
        // replaces them.
        profile::detail_regions(z)
    }
}

/// Max concurrent HTTP fetches at a time.
/// Tune this: higher = faster but more load on remote tile service / network.
const DEFAULT_MAX_CONCURRENT: usize = 1024;
/// HTTP concurrency when bound to a direct interface (MAP_MAX_CONCURRENT overrides).
const DEFAULT_DIRECT_MAX_CONCURRENT: usize = 64;
const DEFAULT_MAX_BANDWIDTH_MIBPS: f64 = 2.5;

const MAX_RETRY_ATTEMPTS: u32 = 40;
const DEFAULT_BUILD_BUNDLE: bool = true;

fn retry_backoff_ms(attempt: u32, z: u32, x: u32, y: u32) -> u64 {
    // Exponential backoff capped at 8s with deterministic per-tile jitter.
    let exp = attempt.saturating_sub(1).min(8);
    let base_ms = 100u64.saturating_mul(1u64 << exp);
    let seed = ((z as u64) << 42) ^ ((x as u64) << 21) ^ (y as u64) ^ (attempt as u64 * 1103515245);
    let jitter_ms = seed % 125;
    (base_ms + jitter_ms).min(8_000)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TileOutcome {
    Complete,
    Unavailable,
    Exhausted,
    Permanent,
    /// The operator stopped the run (Ctrl-C) before this tile completed.
    Cancelled,
}

fn log_progress_error(pb: Option<&ProgressBar>, msg: String) {
    if let Some(pb) = pb {
        pb.println(msg);
    } else {
        eprintln!("{msg}");
    }
}

async fn fetch_valid_raster(client: &TileClient, url: &str) -> Result<network::TileResponse> {
    let mut response = client.fetch(url).await?;
    progress::counters().set_route(response.route);
    if response.status.is_success() {
        response.bytes = raster::validate_download(response.bytes)
            .await
            .context("invalid PNG/JPEG tile response")?;
    }
    Ok(response)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_tile_with_retries(
    z: u32,
    x: u32,
    y: u32,
    z_dir: &Path,
    client: &TileClient,
    bytes_downloaded: &Arc<AtomicU64>,
    pb: Option<&ProgressBar>,
    limiter: Option<&Arc<BandwidthLimiter>>,
    max_attempts: u32,
    base_url: &str,
    force: bool,
) -> TileOutcome {
    let tile_path = z_dir.join(format!("{x}/{y}.{TILE_EXT}"));
    let part_path = tile_path.with_extension(format!("{}.part", TILE_EXT));

    // Skip if final tile already exists
    if !force
        && async_fs::try_exists(&tile_path).await.unwrap_or(false)
        && raster::cached_file_ok(&tile_path).unwrap_or(false)
    {
        return TileOutcome::Complete;
    }

    // Remove any leftover .part file
    if async_fs::try_exists(&part_path).await.unwrap_or(false) {
        let _ = async_fs::remove_file(&part_path).await;
    }

    let url = layer::tile_url(base_url, z, x, y);

    let mut attempts: u32 = 0;
    loop {
        attempts += 1;
        // Transient failures stay quiet. Keep the final cause for one useful
        // report only if this tile exhausts its bounded retry allowance.
        let fetched = tokio::select! {
            biased;
            () = progress::stopped() => return TileOutcome::Cancelled,
            fetched = fetch_valid_raster(client, &url) => fetched,
        };
        let failure = match fetched {
            Ok(resp) => {
                let status = resp.status;
                if status.is_success() {
                    let bytes = resp.bytes;
                    if let Some(lim) = limiter {
                        lim.throttle_bytes(bytes.len()).await;
                    }
                    bytes_downloaded.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    progress::counters().add_downloaded(bytes.len());
                    match write_tile_atomic_async(&tile_path, &bytes).await {
                        Ok(()) => {
                            progress::counters().add_written(bytes.len());
                            return TileOutcome::Complete;
                        }
                        Err(error) => format!("saving tile: {error:#}"),
                    }
                } else if status.as_u16() == 404 {
                    return TileOutcome::Unavailable;
                } else if status.is_client_error() && status.as_u16() != 429 {
                    log_progress_error(
                        pb,
                        format!(
                            "fetch_satellite_tiles_async: skipping non-retryable HTTP {} for tile z={z}, x={x}, y={y}",
                            status.as_u16()
                        ),
                    );
                    return TileOutcome::Permanent;
                } else {
                    format!("HTTP {status}")
                }
            }
            Err(error) if error.is::<network::OversizedTile>() => {
                log_progress_error(
                    pb,
                    format!("tile z={z},x={x},y={y} exceeds512KiB; not retried"),
                );
                return TileOutcome::Permanent;
            }
            Err(error) => format!("request or response body: {error:#}"),
        };
        if attempts >= max_attempts {
            failures::note_reason(&format!("tile {z}/{x}/{y}"), &failure);
            log_progress_error(
                pb,
                format!(
                    "fetch_satellite_tiles_async: giving up on tile z={z}, x={x}, y={y} after {attempts} attempts: {failure}"
                ),
            );
            return TileOutcome::Exhausted;
        }
        let _retrying = progress::counters().retrying();
        tokio::select! {
            biased;
            () = progress::stopped() => return TileOutcome::Cancelled,
            () = sleep(Duration::from_millis(retry_backoff_ms(attempts, z, x, y))) => {}
        }
    }
}

fn max_concurrent() -> usize {
    concurrency(
        env::var("MAP_MAX_CONCURRENT").ok().as_deref(),
        env::var_os("MAP_DIRECT_INTERFACE").is_some(),
    )
}

/// MAP_MAX_CONCURRENT, else a modest default when downloads are bound to one
/// interface (a single uplink saturated by 1024 requests times them out and
/// starves whatever else uses that link), else the normal default.
fn concurrency(value: Option<&str>, direct: bool) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map(|v| v.clamp(1, 16_384))
        .unwrap_or(if direct {
            DEFAULT_DIRECT_MAX_CONCURRENT
        } else {
            DEFAULT_MAX_CONCURRENT
        })
}

fn max_bandwidth_mibps() -> Option<f64> {
    let v = env::var("MAP_MAX_BANDWIDTH_MIBPS")
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(DEFAULT_MAX_BANDWIDTH_MIBPS);
    if v <= 0.0 { None } else { Some(v) }
}

fn should_build_bundle() -> bool {
    match env::var("MAP_BUILD_BUNDLE") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"),
        Err(_) => DEFAULT_BUILD_BUNDLE,
    }
}

fn should_direct_to_bundle() -> bool {
    match env::var("MAP_DIRECT_TO_BUNDLE") {
        Ok(v) => matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
        Err(_) => should_build_bundle(),
    }
}

fn should_keep_tiles() -> bool {
    match env::var("MAP_KEEP_TILES") {
        Ok(v) => matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
        Err(_) => false,
    }
}

fn should_resume_bundle() -> bool {
    match env::var("MAP_BUNDLE_RESUME") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"),
        Err(_) => true,
    }
}

fn bundle_path_for(data_dir: &Path) -> PathBuf {
    match env::var(layer::bundle_path_env()) {
        Ok(raw) if !raw.trim().is_empty() => PathBuf::from(raw),
        _ => data_dir.join(layer::bundle_file()),
    }
}

async fn open_bundle_database(path: &Path) -> Result<SqlitePool> {
    open_bundle_database_with_budget(path, None).await
}

async fn open_bundle_database_with_budget(
    path: &Path,
    budget: Option<Arc<budget::DatasetBudget>>,
) -> Result<SqlitePool> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("create map bundle directory {}", parent.display()))?;
    SqlitePoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let budget = budget.clone();
            Box::pin(async move {
                if let Some(budget) = budget {
                    let page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
                        .fetch_one(&mut *connection)
                        .await?;
                    let pages = budget.max_database_bytes() / page_size as u64;
                    // PRAGMA assignments cannot bind parameters; `pages` is an unsigned integer.
                    let actual: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                        "PRAGMA max_page_count={pages}"
                    )))
                    .fetch_one(&mut *connection)
                    .await?;
                    if actual as u64 > pages {
                        return Err(sqlx::Error::Protocol(
                            "existing RRLS database exceeds its page cap".into(),
                        ));
                    }
                    sqlx::query("PRAGMA cache_spill=OFF")
                        .execute(&mut *connection)
                        .await?;
                    sqlx::query("PRAGMA temp_store=MEMORY")
                        .execute(&mut *connection)
                        .await?;
                    sqlx::query("PRAGMA wal_autocheckpoint=0")
                        .execute(&mut *connection)
                        .await?;
                }
                Ok(())
            })
        })
        .connect_with(
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await
        .with_context(|| {
            format!(
                "open map bundle {} (check directory ownership and write access)",
                path.display()
            )
        })
}

#[cfg(test)]
async fn init_direct_bundle_pool(bundle_path: &Path, resume: bool) -> Result<SqlitePool> {
    init_direct_bundle_pool_with_budget(bundle_path, resume, None).await
}

async fn init_direct_bundle_pool_with_budget(
    bundle_path: &Path,
    resume: bool,
    budget: Option<Arc<budget::DatasetBudget>>,
) -> Result<SqlitePool> {
    anyhow::ensure!(
        budget.is_none() || resume,
        "RRLS dataset must resume; existing data will not be deleted"
    );
    if !resume && bundle_path.exists() {
        fs::remove_file(bundle_path)?;
    }

    let pool = open_bundle_database_with_budget(bundle_path, budget.clone()).await?;
    if let Some(budget) = &budget {
        budget.checkpoint(&pool).await?;
    }
    // A new bundle can give pruned space back (prune::reclaim); SQLite
    // ignores this on an existing database, which keeps its mode.
    sqlx::query("PRAGMA auto_vacuum = INCREMENTAL;")
        .execute(&pool)
        .await?;

    sqlx::query("PRAGMA journal_mode = WAL;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA synchronous = NORMAL;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA locking_mode = NORMAL;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA temp_store = MEMORY;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA cache_size = -262144;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA page_size = 8192;")
        .execute(&pool)
        .await?;
    if let Some(budget) = &budget {
        budget.checkpoint(&pool).await?;
    }
    // One schema transaction keeps initialization inside the same WAL bound.
    let mut schema = pool.begin().await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS tile_blobs (
            id INTEGER PRIMARY KEY,
            hash BLOB NOT NULL UNIQUE,
            image BLOB NOT NULL
        );",
    )
    .execute(&mut *schema)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS tiles (
            z INTEGER NOT NULL,
            x INTEGER NOT NULL,
            y INTEGER NOT NULL,
            blob_id INTEGER NOT NULL,
            fetched_at INTEGER,
            PRIMARY KEY (z, x, y)
        ) WITHOUT ROWID;",
    )
    .execute(&mut *schema)
    .await?;
    // Bundles from older downloaders: add the fetch time (NULL for their tiles).
    let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('tiles')")
        .fetch_all(&mut *schema)
        .await?;
    if !columns.iter().any(|c| c == "fetched_at") {
        sqlx::query("ALTER TABLE tiles ADD COLUMN fetched_at INTEGER")
            .execute(&mut *schema)
            .await?;
    }
    sqlx::query("CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        .execute(&mut *schema)
        .await?;
    schema.commit().await?;
    if let Some(budget) = &budget {
        budget.checkpoint(&pool).await?;
    }
    Ok(pool)
}

async fn finalize_direct_bundle_pool(
    pool: &SqlitePool,
    budget: Option<&budget::DatasetBudget>,
) -> Result<()> {
    if let Some(budget) = budget {
        // Primary-key lookups need no optional statistics writes. Each extra
        // ANALYZE/optimize transaction could otherwise append another full WAL.
        return budget.checkpoint(pool).await;
    }
    sqlx::query("ANALYZE;").execute(pool).await?;
    sqlx::query("PRAGMA optimize;").execute(pool).await?;
    // Append-only downloads need no full-size VACUUM copy. Release WAL space.
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE);")
        .execute(pool)
        .await?;
    Ok(())
}

/// Takes the saved tiles that are current (fetched at or after `cutoff`, see
/// crate::upgrade) and have a valid cached header and trailer out of
/// `pending`. Only rows inside `ranges` (x0, x1, y0, y1 tile ranges at `z`,
/// see plan::ranges) are read, so saved tiles outside the plan (older, larger
/// coverage) cost nothing. Reading a tile's trailer reads its whole image.
async fn remove_saved_coords(
    pool: &SqlitePool,
    z: u32,
    ranges: &[plan::TileRange],
    pending: &mut HashSet<(u32, u32)>,
    cutoff: i64,
) -> Result<()> {
    use futures::TryStreamExt;
    let has_fetched_at: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM pragma_table_info('tiles') WHERE name = 'fetched_at'")
            .fetch_optional(pool)
            .await?;
    let fetched_at = if has_fetched_at.is_some() {
        "t.fetched_at"
    } else {
        "NULL"
    };
    let mut invalid = 0u64;
    let mut stale = 0u64;
    let mut seen = HashSet::new();
    for &(x0, x1, y0, y1) in ranges {
        let mut rows = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT t.x,t.y,{fetched_at} AS fetched_at,length(b.image) AS bytes,substr(b.image,1,32) AS head,substr(b.image,-12) AS tail FROM tiles t LEFT JOIN tile_blobs b ON b.id=t.blob_id WHERE t.z=? AND t.x BETWEEN ? AND ? AND t.y BETWEEN ? AND ?")))
        .bind(i64::from(z))
        .bind(i64::from(x0))
        .bind(i64::from(x1))
        .bind(i64::from(y0))
        .bind(i64::from(y1))
        .fetch(pool);
        while let Some(row) = rows
            .try_next()
            .await
            .context("resume scan failed; saved tiles retained")?
        {
            use sqlx::Row;
            let x: i64 = row.try_get("x")?;
            let y: i64 = row.try_get("y")?;
            if let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) {
                if !seen.insert((x, y)) {
                    continue;
                }
                let length: Option<i64> = row.try_get("bytes")?;
                let head: Option<Vec<u8>> = row.try_get("head")?;
                let tail: Option<Vec<u8>> = row.try_get("tail")?;
                let fetched: Option<i64> = row.try_get("fetched_at")?;
                if upgrade::is_stale(fetched, cutoff) {
                    if pending.contains(&(x, y)) {
                        stale += 1;
                    }
                } else if length
                    .zip(head)
                    .zip(tail)
                    .is_some_and(|((length, head), tail)| {
                        length >= 0 && raster::cached_header_ok(&head, &tail, length as u64)
                    })
                {
                    pending.remove(&(x, y));
                } else if pending.contains(&(x, y)) {
                    invalid += 1;
                }
            }
        }
    }
    if invalid > 0 {
        progress::log_line(format!(
            "z={z}: {invalid} invalid cached tile headers queued for replacement; other saved tiles retained"
        ));
    }
    if stale > 0 {
        progress::log_line(format!(
            "z={z}: {stale} stale saved tiles queued for refresh; each is replaced in place when its new image commits"
        ));
    }
    Ok(())
}

#[cfg(test)]
async fn bundle_has_tile(pool: &SqlitePool, z: u32, x: u32, y: u32) -> Result<bool> {
    let present: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM tiles WHERE z = ? AND x = ? AND y = ? LIMIT 1")
            .bind(i64::from(z))
            .bind(i64::from(x))
            .bind(i64::from(y))
            .fetch_optional(pool)
            .await?;
    Ok(present.is_some())
}

#[cfg(test)]
async fn upsert_tile_to_bundle(
    pool: &SqlitePool,
    z: u32,
    x: u32,
    y: u32,
    bytes: &[u8],
) -> Result<()> {
    let mut hasher = Hasher::new();
    hasher.update(bytes);
    let hash = hasher.finalize();
    let hash_bytes = hash.as_bytes().to_vec();
    let blob_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO tile_blobs (hash, image)
         VALUES (?, ?)
         ON CONFLICT(hash) DO UPDATE SET hash = excluded.hash
         RETURNING id",
    )
    .bind(&hash_bytes)
    .bind(bytes)
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT OR REPLACE INTO tiles (z, x, y, blob_id) VALUES (?, ?, ?, ?)")
        .bind(i64::from(z))
        .bind(i64::from(x))
        .bind(i64::from(y))
        .bind(blob_id)
        .execute(pool)
        .await?;
    Ok(())
}

struct BandwidthLimiter {
    bytes_per_sec: f64,
    next_slot: AsyncMutex<Instant>,
}

impl BandwidthLimiter {
    fn new(mib_per_sec: f64) -> Self {
        Self {
            bytes_per_sec: mib_per_sec * 1024.0 * 1024.0,
            next_slot: AsyncMutex::new(Instant::now()),
        }
    }

    async fn throttle_bytes(&self, bytes: usize) {
        // The session's settings may change the cap while a phase runs.
        let bytes_per_sec =
            live::bandwidth_override().map_or(self.bytes_per_sec, |mib| mib * 1024.0 * 1024.0);
        if bytes == 0 || !bytes_per_sec.is_finite() || bytes_per_sec <= 0.0 {
            return;
        }
        let wait = {
            let mut next = self.next_slot.lock().await;
            let now = Instant::now();
            let start = if *next > now { *next } else { now };
            let slot = Duration::from_secs_f64(((bytes as f64) / bytes_per_sec).max(0.0));
            *next = start + slot;
            start.saturating_duration_since(now)
        };
        if !wait.is_zero() {
            sleep(wait).await;
        }
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    // `--session`: the one process that runs every phase (and owns the
    // terminal UI); it runs this binary again for each phase.
    if env::args().nth(1).as_deref() == Some("--session") {
        let code = session::run(env::args().skip(2).collect()).await?;
        std::process::exit(code);
    }
    events::start();
    let profile = Profile::configured()?;
    if let Some(regions) = profile::selected_regions()? {
        println!(
            "High-detail regions selected by MAP_REGIONS: {} region(s)",
            regions.len()
        );
    }
    let region = env::var("MAP_REGION").unwrap_or_else(|_| profile.default_region().to_string());
    let options = options::Options::parse(env::args().skip(1))?;
    if options.plan {
        let manifest_dir = env::var("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| env::current_dir().expect("failed to get current dir"));
        let data_dir = manifest_dir.join("../backend/data/maps").join(&region);
        let imagery_max_zoom = env::var("MAP_MAX_ZOOM")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(DEFAULT_MAX_ZOOM)
            .min(30);
        let terrain_max_zoom =
            layer::terrain_max_zoom(env::var("MAP_TERRAIN_MAX_ZOOM").ok().as_deref())?;
        return plan::print(profile, imagery_max_zoom, terrain_max_zoom, &data_dir).await;
    }
    if !options.test {
        progress::install_ctrl_c();
    }
    if options.terrain {
        layer::select(layer::Layer::Terrain);
    }
    let max_zoom = if options.terrain {
        let z = layer::terrain_max_zoom(env::var("MAP_TERRAIN_MAX_ZOOM").ok().as_deref())?;
        println!(
            "Terrain (DEM): {} z=0..={z}, {} tiles planned; source {} (open data, attribution: Mapzen/Tilezen terrain sources)",
            layer::bundle_file(),
            layer::planned_terrain_tiles(profile, z),
            layer::TERRAIN_BASE_URL
        );
        z
    } else {
        env::var("MAP_MAX_ZOOM")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(DEFAULT_MAX_ZOOM)
    };

    if max_zoom > 30 {
        anyhow::bail!("MAP_MAX_ZOOM must be between 0 and 30");
    }
    profile.validate(
        max_zoom,
        should_direct_to_bundle(),
        should_resume_bundle(),
        should_build_bundle(),
    )?;
    options.validate(
        profile,
        max_zoom,
        should_resume_bundle(),
        should_direct_to_bundle(),
        should_build_bundle(),
    )?;
    if options.buildings {
        let manifest_dir = env::var("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| env::current_dir().expect("failed to get current dir"));
        let data_dir = manifest_dir.join("../backend/data/maps").join(&region);
        return buildings::run(profile, &data_dir, options.test).await;
    }
    if options.test {
        let manifest_dir = env::var("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| env::current_dir().expect("failed to get current dir"));
        let data_dir = manifest_dir.join("../backend/data/maps").join(&region);
        let cache = cache_probe::check(
            &bundle_path_for(&data_dir),
            &data_dir.join("tiles"),
            &connection_test::sample_tiles_for_profile(max_zoom, profile),
        )
        .await;
        let client = TileClient::configured(&layer::tile_url(layer::base_url(), 0, 0, 0)).await?;
        let network = connection_test::run(
            &client,
            &region,
            profile,
            max_zoom,
            layer::base_url(),
            env::var_os("MAP_DIRECT_INTERFACE").is_some(),
        )
        .await;
        cache?;
        return network;
    }

    limits::prepare(if options.repairs.is_empty() {
        max_concurrent()
    } else {
        max_concurrent().min(options.repairs.len())
    })?;
    live::init_concurrency(max_concurrent());

    // Use CARGO_MANIFEST_DIR if present (when run via `cargo run`),
    // otherwise fall back to current directory.
    let manifest_dir = env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| env::current_dir().expect("failed to get current dir"));

    // ./data/maps/<region>/tiles (adjusted to ../backend/data)
    let data_dir = manifest_dir
        .join("../backend/data")
        .join("maps")
        .join(&region);
    let tiles_root = data_dir.join("tiles");
    let direct_to_bundle = should_direct_to_bundle();

    if !direct_to_bundle {
        fs::create_dir_all(&tiles_root)?;
        println!(
            "fetch_satellite_tiles_async: populating satellite tiles for region '{}' into {} (z={MIN_ZOOM}..={max_zoom})",
            region,
            tiles_root.display()
        );
    } else {
        println!(
            "fetch_satellite_tiles_async: populating bundle DB directly for region '{}' (z={MIN_ZOOM}..={max_zoom})",
            region
        );
    }

    // Async HTTP client
    let client = TileClient::configured(&layer::tile_url(layer::base_url(), 0, 0, 0)).await?;

    if !options.repairs.is_empty() {
        return repair::run(
            &options.repairs,
            &bundle_path_for(&data_dir),
            &tiles_root,
            &client,
            profile,
            direct_to_bundle,
            MAX_RETRY_ATTEMPTS,
            layer::base_url(),
        )
        .await;
    }

    if direct_to_bundle {
        if !should_build_bundle() {
            eprintln!(
                "WARNING: MAP_DIRECT_TO_BUNDLE requested but MAP_BUILD_BUNDLE is disabled; nothing to do."
            );
        } else {
            let bundle_path = bundle_path_for(&data_dir);
            let resume = should_resume_bundle();
            let budget = if profile == Profile::Rrls {
                Some(budget::DatasetBudget::open(&bundle_path)?)
            } else {
                None
            };
            let pool =
                init_direct_bundle_pool_with_budget(&bundle_path, resume, budget.clone()).await?;
            let prune_mode = prune::Mode::configured()?;
            let cutoff = upgrade::prepare(
                &pool,
                budget.as_deref(),
                layer::base_url(),
                upgrade::configured_refresh_cutoff()?,
            )
            .await?;
            let layer_now = layer::current();
            legacy::handle(
                &pool,
                budget.as_deref(),
                &bundle_path,
                &data_dir.join(layer::tile_dir_for(layer_now)),
                layer::tile_ext_for(layer_now),
            )
            .await?;
            let mut scan_job = plan::job(
                layer::current(),
                profile,
                max_zoom,
                Some(bundle_path.clone()),
            );
            scan_job.cutoff = cutoff;
            let levels = scan::scan(vec![scan_job], scan::Depth::Images)
                .await?
                .remove(0);
            let progress = progress::Progress::start(progress::Phase {
                name: layer::phase_name(layer::current()),
                unit: "tiles",
                levels: levels.iter().map(plan::progress_level).collect(),
                disk: bundle_path.parent().map(Path::to_path_buf),
                reserve: storage::minimum_free_bytes()?,
            });
            let mut outcome = Ok(());
            for (index, level) in levels.into_iter().enumerate() {
                progress.begin_level(index);
                let z = level.z;
                if let Err(error) = fetch_tiles_for_zoom_async_to_db(
                    z,
                    level.pending,
                    &pool,
                    &client,
                    budget.clone(),
                    &progress,
                )
                .await
                {
                    outcome = Err(if error.is::<progress::Stopped>() {
                        anyhow::Error::new(progress::Stopped)
                    } else {
                        anyhow::anyhow!("map zoom {z} failed: {error}")
                    });
                    break;
                }
            }
            let last = progress.finish().await;
            if !crate::events::enabled() {
                println!("{}", last.plain_line());
            }
            if let Err(error) = outcome {
                // Committed batches are durable; release the WAL before leaving.
                let _ = finalize_direct_bundle_pool(&pool, budget.as_deref()).await;
                pool.close().await;
                if error.is::<progress::Stopped>() {
                    eprintln!("{error}");
                    std::process::exit(130);
                }
                return Err(error);
            }
            let finalized = finalize_direct_bundle_pool(&pool, budget.as_deref()).await;
            if budget.is_some() {
                finalized.context("RRLS finalization failed; saved tiles retained")?;
            } else if let Err(e) = finalized {
                eprintln!(
                    "WARNING: failed finalizing tile bundle {}: {e:#}",
                    bundle_path.display()
                );
            }
            // Skipped tiles: everything else is saved; pruning waits for a complete run.
            if failures::skipped() > 0 {
                pool.close().await;
                failures::exit_if_incomplete(layer::phase_name(layer::current()));
            }
            // Every planned tile is in place: drop what the plan no longer covers.
            let layer = layer::current();
            let keep = prune::keep(
                prune_mode,
                prune::coverage(|z| layer::bounds(profile, z), max_zoom),
                || {
                    prune::coverage(
                        |z| layer::default_bounds_for(layer, profile, z),
                        layer::default_max_zoom(layer),
                    )
                },
            );
            let directory = bundle_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .to_path_buf();
            prune::prune_tiles(
                &pool,
                budget.as_deref(),
                &directory,
                keep.as_ref(),
                layer::phase_name(layer),
            )
            .await
            .context(
                "pruning failed part way; every remaining tile is intact, run again to finish",
            )?;
            let auto_vacuum = prune::pages(&pool).await?.3;
            let unique_blobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tile_blobs")
                .fetch_one(&pool)
                .await
                .unwrap_or(0);
            let total_tiles: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tiles")
                .fetch_one(&pool)
                .await
                .unwrap_or(0);
            pool.close().await;
            if prune::compact_requested() {
                if auto_vacuum == 2 {
                    println!(
                        "--compact: {} already gives freed space back; nothing to do.",
                        bundle_path.display()
                    );
                } else {
                    println!(
                        "--compact: rewriting {} with incremental vacuum",
                        bundle_path.display()
                    );
                    prune::compact(&bundle_path, budget.as_deref()).await?;
                }
            }
            println!(
                "tile bundle ready: {} ({} tiles, {} unique blobs)",
                bundle_path.display(),
                total_tiles,
                unique_blobs
            );
        }
    } else {
        let levels = scan::scan(
            vec![plan::job(layer::current(), profile, max_zoom, None)],
            scan::Depth::Keys,
        )
        .await?
        .remove(0);
        let progress = progress::Progress::start(progress::Phase {
            name: layer::phase_name(layer::current()),
            unit: "tiles",
            levels: levels.iter().map(plan::progress_level).collect(),
            disk: Some(tiles_root.clone()),
            reserve: storage::minimum_free_bytes()?,
        });
        let mut outcome = Ok(());
        for (index, level) in levels.into_iter().enumerate() {
            progress.begin_level(index);
            let z = level.z;
            if let Err(error) =
                fetch_tiles_for_zoom_async(z, level.pending, &tiles_root, &client, &progress).await
            {
                outcome = Err(if error.is::<progress::Stopped>() {
                    anyhow::Error::new(progress::Stopped)
                } else {
                    anyhow::anyhow!("map zoom {z} failed: {error}")
                });
                break;
            }
        }
        let last = progress.finish().await;
        if !crate::events::enabled() {
            println!("{}", last.plain_line());
        }
        if let Err(error) = outcome {
            if error.is::<progress::Stopped>() {
                eprintln!("{error}");
                std::process::exit(130);
            }
            return Err(error);
        }
        // Skipped tiles stay out of the bundle build until a complete run.
        failures::exit_if_incomplete(layer::phase_name(layer::current()));

        if should_build_bundle() {
            let bundle_path = bundle_path_for(&data_dir);
            build_tile_bundle_sqlite(&tiles_root, &bundle_path)
                .await
                .with_context(|| {
                    format!(
                        "building map bundle {}; saved tiles retained",
                        bundle_path.display()
                    )
                })?;
            if !should_keep_tiles() {
                match fs::remove_dir_all(&tiles_root) {
                    Ok(_) => {
                        println!(
                            "Removed tile directory after successful bundle build (set MAP_KEEP_TILES=1 to keep): {}",
                            tiles_root.display()
                        );
                    }
                    Err(e) => {
                        eprintln!(
                            "WARNING: failed removing tile directory {}: {e}",
                            tiles_root.display()
                        );
                    }
                }
            }
        } else {
            println!("Skipping tile bundle generation (MAP_BUILD_BUNDLE disabled).");
        }
    }

    println!("fetch_satellite_tiles_async: done populating satellite tiles.");
    Ok(())
}

/// Download satellite tiles at zoom level `z` into the legacy tile directory
/// (`--via-tiles`/`--no-bundle`); `coords` are the level's planned tiles.
async fn fetch_tiles_for_zoom_async(
    z: u32,
    coords: Vec<(u32, u32)>,
    tiles_root: &Path,
    client: &TileClient,
    progress: &progress::Progress,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if coords.is_empty() {
        return Ok(());
    }
    let (x_start, x_end, y_start, y_end) = bounds_tile_extent(&coords);
    progress.println(format!(
        "z={z}: fetching satellite tiles x=[{x_start}..={x_end}], y=[{y_start}..={y_end}], total={} tiles",
        coords.len()
    ));

    // Create the base z directory and every x directory once (no per-tile mkdir).
    let z_dir = tiles_root.join(format!("{z}"));
    fs::create_dir_all(&z_dir)?;
    let x_dirs: HashSet<u32> = coords.iter().map(|(x, _)| *x).collect();
    for x in x_dirs {
        let x_dir = z_dir.join(format!("{x}"));
        if let Err(e) = fs::create_dir_all(&x_dir) {
            progress.println(format!(
                "fetch_satellite_tiles_async: failed to create directory {}: {e}",
                x_dir.display()
            ));
        }
    }

    let start = std::time::Instant::now();
    let tally = LevelTally::default();
    // Always present (0: no cap) so a live cap from the session applies.
    let limiter = Some(Arc::new(BandwidthLimiter::new(
        max_bandwidth_mibps().unwrap_or(0.0),
    )));
    let pass = |coords: Vec<(u32, u32, u32)>| {
        let (z_dir, tally, limiter) = (&z_dir, &tally, limiter.as_ref());
        async move {
            let queues = TileQueues::default();
            stream::iter(coords)
                .take_while(|_| futures::future::ready(!progress::stop_requested()))
                .for_each_concurrent(max_concurrent(), |(x, y, round)| {
                    let queues = &queues;
                    async move {
                        let fetch = || async {
                            let _slot = live::slot().await;
                            fetch_tile_with_retries(
                                z,
                                x,
                                y,
                                z_dir,
                                client,
                                &tally.bytes,
                                progress.bar(),
                                limiter,
                                MAX_RETRY_ATTEMPTS,
                                layer::base_url(),
                                false,
                            )
                            .await
                        };
                        queues
                            .settle(z, x, y, round, fetch, || false, tally, progress)
                            .await;
                    }
                })
                .await;
            queues
        }
    };
    let terminal_failed = run_tile_passes(z, coords, pass, || false, progress).await;
    if progress::stop_requested() {
        return Err(progress::Stopped.into());
    }
    tally.finish(z, terminal_failed, start, progress)
}

async fn write_tile_atomic_async(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_tile_atomic_with_reserve(
        path,
        bytes,
        storage::minimum_free_bytes().map_err(std::io::Error::other)?,
    )
    .await
}

async fn write_tile_atomic_with_reserve(
    path: &Path,
    bytes: &[u8],
    reserve: u64,
) -> std::io::Result<()> {
    if bytes.len() > network::MAX_TILE_BYTES {
        return Err(std::io::Error::other(
            "tile exceeds bounded atomic-write size",
        ));
    }
    const WRITE_SLOTS: usize = 32;
    const WRITE_HEADROOM: u64 =
        WRITE_SLOTS as u64 * network::MAX_TILE_BYTES as u64 + 16 * 1024 * 1024;
    static WRITERS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    let _permit = WRITERS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(WRITE_SLOTS)))
        .acquire()
        .await
        .map_err(std::io::Error::other)?;
    let directory = path.parent().unwrap_or(Path::new("."));
    // Allow for every admitted atomic file write before consuming the disk
    // reserve. HTTP concurrency is independent of these bounded disk writes.
    storage::ensure_space(directory, reserve.saturating_add(WRITE_HEADROOM))
        .map_err(std::io::Error::other)?;
    let tmp_path = path.with_extension(format!(
        "{}.part",
        path.extension().unwrap().to_string_lossy()
    ));

    // Write into .part file
    async_fs::write(&tmp_path, bytes).await?;

    // Atomically replace final file
    async_fs::rename(&tmp_path, path).await?;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn fetch_tile_with_retries_to_db(
    z: u32,
    x: u32,
    y: u32,
    client: &TileClient,
    writer: &storage::BundleWriter,
    bytes_downloaded: &Arc<AtomicU64>,
    pb: Option<&ProgressBar>,
    limiter: Option<&Arc<BandwidthLimiter>>,
    max_attempts: u32,
    base_url: &str,
) -> TileOutcome {
    let url = layer::tile_url(base_url, z, x, y);

    let mut attempts: u32 = 0;
    loop {
        if writer.failed() {
            return TileOutcome::Exhausted;
        }
        if progress::stop_requested() {
            return TileOutcome::Cancelled;
        }
        attempts += 1;
        // Transient failures stay quiet. Keep the final cause for one useful
        // report only if this tile exhausts its bounded retry allowance.
        let fetched = tokio::select! {
            biased;
            () = progress::stopped() => return TileOutcome::Cancelled,
            fetched = fetch_valid_raster(client, &url) => fetched,
        };
        let failure = match fetched {
            Ok(resp) => {
                let status = resp.status;
                if status.is_success() {
                    let bytes = resp.bytes;
                    if let Some(lim) = limiter {
                        lim.throttle_bytes(bytes.len()).await;
                    }
                    bytes_downloaded.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    progress::counters().add_downloaded(bytes.len());
                    match writer.save(z, x, y, &bytes).await {
                        Ok(()) => {
                            progress::counters().add_written(bytes.len());
                            return TileOutcome::Complete;
                        }
                        Err(_) => return TileOutcome::Exhausted,
                    }
                } else if status.as_u16() == 404 {
                    return TileOutcome::Unavailable;
                } else if status.is_client_error() && status.as_u16() != 429 {
                    log_progress_error(
                        pb,
                        format!(
                            "fetch_satellite_tiles_async: skipping non-retryable HTTP {} for tile z={z}, x={x}, y={y}",
                            status.as_u16()
                        ),
                    );
                    return TileOutcome::Permanent;
                } else {
                    format!("HTTP {status}")
                }
            }
            Err(error) if error.is::<network::OversizedTile>() => {
                log_progress_error(
                    pb,
                    format!("tile z={z},x={x},y={y} exceeds512KiB; not retried"),
                );
                return TileOutcome::Permanent;
            }
            Err(error) => format!("request or response body: {error:#}"),
        };
        if attempts >= max_attempts {
            failures::note_reason(&format!("tile {z}/{x}/{y}"), &failure);
            log_progress_error(
                pb,
                format!(
                    "fetch_satellite_tiles_async: giving up on tile z={z}, x={x}, y={y} after {attempts} attempts: {failure}"
                ),
            );
            return TileOutcome::Exhausted;
        }
        let _retrying = progress::counters().retrying();
        tokio::select! {
            biased;
            () = progress::stopped() => return TileOutcome::Cancelled,
            () = sleep(Duration::from_millis(retry_backoff_ms(attempts, z, x, y))) => {}
        }
    }
}

/// Download the pending tiles of zoom `z` straight into the bundle through
/// the one bounded writer; `coords` come from the up-front plan (saved valid
/// tiles are already taken out).
async fn fetch_tiles_for_zoom_async_to_db(
    z: u32,
    coords: Vec<(u32, u32)>,
    pool: &SqlitePool,
    client: &TileClient,
    budget: Option<Arc<budget::DatasetBudget>>,
    progress: &progress::Progress,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if coords.is_empty() {
        return Ok(());
    }
    let (x_start, x_end, y_start, y_end) = bounds_tile_extent(&coords);
    progress.println(format!(
        "z={z}: fetching {} {} tiles directly to bundle x=[{x_start}..={x_end}], y=[{y_start}..={y_end}]",
        coords.len(),
        layer::label(),
    ));

    let directory = pool
        .connect_options()
        .get_filename()
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let reserve = storage::minimum_free_bytes()?;
    storage::ensure_space(&directory, reserve.saturating_add(16 * 1024 * 1024))?;

    let start = std::time::Instant::now();
    let tally = LevelTally::default();
    // Always present (0: no cap) so a live cap from the session applies.
    let limiter = Some(Arc::new(BandwidthLimiter::new(
        max_bandwidth_mibps().unwrap_or(0.0),
    )));
    let (writer, writer_task) =
        storage::spawn_with_budget(pool.clone(), directory, reserve, budget);
    let pass = |coords: Vec<(u32, u32, u32)>| {
        let (writer, tally, limiter) = (&writer, &tally, limiter.as_ref());
        async move {
            let queues = TileQueues::default();
            stream::iter(coords)
                .take_while(|_| {
                    futures::future::ready(!writer.failed() && !progress::stop_requested())
                })
                .for_each_concurrent(max_concurrent(), |(x, y, round)| {
                    let queues = &queues;
                    async move {
                        let fetch = || async {
                            let _slot = live::slot().await;
                            fetch_tile_with_retries_to_db(
                                z,
                                x,
                                y,
                                client,
                                writer,
                                &tally.bytes,
                                progress.bar(),
                                limiter,
                                MAX_RETRY_ATTEMPTS,
                                layer::base_url(),
                            )
                            .await
                        };
                        queues
                            .settle(z, x, y, round, fetch, || writer.failed(), tally, progress)
                            .await;
                    }
                })
                .await;
            queues
        }
    };
    let terminal_failed = run_tile_passes(z, coords, pass, || writer.failed(), progress).await;

    // Let every admitted batch commit before reporting anything.
    let writer_failure = writer.failure();
    drop(writer);
    writer_task.await?;
    if let Some(error) = writer_failure {
        return Err(
            anyhow::anyhow!("map bundle writer failed; saved tiles retained: {error}").into(),
        );
    }
    if progress::stop_requested() {
        return Err(progress::Stopped.into());
    }
    tally.finish(z, terminal_failed, start, progress)
}

/// Convert lon/lat (deg) to XYZ tile indices for Web Mercator at zoom `z`.
fn lonlat_to_tile(lon_deg: f64, lat_deg: f64, zoom: u32) -> (u32, u32) {
    let lat_rad = lat_deg.to_radians();
    let n = 2f64.powi(zoom as i32);

    let x = ((lon_deg + 180.0) / 360.0 * n).floor();
    let y = (1.0 - ((lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / PI)) / 2.0 * n;

    let max_idx = n - 1.0;
    let x = x.max(0.0).min(max_idx) as u32;
    let y = y.max(0.0).min(max_idx) as u32;

    (x, y)
}

fn tile_range_for_bounds(bounds: (f64, f64, f64, f64), z: u32) -> (u32, u32, u32, u32) {
    let (lon_min, lat_min, lon_max, lat_max) = bounds;
    let (x_min, y_max) = lonlat_to_tile(lon_min, lat_min, z);
    let (x_max, y_min) = lonlat_to_tile(lon_max, lat_max, z);
    (
        x_min.min(x_max),
        x_min.max(x_max),
        y_min.min(y_max),
        y_min.max(y_max),
    )
}

fn bounds_tile_extent(coords: &[(u32, u32)]) -> (u32, u32, u32, u32) {
    let mut x_min = u32::MAX;
    let mut x_max = 0u32;
    let mut y_min = u32::MAX;
    let mut y_max = 0u32;
    for (x, y) in coords {
        x_min = x_min.min(*x);
        x_max = x_max.max(*x);
        y_min = y_min.min(*y);
        y_max = y_max.max(*y);
    }
    (x_min, x_max, y_min, y_max)
}

#[cfg(test)]
#[path = "tests/bundle_database.rs"]
mod bundle_database_tests;

#[cfg(test)]
#[path = "tests/tile_retry.rs"]
mod tile_retry_tests;

#[cfg(test)]
#[path = "tests/map_pipeline.rs"]
mod map_pipeline_tests;

#[cfg(test)]
#[path = "tests/failure_policy.rs"]
mod failure_policy_tests;
