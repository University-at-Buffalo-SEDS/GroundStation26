//! Burn phases: ignition, the liquid N2O burn, the liquid→vapour transition,
//! the vapour tail and burnout (docs/apogee-planner.md section 8.1).
//!
//! A self-pressurised N2O tank holds its pressure while liquid is left: the
//! liquid boils to replace what flows out and the pressure sags slowly. When
//! the liquid runs out the tank holds only vapour, which expands as it flows:
//! the pressure decay steepens several-fold (the "knee"), the oxidiser flow
//! falls, and the chamber pressure and thrust drop to a decaying vapour tail.
//! The transition is found as that change point on each channel: a
//! continuous two-segment (hinge) least-squares fit, whose break is where the
//! slope changes, over a window from just after ignition to where the channel
//! has fallen to a calibrated fraction of its liquid-phase level. The tank
//! pressure is the reference (every fire has it); the chamber pressure and
//! the thrust corroborate it and stand in for it when it is missing.
//!
//! The window fractions were calibrated on the recorded fires (2026-10-31:
//! tank and chamber PTs; 2026-11-16: tank PT and thrust), leave-one-out
//! (`phases_tests.rs`). The detector is pure: the station runs it on every
//! burn report and on archived fires (`fire_archive`), and the offline
//! review runs the same file.
use serde::{Deserialize, Serialize};

/// Bumped whenever a detected value can change: archived fires whose stored
/// phases carry an older version are recomputed.
pub const DETECTOR_VERSION: u32 = 1;

/// Detector settings. The defaults are the calibration on the recorded fires.
#[derive(Clone, Debug, PartialEq)]
pub struct Params {
    /// Each channel's fit window ends where it has fallen to this fraction of
    /// its liquid-phase level (above its baseline).
    pub tank_frac: f64,
    pub chamber_frac: f64,
    pub thrust_frac: f64,
    /// A knee counts when the slope after it is at least this many times the
    /// slope before it (both falling) ...
    pub min_slope_ratio: f64,
    /// ... and the hinge explains at least this share of the straight line's
    /// residual.
    pub min_gain: f64,
    /// Estimates this far (s) from the reference one disagree.
    pub agree_s: f64,
    /// Burnout: thrust (else chamber pressure above its baseline) under this
    /// fraction of its peak.
    pub burnout_frac: f64,
    /// The tank counts as blown down below this pressure (psig).
    pub tank_empty_psig: f64,
    /// The floor of the transition's uncertainty (s): the leave-one-out error
    /// on the recorded fires.
    pub sigma_floor_s: f64,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            tank_frac: 0.40,
            chamber_frac: 0.30,
            thrust_frac: 0.50,
            min_slope_ratio: 2.0,
            min_gain: 0.6,
            agree_s: 0.35,
            burnout_frac: 0.05,
            tank_empty_psig: 5.0,
            sigma_floor_s: 0.10,
        }
    }
}

/// The channels, as (t s from the ignition reference, value) in time order.
/// An empty slice is a missing channel.
#[derive(Clone, Copy, Debug, Default)]
pub struct Channels<'a> {
    /// Thrust, N. Leave empty when the load cells did not measure it.
    pub thrust: &'a [[f64; 2]],
    /// Ox tank pressure, psig.
    pub tank: &'a [[f64; 2]],
    /// Chamber pressure, psig (any constant offset is fine).
    pub chamber: &'a [[f64; 2]],
    /// Main valve open, s (the reference is usually the valve opening: 0).
    pub valve_open_s: Option<f64>,
}

/// One change point a channel shows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Evidence {
    /// `tank`, `chamber` or `thrust`.
    pub channel: String,
    /// Where the slope changes, s.
    pub knee_s: f64,
    /// Slope before and after (unit per s).
    pub slope_before: f64,
    pub slope_after: f64,
    /// Share of a straight line's squared residual the hinge removes.
    pub fit_gain: f64,
    /// The window fitted, s.
    pub window: [f64; 2],
    /// Whether it entered the transition.
    pub used: bool,
    pub note: String,
}

