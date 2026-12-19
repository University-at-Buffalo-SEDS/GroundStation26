//! The fire archive list as the app shows it (docs/apogee-planner.md
//! section 9): records without a burn left out unless asked for, accepted
//! fires first, and the station's own plain-language text for each record
//! (`status_label`, `reason`).
use super::{FireRecord, MIN_BURN_IMPULSE_NS, NO_BURN_REASON, STATION_REVIEWER, load_all};
use std::path::Path;

/// The short status the app shows beside a record.
pub(crate) fn status_label(status: &str) -> &'static str {
    match status {
        "accepted" => "Accepted",
        "rejected" => "Rejected",
        _ => "Pending review",
    }
}

/// A chamber pressure peak at or above this, psig, is a burn whatever the
/// load cells read.
pub(crate) const CHAMBER_BURN_PSI: f64 = 30.0;
/// A burn time or detected burn phase at least this long, s, is a burn.
pub(crate) const MIN_BURN_TIME_S: f64 = 0.5;
/// This much fill lost between ignition and after, kg, is oxidiser flow.
pub(crate) const MIN_FILL_LOST_KG: f64 = 1.0;

impl FireRecord {
    /// Evidence of a burn other than the measured thrust: a valid chamber
    /// peak, a burn time or burn phases found from the traces (tank or
    /// chamber pressure), or the fill going down through the burn. Dead,
    /// flat or clamped load cells read about 0 N·s at a real fire.
    pub(crate) fn other_burn_evidence(&self) -> bool {
        let chamber = self.chamber_valid
            && self
                .chamber_peak_psi
                .is_some_and(|p| p.is_finite() && p >= CHAMBER_BURN_PSI);
        let timing = self.burn_time_s.is_some_and(|t| t >= MIN_BURN_TIME_S)
            || self.phases.as_ref().is_some_and(|p| {
                p.total_burn_s.is_some_and(|t| t >= MIN_BURN_TIME_S)
                    || p.transition_s.is_some()
                    || p.burnout_s.is_some()
                    || p.tank_empty_s.is_some()
            });
        let flow = matches!(
            (self.fill_kg, self.fill_after_kg),
            (Some(before), Some(after)) if before - after >= MIN_FILL_LOST_KG
        );
        chamber || timing || flow
    }
    /// A record that is surely no fire: the thrust was measured and shows no
    /// burn, nothing else shows one, and no administrator accepted it. A
    /// record whose impulse was never measured (a seed or import without it)
    /// or with any other burn evidence is not "no burn": it stays listed.
    pub(crate) fn no_burn(&self) -> bool {
        self.impulse_ns.is_some()
            && !self.burn_detected()
            && !self.other_burn_evidence()
            && self.review.status != "accepted"
    }
}

/// Words the station's own texts used that the app's reader does not need.
const PLAIN: &[(&str, &str)] = &[
    (" (excluded as in FlightForge's fire registry)", ""),
    (
        "KG1000 did not take load",
        "the large load cell did not take the load",
    ),
    ("KG1000 did not read", "the large load cell did not read"),
    ("KG1000", "the large load cell"),
    ("KG50", "the small load cell"),
];

