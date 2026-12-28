//! Measured thrust (docs/live-prediction.md, "Measured thrust"): the 1000 kg
//! thrust load cell after tare, and what a measured thrust curve gives (total
//! impulse, burn time, the liquid→vapour knee) whatever its source. The knee
//! is the burn report's detector (`burn_report::phases::detect`), run on the
//! thrust and, when the station has it, the ox tank pressure.
use super::*;
use crate::burn_report::phases;

/// Ignition on the thrust cell: the reading this far (kg) above its level of
/// 3 s to 0.5 s before (the burn report's "clear load on KG1000").
pub(crate) const IGNITION_RISE_KG: f64 = 20.0;
/// Bin width of the measured curve (s).
pub(crate) const BIN_S: f64 = 0.05;
/// Baseline window before a bin (s before it).
const BASELINE_FROM_S: f64 = 3.0;
const BASELINE_TO_S: f64 = 0.5;
/// The burn counts as over once thrust has stayed under 5 % of its peak this
/// long (s).
pub(crate) const BURNOUT_HOLD_S: f64 = 1.0;
/// No sample for this long (s): the data has ended.
const SILENT_S: f64 = 5.0;
/// Ended data still shows the burn's end when thrust stayed under 5 % for
/// this long (s) up to the last sample.
const BURNOUT_AT_END_S: f64 = 0.2;
/// Curve kept before ignition (s).
const PRE_S: f64 = 0.5;

pub(crate) const G0: f64 = 9.80665;

fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        0.5 * (v[n / 2 - 1] + v[n / 2])
    })
}

/// Medians of `BIN_S` bins: (bin start ms, value), in time order.
pub(crate) fn bins(samples: &[(i64, f64)]) -> Vec<(i64, f64)> {
    let w = (BIN_S * 1000.0) as i64;
    let mut out: Vec<(i64, f64)> = Vec::new();
    let mut cur: Option<(i64, Vec<f64>)> = None;
    let mut sorted: Vec<(i64, f64)> = samples
        .iter()
        .copied()
        .filter(|s| s.1.is_finite())
        .collect();
    sorted.sort_by_key(|s| s.0);
    for (t, v) in sorted {
        let b = t.div_euclid(w) * w;
        match &mut cur {
            Some((cb, vals)) if *cb == b => vals.push(v),
            _ => {
                if let Some((cb, vals)) = cur.take()
                    && let Some(m) = median(vals)
                {
                    out.push((cb, m));
                }
                cur = Some((b, vec![v]));
            }
        }
    }
    if let Some((cb, vals)) = cur
        && let Some(m) = median(vals)
    {
        out.push((cb, m));
    }
    out
}

/// The first ignition in the binned reading: (index, tare kg).
pub(crate) fn ignition(b: &[(i64, f64)]) -> Option<(usize, f64)> {
    let (from, to) = (
        (BASELINE_FROM_S * 1000.0) as i64,
        (BASELINE_TO_S * 1000.0) as i64,
    );
    let mut lo = 0usize;
    for (i, (t, v)) in b.iter().enumerate() {
        while lo < i && b[lo].0 < t - from {
            lo += 1;
        }
        let base: Vec<f64> = b[lo..i]
            .iter()
            .filter(|x| x.0 <= t - to)
            .map(|x| x.1)
            .collect();
        // At least a second of baseline.
        if base.len() * (BIN_S * 1000.0) as usize >= 1000
            && let Some(m) = median(base)
            && v - m > IGNITION_RISE_KG
        {
            return Some((i, m));
        }
    }
    None
}