/// A time to mark on the burn's charts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Marker {
    pub t_s: f64,
    pub label: String,
    /// `ignition`, `liquid_start`, `transition`, `burnout` or `tank_empty`.
    pub kind: String,
}

/// The burn's phases. Times are s from the ignition reference.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BurnPhases {
    pub detector_version: u32,
    /// Combustion starts (thrust 5 % of peak, else chamber pressure rise).
    pub ignition_s: Option<f64>,
    /// The startup transient ends: thrust (else chamber pressure) reaches
    /// 80 % of its liquid-phase median.
    pub liquid_start_s: Option<f64>,
    /// The liquid runs out: the knee.
    pub transition_s: Option<f64>,
    pub transition_sigma_s: Option<f64>,
    /// Thrust (else chamber pressure) falls under 5 % of its peak for good.
    pub burnout_s: Option<f64>,
    /// The tank is blown down (the vapour flow ends).
    pub tank_empty_s: Option<f64>,
    /// burnout − ignition, transition − ignition, burnout − transition.
    pub total_burn_s: Option<f64>,
    pub liquid_burn_s: Option<f64>,
    pub vapor_burn_s: Option<f64>,
    /// The thrust curve's impulse up to the transition and after it, N·s.
    pub liquid_impulse_ns: Option<f64>,
    pub vapor_impulse_ns: Option<f64>,
    pub liquid_impulse_fraction: Option<f64>,
    /// Phase impulse over phase duration, N.
    pub liquid_avg_thrust_n: Option<f64>,
    pub vapor_avg_thrust_n: Option<f64>,
    /// Tank pressure at the transition, psig.
    pub tank_psi_at_transition: Option<f64>,
    /// 0..1, and `high` (≥ 0.75), `medium` (≥ 0.5), `low` or `none`.
    pub confidence: f64,
    pub confidence_label: String,
    /// The channels the detector had: `tank`, `chamber`, `thrust`.
    pub channels: Vec<String>,
    pub evidence: Vec<Evidence>,
    pub notes: Vec<String>,
    pub markers: Vec<Marker>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Hinge {
    t: f64,
    slope_before: f64,
    slope_after: f64,
    gain: f64,
}

fn round(v: f64, digits: i32) -> f64 {
    let k = 10f64.powi(digits);
    (v * k).round() / k
}

fn median(mut xs: Vec<f64>) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    let n = xs.len();
    Some(if n % 2 == 1 {
        xs[n / 2]
    } else {
        0.5 * (xs[n / 2 - 1] + xs[n / 2])
    })
}

fn quantile(xs: &[f64], q: f64) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    let mut v = xs.to_vec();
    v.sort_by(|a, b| a.total_cmp(b));
    Some(v[((v.len() - 1) as f64 * q).round() as usize])
}

/// Finite points in time order, each replaced by the median of its
/// `n`-point neighbourhood (load-cell clamps and supply-dip spikes go).
fn clean(points: &[[f64; 2]], n: usize) -> Vec<(f64, f64)> {
    let mut p: Vec<(f64, f64)> = points
        .iter()
        .filter(|p| p[0].is_finite() && p[1].is_finite())
        .map(|p| (p[0], p[1]))
        .collect();
    p.sort_by(|a, b| a.0.total_cmp(&b.0));
    let len = p.len();
    (0..len)
        .map(|i| {
            // Symmetric at the ends too: the first and last points stay.
            let h = (n / 2).min(i).min(len - 1 - i);
            let (lo, hi) = (i - h, i + h + 1);
            (
                p[i].0,
                median(p[lo..hi].iter().map(|x| x.1).collect()).unwrap_or(p[i].1),
            )
        })
        .collect()
}

/// Least squares of y = a + b1·min(t − k, 0) + b2·max(t − k, 0): (sse, b1, b2).
fn hinge_at(points: &[(f64, f64)], k: f64) -> Option<(f64, f64, f64)> {
    let mut a = [[0.0f64; 3]; 3];
    let mut r = [0.0f64; 3];
    for (t, y) in points {
        let x = [1.0, (t - k).min(0.0), (t - k).max(0.0)];
        for i in 0..3 {
            r[i] += x[i] * y;
            for j in 0..3 {
                a[i][j] += x[i] * x[j];
            }
        }
    }
    let c = solve3(a, r)?;
    let sse = points
        .iter()
        .map(|(t, y)| {
            let e = c[0] + c[1] * (t - k).min(0.0) + c[2] * (t - k).max(0.0) - y;
            e * e
        })
        .sum();
    Some((sse, c[1], c[2]))
}

