//! Keeping saved imagery/terrain tiles current instead of piling up.
//!
//! Each tile bundle records its tile source in `metadata(key, value)`
//! (`source`, `source_since`) and every newly written tile its fetch time in
//! `tiles.fetched_at` (Unix seconds; NULL for tiles written by older
//! downloaders). A saved tile is **stale** when it was fetched before the
//! cutoff, which is the later of:
//! - `source_since`: when the bundle's tile source last changed (a different
//!   URL than this downloader's means every older tile is refetched in place);
//! - `MAP_REFRESH_OLDER_THAN_DAYS` (`download_map.py --refresh-older-than DAYS`).
//!
//! Stale tiles stay in the plan's pending set like missing ones; the old image
//! is kept until its replacement commits (`INSERT OR REPLACE`), so the station
//! never loses a tile mid-upgrade. Bundles from before this metadata existed
//! are stamped with the current source and no forced refresh (every earlier
//! downloader used the same source URLs).
use anyhow::{Context, Result};
use sqlx::SqlitePool;

/// Unix seconds now.
pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// MAP_REFRESH_OLDER_THAN_DAYS as a cutoff (0 = no age-based refresh).
pub(crate) fn refresh_cutoff(value: Option<&str>, now: i64) -> Result<i64> {
    let Some(raw) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(0);
    };
    let days: f64 = raw
        .parse()
        .ok()
        .filter(|d: &f64| d.is_finite() && *d >= 0.0)
        .context("MAP_REFRESH_OLDER_THAN_DAYS must be a nonnegative number of days")?;
    Ok(now.saturating_sub((days * 86_400.0) as i64).max(1))
}

pub(crate) fn configured_refresh_cutoff() -> Result<i64> {
    refresh_cutoff(
        std::env::var("MAP_REFRESH_OLDER_THAN_DAYS").ok().as_deref(),
        now(),
    )
}

/// Whether a saved tile must be refetched.
pub(crate) fn is_stale(fetched_at: Option<i64>, cutoff: i64) -> bool {
    cutoff > 0 && fetched_at.is_none_or(|t| t < cutoff)
}

/// The effective cutoff for a bundle whose recorded source is `recorded`
/// (since `since`), downloading from `current`.
pub(crate) fn cutoff(
    recorded: Option<&str>,
    since: i64,
    current: &str,
    refresh: i64,
    now: i64,
) -> i64 {
    let source = match recorded {
        Some(old) if old != current => now,
        _ => since,
    };
    source.max(refresh)
}

async fn metadata(pool: &SqlitePool, key: &str) -> Result<Option<String>> {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'metadata'",
    )
    .fetch_optional(pool)
    .await?;
    if exists.is_none() {
        return Ok(None);
    }
    Ok(
        sqlx::query_scalar("SELECT value FROM metadata WHERE key = ?")
            .bind(key)
            .fetch_optional(pool)
            .await?,
    )
}

/// Reads the cutoff without writing (for `--plan`).
pub(crate) async fn read_cutoff(pool: &SqlitePool, current: &str, refresh: i64) -> Result<i64> {
    let recorded = metadata(pool, "source").await?;
    let since = metadata(pool, "source_since")
        .await?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    Ok(cutoff(recorded.as_deref(), since, current, refresh, now()))
}

