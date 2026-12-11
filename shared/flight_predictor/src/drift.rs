//! Where the rocket is after landing (docs/live-prediction.md, "Landing area
//! after landing"). Pure: the station's rocket GPS when it is fresh, else a
//! surface-wind drift from the last good fix.
//!
//! The drift is a conservative model of a canopy dragging the rocket along the
//! ground (no measured data exists for this airframe):
//!
//! - below [`DRAG_ONSET_MPS`] surface wind nothing moves;
//! - above it the rocket moves straight downwind at
//!   [`DRAG_FRACTION`] × (wind − onset), for at most [`MAX_DRAG_M`] (a canopy
//!   snags or collapses);
//! - the uncertainty radius starts at the fix's 2σ ([`FIX_RADIUS_M`]) and grows
//!   with half the distance dragged plus [`RADIUS_GROWTH_MPS`] × time (the
//!   wind gusts and turns; an unknown drag is never ruled out).
//!
//! When the last fix was still in the air (signal lost under a canopy), the
//! drift starts from the loss-of-signal prediction's landing when there is one.
use crate::flight::wind_vector;
use crate::geo::{Origin, distance_bearing, format_age, round};
use serde::{Deserialize, Serialize};

pub const DRAG_ONSET_MPS: f64 = 4.0;
pub const DRAG_FRACTION: f64 = 0.25;
pub const MAX_DRAG_M: f64 = 500.0;
pub const FIX_RADIUS_M: f64 = 10.0;
pub const RADIUS_GROWTH_MPS: f64 = 0.05;
/// A last fix higher than this above the site was still under a canopy.
pub const AIRBORNE_AGL_M: f64 = 20.0;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Fix {
    /// Receipt time (station clock, ms).
    pub t_ms: i64,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_msl_m: f64,
    /// "RF GPS" / "FC GPS".
    pub source: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Wind {
    pub mps: f64,
    pub from_deg: f64,
}

/// The loss-of-signal prediction's landing (lat, lon, t_ms).
pub type PredictedLanding = (f64, f64, i64);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// The rocket's own fresh GPS position.
    RocketGps { fix_age_s: f64 },
    /// Surface-wind drift from `from` since `since_ms`.
    Drift {
        since_ms: i64,
        elapsed_s: f64,
        fix_age_s: Option<f64>,
        from_predicted_landing: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Estimate {
    pub source: Source,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub radius_m: f64,
    /// Moved from the starting point (m) and the drag speed (m/s).
    pub moved_m: f64,
    pub rate_mps: f64,
    pub last_fix: Option<Fix>,
}

impl Estimate {
    /// "Rocket GPS (fix 12 s ago)" or "Predicted drift (since landing 4 min, from last fix …)".
    pub fn source_label(&self) -> String {
        match &self.source {
            Source::RocketGps { fix_age_s } => format!(
                "Rocket GPS (fix {} ago)",
                format_age((fix_age_s * 1000.0) as i64)
            ),
            Source::Drift {
                elapsed_s,
                fix_age_s,
                from_predicted_landing,
                ..
            } => {
                let from = if *from_predicted_landing {
                    "from the loss-of-signal predicted landing".to_string()
                } else {
                    match fix_age_s {
                        Some(age) => {
                            format!("from last fix {} ago", format_age((age * 1000.0) as i64))
                        }
                        None => "from the last fix".into(),
                    }
                };
                format!(
                    "Predicted drift (since {} ago, {from})",
                    format_age((elapsed_s * 1000.0) as i64)
                )
            }
        }
    }
    pub fn source_kind(&self) -> &'static str {
        match self.source {
            Source::RocketGps { .. } => "rocket_gps",
            Source::Drift { .. } => "predicted_drift",
        }
    }
}

/// Drag speed (m/s) for a surface wind.
pub fn drag_rate(wind_mps: f64) -> f64 {
    (DRAG_FRACTION * (wind_mps - DRAG_ONSET_MPS)).max(0.0)
}

/// The landing area now. `stale_after_ms` is the station's rocket-position
/// staleness threshold (the loss-of-signal timeout). `landed_ms`: when the
/// station saw the rocket land (or lose signal after landing), if known.
pub fn estimate(
    fix: Option<Fix>,
    now_ms: i64,
    stale_after_ms: i64,
    wind: Wind,
    site_alt_msl_m: f64,
    predicted_landing: Option<PredictedLanding>,
) -> Option<Estimate> {
    if let Some(f) = fix.clone()
        && now_ms - f.t_ms <= stale_after_ms
    {
        return Some(Estimate {
            source: Source::RocketGps {
                fix_age_s: ((now_ms - f.t_ms).max(0)) as f64 / 1000.0,
            },
            lat_deg: f.lat_deg,
            lon_deg: f.lon_deg,
            radius_m: FIX_RADIUS_M,
            moved_m: 0.0,
            rate_mps: 0.0,
            last_fix: Some(f),
        });
    }
    let airborne = fix
        .as_ref()
        .is_some_and(|f| f.alt_msl_m - site_alt_msl_m > AIRBORNE_AGL_M);
    let (start_lat, start_lon, since_ms, from_predicted) = match (fix.as_ref(), predicted_landing) {
        (Some(f), Some((lat, lon, t))) if airborne => (lat, lon, t.max(f.t_ms), true),
        (None, Some((lat, lon, t))) => (lat, lon, t, true),
        (Some(f), _) => (f.lat_deg, f.lon_deg, f.t_ms, false),
        (None, None) => return None,
    };
    let elapsed_s = ((now_ms - since_ms).max(0)) as f64 / 1000.0;
    let rate = drag_rate(wind.mps);
    let moved = (rate * elapsed_s).min(MAX_DRAG_M);
    let (e, n) = if wind.mps > 0.0 {
        let (ue, un) = wind_vector(1.0, wind.from_deg);
        (ue * moved, un * moved)
    } else {
        (0.0, 0.0)
    };
    let origin = Origin {
        lat_deg: start_lat,
        lon_deg: start_lon,
        alt_msl_m: site_alt_msl_m,
    };
    let (lat, lon) = origin.lat_lon(e, n);
    Some(Estimate {
        source: Source::Drift {
            since_ms,
            elapsed_s,
            fix_age_s: fix
                .as_ref()
                .map(|f| ((now_ms - f.t_ms).max(0)) as f64 / 1000.0),
            from_predicted_landing: from_predicted,
        },
        lat_deg: lat,
        lon_deg: lon,
        radius_m: round(
            FIX_RADIUS_M + moved * 0.5 + RADIUS_GROWTH_MPS * elapsed_s,
            1,
        ),
        moved_m: round(moved, 1),
        rate_mps: round(rate, 2),
        last_fix: fix,
    })
}

/// A circle of `radius_m` around (lat, lon) as `[lat, lon]` points.
pub fn circle(lat: f64, lon: f64, radius_m: f64, k: usize) -> Vec<[f64; 2]> {
    let origin = Origin {
        lat_deg: lat,
        lon_deg: lon,
        alt_msl_m: 0.0,
    };
    (0..=k)
        .map(|i| {
            let a = std::f64::consts::TAU * i as f64 / k as f64;
            let (la, lo) = origin.lat_lon(radius_m * a.sin(), radius_m * a.cos());
            [round(la, 7), round(lo, 7)]
        })
        .collect()
}

/// Distance (m) and bearing (deg) from `a` to `b`.
pub fn offset(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    distance_bearing(a.0, a.1, b.0, b.1)
}
