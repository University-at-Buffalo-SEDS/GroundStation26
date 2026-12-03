//! The HTFP's pressure role and the one combustion chamber (CC) pressure
//! source rule (docs/integration/htfp-live-ingest.md section 3.1,
//! docs/integration/external-board-sd-format.md section 6.1).
//!
//! The HTFP has one PT. Its `pressure_role` says what it measures: the ox
//! tank (`ox_tank`, a tank PT candidate under `crate::tank_source`), the
//! combustion chamber (`chamber`, a chamber PT candidate under this rule) or
//! nothing (`off`).
//!
//! A fire uses exactly one chamber PT: the DAQ's when it is installed and
//! healthy, else the HTFP's (role `chamber`), else the DAQ's anyway, marked
//! suspect. The two are never summed or averaged; the other one stays
//! recorded and shown as the secondary trace. Two adapters apply it, like the
//! tank rule's:
//!
//! * live, per fire as it happens: `htfp_live/chamber_source.rs`;
//! * after the fire, on the merged files: [`select`], called by the burn
//!   report.
//!
//! Display and record only: the HTFP chamber value never feeds Abort,
//! automatic abort, the DAQ's dead chamber PT check, sequencing or any other
//! automatic decision, and nothing here changes what those use.
//!
//! std and serde only: the UI's offline review keeps an exact copy
//! (`scripts/check_review_port.py` in the UI repository).
use serde::{Deserialize, Serialize};

/// `source` values: `daq` | `htfp` | `none`.
pub const DAQ: &str = "daq";
pub const HTFP: &str = "htfp";
pub const NONE: &str = "none";

/// The judged span of the burn report, as the tank rule's: from this long
/// before ignition ...
pub const BEFORE_IGNITION_MS: i64 = 1_500;
/// ... to this long after the burn, and at least [`MIN_SPAN_MS`] in all.
pub const AFTER_BURN_MS: i64 = 1_000;
pub const MIN_SPAN_MS: i64 = 3_000;
/// No reading for longer than this: absent.
pub const ABSENT_MS: i64 = 1_000;
/// A chamber PT whose burn peak is no more than this above its pre-ignition
/// level shows no pressure rise: no signal (the burn report's
/// `chamber_pt_invalid`).
pub const RISE_MIN_PSI: f64 = 5.0;

/// What the HTFP's one PT measures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureRole {
    #[default]
    OxTank,
    Chamber,
    Off,
}

impl PressureRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OxTank => "ox_tank",
            Self::Chamber => "chamber",
            Self::Off => "off",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "ox_tank" => Some(Self::OxTank),
            "chamber" => Some(Self::Chamber),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// The older flag this role implies: the HTFP is not a tank PT candidate.
    pub fn tank_pressure_disabled(self) -> bool {
        self != Self::OxTank
    }

    /// The role a sender means. Absent, it is `ox_tank`, unless
    /// `tank_pressure_disabled` is true (then `off`). When both are given,
    /// `tank_pressure_disabled` must equal `role != ox_tank`.
    pub fn resolve(
        role: Option<Self>,
        tank_pressure_disabled: Option<bool>,
    ) -> Result<Self, String> {
        match (role, tank_pressure_disabled) {
            (Some(role), Some(disabled)) if disabled != role.tank_pressure_disabled() => {
                Err(format!(
                    "tank_pressure_disabled={disabled} contradicts pressure_role={}: tank_pressure_disabled must be {} for that role (or leave it out)",
                    role.as_str(),
                    role.tank_pressure_disabled()
                ))
            }
            (Some(role), _) => Ok(role),
            (None, Some(true)) => Ok(Self::Off),
            (None, _) => Ok(Self::OxTank),
        }
    }
}

/// The health of one chamber PT source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Healthy,
    /// No reading for more than 1 s.
    Absent,
    /// DAQ only: the station's setting says no chamber PT is connected.
    NotInstalled,
    /// HTFP only: its `pressure_role` is not `chamber`.
    DisabledAtSource,
    /// No signal: live, the DAQ's `chamber_no_signal` input fault; after the
    /// fire, no pressure rise over the burn.
    NoSignal,
    /// An over-range reading (ADC beyond full scale) in the judged span.
    OverRange,
    /// DAQ only, live: outside the PT's nominal range (0-1000 psig, 0-5 V)
    /// for a whole second.
    Invalid,
}

impl Health {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Absent => "absent (no reading for 1 s)",
            Self::NotInstalled => "not installed (station setting)",
            Self::DisabledAtSource => "not a chamber PT (HTFP pressure_role is not chamber)",
            Self::NoSignal => "no signal (no pressure rise in the burn)",
            Self::OverRange => "over range (beyond the ADC full scale)",
            Self::Invalid => "invalid (outside its nominal range for 1 s)",
        }
    }

    /// A source the fire can be recorded from (its readings may still be
    /// suspect).
    pub fn usable(self) -> bool {
        !matches!(
            self,
            Self::Absent | Self::NotInstalled | Self::DisabledAtSource
        )
    }
}