/// What a measured thrust curve gives. `curve` is (s from ignition, N);
/// `tank` (s from ignition, psig) may be empty. `complete`: the burn is over.
pub(crate) fn analyse(
    source: &str,
    label: &str,
    curve: Vec<[f64; 2]>,
    tank: &[[f64; 2]],
    complete: bool,
) -> MeasuredBurn {
    let peak = curve.iter().map(|p| p[1]).fold(0.0, f64::max);
    let on = curve.iter().find(|p| p[1] >= 0.05 * peak).map(|p| p[0]);
    let off = curve
        .iter()
        .rev()
        .find(|p| p[1] >= 0.05 * peak)
        .map(|p| p[0]);
    let impulse: f64 = curve
        .windows(2)
        .filter(|w| w[0][0] >= on.unwrap_or(0.0) - BIN_S)
        .map(|w| 0.5 * (w[0][1].max(0.0) + w[1][1].max(0.0)) * (w[1][0] - w[0][0]))
        .sum();
    let mut out = MeasuredBurn {
        source: source.into(),
        label: label.into(),
        complete,
        total_impulse_ns: Some(compute::round(impulse, 0)),
        peak_thrust_n: (peak > 0.0).then(|| compute::round(peak, 0)),
        burn_time_s: match (on, off, complete) {
            (Some(a), Some(b), true) => Some(compute::round(b - a, 2)),
            _ => None,
        },
        ..Default::default()
    };
    if complete && curve.len() >= 8 {
        let ph = phases::detect(
            &phases::Channels {
                thrust: &curve,
                tank,
                chamber: &[],
                valve_open_s: None,
            },
            &phases::Params::default(),
        );
        out.transition_s = ph.transition_s.map(|x| compute::round(x, 2));
        out.liquid_burn_s = ph.liquid_burn_s.map(|x| compute::round(x, 2));
        out.vapour_burn_s = ph.vapor_burn_s.map(|x| compute::round(x, 2));
        if ph.transition_s.is_none() {
            out.notes.push(format!(
                "No liquid→vapour knee found on the measured curve ({}).",
                ph.notes.join("; ")
            ));
        }
    }
    out.curve = curve
        .into_iter()
        .map(|p| [compute::round(p[0], 3), compute::round(p[1], 1)])
        .collect();
    let stride = out.curve.len().div_ceil(compute::CURVE_POINTS * 2).max(1);
    out.curve = out.curve.iter().copied().step_by(stride).collect();
    out
}

/// The thrust cell's burn from its samples (ms, kg) and the ox tank pressure
/// (ms, psig): the first ignition in the buffer, tared to the reading before
/// it. None before an ignition. Only a fallen thrust ends a burn: data that
/// stops under thrust (nothing for [`SILENT_S`] at `now_ms`) is said to have
/// ended during the burn.
pub(crate) fn load_cell_burn(
    samples: &[(i64, f64)],
    tank: &[(i64, f64)],
    label: &str,
    now_ms: i64,
) -> Option<MeasuredBurn> {
    let b = bins(samples);
    let (i0, tare) = ignition(&b)?;
    let t_ign = b[i0].0;
    let pre = (PRE_S * 1000.0) as i64;
    let curve: Vec<[f64; 2]> = b
        .iter()
        .filter(|x| x.0 >= t_ign - pre)
        .map(|x| [(x.0 - t_ign) as f64 / 1000.0, (x.1 - tare) * G0])
        .collect();
    let peak = curve.iter().map(|p| p[1]).fold(0.0, f64::max);
    let last_hot = curve
        .iter()
        .rev()
        .find(|p| p[1] >= 0.05 * peak)
        .map(|p| p[0])
        .unwrap_or(0.0);
    let newest = (b.last()?.0 - t_ign) as f64 / 1000.0;
    let quiet = newest - last_hot >= BURNOUT_HOLD_S;
    let silent = (now_ms - b.last()?.0) as f64 / 1000.0 > SILENT_S;
    let complete = quiet || silent && newest - last_hot >= BURNOUT_AT_END_S;
    let last_n = curve.last()?[1];
    // Trim the tail a little after burnout.
    let end = last_hot + BURNOUT_HOLD_S;
    let curve: Vec<[f64; 2]> = curve.into_iter().filter(|p| p[0] <= end).collect();
    let tank: Vec<[f64; 2]> = bins(tank)
        .into_iter()
        .map(|x| [(x.0 - t_ign) as f64 / 1000.0, x.1])
        .filter(|p| p[0] >= -PRE_S && p[0] <= end)
        .collect();
    let mut out = analyse(SOURCE_LOAD_CELL, label, curve, &tank, complete);
    out.ignition_ms = Some(t_ign);
    out.tare_kg = Some(compute::round(tare, 2));
    if silent && !complete {
        out.data_ended = true;
        out.notes.push(format!(
            "Data ended during the burn: the cell's last reading is {newest:.2} s after ignition, at {last_n:.0} N. The total impulse and the peak are at least the values shown; the burn time is not known."
        ));
    }
    out.notes.push(format!(
        "Tared to the cell's median of {BASELINE_FROM_S}–{BASELINE_TO_S} s before ignition ({tare:.1} kg), on top of any zero the DAQ applied."
    ));
    Some(out)
}