fn solve3(mut a: [[f64; 3]; 3], mut b: [f64; 3]) -> Option<[f64; 3]> {
    for col in 0..3 {
        let piv = (col..3).max_by(|&i, &j| a[i][col].abs().total_cmp(&a[j][col].abs()))?;
        if a[piv][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, piv);
        b.swap(col, piv);
        for row in 0..3 {
            if row != col {
                let f = a[row][col] / a[col][col];
                for k in 0..3 {
                    a[row][k] -= f * a[col][k];
                }
                b[row] -= f * b[col];
            }
        }
    }
    Some([b[0] / a[0][0], b[1] / a[1][1], b[2] / a[2][2]])
}

/// The best hinge over `points` (break searched every 0.01 s, at least three
/// points on each side) and its gain over a straight line.
fn hinge(points: &[(f64, f64)]) -> Option<Hinge> {
    if points.len() < 8 {
        return None;
    }
    let n = points.len();
    let (lo, hi) = (points[2].0, points[n - 3].0);
    let mut best: Option<(f64, f64, f64, f64)> = None;
    let mut k = lo;
    while k <= hi + 1e-9 {
        if let Some((sse, b1, b2)) = hinge_at(points, k)
            && best.is_none_or(|b| sse < b.0)
        {
            best = Some((sse, k, b1, b2));
        }
        k += 0.01;
    }
    let (sse, t, b1, b2) = best?;
    // The straight line's residual.
    let m = n as f64;
    let (st, sy) = points
        .iter()
        .fold((0.0, 0.0), |acc, (t, y)| (acc.0 + t, acc.1 + y));
    let (mt, my) = (st / m, sy / m);
    let (sxx, sxy) = points.iter().fold((0.0, 0.0), |acc, (t, y)| {
        (acc.0 + (t - mt).powi(2), acc.1 + (t - mt) * (y - my))
    });
    let slope = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    let sse_line: f64 = points
        .iter()
        .map(|(t, y)| (my + slope * (t - mt) - y).powi(2))
        .sum();
    let gain = if sse_line > 0.0 {
        1.0 - sse / sse_line
    } else {
        0.0
    };
    Some(Hinge {
        t,
        slope_before: b1,
        slope_after: b2,
        gain,
    })
}

/// A channel's knee: the hinge over [start, where it has fallen to `frac`
/// of its level at `start` above `base`].
fn knee(
    name: &str,
    points: &[(f64, f64)],
    start: f64,
    level: f64,
    base: f64,
    frac: f64,
    p: &Params,
) -> Option<Evidence> {
    let threshold = base + frac * (level - base);
    let end = points
        .iter()
        .find(|(t, v)| *t >= start + 0.5 && *v <= threshold)
        .map(|(t, _)| *t)
        .or_else(|| points.last().map(|x| x.0))?;
    let window: Vec<(f64, f64)> = points
        .iter()
        .copied()
        .filter(|(t, _)| *t >= start && *t <= end)
        .collect();
    let h = hinge(&window)?;
    let mut e = Evidence {
        channel: name.into(),
        knee_s: round(h.t, 3),
        slope_before: round(h.slope_before, 2),
        slope_after: round(h.slope_after, 2),
        fit_gain: round(h.gain, 3),
        window: [round(start, 3), round(end, 3)],
        used: false,
        note: String::new(),
    };
    let scale = (level - base).abs().max(1e-9);
    // Falling after the knee, several times faster than before it.
    let steeper = h.slope_after < 0.0
        && -h.slope_after >= p.min_slope_ratio * (-h.slope_before).max(0.02 * scale);
    if !steeper {
        e.note = format!(
            "no clear knee: the slope goes from {:.1} to {:.1} per s",
            h.slope_before, h.slope_after
        );
    } else if h.gain < p.min_gain {
        e.note = format!(
            "weak knee: the hinge removes only {:.0} % of a straight line's residual",
            h.gain * 100.0
        );
    }
    Some(e)
}

