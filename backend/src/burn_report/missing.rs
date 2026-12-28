//! A burn the station could not make a report of: named with the reason where
//! the report would be (`missing` in `GET /api/burn_reports`, a notification),
//! docs/apogee-planner.md section 8. Analysis only: the recording and its raw
//! channels are not touched; the reason is kept in the capture manifest's
//! `details.no_burn_report` (as `details.tank_pressure_source`) until a later
//! calculation gives a report.
use super::*;

pub(crate) const NO_BURN: &str = "no burn found (no valve open and no load-cell unloading)";
pub(crate) const NO_LOAD_CELLS: &str =
    "the main valve opened, but there is no usable load-cell data around it";
/// The capture manifest's detail that holds the reason, null once there is a report.
const DETAIL: &str = "no_burn_report";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Missing {
    /// The id the report would have.
    pub id: String,
    pub capture_id: Option<String>,
    pub capture_label: String,
    pub simulated: bool,
    pub reason: String,
    /// The same as a sentence, for every client to show as it is.
    pub text: String,
}

impl Missing {
    pub(crate) fn new(meta: &Meta, reason: String) -> Self {
        Self {
            id: meta.id.clone(),
            capture_id: meta.capture_id.clone(),
            capture_label: meta.capture_label.clone(),
            simulated: meta.simulated,
            text: format!("No burn report: {reason}. The recording and its raw data are kept."),
            reason,
        }
    }
}

/// Whether a burn lacks its report: not for a valve that opened without a
/// burn, and not for a flight, which has no load cells.
pub(crate) fn is_missed(reason: &str, mode: &str) -> bool {
    match reason {
        NO_BURN | thrust::NO_THRUST => false,
        NO_LOAD_CELLS => mode == "test_fire",
        _ => true,
    }
}

/// Keeps (or, with None, removes) the reason with the capture.
pub(crate) fn keep(folder: &Path, reason: Option<&str>) {
    if reason.is_none() && saved_reason(folder).is_none() {
        return;
    }
    if let Err(e) = crate::recording_store::board_sd::set_detail(folder, DETAIL, json!(reason)) {
        log::warn!("{}: {e}", folder.display());
    }
}

fn saved_reason(folder: &Path) -> Option<String> {
    let manifest = crate::recording_store::read_manifest(folder)?;
    Some(manifest.details.get(DETAIL)?.as_str()?.to_owned())
}

/// The capture folder's missing report; None when it has one or needs none.
pub(crate) fn read(folder: &Path) -> Option<Missing> {
    let manifest = crate::recording_store::read_manifest(folder)?;
    let reason = manifest.details.get(DETAIL)?.as_str()?.to_owned();
    if read_report(folder).is_some() {
        return None;
    }
    let meta = meta_for(&manifest, folder.file_name()?.to_str()?, 0);
    Some(Missing::new(&meta, reason))
}