/// Which chamber PT a fire uses, why, and how each source looked. The live
/// `chamber_pressure_source` and the burn report's `chamber_pressure_source`
/// (and the capture's `details.chamber_pressure_source`) carry these fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChamberSource {
    /// `daq`, `htfp` or `none`.
    pub source: String,
    pub reason: String,
    pub daq: Health,
    pub htfp: Health,
    /// The other source, kept as the secondary trace.
    #[serde(default)]
    pub secondary: Option<String>,
    /// The DAQ chamber PT is used although it is not healthy (no usable HTFP
    /// chamber PT): its readings are suspect.
    #[serde(default)]
    pub chamber_pt_suspect: bool,
}

/// The decision table, the same live and after the fire:
///
/// 1. the DAQ chamber PT when it is healthy;
/// 2. else the HTFP chamber PT when it is usable (role `chamber`, present);
/// 3. else the DAQ chamber PT anyway when it is usable, `chamber_pt_suspect`;
/// 4. else none.
pub fn choose(daq: Health, htfp: Health) -> ChamberSource {
    let (source, reason, suspect) = if daq == Health::Healthy {
        (
            DAQ,
            "DAQ chamber PT installed and healthy".to_string(),
            false,
        )
    } else if htfp.usable() {
        let itself = if htfp == Health::Healthy {
            String::new()
        } else {
            format!(" (itself {})", htfp.describe())
        };
        (
            HTFP,
            format!(
                "DAQ chamber PT {}; using the HTFP chamber PT{itself}",
                daq.describe()
            ),
            false,
        )
    } else if daq.usable() {
        (
            DAQ,
            format!(
                "DAQ chamber PT {}, the HTFP chamber PT {}: the DAQ chamber PT is used, its readings are suspect",
                daq.describe(),
                htfp.describe()
            ),
            true,
        )
    } else {
        (
            NONE,
            format!(
                "no chamber PT: DAQ {}, HTFP {}",
                daq.describe(),
                htfp.describe()
            ),
            false,
        )
    };
    let secondary = match source {
        DAQ if htfp.usable() => Some(HTFP.to_string()),
        HTFP if daq.usable() => Some(DAQ.to_string()),
        _ => None,
    };
    ChamberSource {
        source: source.into(),
        reason,
        daq,
        htfp,
        secondary,
        chamber_pt_suspect: suspect,
    }
}

/// The whole-window adapter: the health of a chamber PT from its (s from the
/// ignition reference, psi) readings, ±inf marking an over-range reading,
/// judged from 1.5 s before ignition to 1 s after the burn (at least 3 s).
pub fn assess(readings: &[(f64, f64)], burn_end_s: f64) -> Health {
    let from = -BEFORE_IGNITION_MS;
    let to = ((burn_end_s * 1000.0).round() as i64 + AFTER_BURN_MS).max(from + MIN_SPAN_MS);
    let mut v: Vec<(i64, f64)> = readings
        .iter()
        .map(|(t, p)| ((t * 1000.0).round() as i64, *p))
        .filter(|(t, p)| *t >= from && *t <= to && !p.is_nan())
        .collect();
    v.sort_by_key(|(t, _)| *t);
    let (Some((first, _)), Some((last, _))) = (v.first(), v.last()) else {
        return Health::Absent;
    };
    if first - from > ABSENT_MS
        || to - last > ABSENT_MS
        || v.windows(2).any(|w| w[1].0 - w[0].0 > ABSENT_MS)
    {
        return Health::Absent;
    }
    if v.iter().any(|(_, p)| p.is_infinite()) {
        return Health::OverRange;
    }
    let base = median(
        v.iter()
            .filter(|(t, p)| *t < 0 && p.is_finite())
            .map(|(_, p)| *p)
            .collect(),
    )
    .unwrap_or(0.0);
    let burn_end_ms = (burn_end_s * 1000.0).round() as i64;
    let peak = v
        .iter()
        .filter(|(t, p)| *t >= 0 && *t <= burn_end_ms && p.is_finite())
        .map(|(_, p)| *p)
        .fold(None, |m: Option<f64>, p| Some(m.map_or(p, |m| m.max(p))));
    if !peak.is_some_and(|peak| peak - base > RISE_MIN_PSI) {
        return Health::NoSignal;
    }
    Health::Healthy
}

fn median(mut xs: Vec<f64>) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(f64::total_cmp);
    let n = xs.len();
    Some(if n % 2 == 1 {
        xs[n / 2]
    } else {
        (xs[n / 2 - 1] + xs[n / 2]) / 2.0
    })
}

