//! "Scanning existing map data": which planned tiles a bundle already holds,
//! shown live and done in parallel.
//!
//! Each zoom's planned tiles are cut into chunks of neighbouring columns; a
//! pool of read-only connections (WAL readers, so the station keeps reading
//! and nothing is locked) runs one primary-key range query per chunk,
//! `workers()` at a time. `Depth::Keys` reads tile keys only (instant even on
//! a large bundle with older, wider coverage: `--plan`); `Depth::Images` also
//! checks each saved image's header and trailer, as resume always has (the
//! run itself), which reads those images.
//!
//! The display matches the download's: an overall bar (tiles checked of all
//! planned, rate, ETA) and one bar per layer ("found N of M needed").
//! Off a terminal it prints the same numbers as plain lines. The download
//! display then starts with every found tile already counted as done.
use crate::progress::{count_text, eta_text};
use anyhow::Result;
use futures::stream::{self, StreamExt};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Planned tiles per query.
const CHUNK_TILES: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Depth {
    Keys,
    Images,
}

/// Parallel readers: the CPU count, at least 2, at most 8.
pub(crate) fn workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 8)
}

/// One layer's planned tiles, per zoom.
pub(crate) struct Job {
    pub name: &'static str,
    pub levels: Vec<(u32, HashSet<(u32, u32)>)>,
    /// The layer's bundle, if it exists yet.
    pub bundle: Option<std::path::PathBuf>,
    /// Saved tiles fetched before this are stale (crate::upgrade): needed again.
    pub cutoff: i64,
}

/// One zoom's outcome: planned count and the tiles still to fetch (sorted).
pub(crate) struct Level {
    pub z: u32,
    pub planned: u64,
    pub pending: Vec<(u32, u32)>,
}

/// Chunks of a zoom's planned tiles in column order. A chunk never spans a
/// gap between columns or rows (two coverage boxes), so its query rectangle
/// never takes in saved tiles between them (older, wider coverage).
pub(crate) fn chunks(planned: &HashSet<(u32, u32)>) -> Vec<Vec<(u32, u32)>> {
    let mut coords: Vec<(u32, u32)> = planned.iter().copied().collect();
    coords.sort_unstable();
    let mut out: Vec<Vec<(u32, u32)>> = Vec::new();
    for c in coords {
        let split = match out.last().and_then(|chunk| chunk.last()) {
            None => true,
            Some(&(x, y)) => {
                out.last().unwrap().len() >= CHUNK_TILES
                    || c.0 > x + 1
                    || (c.0 == x && c.1 > y + 1)
                    || (c.0 == x + 1 && !column_continues(out.last().unwrap(), c))
            }
        };
        if split {
            out.push(Vec::new());
        }
        out.last_mut().unwrap().push(c);
    }
    out
}

/// Whether the next column's first tile keeps the chunk's rows contiguous
/// (its column starts where the chunk's first column started).
fn column_continues(chunk: &[(u32, u32)], next: (u32, u32)) -> bool {
    let first_column = chunk[0].0;
    let start = chunk
        .iter()
        .take_while(|c| c.0 == first_column)
        .map(|c| c.1)
        .min()
        .unwrap_or(next.1);
    next.1 == start
}

/// A read-only pool for parallel scanning (WAL readers; never creates a file).
pub(crate) async fn reader(path: &Path, connections: usize) -> Result<SqlitePool> {
    Ok(SqlitePoolOptions::new()
        .max_connections(connections as u32)
        .connect_with(SqliteConnectOptions::new().filename(path).read_only(true))
        .await?)
}

/// The saved tiles of one chunk that count as present.
pub(crate) async fn found_in_chunk(
    pool: &SqlitePool,
    z: u32,
    chunk: &[(u32, u32)],
    depth: Depth,
    cutoff: i64,
) -> Result<HashSet<(u32, u32)>> {
    let wanted: HashSet<(u32, u32)> = chunk.iter().copied().collect();
    let (x0, x1) = (
        chunk.first().map_or(0, |c| c.0),
        chunk.last().map_or(0, |c| c.0),
    );
    let (y0, y1) = chunk
        .iter()
        .fold((u32::MAX, 0), |(lo, hi), c| (lo.min(c.1), hi.max(c.1)));
    let mut found = HashSet::new();
    match depth {
        Depth::Keys => {
            if cutoff > 0 {
                let has_fetched_at: Option<i64> = sqlx::query_scalar(
                    "SELECT 1 FROM pragma_table_info('tiles') WHERE name = 'fetched_at'",
                )
                .fetch_optional(pool)
                .await?;
                if has_fetched_at.is_none() {
                    // An older bundle has no fetch times: every row is older than the cutoff.
                    return Ok(found);
                }
            }
            let fresh = if cutoff > 0 {
                " AND fetched_at >= ?"
            } else {
                ""
            };
            let sql = format!(
                "SELECT x, y FROM tiles WHERE z = ? AND x BETWEEN ? AND ? AND y BETWEEN ? AND ?{fresh}"
            );
            let query = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(i64::from(z))
                .bind(i64::from(x0))
                .bind(i64::from(x1))
                .bind(i64::from(y0))
                .bind(i64::from(y1));
            let query = if cutoff > 0 {
                query.bind(cutoff)
            } else {
                query
            };
            let rows: Vec<(i64, i64)> = query.fetch_all(pool).await?;
            found.extend(
                rows.into_iter()
                    .filter_map(|(x, y)| Some((u32::try_from(x).ok()?, u32::try_from(y).ok()?)))
                    .filter(|c| wanted.contains(c)),
            );
        }
        Depth::Images => {
            let mut pending = wanted.clone();
            crate::remove_saved_coords(pool, z, &[(x0, x1, y0, y1)], &mut pending, cutoff).await?;
            found.extend(wanted.difference(&pending).copied());
        }
    }
    Ok(found)
}