/// `text` in sentence case with the jargon above replaced and a final stop.
pub(crate) fn sentence(text: &str) -> String {
    let mut out = text.trim().to_string();
    for (from, to) in PLAIN {
        out = out.replace(from, to);
    }
    let mut chars = out.chars();
    let mut out = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect::<String>(),
        None => return String::new(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

/// The station's plain-language reason for a record's status.
pub(crate) fn reason(r: &FireRecord) -> String {
    if r.no_burn() {
        return format!(
            "No burn was detected: the total impulse stayed under {MIN_BURN_IMPULSE_NS:.0} N·s."
        );
    }
    if !r.simulated && r.impulse_ns.is_some() && !r.burn_detected() {
        return "The load cells measured no thrust, but other data shows a burn (chamber pressure, burn timing or fill flow): check the load cells before accepting it.".into();
    }
    if r.simulated {
        return "Simulated data (simulated firmware or the flight sim) is never used as a fire."
            .into();
    }
    let stored = r.review.reason.trim();
    // A one-time migration's reason is served as the station ships it now.
    if r.review.reviewed_by.as_deref() == Some(super::upgrade::MIGRATION_REVIEWER)
        && let Some(m) = super::upgrade::shipped().into_iter().find(|m| m.id == r.id)
        && m.status == r.review.status
    {
        return sentence(&m.reason);
    }
    if !stored.is_empty() && stored != NO_BURN_REASON {
        return sentence(stored);
    }
    let lower_bound = r.quality_flags.iter().any(|f| f.code == "kg1000_no_load");
    let over_range = r
        .quality_flags
        .iter()
        .any(|f| f.code.ends_with("_over_range"));
    match r.review.status.as_str() {
        "accepted" if r.in_fit => "Used by the motor model.".into(),
        "accepted" if r.review.exclude_from_fit => {
            "Accepted, but kept out of the motor model.".into()
        }
        "accepted" => "Accepted, but the fill mass is missing, so the motor model cannot use it."
            .into(),
        "rejected" if lower_bound => {
            "The large load cell did not take the load, so only a lower bound of the impulse is known."
                .into()
        }
        "rejected" if r.review.reviewed_by.as_deref() == Some(STATION_REVIEWER) => {
            "Rejected by the station.".into()
        }
        "rejected" => "Rejected by an administrator.".into(),
        _ if lower_bound => "The large load cell did not take the load, so only a lower bound of the impulse is known. Waiting for an administrator's review.".into(),
        _ if over_range => "The thrust went over range, so only a lower bound of the impulse is known. Waiting for an administrator's review.".into(),
        _ => "Waiting for an administrator's review.".into(),
    }
}

/// The list order: accepted (newest first), then pending, then rejected.
fn rank(status: &str) -> u8 {
    match status {
        "accepted" => 0,
        "pending" => 1,
        _ => 2,
    }
}

/// The records `GET /api/fire_archive` serves: without the no-burn records
/// unless `include_no_burn`, accepted first, each group newest first.
pub(crate) fn list(data: &Path, include_no_burn: bool) -> Vec<FireRecord> {
    let mut out: Vec<FireRecord> = load_all(data)
        .into_iter()
        .filter(|r| include_no_burn || !r.no_burn())
        .collect();
    // `load_all` is newest first; a stable sort keeps that inside each group.
    out.sort_by_key(|r| rank(&r.review.status));
    out
}

/// Whether the recording a fire came from is still on the station (a plain
/// file at its id's place under the data directory). An id that does not
/// parse is no recording.
pub(crate) fn capture_exists(data: &Path, capture_id: &str) -> bool {
    crate::recording_store::RecordingId::parse(capture_id).is_some_and(|id| {
        std::fs::symlink_metadata(data.join(id.relative_path()))
            .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
    })
}

/// The records as `GET /api/fire_archive` serves them: a fire whose
/// recording was deleted (or never kept) keeps its own curves and figures,
/// but names no recording (`capture_id` null, `capture_missing` true), so no
/// client offers a download that cannot work. `capture_missing` is false
/// when the recording is there and absent when the fire never had one.
pub(crate) fn served(data: &Path, include_no_burn: bool) -> Vec<serde_json::Value> {
    list(data, include_no_burn)
        .into_iter()
        .map(|r| {
            let missing = r.capture_id.as_deref().map(|c| !capture_exists(data, c));
            let mut v = serde_json::to_value(&r).unwrap_or_default();
            if let Some(missing) = missing {
                if missing {
                    v["capture_id"] = serde_json::Value::Null;
                }
                v["capture_missing"] = serde_json::Value::Bool(missing);
            }
            v
        })
        .collect()
}
