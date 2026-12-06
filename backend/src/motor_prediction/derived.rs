//! Thrust derived from the trajectory and the weather (docs/live-prediction.md,
//! "Measured thrust"): when no thrust load cell is live, the rocket's own data
//! give the thrust along the flight path,
//!
//! ```text
//! IMU:        F = m(t)·f_axial + D                (f: specific force, gravity excluded)
//! kinematic:  F = m(t)·dv/dt   + D + m(t)·g·sin γ (v: speed along the path, γ: path angle)
//! D = ½·ρ(h)·v²·Cd(M, Re, thrusting)·A
//! ```
//!
//! with `m(t)` the dry mass plus the loaded propellant, depleted on the
//! predicted motor's own propellant curve (scaled to the loaded fill), `ρ`
//! from the resolved weather at the altitude, and `Cd`/`A` from the vehicle
//! model the predictor flies. The accelerometer's axial component is the
//! axis that reads the most on the pad (+1 g there: its sign comes from the
//! pad), so it turns negative in the coast; without pad samples its
//! magnitude stands in (during the burn the specific force is along the axis
//! to within the angle of attack). Before liftoff the rail carries the rocket and
//! the thrust below its weight is not observable: the derived curve starts at
//! liftoff.
use super::*;
use crate::apogee_planner::flight::{self, Config, Environment, Motor};

/// Liftoff on the accelerometer: specific force above this many g.
pub(crate) const LIFTOFF_G: f64 = 1.5;
/// Liftoff from the velocity: climbing faster than this (m/s).
pub(crate) const LIFTOFF_VU_MPS: f64 = 5.0;
/// Grid step of the derived curve (s).
pub(crate) const STEP_S: f64 = 0.05;
/// The uncertainty band's drag-coefficient and loaded-mass excursions.
pub(crate) const CD_REL_SIGMA: f64 = 0.10;
pub(crate) const MASS_SIGMA_KG: f64 = 0.2;
/// The smoothing and differencing reach this far (s): the curve is computed
/// this far past its end and never into the newest data's last stretch, so
/// neither end is a one-sided estimate.
pub(crate) const EDGE_S: f64 = 0.5;
/// Accelerometer samples per second needed for the IMU form.
pub(crate) const IMU_MIN_RATE_HZ: f64 = 2.0;

/// The rocket's data (station receipt or source ms).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RocketData<'a> {
    /// Specific force x, y, z (m/s², body axes).
    pub accel: &'a [(i64, [f64; 3])],
    /// Velocity east, north, up (m/s), GNSS.
    pub vel: &'a [(i64, [f64; 3])],
    /// Altitude above the pad (m), barometer.
    pub alt: &'a [(i64, f64)],
    /// Ox tank pressure (psig), for the knee.
    pub tank: &'a [(i64, f64)],
}

/// The model side: the vehicle, the weather, the predicted motor (its
/// propellant curve shapes the mass) and the loaded fill.
pub(crate) struct Model<'a> {
    pub cfg: &'a Config,
    pub env: &'a Environment,
    pub motor: &'a Motor,
    /// The predicted flight's liftoff on the motor's time base (s).
    pub liftoff_s: f64,
    /// The predicted ignition (thrust 5 % of peak) on the motor's time base
    /// (s): the derived curve is placed on the time from ignition as
    /// predicted (liftoff at `liftoff_s - ignition_s`).
    pub ignition_s: f64,
    /// The fill the motor was predicted for, and the fill loaded (kg).
    pub fill_pred_kg: f64,
    pub fill_loaded_kg: f64,
}

fn interp(xs: &[(f64, f64)], t: f64) -> Option<f64> {
    let first = xs.first()?;
    let last = xs.last()?;
    if t <= first.0 {
        return Some(first.1);
    }
    if t >= last.0 {
        return Some(last.1);
    }
    let i = xs.partition_point(|p| p.0 <= t).saturating_sub(1);
    let (a, b) = (xs[i], xs[(i + 1).min(xs.len() - 1)]);
    let k = if b.0 > a.0 {
        (t - a.0) / (b.0 - a.0)
    } else {
        0.0
    };
    Some(a.1 + (b.1 - a.1) * k)
}

