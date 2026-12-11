//! Passes over a level's tiles: each tile is fetched until it completes or
//! crate::failures decides what happens to it, and requeued tiles get
//! another pass.
use crate::*;

/// What one pass over a level's tiles left: tiles requeued for the next pass
/// (with how many budgets each used up) and tiles given up on.
#[derive(Default)]
pub(crate) struct TileQueues {
    pub(crate) requeued: AsyncMutex<Vec<(u32, u32, u32)>>,
    pub(crate) failed: AtomicU64,
}

impl TileQueues {
    /// Fetches one tile until it completes or crate::failures decides what
    /// happens to it after its retry budget is used up.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn settle<F, Fut>(
        &self,
        z: u32,
        x: u32,
        y: u32,
        mut round: u32,
        fetch: F,
        writer_failed: impl Fn() -> bool,
        tally: &LevelTally,
        progress: &progress::Progress,
    ) where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = TileOutcome>,
    {
        loop {
            let outcome = fetch().await;
            if outcome != TileOutcome::Exhausted {
                tally.record(outcome, progress);
                return;
            }
            if writer_failed() || progress::stop_requested() {
                // The level stops anyway; keep the tile for the next run.
                self.requeued.lock().await.push((x, y, round + 1));
                return;
            }
            let phase = layer::phase_name(layer::current());
            match failures::after_exhausted(
                phase,
                &format!("tile {z}/{x}/{y}"),
                MAX_RETRY_ATTEMPTS,
                round,
            )
            .await
            {
                failures::After::Retry => round += 1,
                failures::After::Requeue => {
                    self.requeued.lock().await.push((x, y, round + 1));
                    return;
                }
                failures::After::Skip => {
                    progress.failed(1);
                    return;
                }
                failures::After::Fail => {
                    self.failed.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                failures::After::Quit => return,
            }
        }
    }
}

/// Runs passes over a level until no tile is requeued (or the run stops);
/// returns the tiles given up on (the level then fails).
pub(crate) async fn run_tile_passes<F, Fut>(
    z: u32,
    coords: Vec<(u32, u32)>,
    pass: F,
    writer_failed: impl Fn() -> bool,
    progress: &progress::Progress,
) -> usize
where
    F: Fn(Vec<(u32, u32, u32)>) -> Fut,
    Fut: std::future::Future<Output = TileQueues>,
{
    let mut queue: Vec<(u32, u32, u32)> = coords.into_iter().map(|(x, y)| (x, y, 1)).collect();
    let mut terminal_failed = 0usize;
    loop {
        let left = pass(queue).await;
        terminal_failed += left.failed.load(Ordering::Relaxed) as usize;
        queue = left.requeued.into_inner();
        if queue.is_empty() || writer_failed() || progress::stop_requested() {
            break;
        }
        log_progress_error(
            progress.bar(),
            format!(
                "z={z}: another pass for {} tile(s) requeued after failing",
                queue.len()
            ),
        );
    }
    if terminal_failed > 0 {
        progress.failed(terminal_failed as u64);
        log_progress_error(
            progress.bar(),
            format!("z={z}: {terminal_failed} tiles still failed after their retries"),
        );
    }
    terminal_failed
}

/// Per-level outcome counts shared by both download modes.
#[derive(Default)]
pub(crate) struct LevelTally {
    pub(crate) bytes: Arc<AtomicU64>,
    done: AtomicU64,
    unavailable: AtomicU64,
    permanent: AtomicU64,
}

impl LevelTally {
    pub(crate) fn record(&self, outcome: TileOutcome, progress: &progress::Progress) {
        match outcome {
            TileOutcome::Complete => {
                self.done.fetch_add(1, Ordering::Relaxed);
                progress.unit_done();
            }
            TileOutcome::Unavailable => {
                self.unavailable.fetch_add(1, Ordering::Relaxed);
                self.done.fetch_add(1, Ordering::Relaxed);
                progress.unit_done();
            }
            TileOutcome::Permanent => {
                self.permanent.fetch_add(1, Ordering::Relaxed);
                progress.failed(1);
            }
            TileOutcome::Exhausted | TileOutcome::Cancelled => {}
        }
    }

    pub(crate) fn finish(
        &self,
        z: u32,
        exhausted: usize,
        start: std::time::Instant,
        progress: &progress::Progress,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let terminal_failed = exhausted + self.permanent.load(Ordering::Relaxed) as usize;
        if terminal_failed != 0 {
            return Err(anyhow::anyhow!(
                "{terminal_failed} tiles unresolved (permanent responses or exhausted retries); rerun to resume"
            )
            .into());
        }
        let elapsed_s = start.elapsed().as_secs_f64().max(0.001);
        let avg_mib_per_s =
            (self.bytes.load(Ordering::Relaxed) as f64 / elapsed_s) / (1024.0 * 1024.0);
        let unavailable = self.unavailable.load(Ordering::Relaxed);
        let available = self
            .done
            .load(Ordering::Relaxed)
            .saturating_sub(unavailable);
        progress.println(format!(
            "z={z} complete: {available} fetched, {unavailable} unavailable in {elapsed_s:.1}s at {avg_mib_per_s:.2} MiB/s"
        ));
        progress.level_finished();
        Ok(())
    }
}
