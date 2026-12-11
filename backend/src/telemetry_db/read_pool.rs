//! Read-only connections to the live recording for the HTTP readers
//! (history reseed, alerts, latest valve state and GPS).
//!
//! The recording pool has one connection, owned by the DB worker that writes
//! every row. A reader on that pool held it for as long as it read: a native
//! UI reseed (`/api/recent` as NDJSON) kept its cursor open while streaming
//! tens of MB of history to a slow client, and the DB worker waited behind it
//! for seconds, its queue filled and the station dropped rows (the HTFP ingest
//! answered 503). WAL lets readers run beside the writer, so the readers get
//! their own pool on the same file and never take the writer's connection.
//! An in-memory database (no recording file) has no second connection: its
//! readers keep using the writer pool.
use super::*;
use sqlx::sqlite::SqliteConnectOptions;
use std::sync::Mutex;

/// Reader connections at once (one reseed, alerts, small lookups).
const MAX_READERS: u32 = 4;
/// Idle reader connections close after this (a recording rotates every few
/// minutes; its finalization needs them closed).
const IDLE: Duration = Duration::from_secs(30);

static READERS: Mutex<Option<(String, SqlitePool)>> = Mutex::new(None);

fn readers() -> std::sync::MutexGuard<'static, Option<(String, SqlitePool)>> {
    READERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether `path` names a recording file (not `sqlite::memory:`).
fn is_file(path: &str) -> bool {
    !path.is_empty() && !path.starts_with("sqlite:") && Path::new(path).is_file()
}

/// The pool HTTP readers use for the recording at `path`; `writer` when the
/// recording has no file.
pub fn reader(path: &str, writer: SqlitePool) -> SqlitePool {
    if !is_file(path) {
        return writer;
    }
    let mut guard = readers();
    if let Some((current, pool)) = guard.as_ref()
        && current == path
        && !pool.is_closed()
    {
        return pool.clone();
    }
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(MAX_READERS)
        .min_connections(0)
        .idle_timeout(Some(IDLE))
        .acquire_timeout(Duration::from_secs(10))
        .connect_lazy_with(options);
    if let Some((_, old)) = guard.replace((path.to_string(), pool.clone()))
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        runtime.spawn(async move { old.close().await });
    }
    pool
}

/// Closes the readers of the recording at `path` (before it is finalized),
/// waiting at most `wait` for a read in progress.
pub async fn close_for(path: &str, wait: Duration) {
    let pool = {
        let mut guard = readers();
        match guard.as_ref() {
            Some((current, _)) if current == path => guard.take().map(|(_, pool)| pool),
            _ => None,
        }
    };
    if let Some(pool) = pool
        && tokio::time::timeout(wait, pool.close()).await.is_err()
    {
        log::warn!("a history read still holds the recording {path}; finalizing beside it");
    }
}