/// Records the current source (stamping legacy bundles) and returns the
/// cutoff for this run. One small transaction.
pub(crate) async fn prepare(
    pool: &SqlitePool,
    budget: Option<&crate::budget::DatasetBudget>,
    current: &str,
    refresh: i64,
) -> Result<i64> {
    let recorded = metadata(pool, "source").await?;
    let since: i64 = metadata(pool, "source_since")
        .await?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let now = now();
    let effective = cutoff(recorded.as_deref(), since, current, refresh, now);
    let since = match recorded.as_deref() {
        Some(old) if old != current => {
            println!(
                "Tile source changed ({old} -> {current}): every saved tile will be refetched and replaced in place; old tiles stay until each replacement commits."
            );
            now
        }
        _ => since,
    };
    if recorded.as_deref() != Some(current) {
        if let Some(budget) = budget {
            budget.checkpoint(pool).await?;
        }
        let mut tx = pool.begin().await?;
        for (key, value) in [
            ("source", current.to_string()),
            ("source_since", since.to_string()),
        ] {
            sqlx::query("INSERT OR REPLACE INTO metadata (key, value) VALUES (?, ?)")
                .bind(key)
                .bind(value)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if let Some(budget) = budget {
            budget.checkpoint(pool).await?;
        }
    }
    if refresh > 0 {
        println!(
            "Refreshing saved tiles fetched before {} (MAP_REFRESH_OLDER_THAN_DAYS); tiles from older downloaders count as older.",
            refresh
        );
    }
    Ok(effective)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staleness_follows_the_source_and_the_refresh_age() {
        let now = 1_000_000;
        // Same source, no refresh: nothing is stale, legacy NULL included.
        assert_eq!(cutoff(Some("a"), 0, "a", 0, now), 0);
        assert!(!is_stale(None, 0));
        assert!(!is_stale(Some(5), 0));
        // A legacy bundle with no recorded source is assumed current.
        assert_eq!(cutoff(None, 0, "a", 0, now), 0);
        // A new source makes everything fetched before now stale.
        let c = cutoff(Some("old"), 0, "new", 0, now);
        assert_eq!(c, now);
        assert!(is_stale(Some(now - 1), c));
        assert!(is_stale(None, c));
        assert!(!is_stale(Some(now), c));
        // After the switch was recorded, tiles refetched since are current.
        assert_eq!(cutoff(Some("new"), now, "new", 0, now + 50), now);
        // The refresh age wins when it is later.
        let refresh = refresh_cutoff(Some("2"), now).unwrap();
        assert_eq!(refresh, now - 172_800);
        assert_eq!(cutoff(Some("a"), 10, "a", refresh, now), refresh);
        assert!(is_stale(Some(refresh - 1), refresh) && !is_stale(Some(refresh), refresh));
        assert_eq!(refresh_cutoff(None, now).unwrap(), 0);
        assert_eq!(refresh_cutoff(Some(" "), now).unwrap(), 0);
        assert_eq!(refresh_cutoff(Some("0"), now).unwrap(), now);
        assert!(refresh_cutoff(Some("-1"), now).is_err());
        assert!(refresh_cutoff(Some("x"), now).is_err());
    }

    #[tokio::test]
    async fn prepare_stamps_legacy_bundles_and_detects_a_source_change() {
        let root = std::env::temp_dir().join(format!("gs-upgrade-{}", std::process::id()));
        let path = root.join("tiles.sqlite3");
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        assert_eq!(read_cutoff(&pool, "https://a", 0).await.unwrap(), 0);
        assert_eq!(prepare(&pool, None, "https://a", 0).await.unwrap(), 0);
        assert_eq!(
            metadata(&pool, "source").await.unwrap().as_deref(),
            Some("https://a")
        );
        let before = now();
        let c = prepare(&pool, None, "https://b", 0).await.unwrap();
        assert!(c >= before);
        // Interrupted and run again: the same cutoff, not a fresh one.
        assert_eq!(read_cutoff(&pool, "https://b", 0).await.unwrap(), c);
        assert_eq!(prepare(&pool, None, "https://b", 0).await.unwrap(), c);
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn stale_tiles_are_queued_kept_until_replaced_and_then_current() {
        let root = std::env::temp_dir().join(format!("gs-upgrade-stale-{}", std::process::id()));
        let path = root.join("tiles.sqlite3");
        let pool = crate::init_direct_bundle_pool(&path, true).await.unwrap();
        let old = crate::raster::image();
        crate::upsert_tile_to_bundle(&pool, 3, 1, 1, &old)
            .await
            .unwrap();
        crate::upsert_tile_to_bundle(&pool, 3, 2, 2, &old)
            .await
            .unwrap();
        sqlx::query("UPDATE tiles SET fetched_at = 100 WHERE x = 1")
            .execute(&pool)
            .await
            .unwrap();
        let pending = || std::collections::HashSet::from([(1, 1), (2, 2)]);
        // No cutoff: both saved tiles count (the legacy NULL one too).
        let mut p = pending();
        crate::remove_saved_coords(&pool, 3, &[crate::plan::ALL], &mut p, 0)
            .await
            .unwrap();
        assert!(p.is_empty());
        // Cutoff 200: the tile from 100 and the legacy NULL tile are stale.
        let mut p = pending();
        crate::remove_saved_coords(&pool, 3, &[crate::plan::ALL], &mut p, 200)
            .await
            .unwrap();
        assert_eq!(p, pending());
        // The old image is still served until the replacement commits.
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tiles")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 2);
        let (writer, task) = crate::storage::spawn(pool.clone(), root.clone(), 0);
        let mut new = old.clone();
        let middle = new.len() / 2;
        new[middle] ^= 0x5a;
        writer.save(3, 1, 1, &new).await.unwrap();
        drop(writer);
        task.await.unwrap();
        let (image, at): (Vec<u8>, i64) = sqlx::query_as("SELECT b.image, t.fetched_at FROM tiles t JOIN tile_blobs b ON b.id = t.blob_id WHERE t.x = 1").fetch_one(&pool).await.unwrap();
        assert_eq!(image, new);
        assert!(at >= now() - 5);
        let mut p = pending();
        crate::remove_saved_coords(&pool, 3, &[crate::plan::ALL], &mut p, 200)
            .await
            .unwrap();
        assert_eq!(p, std::collections::HashSet::from([(2, 2)]));
        pool.close().await;
        std::fs::remove_dir_all(&root).unwrap();
    }
}
