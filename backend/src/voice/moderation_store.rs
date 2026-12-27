//! Voice moderation kept across station restarts: each account's mute,
//! deafen and timed disable (with its absolute end, wall-clock ms) in the
//! station's auth database, next to the sessions it moderates.
//!
//! Loaded once, before the first voice connection or moderation request is
//! served (`VoiceState::ready`). Disables that ended while the station was
//! down are pruned at load and never come back. Kick fences stay in memory
//! only: they are an hour-long guard against a raced rejoin, not a ban.
//! A failed write is logged; the action still applies until the next restart.
use super::moderation::{Moderation, Stored};
use sqlx::SqlitePool;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

async fn ensure(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS voice_moderation (
            username TEXT PRIMARY KEY, muted INTEGER NOT NULL, deafened INTEGER NOT NULL,
            disabled_until_ms INTEGER, disabled_by TEXT NOT NULL DEFAULT '')",
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Reads the stored state into `moderation`, pruning disables that ended
/// (at `now_ms`) and rows left with nothing.
pub(crate) async fn load(db: &SqlitePool, moderation: &std::sync::Mutex<Moderation>) {
    if let Err(error) = try_load(db, moderation).await {
        log::warn!("voice moderation state not loaded: {error}");
    }
}

async fn try_load(
    db: &SqlitePool,
    moderation: &std::sync::Mutex<Moderation>,
) -> Result<(), sqlx::Error> {
    ensure(db).await?;
    let wall = now_ms();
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
    let rows: Vec<(String, bool, bool, Option<i64>, String)> = sqlx::query_as(
        "SELECT username, muted, deafened, disabled_until_ms, disabled_by FROM voice_moderation",
    )
    .fetch_all(db)
    .await?;
    let now = Instant::now();
    let mut moderation = moderation.lock().unwrap_or_else(|e| e.into_inner());
    for (user, muted, deafened, until_ms, by) in rows {
        moderation.restore(
            &user,
            Stored {
                muted,
                deafened,
                disabled_until_ms: until_ms,
                disabled_by: by,
            },
            wall,
            now,
        );
    }
    Ok(())
}

/// Writes one account's state (`None`: nothing left, the row goes).
pub(crate) async fn save(db: &SqlitePool, user: &str, stored: Option<Stored>) {
    let result = async {
        ensure(db).await?;
        match stored {
            Some(s) => sqlx::query(
                "INSERT INTO voice_moderation(username,muted,deafened,disabled_until_ms,disabled_by)
                 VALUES(?,?,?,?,?) ON CONFLICT(username) DO UPDATE SET muted=excluded.muted,
                 deafened=excluded.deafened, disabled_until_ms=excluded.disabled_until_ms,
                 disabled_by=excluded.disabled_by",
            )
            .bind(user)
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
    if let Err(error) = result {
        log::warn!("voice moderation state for {user} not stored: {error}");
    }
}