fn valid(e: &Evidence) -> bool {
    e.note.is_empty()
}

/// Trapezoid integral of the points over [a, b].
fn integral(points: &[(f64, f64)], a: f64, b: f64) -> f64 {
    let at = |t: f64| -> f64 {
        match points.iter().position(|p| p.0 >= t) {
            Some(0) => points[0].1,
            Some(i) => {
                let (p0, p1) = (points[i - 1], points[i]);
                let w = if p1.0 > p0.0 {
                    (t - p0.0) / (p1.0 - p0.0)
                } else {
                    0.0
                };
                p0.1 + w * (p1.1 - p0.1)
            }
            None => points.last().map_or(0.0, |p| p.1),
        }
    };
    let mut xs: Vec<f64> = vec![a];
    xs.extend(points.iter().map(|p| p.0).filter(|t| *t > a && *t < b));
    xs.push(b);
    xs.windows(2)
        .map(|w| 0.5 * (at(w[0]) + at(w[1])) * (w[1] - w[0]))
        .sum()
}

/// The burn's phases from its channels.
pub fn detect(ch: &Channels<'_>, p: &Params) -> BurnPhases {
    let mut out = BurnPhases {
        detector_version: DETECTOR_VERSION,
        ..Default::default()
    };
    // Peak, onset and burnout on the thrust as given (the burn report's
    // definition); the knee on the cleaned curve.
    let thrust_raw: Vec<(f64, f64)> = ch
        .thrust
        .iter()
        .filter(|p| p[0].is_finite() && p[1].is_finite())
        .map(|p| (p[0], p[1]))
        .collect();
    let thrust = clean(ch.thrust, 5);
    let tank = clean(ch.tank, 3);
    let chamber = clean(ch.chamber, 3);
    for (name, s) in [("tank", &tank), ("chamber", &chamber), ("thrust", &thrust)] {
        if s.len() >= 8 {
            out.channels.push(name.into());
        }
    }
    let have = |name: &str| out.channels.iter().any(|c| c == name);
    let (has_tank, has_chamber, has_thrust) = (have("tank"), have("chamber"), have("thrust"));
    if !has_chamber {
        out.notes.push(
            "no chamber pressure: the transition rests on the tank pressure and the thrust".into(),
        );
    }
    if !has_thrust {
        out.notes
            .push("no trusted thrust: no impulse split, burnout from the chamber pressure".into());
    }

    // ---- Ignition and the level of each channel.
    let thrust_peak = thrust_raw.iter().map(|x| x.1).fold(0.0, f64::max);
    let chamber_vals: Vec<f64> = chamber.iter().map(|x| x.1).collect();
    let chamber_base = quantile(&chamber_vals, 0.05).unwrap_or(0.0);
    let chamber_peak = chamber_vals.iter().copied().fold(f64::MIN, f64::max);
    let chamber_rise = chamber_peak - chamber_base;
    let chamber_ok = has_chamber && chamber_rise > 5.0;
    if has_chamber && !chamber_ok {
        out.notes
            .push("the chamber pressure shows no rise: not used".into());
    }
    let thrust_ok = has_thrust && thrust_peak > 0.0;
    let t_thrust_on = thrust_ok
        .then(|| {
            thrust_raw
                .iter()
                .find(|x| x.1 >= p.burnout_frac * thrust_peak)
                .map(|x| x.0)
        })
        .flatten();
    let t_chamber_on = chamber_ok
        .then(|| {
            chamber
                .iter()
                .find(|x| x.1 >= chamber_base + 0.2 * chamber_rise)
                .map(|x| x.0)
        })
        .flatten();
    let ignition = match (t_thrust_on, t_chamber_on) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    let ignition_est = ignition.unwrap_or(ch.valve_open_s.unwrap_or(0.0) + 0.1);
    if ignition.is_none() {
        out.notes
            .push("no thrust or chamber rise: ignition taken as the valve opening + 0.1 s".into());
    }
    let start = ignition_est + 0.3;

    // ---- Knees.
    let mut evidence: Vec<Evidence> = Vec::new();
    if has_tank {
        let level = median(
            tank.iter()
                .filter(|x| x.0 >= start && x.0 <= start + 0.3)
                .map(|x| x.1)
                .collect(),
        );
        if let Some(level) = level.filter(|l| *l > 20.0) {
            if let Some(e) = knee("tank", &tank, start, level, 0.0, p.tank_frac, p) {
                evidence.push(e);
            }
        } else {
            out.notes
                .push("the tank pressure is too low to show a knee".into());
        }
    }
    for (name, series, ok, base, frac) in [
        (
            "chamber",
            &chamber,
            chamber_ok,
            chamber_base,
            p.chamber_frac,
        ),
        ("thrust", &thrust, thrust_ok, 0.0, p.thrust_frac),
    ] {
        if !ok {
            continue;
        }
        // The liquid-phase level: the median of the second after the startup peak.
        let t_peak = series
            .iter()
            .filter(|x| x.0 <= start + 1.5)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map_or(start, |x| x.0);
        let s = start.max(t_peak + 0.1);
        let level = median(
            series
                .iter()
                .filter(|x| x.0 >= s && x.0 <= s + 1.0)
                .map(|x| x.1)
                .collect(),
        );
        if let Some(level) = level.filter(|l| *l > base)
            && let Some(e) = knee(name, series, s, level, base, frac, p)
        {
            evidence.push(e);
        }
    }

    // ---- Fusion: the tank's knee is the reference; the others agree or not.
    let reference = evidence
        .iter()
        .find(|e| e.channel == "tank" && valid(e))
        .or_else(|| evidence.iter().find(|e| e.channel == "chamber" && valid(e)))
        .or_else(|| evidence.iter().find(|e| valid(e)))
        .map(|e| e.knee_s);
    let mut confidence = 0.0f64;
    if let Some(r) = reference {
        let (mut sw, mut swt) = (0.0, 0.0);
        let mut used: Vec<f64> = Vec::new();
        for e in evidence.iter_mut() {
            if !valid(e) {
                continue;
            }
            if (e.knee_s - r).abs() > p.agree_s {
                e.note = format!(
                    "disagrees with the {:.2} s reference by {:+.2} s: not used",
                    r,
                    e.knee_s - r
                );
                confidence -= 0.15;
                continue;
            }
            let w = e.fit_gain.clamp(0.1, 1.0) * if e.channel == "thrust" { 0.6 } else { 1.0 };
            sw += w;
            swt += w * e.knee_s;
            used.push(e.knee_s);
            e.used = true;
            confidence += match e.channel.as_str() {
                "tank" => {
                    0.45 + 0.2 * ((e.fit_gain - p.min_gain) / (0.95 - p.min_gain)).clamp(0.0, 1.0)
                }
                "chamber" if used.len() == 1 => 0.45,
                "thrust" if used.len() == 1 => 0.35,
                _ => 0.15,
            };
        }
        let t = swt / sw;
        let spread = if used.len() > 1 {
            (used.iter().map(|x| (x - t).powi(2)).sum::<f64>() / (used.len() - 1) as f64).sqrt()
        } else {
            0.0
        };
        out.transition_s = Some(round(t, 3));
        out.transition_sigma_s = Some(round(spread.max(p.sigma_floor_s), 3));
        if !evidence.iter().any(|e| e.used && e.channel == "tank") {
            out.notes
                .push("no tank pressure knee: the transition is from the chamber pressure or thrust alone".into());
        }
    } else {
        out.notes
            .push("no liquid→vapour knee found on any channel".into());
    }
    out.confidence = round(confidence.clamp(0.0, 1.0), 2);
    out.confidence_label = if out.transition_s.is_none() {
        "none"
    } else if out.confidence >= 0.75 {
        "high"
    } else if out.confidence >= 0.5 {
        "medium"
    } else {
        "low"
    }
    .into();
    out.evidence = evidence;

    // ---- Burnout and the end of the vapour flow.
    let burnout = if thrust_ok {
        thrust_raw
            .iter()
            .rev()
            .find(|x| x.1 >= p.burnout_frac * thrust_peak)
            .map(|x| x.0)
    } else if chamber_ok {
        chamber
            .iter()
            .rev()
            .find(|x| x.1 >= chamber_base + p.burnout_frac * chamber_rise)
            .map(|x| x.0)
    } else {
        None
    };
    if burnout.is_none() {
        out.notes
            .push("no thrust or chamber pressure: burnout unknown".into());
    }
    let after = out.transition_s.unwrap_or(start);
    let tank0 = tank.first().map_or(0.0, |x| x.1);
    out.tank_empty_s = tank
        .iter()
        .find(|x| x.0 > after && x.1 <= p.tank_empty_psig.max(0.02 * tank0))
        .map(|x| round(x.0, 3));
    out.tank_psi_at_transition = out.transition_s.and_then(|t| {
        median(
            tank.iter()
                .filter(|x| (x.0 - t).abs() <= 0.1)
                .map(|x| x.1)
                .collect(),
        )
        .map(|v| round(v, 1))
    });

    // ---- Liquid start: the startup transient ends.
    let level_series = if thrust_ok {
        Some(&thrust)
    } else if chamber_ok {
        Some(&chamber)
    } else {
        None
    };
    let base = if thrust_ok { 0.0 } else { chamber_base };
    out.liquid_start_s = match (ignition, level_series, out.transition_s) {
        (Some(ig), Some(s), Some(tr)) => median(
            s.iter()
                .filter(|x| x.0 >= ig && x.0 <= tr)
                .map(|x| x.1 - base)
                .collect(),
        )
        .and_then(|m| {
            s.iter()
                .find(|x| x.0 >= ig && x.1 - base >= 0.8 * m)
                .map(|x| round(x.0, 3))
        }),
        (Some(ig), _, _) => Some(round(ig, 3)),
        _ => None,
    };

    // ---- Durations and the impulse split.
    out.ignition_s = ignition.map(|t| round(t, 3));
    out.burnout_s = burnout.map(|t| round(t, 3));
    if let (Some(ig), Some(bo)) = (out.ignition_s, out.burnout_s) {
        out.total_burn_s = Some(round(bo - ig, 3));
    }
    if let (Some(ig), Some(tr)) = (out.ignition_s, out.transition_s) {
        out.liquid_burn_s = Some(round((tr - ig).max(0.0), 3));
    }
    if let (Some(tr), Some(bo)) = (out.transition_s, out.burnout_s) {
        if bo < tr {
            out.notes.push(
                "burnout before the transition: the liquid did not run out before the flame went out"
                    .into(),
            );
        }
        out.vapor_burn_s = Some(round((bo - tr).max(0.0), 3));
    }
    if thrust_ok && let Some(tr) = out.transition_s {
        let first = thrust.first().map_or(0.0, |x| x.0);
        let last = thrust.last().map_or(0.0, |x| x.0);
        let liquid = integral(&thrust, first, tr).max(0.0);
        let vapor = integral(&thrust, tr, last).max(0.0);
        out.liquid_impulse_ns = Some(round(liquid, 1));
        out.vapor_impulse_ns = Some(round(vapor, 1));
        if liquid + vapor > 0.0 {
            out.liquid_impulse_fraction = Some(round(liquid / (liquid + vapor), 3));
        }
        out.liquid_avg_thrust_n = out
            .liquid_burn_s
            .filter(|d| *d > 0.05)
            .map(|d| round(liquid / d, 1));
        out.vapor_avg_thrust_n = out
            .vapor_burn_s
            .filter(|d| *d > 0.05)
            .map(|d| round(vapor / d, 1));
    }

    // ---- Chart markers.
    for (t, label, kind) in [
        (out.ignition_s, "ignition", "ignition"),
        (out.liquid_start_s, "liquid burn", "liquid_start"),
        (out.transition_s, "liquid → vapour", "transition"),
        (out.burnout_s, "burnout", "burnout"),
        (out.tank_empty_s, "tank empty", "tank_empty"),
    ] {
        if let Some(t) = t {
            out.markers.push(Marker {
                t_s: t,
                label: label.into(),
                kind: kind.into(),
            });
        }
    }
    out
}