/// A chunk's level index and the tiles it still needs.
type ChunkResult = (usize, Vec<(u32, u32)>);

struct Counters {
    planned: u64,
    checked: AtomicU64,
    found: AtomicU64,
}

/// Scans every job in parallel with the live display; returns each job's levels.
pub(crate) async fn scan(jobs: Vec<Job>, depth: Depth) -> Result<Vec<Vec<Level>>> {
    let workers = workers();
    let started = Instant::now();
    let counters: Vec<Arc<Counters>> = jobs
        .iter()
        .map(|j| {
            Arc::new(Counters {
                planned: j.levels.iter().map(|(_, p)| p.len() as u64).sum(),
                checked: AtomicU64::new(0),
                found: AtomicU64::new(0),
            })
        })
        .collect();
    let display = Display::start(&jobs, &counters, started, depth);
    let mut out = Vec::new();
    let mut failure = None;
    for (job, counter) in jobs.iter().zip(&counters) {
        let pool = match &job.bundle {
            Some(path) if path.is_file() => match reader(path, workers).await {
                Ok(pool)
                    if sqlx::query("SELECT 1 FROM tiles LIMIT 1")
                        .fetch_optional(&pool)
                        .await
                        .is_ok() =>
                {
                    Some(pool)
                }
                _ => None,
            },
            _ => None,
        };
        let mut levels = Vec::new();
        let mut tasks = Vec::new();
        for (index, (z, planned)) in job.levels.iter().enumerate() {
            levels.push(Level {
                z: *z,
                planned: planned.len() as u64,
                pending: Vec::new(),
            });
            for chunk in chunks(planned) {
                tasks.push((index, *z, chunk));
            }
        }
        let results: Vec<Result<ChunkResult>> = stream::iter(tasks)
            .map(|(index, z, chunk)| {
                let pool = pool.clone();
                let counter = counter.clone();
                let cutoff = job.cutoff;
                async move {
                    let found = match &pool {
                        Some(pool) => found_in_chunk(pool, z, &chunk, depth, cutoff).await?,
                        None => HashSet::new(),
                    };
                    counter
                        .found
                        .fetch_add(found.len() as u64, Ordering::Relaxed);
                    counter
                        .checked
                        .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    Ok((
                        index,
                        chunk.into_iter().filter(|c| !found.contains(c)).collect(),
                    ))
                }
            })
            .buffer_unordered(workers)
            .collect()
            .await;
        if let Some(pool) = pool {
            pool.close().await;
        }
        for result in results {
            match result {
                Ok((index, pending)) => levels[index].pending.extend(pending),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        for level in &mut levels {
            level.pending.sort_unstable();
        }
        out.push(levels);
    }
    display.finish(&jobs, &counters, started, workers);
    match failure {
        Some(error) => Err(error.context("scanning saved tiles failed; nothing was changed")),
        None => Ok(out),
    }
}

/// The scan screen (terminal) or plain lines.
struct Display {
    multi: Option<MultiProgress>,
    done: Arc<std::sync::atomic::AtomicBool>,
    ticker: Option<std::thread::JoinHandle<()>>,
}

fn bar(template: &str, len: u64) -> ProgressBar {
    let pb = ProgressBar::new(len.max(1));
    pb.set_style(
        ProgressStyle::with_template(template)
            .expect("valid template")
            .progress_chars("=> "),
    );
    pb
}

/// "checked/total pct ETA rate" for the overall scan line.
pub(crate) fn overall_text(checked: u64, total: u64, elapsed_s: f64) -> String {
    let rate = if elapsed_s > 0.0 {
        checked as f64 / elapsed_s
    } else {
        0.0
    };
    let eta = (checked > 0 && elapsed_s > 0.0)
        .then(|| total.saturating_sub(checked) as f64 * elapsed_s / checked as f64);
    let pct = if total == 0 {
        100.0
    } else {
        checked as f64 * 100.0 / total as f64
    };
    format!(
        "{}/{} {pct:5.1}%  ETA {}  {} tiles/s checked",
        count_text(checked),
        count_text(total),
        eta_text(eta),
        count_text(rate as u64)
    )
}

pub(crate) fn layer_text(found: u64, planned: u64) -> String {
    format!(
        "found {} of {} needed",
        count_text(found),
        count_text(planned)
    )
}

impl Display {
    fn start(jobs: &[Job], counters: &[Arc<Counters>], started: Instant, depth: Depth) -> Self {
        let what = match depth {
            Depth::Keys => "saved tile keys",
            Depth::Images => "saved tiles (image header and trailer)",
        };
        let total: u64 = counters.iter().map(|c| c.planned).sum();
        // --plan's stdout is read by download_map.py: draw on stderr then.
        let (tty, target) = if std::io::stdout().is_terminal() {
            (true, ProgressDrawTarget::stdout_with_hz(4))
        } else {
            (
                std::io::stderr().is_terminal(),
                ProgressDrawTarget::stderr_with_hz(4),
            )
        };
        let tty = tty && std::env::var_os("MAP_PROGRESS_PLAIN").is_none();
        eprintln!(
            "Scanning existing map data: {} planned tiles, checking {what} with {} parallel readers",
            count_text(total),
            workers()
        );
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let names: Vec<&'static str> = jobs.iter().map(|j| j.name).collect();
        let counters: Vec<Arc<Counters>> = counters.to_vec();
        let multi = tty.then(|| MultiProgress::with_draw_target(target));
        let bars = multi.as_ref().map(|multi| {
            let overall = multi.add(bar("{prefix:<15} [{bar:28.green/blue}] {wide_msg}", total));
            overall.set_prefix("scanning");
            let layers: Vec<ProgressBar> = names
                .iter()
                .zip(&counters)
                .map(|(name, c)| {
                    let pb = multi.add(bar(
                        "{prefix:<15} [{bar:28.cyan/blue}] {wide_msg}",
                        c.planned,
                    ));
                    pb.set_prefix(*name);
                    pb
                })
                .collect();
            (overall, layers)
        });
        let ticker = {
            let done = done.clone();
            let interval = std::env::var("MAP_PROGRESS_INTERVAL_S")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|s| *s > 0)
                .map(Duration::from_secs)
                .unwrap_or(Duration::from_secs(15));
            std::thread::spawn(move || {
                let mut last = Instant::now();
                while !done.load(Ordering::Relaxed) {
                    let checked: u64 = counters
                        .iter()
                        .map(|c| c.checked.load(Ordering::Relaxed))
                        .sum();
                    if crate::events::enabled() {
                        if last.elapsed() >= Duration::from_millis(250) {
                            crate::events::emit(&crate::session::protocol::Event::Scan(
                                crate::session::protocol::ScanSnap {
                                    checked,
                                    total,
                                    elapsed_s: started.elapsed().as_secs_f64(),
                                    layers: names
                                        .iter()
                                        .zip(&counters)
                                        .map(|(n, c)| {
                                            (
                                                (*n).to_owned(),
                                                c.found.load(Ordering::Relaxed),
                                                c.planned,
                                            )
                                        })
                                        .collect(),
                                },
                            ));
                            last = Instant::now();
                        }
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    let text = overall_text(checked, total, started.elapsed().as_secs_f64());
                    match &bars {
                        Some((overall, layers)) => {
                            overall.set_position(checked);
                            overall.set_message(text);
                            for (pb, c) in layers.iter().zip(&counters) {
                                pb.set_position(c.checked.load(Ordering::Relaxed));
                                pb.set_message(layer_text(
                                    c.found.load(Ordering::Relaxed),
                                    c.planned,
                                ));
                            }
                        }
                        None if last.elapsed() >= interval => {
                            let layers: Vec<String> = names
                                .iter()
                                .zip(&counters)
                                .map(|(n, c)| {
                                    format!(
                                        "{n} {}",
                                        layer_text(c.found.load(Ordering::Relaxed), c.planned)
                                    )
                                })
                                .collect();
                            eprintln!("scanning: {text} | {}", layers.join(" | "));
                            last = Instant::now();
                        }
                        None => {}
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        Self {
            multi,
            done,
            ticker: Some(ticker),
        }
    }

    fn finish(
        mut self,
        jobs: &[Job],
        counters: &[Arc<Counters>],
        started: Instant,
        workers: usize,
    ) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
        if let Some(multi) = &self.multi {
            let _ = multi.clear();
        }
        for (job, c) in jobs.iter().zip(counters) {
            eprintln!(
                "  {}: {}",
                job.name,
                layer_text(c.found.load(Ordering::Relaxed), c.planned)
            );
        }
        eprintln!(
            "Scan finished in {:.1} s with {workers} parallel readers.",
            started.elapsed().as_secs_f64()
        );
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(multi) = &self.multi {
            let _ = multi.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_cover_every_planned_tile_once_in_column_order() {
        let planned: HashSet<(u32, u32)> = (0..100)
            .flat_map(|x| (0..50).map(move |y| (x, y)))
            .collect();
        let chunks = chunks(&planned);
        assert!(
            chunks.len() <= 2 * 5000_usize.div_ceil(CHUNK_TILES),
            "{}",
            chunks.len()
        );
        let mut all: Vec<(u32, u32)> = chunks.concat();
        assert_eq!(all.len(), 5000);
        all.dedup();
        assert_eq!(all.len(), 5000);
        assert!(chunks.iter().all(|c| c.windows(2).all(|w| w[0] < w[1])));
        // Two boxes in different columns, or in the same columns at
        // different rows, never share a chunk (and so a query rectangle).
        let mut two: HashSet<(u32, u32)> =
            (0..4).flat_map(|x| (0..4).map(move |y| (x, y))).collect();
        two.extend((100..104).flat_map(|x| (0..4).map(move |y| (x, y))));
        two.extend((0..4).flat_map(|x| (50..54).map(move |y| (x, y))));
        let split = super::chunks(&two);
        for chunk in &split {
            let (x0, x1) = (chunk.first().unwrap().0, chunk.last().unwrap().0);
            let (y0, y1) = chunk
                .iter()
                .fold((u32::MAX, 0), |(lo, hi), c| (lo.min(c.1), hi.max(c.1)));
            let area = (u64::from(x1 - x0) + 1) * (u64::from(y1 - y0) + 1);
            assert!(area <= chunk.len() as u64 * 2, "{chunk:?}");
        }
        assert_eq!(split.concat().len(), two.len());
    }

    #[test]
    fn texts_show_found_of_needed_and_checked_of_total() {
        assert_eq!(layer_text(12_345, 45_450), "found 12,345 of 45,450 needed");
        let t = overall_text(500, 1000, 2.0);
        assert!(
            t.starts_with("500/1,000  50.0%  ETA 0h00m02s  250 tiles/s checked"),
            "{t}"
        );
        assert!(overall_text(0, 10, 0.0).contains("ETA --"));
        assert!(workers() >= 2 && workers() <= 8);
    }

    #[tokio::test]
    async fn parallel_scan_finds_saved_tiles_inside_the_plan_only() {
        let root = std::env::temp_dir().join(format!("gs-scan-{}", std::process::id()));
        let path = root.join("tiles.sqlite3");
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        let image = crate::raster::image();
        // Saved: three planned tiles (one broken) and one outside the plan.
        for (x, y) in [(0, 0), (5, 7), (4095, 3)] {
            crate::upsert_tile_to_bundle(&pool, 12, x, y, &image)
                .await
                .unwrap();
        }
        crate::upsert_tile_to_bundle(&pool, 12, 9, 9, b"<html>broken</html>")
            .await
            .unwrap();
        crate::upsert_tile_to_bundle(&pool, 12, 4000, 4000, &image)
            .await
            .unwrap();
        pool.close().await;
        let planned: HashSet<(u32, u32)> = (0..4096)
            .flat_map(|x| (0..10).map(move |y| (x, y)))
            .collect();
        let job = |bundle| Job {
            name: "imagery",
            levels: vec![(12, planned.clone())],
            bundle,
            cutoff: 0,
        };
        let keys = scan(vec![job(Some(path.clone()))], Depth::Keys)
            .await
            .unwrap();
        assert_eq!(keys[0][0].planned, 40_960);
        assert_eq!(keys[0][0].pending.len(), 40_960 - 4);
        let images = scan(vec![job(Some(path.clone()))], Depth::Images)
            .await
            .unwrap();
        assert_eq!(images[0][0].pending.len(), 40_960 - 3);
        assert!(images[0][0].pending.contains(&(9, 9)));
        assert!(images[0][0].pending.windows(2).all(|w| w[0] < w[1]));
        // No bundle yet: everything is pending and nothing is created.
        let absent = root.join("absent.sqlite3");
        let none = scan(vec![job(Some(absent.clone()))], Depth::Keys)
            .await
            .unwrap();
        assert_eq!(none[0][0].pending.len(), 40_960);
        assert!(!absent.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
