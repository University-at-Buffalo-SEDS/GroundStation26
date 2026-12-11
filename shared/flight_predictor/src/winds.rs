//! Winds aloft as layers with a source, and the winds estimated from the
//! rocket's own GPS track (docs/flight-predictor.md, "Weather sources").
//!
//! - [`ProfileLevel`]: one layer of the winds-aloft profile with where it came
//!   from (`measured`, `estimated`, `forecast`, `manual`, `assumed`), a label
//!   and its age; [`wind_at`] interpolates a layer list by components.
//! - [`FlightWinds`]: GPS drift samples binned by height. Under a canopy the
//!   rocket drifts with the air, so its horizontal velocity is the wind there
//!   (main: full weight, drogue: less, a few seconds after a deployment
//!   rejected). On the way up the rocket weathercocks into the wind, so ascent
//!   samples count only near apogee, at a low weight.
//! - [`blend`]: the flight estimates over a base profile, layer by layer: a
//!   layer with enough samples replaces the base there; a thin one is mixed
//!   with the base in proportion to its weight.
use crate::flight::wind_vector;
use crate::geo::round;
use crate::inflight::Phase;
use crate::weather::Level;
use serde::{Deserialize, Serialize};

/// Height bins of the flight estimate (m).
pub const BIN_M: f64 = 150.0;
/// A bin with this much weight replaces the base profile there.
pub const FULL_WEIGHT: f64 = 3.0;
/// Samples this soon after a deployment are the ejection transient (s).
pub const AFTER_EVENT_S: f64 = 3.0;
/// Ascent samples count only this close to apogee (|vertical speed|, m/s).
pub const ASCENT_MAX_VU: f64 = 20.0;
/// No horizontal velocity above this is a wind (m/s).
pub const MAX_WIND_MPS: f64 = 60.0;

/// Source kinds a layer or a surface value may have.
pub const MEASURED: &str = "measured";
pub const ESTIMATED: &str = "estimated";
pub const FORECAST: &str = "forecast";
pub const MANUAL: &str = "manual";
pub const ASSUMED: &str = "assumed";
pub const FLIGHT_TRACK_LABEL: &str = "estimated from flight track";

/// One winds-aloft layer with its provenance.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileLevel {
    pub h_agl_m: f64,
    pub speed_mps: f64,
    pub from_deg: f64,
    pub temp_c: Option<f64>,
    /// `measured`, `estimated`, `forecast`, `manual` or `assumed`.
    pub source: String,
    /// In words: "estimated from flight track", "forecast (Open-Meteo)", ...
    pub label: String,
    pub age_s: Option<f64>,
    /// Flight-track layers: the samples behind it and their weight.
    pub samples: Option<u32>,
    pub weight: Option<f64>,
}

impl ProfileLevel {
    pub fn from_level(l: &Level, source: &str, label: &str, age_s: Option<f64>) -> Self {
        Self {
            h_agl_m: l.h_agl_m,
            speed_mps: l.speed_mps,
            from_deg: l.from_deg,
            temp_c: l.temp_c,
            source: source.into(),
            label: label.into(),
            age_s,
            samples: None,
            weight: None,
        }
    }
    pub fn level(&self) -> Level {
        Level {
            h_agl_m: self.h_agl_m,
            speed_mps: self.speed_mps,
            from_deg: self.from_deg,
            temp_c: self.temp_c,
        }
    }
    fn en(&self) -> (f64, f64) {
        wind_vector(self.speed_mps, self.from_deg)
    }
}

/// Speed and the direction the wind blows from, of an east/north vector.
pub fn speed_from(e: f64, n: f64) -> (f64, f64) {
    let speed = (e * e + n * n).sqrt();
    let from = if speed < 1e-9 {
        0.0
    } else {
        (e.atan2(n).to_degrees() + 180.0).rem_euclid(360.0)
    };
    (speed, from)
}

/// The wind (east, north m/s) at `h_agl` from ascending layers: linear by
/// components between layers, the nearest layer beyond either end, calm with
/// no layers.
pub fn wind_at(levels: &[ProfileLevel], h_agl: f64) -> (f64, f64) {
    let Some(first) = levels.first() else {
        return (0.0, 0.0);
    };
    if h_agl <= first.h_agl_m {
        return first.en();
    }
    for w in levels.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        if h_agl <= b.h_agl_m {
            let span = (b.h_agl_m - a.h_agl_m).max(1e-9);
            let x = (h_agl - a.h_agl_m) / span;
            let (ae, an) = a.en();
            let (be, bn) = b.en();
            return (ae + (be - ae) * x, an + (bn - an) * x);
        }
    }
    levels[levels.len() - 1].en()
}

/// One horizontal-velocity sample from the rocket's track.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DriftSample {
    pub t_ms: i64,
    pub h_agl_m: f64,
    pub ve_mps: f64,
    pub vn_mps: f64,
    pub vu_mps: f64,
    pub phase: Phase,
    /// Seconds since the last deployment (or apogee) event; None: none yet.
    pub since_event_s: Option<f64>,
}

/// Why a drift sample was not used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriftReject {
    /// Climbing fast: the rocket flies its own path, not the air's.
    Ascent,
    /// Within [`AFTER_EVENT_S`] of a deployment.
    Ejection,
    Landed,
    /// Not finite or faster than any wind.
    Invalid,
}

