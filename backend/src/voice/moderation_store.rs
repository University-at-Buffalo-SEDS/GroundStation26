//! Voice moderation kept across station restarts: each account's mute,
//! deafen and timed disable (with its absolute end, wall-clock ms) in the
//! station's auth database, next to the sessions it moderates.
//!
//! Loaded once, before the first voice connection or moderation request is
//! served (`VoiceState::ready`). Disables that ended while the station was
//! down are pruned at load and never come back. Kick fences stay in memory
//! only: they are an hour-long guard against a raced rejoin, not a ban.
//! A failed write is logged and reported (`save` returns `false`); the
//! action still applies in memory until the next restart.
use super::VoiceState;
use super::moderation::Stored;
use sqlx::SqlitePool;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// The station's corrected UTC in ms once its clock is synced (GPS, NTP,
/// or held after either); `None` before: the Pi has no real-time clock, so
/// the host clock at boot cannot judge a stored disable's end.
pub(crate) fn station_utc_ms() -> Option<i64> {
    let status = crate::telemetry_task::absolute_time_status();
    (status.source != crate::absolute_time::AbsoluteSource::Unsynced)
        .then(|| now_ms().saturating_add(status.correction_us / 1000))
}

async fn ensure(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS voice_moderation (
            username TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '',
            muted INTEGER NOT NULL, deafened INTEGER NOT NULL,
            disabled_until_ms INTEGER, disabled_by TEXT NOT NULL DEFAULT '')",
    )
    .execute(db)
    .await?;
    // A table from before the accounts file's spelling was kept.
    let columns: Vec<(String,)> =
        sqlx::query_as("SELECT name FROM pragma_table_info('voice_moderation')")
            .fetch_all(db)
            .await?;
    if !columns.iter().any(|(name,)| name == "name") {
        sqlx::query("ALTER TABLE voice_moderation ADD COLUMN name TEXT NOT NULL DEFAULT ''")
            .execute(db)
            .await?;
    }
    Ok(())
}

/// Reads the stored state into the station's moderation. Only the reads
/// can fail the load (tried again on the next request): ended disables are
/// dropped in memory (`Moderation::restore`), and creating or upgrading the
/// table and pruning its rows are best effort, so a database that has gone
/// read-only (a remount, a long-held write lock) still loads and enforces
/// the stored mutes and disables.
pub(crate) async fn load(state: &VoiceState) -> Result<(), sqlx::Error> {
    let result = try_load(state).await;
    if let Err(error) = &result {
        log::error!("voice moderation state not loaded (tried again on the next request): {error}");
    }
    result
}

async fn try_load(state: &VoiceState) -> Result<(), sqlx::Error> {
    let db = &state.app.auth_db;
    let wall = state
        .moderation
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .wall();
    let present: (i64,) = sqlx::query_as(
        "SELECT count(*) FROM sqlite_master WHERE type IN ('table','view') AND name='voice_moderation'",
    )
    .fetch_one(db)
    .await?;
    let rows: Vec<(String, String, bool, bool, Option<i64>, String)> = if present.0 == 0 {
        Vec::new()
    } else {
        let columns: Vec<(String,)> =
            sqlx::query_as("SELECT name FROM pragma_table_info('voice_moderation')")
                .fetch_all(db)
                .await?;
        // A table from before the accounts file's spelling was kept.
        let query = if columns.iter().any(|(name,)| name == "name") {
            "SELECT username, name, muted, deafened, disabled_until_ms, disabled_by FROM voice_moderation"
        } else {
            "SELECT username, '', muted, deafened, disabled_until_ms, disabled_by FROM voice_moderation"
        };
        sqlx::query_as(query).fetch_all(db).await?
    };
    {
        let now = Instant::now();
        let mut moderation = state.moderation.lock().unwrap_or_else(|e| e.into_inner());
        for (user, name, muted, deafened, until_ms, by) in rows {
            moderation.restore(
                &user,
                Stored {
                    name,
                    muted,
                    deafened,
                    disabled_until_ms: until_ms,
                    disabled_by: by,
                },
                wall,
                now,
            );
        }
    }
    super::stream_cut::load(state).await?;
    // Ended disables are judged (and tidied) only with a synced clock.
    if let Some(wall) = wall {
        if let Err(error) = prune(state, wall).await {
            log::warn!("voice moderation: stored rows not tidied (they stay ignored): {error}");
        }
    }
    Ok(())
}

/// Drops ended disables and empty rows from the table (best effort).
async fn prune(state: &VoiceState, wall: i64) -> Result<(), sqlx::Error> {
    let db = &state.app.auth_db;
    ensure_once(state).await?;
    sqlx::query(
        "UPDATE voice_moderation SET disabled_until_ms=NULL, disabled_by=''
         WHERE disabled_until_ms IS NOT NULL AND disabled_until_ms<=?",
    )
    .bind(wall)
    .execute(db)
    .await?;
    sqlx::query(
        "DELETE FROM voice_moderation WHERE muted=0 AND deafened=0 AND disabled_until_ms IS NULL",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Creates or upgrades the table once per station run (tried again after a
/// failure).
async fn ensure_once(state: &VoiceState) -> Result<(), sqlx::Error> {
    state
        .store_ready
        .get_or_try_init(|| ensure(&state.app.auth_db))
        .await
        .map(|_| ())
}

/// Writes one account's state (`None`: nothing left, the row goes), under
/// its `moderation::key`; `false` (logged) when the database refused it.
pub(crate) async fn save(state: &VoiceState, user: &str, stored: Option<Stored>) -> bool {
    let db = &state.app.auth_db;
    let user = &super::moderation::key(user);
    let result = async {
        ensure_once(state).await?;
        match stored {
            Some(s) => sqlx::query(
                "INSERT INTO voice_moderation(username,name,muted,deafened,disabled_until_ms,disabled_by)
                 VALUES(?,?,?,?,?,?) ON CONFLICT(username) DO UPDATE SET name=excluded.name, muted=excluded.muted,
                 deafened=excluded.deafened, disabled_until_ms=excluded.disabled_until_ms,
                 disabled_by=excluded.disabled_by",
            )
            .bind(user)
            .bind(s.name)
            .bind(s.muted)
            .bind(s.deafened)
            .bind(s.disabled_until_ms)
            .bind(s.disabled_by)
            .execute(db)
            .await
            .map(|_| ()),
            None => sqlx::query("DELETE FROM voice_moderation WHERE username=?")
                .bind(user)
                .execute(db)
                .await
                .map(|_| ()),
        }
    }
    .await;
    match result {
        Ok(()) => true,
        Err(error) => {
            log::warn!("voice moderation state for {user} not stored: {error}");
            false
        }
    }
}
