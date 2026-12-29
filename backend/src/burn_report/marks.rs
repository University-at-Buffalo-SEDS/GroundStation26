//! Load-cell readings of a recorded fire marked unreliable
//! (docs/apogee-planner.md section 8.2).
//!
//! A fire archive record may list spans of a load cell's readings that are
//! known to be wrong (`FireRecord::unreliable_readings`), each with its
//! reason. The burn report of any recording of that fire (the capture, an
//! imported station recording, a replay) leaves those readings out: a fire
//! is matched by its ignition time, so the marks need no recording id and no
//! fire is named in code. Times are seconds from the burn report's ignition
//! reference.
//!
//! What leaving out means:
//! - `kg1000`: the readings are taken out of the curve like a rail, but
//!   without making their neighbours suspect. The peak thrust comes from the
//!   other readings. The curve bridges the span: at the start with the
//!   report's usual assumed ramp to the first trusted level (its impulse is
//!   counted in `startup_fill_impulse_ns` and weighted 60 % in the
//!   uncertainty), later by joining the trusted readings on each side. So
//!   the impulse is never built on a marked reading either.
//! - `kg50`: the readings are taken out before the KG50 level and its
//!   rolling median are formed; the unloading term joins the readings on
//!   each side.
//!
//! A mark with another channel or an empty span is not applied; the report's
//! flag says how many. GroundStation26 `backend/src/burn_report/marks.rs`;
//! the offline review (Seds-Ground-Station-Frontend) holds a copy.
use super::thrust::Flag;
use serde::{Deserialize, Serialize};

/// The channels a mark can name.
pub(crate) const KG1000: &str = "kg1000";
pub(crate) const KG50: &str = "kg50";
/// The report's flag naming the marks it applied.
pub(crate) const FLAG: &str = "readings_marked_unreliable";
/// A record's marks apply to a burn whose ignition reference lies this close
/// to the record's `ignition_ms`. Different sources of one fire put the
/// ignition up to a few hundred ms apart (the 11-16 seed and the report of
/// its recording: 114 ms); fires are hours apart.
pub(crate) const MATCH_MS: i64 = 2_000;

/// One span of one load cell's readings that is not trusted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnreliableReadings {
    /// `kg1000` or `kg50`.
    pub channel: String,
    /// The span, s from the burn report's ignition reference (both ends in).
    pub from_s: f64,
    pub to_s: f64,
    /// Why, in a sentence: shown in the report.
    pub reason: String,
    /// On a burn report only: the fire archive record the mark comes from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fire_id: Option<String>,
}

impl UnreliableReadings {
    fn usable(&self) -> bool {
        matches!(self.channel.as_str(), KG1000 | KG50)
            && self.from_s.is_finite()
            && self.to_s.is_finite()
            && self.from_s <= self.to_s
    }
    fn contains(&self, t: f64) -> bool {
        t >= self.from_s && t <= self.to_s
    }
}

/// The marks of one fire archive record.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct FireMarks {
    pub fire_id: String,
    pub ignition_ms: i64,
    pub readings: Vec<UnreliableReadings>,
}

/// The marks of the fire with ignition reference `t0` (network ms), each with
/// the record it comes from.
fn of_burn(marks: &[FireMarks], t0: i64) -> impl Iterator<Item = UnreliableReadings> + '_ {
    marks
        .iter()
        .filter(move |f| (f.ignition_ms - t0).abs() <= MATCH_MS)
        .flat_map(|f| {
            f.readings.iter().map(|m| UnreliableReadings {
                fire_id: Some(f.fire_id.clone()),
                ..m.clone()
            })
        })
}

/// The marks that apply to a burn with ignition reference `t0`.
pub(crate) fn for_burn(marks: &[FireMarks], t0: i64) -> Vec<UnreliableReadings> {
    of_burn(marks, t0)
        .filter(UnreliableReadings::usable)
        .collect()
}

/// That fire's marks that cannot be applied: another channel, or an empty
/// or not finite span. The report's flag counts them.
pub(crate) fn not_applied(marks: &[FireMarks], t0: i64) -> usize {
    of_burn(marks, t0).filter(|m| !m.usable()).count()
}

/// The spans of one channel, s from the ignition reference.
pub(crate) fn spans(marks: &[UnreliableReadings], channel: &str) -> Vec<(f64, f64)> {
    marks
        .iter()
        .filter(|m| m.channel == channel)
        .map(|m| (m.from_s, m.to_s))
        .collect()
}

/// Whether `t` lies in one of `spans`.
pub(crate) fn marked(spans: &[(f64, f64)], t: f64) -> bool {
    spans.iter().any(|(a, b)| t >= *a && t <= *b)
}

/// The report's flag for the marks it applied: per mark the channel, the
/// span, the readings in it the report left out and the reason, and how many
/// of the fire's marks could not be applied. `readings` gives a channel's
/// readings in the report window (s from ignition).
pub(crate) fn flag(
    marks: &[UnreliableReadings],
    not_applied: usize,
    readings: impl Fn(&str) -> Vec<f64>,
) -> Option<Flag> {
    if marks.is_empty() && not_applied == 0 {
        return None;
    }
    let skipped = if not_applied > 0 {
        format!(
            ". {not_applied} mark(s) of this fire were not applied: a mark needs the channel kg1000 or kg50 and from_s <= to_s"
        )
    } else {
        String::new()
    };
    if marks.is_empty() {
        return Some(Flag::new(
            FLAG,
            "warn",
            skipped.trim_start_matches(". ").to_owned(),
        ));
    }
    let fires: Vec<&str> = {
        let mut ids: Vec<&str> = marks.iter().filter_map(|m| m.fire_id.as_deref()).collect();
        ids.dedup();
        ids
    };
    let parts: Vec<String> = marks
        .iter()
        .map(|m| {
            let n = readings(&m.channel)
                .into_iter()
                .filter(|t| m.contains(*t))
                .count();
            format!(
                "{} readings T{:+.2} to T{:+.2} s ({n} left out): {}",
                m.channel.to_uppercase(),
                m.from_s,
                m.to_s,
                m.reason.trim().trim_end_matches('.')
            )
        })
        .collect();
    Some(Flag::new(
        FLAG,
        "warn",
        format!(
            "Readings marked unreliable for this fire (fire archive {}): {}. They are left out of the peak thrust, the curve and the impulse; the curve bridges each span (at the start, the assumed ramp to the first trusted reading, weighted 60 % in the uncertainty){skipped}",
            fires.join(", "),
            parts.join("; ")
        ),
    ))
}
