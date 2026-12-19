//! The burn as the rocket's own sensors show it (docs/flight-predictor.md,
//! "In flight"): liftoff and the measured thrust, for the in-flight path
//! ([`crate::inflight::Boost`]).
//!
//! [`BoostTracker`] reads the accelerometer's samples (specific force, m/s²,
//! x y z) as they arrive:
//!
//! - the **axial axis** is the one reading the most on the pad (+1 g there),
//!   with its sign, from the newest [`PAD_SAMPLES`] before liftoff; without
//!   pad samples the magnitude stands in;
//! - **liftoff** is the axial reading above [`LIFTOFF_G`] on two samples in a
//!   row; without an accelerometer, the barometer/GPS climb rate's crossing
//!   ([`BoostTracker::climb_liftoff`]) less the model's time to reach it;
//! - the **thrust factor** is the measured thrust over the motor model's,
//!   averaged over the burn so far (weighted by the model's thrust):
//!   [`crate::inflight::Predictor::thrust_ratio`] per update from the mean
//!   axial reading since the last one. The path then flies the rest of the
//!   model's burn times that factor.
//!
//! Advisory: it only reads samples the station already receives.
use crate::flight::G0;
use crate::inflight::{Boost, Predictor};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Liftoff: the axial specific force above this many g, two samples in a row.
pub const LIFTOFF_G: f64 = 1.5;
/// Pad samples kept to find the axial axis.
pub const PAD_SAMPLES: usize = 40;
/// The thrust factor is kept within this range (a saturated or misread
/// accelerometer cannot make the path absurd).
pub const FACTOR_MIN: f64 = 0.6;
pub const FACTOR_MAX: f64 = 1.4;
/// The thrust's 1σ (fraction) from the motor model alone, and once measured.
pub const SIGMA_MODEL: f64 = 0.10;
pub const SIGMA_MEASURED: f64 = 0.04;
/// Updates with a measured ratio before the factor counts as measured.
pub const MEASURED_AFTER: u32 = 3;

/// How liftoff was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiftoffSource {
    Accelerometer,
    ClimbRate,
}

/// The tracker's state, for the outputs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BoostStatus {
    pub liftoff_ms: Option<i64>,
    pub liftoff_source: Option<LiftoffSource>,
    /// Accelerometer samples seen, and the newest one's time.
    pub accel_samples: u64,
    pub accel_last_ms: Option<i64>,
    /// The axial axis (0 x, 1 y, 2 z) and sign, or None (magnitude).
    pub axis: Option<(usize, f64)>,
    /// The thrust factor so far and the updates it rests on.
    pub thrust_factor: Option<f64>,
    pub thrust_updates: u32,
}

#[derive(Clone, Debug, Default)]
pub struct BoostTracker {
    pad: VecDeque<[f64; 3]>,
    axis: Option<(usize, f64)>,
    prev_above: bool,
    liftoff_ms: Option<i64>,
    liftoff_source: Option<LiftoffSource>,
    accel_samples: u64,
    accel_last_ms: Option<i64>,
    /// Axial readings since the last thrust update: sum, count, sum of times.
    pending: (f64, u32, i64),
    sum_measured: f64,
    sum_model: f64,
    updates: u32,
}

