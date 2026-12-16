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

impl FireRecord {
    /// A measured burn record that shows no burn (total impulse or peak
    /// thrust under the burn limits). A record whose impulse was never
    /// measured (a seed or import without it) is not "no burn".
    pub(crate) fn no_burn(&self) -> bool {
        self.impulse_ns.is_some() && !self.burn_detected()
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