/// The weight of one sample in its height bin, or why it has none.
pub fn drift_weight(s: &DriftSample) -> Result<f64, DriftReject> {
    let finite = [s.h_agl_m, s.ve_mps, s.vn_mps, s.vu_mps]
        .iter()
        .all(|x| x.is_finite());
    if !finite || s.ve_mps.hypot(s.vn_mps) > MAX_WIND_MPS || s.h_agl_m < 0.0 {
        return Err(DriftReject::Invalid);
    }
    if s.since_event_s.is_some_and(|t| t < AFTER_EVENT_S) {
        return Err(DriftReject::Ejection);
    }
    match s.phase {
        Phase::Main => Ok(1.0),
        Phase::Drogue => Ok(0.6),
        Phase::Ascent if s.vu_mps.abs() <= ASCENT_MAX_VU => Ok(0.15),
        Phase::Ascent => Err(DriftReject::Ascent),
        Phase::Landed => Err(DriftReject::Landed),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Bin {
    e: f64,
    n: f64,
    weight: f64,
    samples: u32,
    newest_ms: i64,
}

/// The flight's wind estimate, binned by height ([`BIN_M`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FlightWinds {
    bins: std::collections::BTreeMap<i64, Bin>,
    /// Changes each time a sample is accepted (callers rebuild on a change).
    pub revision: u64,
}

/// One estimated layer: the weighted mean drift in a height bin.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindLayer {
    pub h_agl_m: f64,
    pub e_mps: f64,
    pub n_mps: f64,
    pub weight: f64,
    pub samples: u32,
    pub newest_ms: i64,
}

impl FlightWinds {
    /// Adds one sample; returns its weight or why it was not used.
    pub fn add(&mut self, s: &DriftSample) -> Result<f64, DriftReject> {
        let w = drift_weight(s)?;
        let bin = self
            .bins
            .entry((s.h_agl_m / BIN_M).floor() as i64)
            .or_default();
        bin.e += s.ve_mps * w;
        bin.n += s.vn_mps * w;
        bin.weight += w;
        bin.samples += 1;
        bin.newest_ms = bin.newest_ms.max(s.t_ms);
        self.revision += 1;
        Ok(w)
    }
    pub fn is_empty(&self) -> bool {
        self.bins.is_empty()
    }
    /// The estimated layers, ascending (bin centres).
    pub fn layers(&self) -> Vec<WindLayer> {
        self.bins
            .iter()
            .filter(|(_, b)| b.weight > 0.0)
            .map(|(k, b)| WindLayer {
                h_agl_m: (*k as f64 + 0.5) * BIN_M,
                e_mps: b.e / b.weight,
                n_mps: b.n / b.weight,
                weight: b.weight,
                samples: b.samples,
                newest_ms: b.newest_ms,
            })
            .collect()
    }
}

/// The flight estimates over `base` (ascending), layer by layer. A layer of
/// weight `w` takes `min(1, w / FULL_WEIGHT)` of its estimate and the rest
/// from the base wind at that height; base layers inside an estimated bin
/// give way to it. Estimated layers are labelled [`FLIGHT_TRACK_LABEL`]
/// (`blended with ...` when part base), keep the base temperature, and are
/// aged from their newest sample.
pub fn blend(base: &[ProfileLevel], estimates: &[WindLayer], now_ms: i64) -> Vec<ProfileLevel> {
    let mut out: Vec<ProfileLevel> = base
        .iter()
        .filter(|l| {
            !estimates
                .iter()
                .any(|e| (l.h_agl_m - e.h_agl_m).abs() < BIN_M / 2.0)
        })
        .cloned()
        .collect();
    for est in estimates {
        let c = (est.weight / FULL_WEIGHT).clamp(0.0, 1.0);
        let (be, bn) = if base.is_empty() {
            (est.e_mps, est.n_mps)
        } else {
            wind_at(base, est.h_agl_m)
        };
        let e = c * est.e_mps + (1.0 - c) * be;
        let n = c * est.n_mps + (1.0 - c) * bn;
        let (speed, from) = speed_from(e, n);
        let nearest = base.iter().min_by(|a, b| {
            (a.h_agl_m - est.h_agl_m)
                .abs()
                .total_cmp(&(b.h_agl_m - est.h_agl_m).abs())
        });
        let label = match nearest {
            Some(b) if c < 1.0 => format!(
                "{FLIGHT_TRACK_LABEL} ({:.0} % blended with {})",
                (1.0 - c) * 100.0,
                b.label
            ),
            _ => FLIGHT_TRACK_LABEL.to_string(),
        };
        out.push(ProfileLevel {
            h_agl_m: round(est.h_agl_m, 1),
            speed_mps: round(speed, 2),
            from_deg: round(from, 1),
            temp_c: nearest.and_then(|b| b.temp_c),
            source: ESTIMATED.into(),
            label,
            age_s: Some(round(((now_ms - est.newest_ms).max(0)) as f64 / 1000.0, 1)),
            samples: Some(est.samples),
            weight: Some(round(est.weight, 2)),
        });
    }
    out.sort_by(|a, b| a.h_agl_m.total_cmp(&b.h_agl_m));
    out
}