/// Centred moving average over `n` points each side.
fn smooth(y: &[f64], n: usize) -> Vec<f64> {
    (0..y.len())
        .map(|i| {
            let (a, b) = (i.saturating_sub(n), (i + n + 1).min(y.len()));
            y[a..b].iter().sum::<f64>() / (b - a) as f64
        })
        .collect()
}

fn secs(t_ms: i64, t0: i64) -> f64 {
    (t_ms - t0) as f64 / 1000.0
}

fn norm(v: &[f64; 3]) -> f64 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

/// The accelerometer's axial specific force (m/s²) and whether it is signed:
/// the axis with the largest median on the pad (before the magnitude first
/// passes `LIFTOFF_G` twice in a row), with that median's sign; without pad
/// samples, the magnitude.
pub(crate) fn axial(accel: &[(i64, [f64; 3])]) -> (Vec<(i64, f64)>, bool) {
    let g = LIFTOFF_G * measured::G0;
    let k = accel
        .windows(2)
        .position(|w| norm(&w[0].1) > g && norm(&w[1].1) > g)
        .unwrap_or(accel.len());
    let pad = &accel[k.saturating_sub(40)..k];
    if pad.len() >= 3 {
        let med = |i: usize| {
            let mut v: Vec<f64> = pad.iter().map(|a| a.1[i]).collect();
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        let m = [med(0), med(1), med(2)];
        let axis = (0..3)
            .max_by(|a, b| m[*a].abs().total_cmp(&m[*b].abs()))
            .unwrap_or(2);
        let sign = if m[axis] < 0.0 { -1.0 } else { 1.0 };
        return (
            accel.iter().map(|a| (a.0, sign * a.1[axis])).collect(),
            true,
        );
    }
    (accel.iter().map(|a| (a.0, norm(&a.1))).collect(), false)
}

/// Liftoff (ms): the axial accelerometer above `LIFTOFF_G` on two samples in
/// a row, else the climb rate above `LIFTOFF_VU_MPS`.
pub(crate) fn liftoff(d: &RocketData<'_>, axial: &[(i64, f64)]) -> Option<i64> {
    let g = LIFTOFF_G * measured::G0;
    let from_accel = axial
        .windows(2)
        .find(|w| w[0].1 > g && w[1].1 > g)
        .map(|w| w[0].0);
    from_accel.or_else(|| {
        d.vel
            .iter()
            .find(|v| v.1[2] > LIFTOFF_VU_MPS)
            .map(|v| v.0)
            .or_else(|| {
                d.alt.windows(2).find_map(|w| {
                    let dt = secs(w[1].0, w[0].0);
                    (dt > 0.0 && (w[1].1 - w[0].1) / dt > LIFTOFF_VU_MPS).then_some(w[0].0)
                })
            })
    })
}

/// Propellant on board at motor time `tb` (the flight model's rule).
fn prop_left(cfg: &Config, m: &Motor, tb: f64) -> f64 {
    if m.prop_curve.is_empty() {
        let resid = m.prop_kg * cfg.motor.residual_fraction;
        resid + (m.prop_kg - resid) * (1.0 - m.burnt_fraction(tb))
    } else {
        m.prop_left(tb)
    }
}

/// The derived thrust curve, (s from liftoff, N), for one drag scale and
/// loaded-mass offset, and the form used.
fn thrust_curve(
    d: &RocketData<'_>,
    axial: &[(i64, f64)],
    model: &Model<'_>,
    t0: i64,
    end_s: f64,
    cd_k: f64,
    dm_kg: f64,
) -> (Vec<[f64; 2]>, &'static str) {
    let cfg = model.cfg;
    let env = model.env;
    let (aref, len) = flight::reference_area_length(cfg);
    let accel: Vec<(f64, f64)> = axial.iter().map(|a| (secs(a.0, t0), a.1)).collect();
    let n_acc = accel.iter().filter(|a| a.0 >= 0.0 && a.0 <= end_s).count();
    let imu = end_s > 0.0 && n_acc as f64 / end_s.max(1e-3) >= IMU_MIN_RATE_HZ;
    let alt: Vec<(f64, f64)> = d.alt.iter().map(|a| (secs(a.0, t0), a.1)).collect();
    let comp =
        |i: usize| -> Vec<(f64, f64)> { d.vel.iter().map(|v| (secs(v.0, t0), v.1[i])).collect() };
    let (ve, vn, vu) = (comp(0), comp(1), comp(2));
    let tilt = cfg.launch.tilt_deg.to_radians();
    let n = (((end_s + EDGE_S) / STEP_S).floor() as usize).max(1);
    let ts: Vec<f64> = (0..=n).map(|i| i as f64 * STEP_S).collect();
    // Altitude: the barometer, else the GNSS climb integrated.
    let mut h = vec![0.0; ts.len()];
    let mut climb = vec![0.0; ts.len()];
    for (i, t) in ts.iter().enumerate() {
        climb[i] = if !vu.is_empty() {
            interp(&vu, *t).unwrap_or(0.0)
        } else if alt.len() >= 2 {
            let (a, b) = (interp(&alt, t - 0.25), interp(&alt, t + 0.25));
            a.zip(b).map(|(a, b)| (b - a) / 0.5).unwrap_or(0.0)
        } else {
            0.0
        };
        h[i] = match interp(&alt, *t) {
            Some(x) if !alt.is_empty() => x,
            _ if i > 0 => h[i - 1] + climb[i] * STEP_S,
            _ => 0.0,
        };
    }
    let climb = smooth(&climb, 3);
    let speed: Vec<f64> = ts
        .iter()
        .zip(&climb)
        .map(|(t, u)| {
            if !ve.is_empty() {
                let e = interp(&ve, *t).unwrap_or(0.0);
                let nn = interp(&vn, *t).unwrap_or(0.0);
                (e * e + nn * nn + u * u).sqrt()
            } else {
                // Climb only: the path is taken along the launch tilt.
                (u / tilt.cos().max(0.2)).max(0.0)
            }
        })
        .collect();
    let speed = smooth(&speed, 3);
    let mut out = Vec::with_capacity(ts.len());
    for i in 0..ts.len() {
        let t = ts[i];
        let tb = t + model.liftoff_s;
        let frac = 1.0 - model.motor.burnt_fraction(tb);
        let m = cfg.vehicle.dry_mass_kg
            + prop_left(cfg, model.motor, tb)
            + (model.fill_loaded_kg - model.fill_pred_kg + dm_kg) * frac;
        let (_, _, rho, a_snd, mu) = flight::atmosphere(
            env.site_msl_m + h[i].max(0.0),
            env.temp_offset_k,
            env.p_sl_pa,
        );
        let (we, wn) = env.wind.at(h[i].max(0.0));
        let v = speed[i];
        let vair = if !ve.is_empty() {
            let e = interp(&ve, t).unwrap_or(0.0) - we;
            let nn = interp(&vn, t).unwrap_or(0.0) - wn;
            (e * e + nn * nn + climb[i] * climb[i]).sqrt()
        } else {
            v
        };
        let thrusting = model.motor.thrust(tb) > 0.0;
        let cd = flight::drag_coefficient_with(
            cfg,
            model.motor.exit_d,
            vair / a_snd,
            rho * vair.max(0.1) * len / mu,
            thrusting,
        ) * cd_k;
        let drag = 0.5 * rho * vair * vair * cd * aref;
        let f = if imu {
            (m * interp(&accel, t).unwrap_or(0.0) + drag).max(0.0)
        } else {
            let (a, b) = (
                i.saturating_sub(2).min(ts.len() - 1),
                (i + 2).min(ts.len() - 1),
            );
            let dvdt = if b > a {
                (speed[b] - speed[a]) / (ts[b] - ts[a])
            } else {
                0.0
            };
            let sin_g = if v > 1.0 {
                (climb[i] / v).clamp(-1.0, 1.0)
            } else {
                tilt.cos()
            };
            let g = flight::gravity(env.site_lat_deg, env.site_msl_m + h[i]);
            m * dvdt + drag + m * g * sin_g
        };
        if t <= end_s + 1e-9 {
            out.push([t, f.max(0.0)]);
        }
    }
    (out, if imu { "imu" } else { "kinematic" })
}

fn impulse(c: &[[f64; 2]]) -> f64 {
    c.windows(2)
        .map(|w| 0.5 * (w[0][1] + w[1][1]) * (w[1][0] - w[0][0]))
        .sum()
}

/// The derived burn: None before liftoff. `newest_ms` is the newest rocket
/// sample; the burn is complete once the thrust has stayed under 5 % of its
/// peak for a second.
pub(crate) fn derived_burn(d: &RocketData<'_>, model: &Model<'_>) -> Option<MeasuredBurn> {
    let (ax, signed) = axial(d.accel);
    let t0 = liftoff(d, &ax)?;
    let newest = d
        .accel
        .last()
        .map(|a| a.0)
        .into_iter()
        .chain(d.vel.last().map(|v| v.0))
        .chain(d.alt.last().map(|a| a.0))
        .max()?;
    let span = model.motor.burn_s() - model.liftoff_s;
    let end_s = (secs(newest, t0) - EDGE_S).min(span * 2.0 + 3.0);
    if end_s < 2.0 * STEP_S {
        return None;
    }
    let (curve, form) = thrust_curve(d, &ax, model, t0, end_s, 1.0, 0.0);
    let peak = curve.iter().map(|p| p[1]).fold(0.0, f64::max);
    let last_hot = curve
        .iter()
        .rev()
        .find(|p| p[1] >= 0.05 * peak)
        .map(|p| p[0])
        .unwrap_or(0.0);
    let complete = end_s - last_hot >= measured::BURNOUT_HOLD_S;
    let cut = last_hot + measured::BURNOUT_HOLD_S;
    let trim =
        |c: Vec<[f64; 2]>| -> Vec<[f64; 2]> { c.into_iter().filter(|p| p[0] <= cut).collect() };
    let shift = (model.liftoff_s - model.ignition_s).max(0.0);
    let curve: Vec<[f64; 2]> = trim(curve)
        .into_iter()
        .map(|p| [p[0] + shift, p[1]])
        .collect();
    // The band: the drag coefficient and the loaded mass at their excursions.
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for cd_k in [1.0 - CD_REL_SIGMA, 1.0 + CD_REL_SIGMA] {
        for dm in [-MASS_SIGMA_KG, MASS_SIGMA_KG] {
            let i = impulse(&trim(thrust_curve(d, &ax, model, t0, end_s, cd_k, dm).0));
            lo = lo.min(i);
            hi = hi.max(i);
        }
    }
    let tank: Vec<[f64; 2]> = d
        .tank
        .iter()
        .map(|p| [secs(p.0, t0), p.1])
        .filter(|p| p[0] >= 0.0 && p[0] <= cut)
        .map(|p| [p[0] + shift, p[1]])
        .collect();
    let mut out = measured::analyse(SOURCE_DERIVED, LABEL_DERIVED, curve, &tank, complete);
    out.ignition_ms = Some(t0 - (shift * 1000.0) as i64);
    out.liftoff_ms = Some(t0);
    out.form = Some(form.into());
    out.impulse_band_ns = Some([compute::round(lo, 0), compute::round(hi, 0)]);
    out.notes.push(match form {
        "imu" if signed => "From the accelerometer's axial specific force (× mass, + drag); its axis and sign from the pad.".into(),
        "imu" => "From the accelerometer's magnitude (× mass, + drag): no pad samples to find its axis, so the coast is not told apart by sign.".into(),
        _ => "From the velocity (mass × dv/dt + drag + weight along the path): no accelerometer at a usable rate.".into(),
    });
    out.notes.push(format!(
        "Times from ignition with the predicted liftoff delay; the curve starts at liftoff: thrust below the weight on the rail is not observable. Band: drag coefficient ±{:.0} % and loaded mass ±{MASS_SIGMA_KG} kg; sensor noise is not in it.",
        CD_REL_SIGMA * 100.0
    ));
    Some(out)
}