/// A channel (ms, value) as (s from `t_ign`, value) in `BIN_S` medians over
/// `[-PRE_S, end_s]`, optionally relative to its value at ignition.
pub(crate) fn series_from(
    samples: &[(i64, f64)],
    t_ign: i64,
    end_s: f64,
    relative: bool,
) -> Vec<[f64; 2]> {
    let pts: Vec<[f64; 2]> = bins(samples)
        .into_iter()
        .map(|x| [(x.0 - t_ign) as f64 / 1000.0, x.1])
        .filter(|p| p[0] >= -PRE_S && p[0] <= end_s)
        .collect();
    let base = if relative {
        median(pts.iter().filter(|p| p[0] < 0.0).map(|p| p[1]).collect()).unwrap_or(0.0)
    } else {
        0.0
    };
    let stride = pts.len().div_ceil(compute::CURVE_POINTS * 2).max(1);
    pts.into_iter()
        .step_by(stride)
        .map(|p| [compute::round(p[0], 3), compute::round(p[1] - base, 2)])
        .collect()
}

/// Predicted against measured: one row per quantity both sides have.
pub(crate) fn comparison(p: &MotorPrediction, m: &MeasuredBurn) -> Vec<ComparisonRow> {
    let pick = |id: &str| p.motor.iter().find(|s| s.id == id).and_then(|s| s.value);
    let ph = p.phases.as_ref();
    // A lower bound is no measurement to hold the prediction against.
    let whole = |v: Option<f64>| v.filter(|_| !m.data_ended);
    let rows = [
        (
            "total_impulse_ns",
            "Total impulse",
            "N·s",
            pick("total_impulse_ns"),
            whole(m.total_impulse_ns),
        ),
        (
            "burn_time_s",
            "Burn time",
            "s",
            ph.map(|x| x.total_burn_s).or(pick("burn_time_s")),
            m.burn_time_s,
        ),
        (
            "liquid_burn_s",
            "Liquid burn",
            "s",
            ph.map(|x| x.liquid_burn_s),
            m.liquid_burn_s,
        ),
        (
            "vapour_burn_s",
            "Vapour burn",
            "s",
            ph.map(|x| x.vapour_burn_s),
            m.vapour_burn_s,
        ),
        (
            "transition_s",
            "Liquid → vapour (from ignition)",
            "s",
            ph.map(|x| x.transition_s - x.ignition_s),
            m.transition_s,
        ),
        (
            "peak_thrust_n",
            "Peak thrust",
            "N",
            pick("peak_thrust_n"),
            whole(m.peak_thrust_n),
        ),
    ];
    rows.into_iter()
        .map(|(id, label, unit, pr, me)| comparison_row(id, label, unit, pr, me))
        .collect()
}

pub(crate) fn comparison_row(
    id: &str,
    label: &str,
    unit: &str,
    predicted: Option<f64>,
    measured: Option<f64>,
) -> ComparisonRow {
    let error = match (predicted, measured) {
        (Some(p), Some(m)) => Some(m - p),
        _ => None,
    };
    let digits = if unit == "s" { 2 } else { 0 };
    ComparisonRow {
        id: id.into(),
        label: label.into(),
        unit: unit.into(),
        predicted: predicted.map(|x| compute::round(x, digits)),
        measured: measured.map(|x| compute::round(x, digits)),
        error: error.map(|x| compute::round(x, digits)),
        error_pct: match (error, predicted) {
            (Some(e), Some(p)) if p.abs() > 1e-9 => Some(compute::round(100.0 * e / p, 1)),
            _ => None,
        },
    }
}
