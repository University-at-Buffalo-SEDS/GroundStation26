//! The HTFP recorder queue. An accepted batch's DB writes wait here (bounded,
//! in order) and move into the station's DB queue only while that queue has
//! room above the half the station keeps for its own telemetry. The ingest
//! handler never waits for the recorder: a full queue is a 503 with
//! Retry-After, and a slow database only lets this queue grow.
use crate::state::AppState;
use crate::telemetry_db::DbQueueItem;
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// DB writes the queue holds (one per recorded row: about 55 s of a full
/// 290 samples/s stream with raw volts, over 3 min without them).
pub const MAX_QUEUED_WRITES: usize = 65_536;
/// How often the background drainer offers queued writes to the DB queue.
const DRAIN_INTERVAL: Duration = Duration::from_millis(10);

struct Queue {
    items: VecDeque<DbQueueItem>,
    capacity: usize,
    high_water: usize,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue {
    items: VecDeque::new(),
    capacity: MAX_QUEUED_WRITES,
    high_water: 0,
});

fn queue() -> MutexGuard<'static, Queue> {
    QUEUE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The queue as `GET /api/ingest/live/HTFP` reports it.
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq)]
pub struct RecorderQueue {
    /// Writes accepted but not yet handed to the station's DB queue.
    pub queued: usize,
    pub capacity: usize,
    /// The most writes queued at once since the station started.
    pub high_water: usize,
}

pub(super) fn snapshot() -> RecorderQueue {
    let q = queue();
    RecorderQueue {
        queued: q.items.len(),
        capacity: q.capacity,
        high_water: q.high_water,
    }
}

/// Free DB queue slots this ingest leaves for the station's telemetry.
pub(super) fn db_reserve(state: &AppState) -> usize {
    state.db_queue_tx.max_capacity() / 2
}

/// Queues all of `items` or none (false: no room, nothing queued).
pub(super) fn push(items: Vec<DbQueueItem>) -> bool {
    let mut q = queue();
    if q.capacity.saturating_sub(q.items.len()) < items.len() {
        return false;
    }
    q.items.extend(items);
    q.high_water = q.high_water.max(q.items.len());
    true
}

/// Moves queued writes, oldest first, into the station's DB queue while it
/// has room above the reserve; returns how many moved. Never waits.
pub(super) fn drain(state: &AppState) -> usize {
    let reserve = db_reserve(state);
    let mut q = queue();
    let mut moved = 0;
    while state.db_queue_tx.capacity() > reserve
        && let Some(item) = q.items.pop_front()
    {
        match state.db_queue_tx.try_send(item) {
            Ok(()) => moved += 1,
            Err(tokio::sync::mpsc::error::TrySendError::Full(item)) => {
                q.items.push_front(item);
                break;
            }
            // The DB worker is gone (shutdown): nothing can record it.
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                q.items.clear();
                break;
            }
        }
    }
    moved
}

/// The background drainer (spawned by the HTFP service).
pub(crate) async fn drainer(
    state: Arc<AppState>,
    mut shutdown_rx: tokio::sync::broadcast::Receiver<()>,
) {
    let mut tick = tokio::time::interval(DRAIN_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => break,
            _ = tick.tick() => {
                drain(&state);
            }
        }
    }
    // Hand over what still fits before the DB worker finishes.
    drain(&state);
}

#[cfg(test)]
pub(crate) fn reset_for_test(capacity: usize) {
    let mut q = queue();
    q.items.clear();
    q.capacity = capacity;
    q.high_water = 0;
}
