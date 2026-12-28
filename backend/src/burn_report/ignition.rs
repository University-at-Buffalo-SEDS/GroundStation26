//! Where the burn starts in the merged channels, and which KG1000 readings
//! above their cell's rating the load rose to (docs/apogee-planner.md
//! section 8).
use super::*;

/// [`ignition`] for other reviews of the same inputs (the load-cell
/// oscillation review, `flight_review/oscillation.rs`).
pub(crate) fn ignition_reference(inputs: &Inputs) -> Option<(i64, &'static str)> {
    ignition(inputs)
}

/// The ignition reference: the first main-valve open with load-cell data
/// around it, else the first clear unloading of KG50 / load on KG1000
/// (minus the nominal ignition delay).
pub(super) fn ignition(inputs: &Inputs) -> Option<(i64, &'static str)> {
    let k50 = inputs.series(Channel::Kg50);
    // No KG1000 reading counts for its height alone, only above its rating.
    let k1k = &inputs.kg1000_readings()[..];
    let mut valves = inputs.valve_open_ms.clone();
    valves.sort();
    let near: Vec<i64> = valves
        .into_iter()
        .filter(|t| k50.iter().chain(k1k).any(|s| (s.t_ms - t).abs() < 5_000))
        .collect();
    // A capture can hold earlier main-valve openings with no burn (the valve self-test of the GSE procedure): the
    // ignition is the opening the load cells answer within 3 s (KG50 unloading or load on KG1000); without a clear
    // answer, the first opening as before.
    if let Some(&t) = near
        .iter()
        .find(|&&t| load_answers(k50, k1k, t))
        .or(near.first())
    {
        return Some((t, "main_valve_open"));
    }
    // Over-range markers carry no level for the unloading detection. Dense
    // series (the HTFP streams at 1 kHz) are looked at in 20 ms means.
    let sorted = detection_series(k50);
    for (i, &(t_s, value)) in sorted.iter().enumerate() {
        let before: Vec<f64> = sorted[..i]
            .iter()
            .rev()
            .take_while(|p| t_s - p.0 <= 3_000)
            .map(|p| p.1)
            .collect();
        if before.len() < 10 {
            continue;
        }
        let base = median(before).unwrap_or(value);
        let next: Vec<f64> = sorted[i..].iter().take(5).map(|p| p.1).collect();
        if next.len() == 5 && median(next).is_some_and(|m| m < base - 3.0) {
            let k1k_first = k1k.iter().filter(|p| p.value > 20.0).map(|p| p.t_ms).min();
            let t = k1k_first.map_or(t_s, |k| k.min(t_s));
            return Some((t - 150, "load_cell_detected"));
        }
    }
    // No KG50 at all (an HTFP without a calibrated 50 kg cell): the first
    // clear load on KG1000, 20 kg over its level of the 3 s before.
    if sorted.is_empty() {
        let k = detection_series(k1k);
        for (i, &(t, _)) in k.iter().enumerate() {
            let before: Vec<f64> = k[..i]
                .iter()
                .rev()
                .take_while(|p| t - p.0 <= 3_000)
                .map(|p| p.1)
                .collect();
            if before.len() < 10 {
                continue;
            }
            let Some(base) = median(before) else { continue };
            let next: Vec<f64> = k[i..].iter().take(5).map(|p| p.1).collect();
            if next.len() == 5 && median(next).is_some_and(|m| m > base + 20.0) {
                return Some((t - 150, "load_cell_detected"));
            }
        }
    }
    None
}

/// A load-cell series for the burn detection: finite samples in time order,
/// in 20 ms means (at the first sample's time) when denser than that.
fn detection_series(series: &[Sample]) -> Vec<(i64, f64)> {
    let mut v: Vec<(i64, f64)> = series
        .iter()
        .filter(|s| s.value.is_finite())
        .map(|s| (s.t_ms, s.value))
        .collect();
    v.sort_by_key(|p| p.0);
    let span = v.last().map_or(0, |l| l.0) - v.first().map_or(0, |f| f.0);
    if (v.len() as i64) <= span / 20 + 1 {
        return v;
    }
    let mut out: Vec<(i64, f64)> = Vec::new();
    let mut bin: Option<(i64, i64, f64, u32)> = None;
    for (t, x) in v {
        match &mut bin {
            Some((index, _, sum, n)) if *index == t.div_euclid(20) => {
                *sum += x;
                *n += 1;
            }
            _ => {
                if let Some((_, at, sum, n)) = bin.take() {
                    out.push((at, sum / f64::from(n)));
                }
                bin = Some((t.div_euclid(20), t, x, 1));
            }
        }
    }
    if let Some((_, at, sum, n)) = bin {
        out.push((at, sum / f64::from(n)));
    }
    out
}

/// The load cells answer a main-valve opening at `t`: within 3 s the KG50 falls 3 kg below its median of the second
/// before, or the KG1000 reads more than 20 kg.
fn load_answers(k50: &[Sample], k1k: &[Sample], t: i64) -> bool {
    let before = median(
        k50.iter()
            .filter(|s| s.t_ms > t - 1_000 && s.t_ms <= t)
            .map(|s| s.value)
            .collect(),
    );
    let after: Vec<&Sample> = k50
        .iter()
        .filter(|s| s.t_ms > t && s.t_ms <= t + 3_000)
        .collect();
    let unloads = before.is_some_and(|b| {
        after
            .windows(5)
            .any(|w| median(w.iter().map(|s| s.value).collect()).is_some_and(|m| m < b - 3.0))
    });
    unloads
        || k1k
            .iter()
            .any(|s| s.t_ms > t && s.t_ms <= t + 3_000 && s.value > 20.0)
}

/// A stretch above the rating whose readings spread less than this (kg) is
/// a converter pinned at one code, not load. Evidence: the 11-16 clamp read
/// 1725.9968 kg, the same value to the last bit, 125 times in a row; a real
/// load varies by kilograms (the stand rings) at any rate.
const PINNED_SPREAD_KG: f64 = 0.01;

/// The KG1000 readings above their cell's rating that the load rose to
/// (time s, kg, rating kg): the stretches of consecutive readings above the
/// rating that hold for at least [`thrust::PERSIST_SAMPLES`] readings and are
/// not pinned at one value. A shorter stretch is a spike, and a pinned one a
/// clamp (a DAQ supply dip, docs/loadcell-investigation-2026-11.md): both are
/// left out with the cell's rails (`kg1000_clamp`) and make no lower bound.
pub(super) fn overloads(readings: &[(f64, f64, Option<f64>)]) -> Vec<(f64, f64, f64)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < readings.len() {
        let Some(rated) = readings[i].2 else {
            i += 1;
            continue;
        };
        let end = readings[i..]
            .iter()
            .position(|p| p.2.is_none())
            .map_or(readings.len(), |n| i + n);
        let run = &readings[i..end];
        let (lo, hi) = run.iter().fold((f64::MAX, f64::MIN), |(lo, hi), p| {
            (lo.min(p.1), hi.max(p.1))
        });
        if run.len() >= thrust::PERSIST_SAMPLES && hi - lo > PINNED_SPREAD_KG {
            out.extend(run.iter().map(|p| (p.0, p.1, rated)));
        }
        i = end;
    }
    out
}
