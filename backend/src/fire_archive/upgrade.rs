//! Start-up review changes of the fire archive (docs/apogee-planner.md
//! section 9):
//!
//! - **No burn**: a pending record without a burn is rejected by the station
//!   with the reason "no burn detected" ([`super::auto_review_burn`]).
//! - **Review migrations**: `config/fire_archive_seed/review_migrations.json`
//!   lists one-time review changes keyed by archive id. Each is applied once
//!   per station, only to a record that exists and that no administrator has
//!   reviewed (unreviewed, or reviewed by the seed or the station), and is
//!   then remembered in `<data>/fire_archive/review_migrations.json` so a
//!   later review is never overwritten. A station without the record is not
//!   changed. No fire id or value is written in code.
use super::{LOCK, STATION_REVIEWER, archive_dir, read_record, save_record, write_atomic};
use serde::Deserialize;
use std::path::Path;

const MIGRATIONS: &str = include_str!("../../config/fire_archive_seed/review_migrations.json");
/// Under the archive folder: the migration ids already applied (a file, so
/// the record listing skips it).
const APPLIED_FILE: &str = "review_migrations.json";
/// Who a migrated review names.
pub(crate) const MIGRATION_REVIEWER: &str = "upgrade";

/// Whether a person (an administrator's review) decided this review, not the
/// seed, the station or an upgrade.
pub(crate) fn by_administrator(review: &super::Review) -> bool {
    review
        .reviewed_by
        .as_deref()
        .is_some_and(|who| !matches!(who, "seed" | STATION_REVIEWER | MIGRATION_REVIEWER))
}

#[derive(Deserialize)]
struct Migrations {
    migrations: Vec<Migration>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct Migration {
    pub id: String,
    pub status: String,
    #[serde(default)]
    pub reason: String,
}

pub(super) fn shipped() -> Vec<Migration> {
    serde_json::from_str::<Migrations>(MIGRATIONS)
        .map(|m| m.migrations)
        .unwrap_or_default()
}

/// Runs both passes with the shipped migrations; returns one line per change.
pub(crate) fn run(data: &Path, now_ms: i64) -> std::io::Result<Vec<String>> {
    run_with(data, &shipped(), now_ms)
}

pub(crate) fn run_with(
    data: &Path,
    migrations: &[Migration],
    now_ms: i64,
) -> std::io::Result<Vec<String>> {
    let _guard = LOCK.lock().unwrap();
    let mut out = Vec::new();
    let dir = archive_dir(data);
    let applied_path = dir.join(APPLIED_FILE);
    let mut applied: Vec<String> = std::fs::read(&applied_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let before = applied.len();
    for m in migrations {
        if applied.contains(&m.id)
            || !matches!(m.status.as_str(), "accepted" | "rejected" | "pending")
        {
            continue;
        }
        let Some(mut record) = read_record(&dir.join(&m.id)) else {
            continue;
        };
        super::real_source(data, &mut record);
        let by_admin = by_administrator(&record.review);
        if !by_admin && record.id == m.id {
            // An accept needs a real burn; the migration does not override that.
            let refuse = m.status == "accepted" && (record.simulated || !record.burn_detected());
            if !refuse {
                let from = record.review.status.clone();
                record.review.status = m.status.clone();
                record.review.exclude_from_fit = m.status == "rejected";
                record.review.reason = m.reason.clone();
                record.review.reviewed_by = Some(MIGRATION_REVIEWER.into());
                record.review.reviewed_ms = Some(now_ms);
                save_record(data, &record, None)?;
                out.push(format!(
                    "Fire archive {}: review {from}→{} at upgrade ({}).",
                    m.id, m.status, m.reason
                ));
            }
        }
        applied.push(m.id.clone());
    }
    if applied.len() != before {
        std::fs::create_dir_all(&dir)?;
        write_atomic(
            &applied_path,
            &serde_json::to_vec_pretty(&applied).unwrap_or_default(),
        )?;
    }
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let Some(mut record) = read_record(&entry.path()) else {
            continue;
        };
        if super::auto_review_burn(&mut record, now_ms) {
            save_record(data, &record, None)?;
            out.push(format!(
                "Fire archive {}: review {} by the station ({}).",
                record.id,
                record.review.status,
                if record.review.reason.is_empty() {
                    "a burn is detected now"
                } else {
                    record.review.reason.as_str()
                }
            ));
        }
    }
    Ok(out)
}