/// The whole-window adapter's choice of the fire's one chamber PT.
///
/// `daq`, `htfp`: (s from the ignition reference, psi) with ±inf for
/// over-range readings; `htfp_disabled`: the HTFP's file says its
/// `pressure_role` is not `chamber`.
pub fn select(
    daq: &[(f64, f64)],
    htfp: &[(f64, f64)],
    htfp_disabled: bool,
    burn_end_s: f64,
) -> ChamberSource {
    let htfp_health = if htfp_disabled && htfp.is_empty() {
        Health::DisabledAtSource
    } else {
        assess(htfp, burn_end_s)
    };
    choose(assess(daq, burn_end_s), htfp_health)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 20 psig at rest rising to 400 psig over a 4 s burn, every 20 ms.
    fn burn(from: f64, to: f64) -> Vec<(f64, f64)> {
        (0..)
            .map(|i| from + i as f64 * 0.02)
            .take_while(|t| *t <= to)
            .map(|t| (t, if (0.0..4.0).contains(&t) { 400.0 } else { 20.0 }))
            .collect()
    }

    #[test]
    fn the_role_defaults_to_the_tank_and_follows_the_older_flag() {
        use PressureRole::*;
        assert_eq!(PressureRole::resolve(None, None), Ok(OxTank));
        assert_eq!(PressureRole::resolve(None, Some(false)), Ok(OxTank));
        assert_eq!(PressureRole::resolve(None, Some(true)), Ok(Off));
        assert_eq!(PressureRole::resolve(Some(Chamber), None), Ok(Chamber));
        assert_eq!(
            PressureRole::resolve(Some(Chamber), Some(true)),
            Ok(Chamber)
        );
        assert_eq!(PressureRole::resolve(Some(Off), Some(true)), Ok(Off));
        assert_eq!(PressureRole::resolve(Some(OxTank), Some(false)), Ok(OxTank));
        for (role, flag) in [(OxTank, true), (Chamber, false), (Off, false)] {
            let err = PressureRole::resolve(Some(role), Some(flag)).unwrap_err();
            assert!(err.contains("contradicts"), "{err}");
        }
        for role in [OxTank, Chamber, Off] {
            assert_eq!(PressureRole::parse(role.as_str()), Some(role));
            assert_eq!(
                serde_json::to_value(role).unwrap(),
                serde_json::json!(role.as_str())
            );
        }
        assert_eq!(PressureRole::parse("tank"), None);
    }

    #[test]
    fn the_healthy_daq_pt_is_used_else_the_htfp_never_both() {
        let daq = burn(-3.0, 6.0);
        let htfp = burn(-3.0, 6.0);
        let both = select(&daq, &htfp, false, 4.0);
        assert_eq!(
            (both.source.as_str(), both.secondary.as_deref()),
            ("daq", Some("htfp"))
        );
        assert!(!both.chamber_pt_suspect);
        // A dead DAQ PT (no rise): the HTFP's, the DAQ's the secondary trace.
        let dead: Vec<(f64, f64)> = daq.iter().map(|(t, _)| (*t, 0.3)).collect();
        let r = select(&dead, &htfp, false, 4.0);
        assert_eq!((r.source.as_str(), r.daq), ("htfp", Health::NoSignal));
        assert_eq!(r.secondary.as_deref(), Some("daq"));
        assert!(r.reason.contains("no signal"), "{}", r.reason);
        // Over range in the burn: the HTFP's.
        let mut over = daq.clone();
        over[200].1 = f64::INFINITY;
        let r = select(&over, &htfp, false, 4.0);
        assert_eq!((r.source.as_str(), r.daq), ("htfp", Health::OverRange));
        // HTFP not in the chamber role: the dead DAQ PT, suspect.
        let r = select(&dead, &[], true, 4.0);
        assert_eq!(
            (r.source.as_str(), r.htfp, r.chamber_pt_suspect, r.secondary),
            ("daq", Health::DisabledAtSource, true, None)
        );
        // No DAQ chamber data at all: the HTFP's alone.
        let r = select(&[], &htfp, false, 4.0);
        assert_eq!(
            (r.source.as_str(), r.daq, r.secondary),
            ("htfp", Health::Absent, None)
        );
        // Neither.
        let r = select(&[], &[], true, 4.0);
        assert_eq!(r.source, "none");
        // A gap over 1 s inside the span is absent.
        let gappy: Vec<_> = daq
            .iter()
            .copied()
            .filter(|(t, _)| !(1.0..2.5).contains(t))
            .collect();
        assert_eq!(assess(&gappy, 4.0), Health::Absent);
    }

    #[test]
    fn json_names_are_the_documented_ones() {
        let json = serde_json::to_value(choose(Health::NotInstalled, Health::Healthy)).unwrap();
        assert_eq!(json["source"], "htfp");
        assert_eq!(json["daq"], "not_installed");
        assert_eq!(json["htfp"], "healthy");
        assert_eq!(json["secondary"], serde_json::Value::Null);
        assert_eq!(json["chamber_pt_suspect"], false);
        assert!(json["reason"].as_str().unwrap().contains("not installed"));
    }
}