fn norm(v: &[f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

impl BoostTracker {
    /// The axial reading of one sample (with the axis found on the pad).
    fn axial(&self, a: &[f64; 3]) -> f64 {
        match self.axis {
            Some((i, sign)) => sign * a[i],
            None => norm(a),
        }
    }

    fn lock_axis(&mut self) {
        if self.pad.len() < 3 {
            return;
        }
        let med = |i: usize| {
            let mut v: Vec<f64> = self.pad.iter().map(|a| a[i]).collect();
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        let m = [med(0), med(1), med(2)];
        let i = (0..3)
            .max_by(|a, b| m[*a].abs().total_cmp(&m[*b].abs()))
            .unwrap_or(2);
        self.axis = Some((i, if m[i] < 0.0 { -1.0 } else { 1.0 }));
    }

    /// One accelerometer sample (station clock ms, specific force m/s²).
    pub fn accel(&mut self, t_ms: i64, a: [f64; 3]) {
        if !a.iter().all(|x| x.is_finite()) {
            return;
        }
        self.accel_samples += 1;
        self.accel_last_ms = Some(t_ms);
        if self.liftoff_ms.is_none() {
            let above = norm(&a) > LIFTOFF_G * G0;
            if above && self.prev_above {
                self.lock_axis();
                self.liftoff_ms = Some(t_ms);
                self.liftoff_source = Some(LiftoffSource::Accelerometer);
            } else if !above {
                self.pad.push_back(a);
                while self.pad.len() > PAD_SAMPLES {
                    self.pad.pop_front();
                }
            }
            self.prev_above = above;
            if self.liftoff_ms.is_none() {
                return;
            }
        }
        let f = self.axial(&a);
        self.pending.0 += f;
        self.pending.1 += 1;
        self.pending.2 += t_ms;
    }

    /// Liftoff from the climb rate when no accelerometer showed it: the
    /// crossing of `vu_mps` at `t_ms` less the model's time to reach it.
    pub fn climb_liftoff(&mut self, p: &Predictor, t_ms: i64, vu_mps: f64) {
        if self.liftoff_ms.is_none() {
            self.liftoff_ms = Some(t_ms - (p.time_to_climb_rate(vu_mps) * 1000.0) as i64);
            self.liftoff_source = Some(LiftoffSource::ClimbRate);
        }
    }

    pub fn liftoff_ms(&self) -> Option<i64> {
        self.liftoff_ms
    }

    /// The motor time (s from ignition) at `t_ms`, once lifted off.
    pub fn motor_time_s(&self, p: &Predictor, t_ms: i64) -> Option<f64> {
        self.liftoff_ms
            .map(|l| p.liftoff_motor_time_s() + (t_ms - l) as f64 / 1000.0)
    }

    /// One update: the mean axial reading since the last one, at the rocket's
    /// speed and altitude now, becomes one thrust ratio.
    pub fn update_thrust(&mut self, p: &Predictor, speed_mps: f64, h_agl_m: f64) {
        let (sum, n, ts) = std::mem::take(&mut self.pending);
        if n == 0 {
            return;
        }
        let t_ms = ts / i64::from(n);
        let Some(tb) = self.motor_time_s(p, t_ms) else {
            return;
        };
        // The first 0.3 s off the rail and the tail-off say little.
        if tb < p.liftoff_motor_time_s() + 0.3 || tb >= p.burn_s() {
            return;
        }
        let f = sum / f64::from(n);
        let Some(r) = p.thrust_ratio(tb, f, speed_mps, h_agl_m) else {
            return;
        };
        let w = p.motor().0.thrust(tb);
        self.sum_measured += r.clamp(FACTOR_MIN, FACTOR_MAX) * w;
        self.sum_model += w;
        self.updates += 1;
    }

    /// The thrust factor so far (None before a measured update).
    pub fn thrust_factor(&self) -> Option<f64> {
        (self.sum_model > 0.0)
            .then(|| (self.sum_measured / self.sum_model).clamp(FACTOR_MIN, FACTOR_MAX))
    }

    /// The burn at `t_ms` for the path: None before liftoff and once the
    /// model's burn is over.
    pub fn boost(&self, p: &Predictor, t_ms: i64) -> Option<Boost> {
        let tb = self.motor_time_s(p, t_ms)?;
        if tb >= p.burn_s() {
            return None;
        }
        let measured = self.updates >= MEASURED_AFTER;
        Some(Boost {
            motor_time_s: (tb * 1000.0).round() / 1000.0,
            thrust_factor: if measured {
                self.thrust_factor().unwrap_or(1.0)
            } else {
                1.0
            },
            thrust_sigma: if measured {
                SIGMA_MEASURED
            } else {
                SIGMA_MODEL
            },
            thrust_source: if measured {
                "accelerometer"
            } else {
                "motor_model"
            },
        })
    }

    pub fn status(&self) -> BoostStatus {
        BoostStatus {
            liftoff_ms: self.liftoff_ms,
            liftoff_source: self.liftoff_source,
            accel_samples: self.accel_samples,
            accel_last_ms: self.accel_last_ms,
            axis: self.axis,
            thrust_factor: self.thrust_factor().map(|k| (k * 1000.0).round() / 1000.0),
            thrust_updates: self.updates,
        }
    }
}
