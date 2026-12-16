//! Deleting fire archive records (docs/apogee-planner.md section 9,
//! "Deleting a record"; the route is `data_delete`).
//!
//! A deleted record is remembered in `<data>/fire_archive/deleted.json` (its
//! id and its burn report id), so a shipped seed is not written back at the
//! next start and a later recompute of the capture's burn report does not
//! add it again.
use super::{
    DIR, FireRecord, LOCK, archive_dir, get, load_all, safe_id, save_record, write_atomic,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const DELETED_FILE: &str = "deleted.json";

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Deleted {
    ids: Vec<String>,
    burn_reports: Vec<String>,
}

fn read_deleted(data: &Path) -> Deleted {
    std::fs::read(archive_dir(data).join(DELETED_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Whether an administrator deleted the record with this id.
pub(crate) fn id_deleted(data: &Path, id: &str) -> bool {
    read_deleted(data).ids.iter().any(|d| d == id)
}

/// Whether an administrator deleted the record of this burn report.
pub(crate) fn burn_report_deleted(data: &Path, burn_report_id: &str) -> bool {
    read_deleted(data)
        .burn_reports
        .iter()
        .any(|d| d == burn_report_id)
}

/// Whether `id` can name a record (letters, digits, '-' and '_' only).
pub(crate) fn valid_id(id: &str) -> bool {
    safe_id(id)
}

/// What deleting one record removes and what it changes.
pub(crate) struct RecordPlan {
    pub record: FireRecord,
    /// The record's folder, `<data>/fire_archive/<id>` (checked: a real
    /// folder under the data folder, no link).
    pub folder: PathBuf,
    /// Whether the motor fit uses the record now.
    pub in_fit: bool,
    /// What deleting it does to the motor model (records in the fit only).
    pub consequence: Option<String>,
}

/// The record `id` and its folder. None: no such record (or an id that is
/// not a record id, or a folder that is a link or not where it belongs).
pub(crate) fn plan(data: &Path, id: &str) -> Option<RecordPlan> {
    if !safe_id(id) {
        return None;
    }
    let root = std::fs::canonicalize(data).ok()?;
    let folder = root.join(DIR).join(id);
    let meta = std::fs::symlink_metadata(&folder).ok()?;
    if !meta.is_dir() || std::fs::canonicalize(&folder).ok()? != folder {
        return None;
    }
    let record = get(data, id)?;
    let in_fit = record.in_fit;
    let consequence = in_fit.then(|| {
        let next = load_all(data)
            .into_iter()
            .find(|r| r.in_fit && r.id != record.id);
        match next {
            Some(n) => format!(
                "The motor model is fitted from this fire. Deleting it changes the planner's motor model: the fit falls back to the next accepted fire ({}{}).",
                n.label,
                if n.date.is_empty() {
                    String::new()
                } else {
                    format!(", {}", n.date)
                }
            ),
            None => "The motor model is fitted from this fire, the only accepted fire. Deleting it leaves the planner with no fitted motor: it uses the motor file alone until another fire is accepted.".to_string(),
        }
    });
    Some(RecordPlan {
        record,
        folder,
        in_fit,
        consequence,
    })
}

/// Removes the record's folder and remembers the deletion. The caller has
/// checked the plan and the confirmations.
pub(crate) fn delete(data: &Path, plan: &RecordPlan) -> std::io::Result<()> {
    let _guard = LOCK.lock().unwrap();
    let mut deleted = read_deleted(data);
    if !deleted.ids.contains(&plan.record.id) {
        deleted.ids.push(plan.record.id.clone());
    }
    if let Some(b) = &plan.record.burn_report_id
        && !deleted.burn_reports.contains(b)
    {
        deleted.burn_reports.push(b.clone());
    }
    std::fs::create_dir_all(archive_dir(data))?;
    let path = archive_dir(data).join(DELETED_FILE);
    let before = std::fs::read(&path).ok();
    write_atomic(
        &path,
        &serde_json::to_vec_pretty(&deleted).unwrap_or_default(),
    )?;
    if let Err(error) = std::fs::remove_dir_all(&plan.folder) {
        // Not removed: the deletion is not remembered either.
        let restored = match &before {
            Some(bytes) => write_atomic(&path, bytes),
            None => std::fs::remove_file(&path),
        };
        if let Err(e) = restored {
            log::warn!("fire archive: {DELETED_FILE} not rolled back: {e}");
        }
        return Err(error);
    }
    Ok(())
}

/// The records made from the capture `capture_id` (a recording id) or its
/// burn report `burn_report_id`.
pub(crate) fn records_of_capture(
    data: &Path,
    capture_id: &str,
    burn_report_id: &str,
) -> Vec<FireRecord> {
    load_all(data)
        .into_iter()
        .filter(|r| {
            r.capture_id.as_deref() == Some(capture_id)
                || r.burn_report_id.as_deref() == Some(burn_report_id)
        })
        .collect()
}

/// Before its capture is deleted: a record saved simulated whose capture
/// says hardware is stored real, so the record no longer needs the capture
/// to be served as the test fire it is (the review is kept).
pub(crate) fn detach_capture(data: &Path, capture_id: &str, burn_report_id: &str) {
    let _guard = LOCK.lock().unwrap();
    for served in records_of_capture(data, capture_id, burn_report_id) {
        let Some(mut stored) = super::read_record(&archive_dir(data).join(&served.id)) else {
            continue;
        };
        if stored.simulated && !served.simulated {
            stored.simulated = false;
            stored.quality_flags.retain(|f| f.code != "simulated");
            stored.review.exclude_from_fit = served.review.exclude_from_fit;
            if let Err(error) = save_record(data, &stored, None) {
                log::warn!(
                    "fire archive {}: not stored real before its capture was deleted: {error}",
                    stored.id
                );
            }
        }
    }
}
