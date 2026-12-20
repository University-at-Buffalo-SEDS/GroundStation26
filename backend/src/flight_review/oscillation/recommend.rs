//! The recommended filter (docs/loadcell-oscillation.md section 4): the
//! thrust's own bandwidth from its fastest edge, notches only above twice
//! it, and a low-pass kept well above it when a broad ripple is left in the
//! middle of the burn after the notches (FlightForge's rule: ripple RMS
//! above 2 % of the peak load, low-pass at eight times the bandwidth).
use super::{ChannelData, Notch, Recommendation, Thresholds, round_to};
use crate::burn_report::Inputs;
use crate::burn_report::merge::Channel;
use crate::spectral::{filter, grid};

/// Centred moving average over `n` samples (odd), shorter at the ends.
pub(crate) fn moving_average(v: &[f64], n: usize) -> Vec<f64> {
    let h = n / 2;
    let mut sum = vec![0.0; v.len() + 1];
    for (i, x) in v.iter().enumerate() {
        sum[i + 1] = sum[i] + x;
    }
    (0..v.len())
        .map(|i| {
            let (a, b) = (i.saturating_sub(h), (i + h + 1).min(v.len()));
            (sum[b] - sum[a]) / (b - a) as f64
        })
        .collect()
}

/// The thrust cell's load over the burn on its own grid, as the deviation
/// from its level before ignition (whichever way the load goes), with the
/// grid's rate and start.
fn load(grid: &grid::Grid) -> Option<Vec<f64>> {
    let pre = grid.range(-1.5, -0.2);
    let base = crate::spectral::median(grid.values[pre].to_vec())?;
    let dev: Vec<f64> = grid.values.iter().map(|v| v - base).collect();
    let (hi, lo) = dev
        .iter()
        .fold((0.0f64, 0.0f64), |(h, l), v| (h.max(*v), l.min(*v)));
    Some(if hi >= -lo {
        dev
    } else {
        dev.iter().map(|v| -v).collect()
    })
}

/// 0.35 / the faster of the 10–90 % rise and 90–10 % fall of the thrust
/// cell's 0.1 s average over the burn, Hz.
pub(crate) fn envelope_bandwidth(inputs: &Inputs, t0: i64, burn_end_s: f64) -> Option<f64> {
    let samples = inputs.channels.get(&Channel::Kg1000)?;
    let (pts, _, _) = super::span_points(samples, t0);
    let pts: Vec<(f64, f64)> = pts
        .into_iter()
        .filter(|p| p.0 >= -2.0 && p.0 <= burn_end_s + 1.0)
        .collect();
    let grid = grid::uniform(&pts)?;
    let fs = grid.sample_rate_hz();
    let v = load(&grid)?;
    let avg = moving_average(&v, ((0.1 * fs).round() as usize) | 1);
    let top = avg.iter().copied().fold(f64::MIN, f64::max);
    if top.is_nan() || top <= 0.0 {
        return None;
    }
    let t = |i: usize| grid.time(i);
    let up = |level: f64| avg.iter().position(|x| *x >= level).map(t);
    let down = |level: f64| avg.iter().rposition(|x| *x >= level).map(t);
    let rise = up(0.9 * top).zip(up(0.1 * top)).map(|(b, a)| b - a);
    let fall = down(0.1 * top).zip(down(0.9 * top)).map(|(b, a)| b - a);
    let fastest = [rise, fall]
        .into_iter()
        .flatten()
        .filter(|x| *x > 0.0)
        .fold(f64::INFINITY, f64::min)
        .max(1.0 / fs);
    fastest.is_finite().then(|| round_to(0.35 / fastest, 3))
}

/// The recommended notches and low-pass.
pub(crate) fn recommend(
    data: &[ChannelData],
    notches: &[Notch],
    bandwidth: Option<f64>,
    notch_from: f64,
    burn_end_s: f64,
    t: &Thresholds,
) -> Recommendation {
    let mut out = Recommendation {
        notches: notches.to_vec(),
        envelope_bandwidth_hz: bandwidth,
        notch_from_hz: Some(round_to(notch_from, 2)),
        ..Recommendation::default()
    };
    for n in notches {
        out.reasons.push(format!(
            "Notch {:.2} Hz: a likely stand resonance in the burn, above {:.1} Hz (twice the thrust's own bandwidth).",
            n.freq_hz, notch_from
        ));
    }
    let Some(grid) = data
        .iter()
        .find(|d| d.channel == Channel::Kg1000)
        .and_then(|d| d.grid.as_ref())
    else {
        return out;
    };
    let fs = grid.sample_rate_hz();
    let sections: Vec<filter::Biquad> = notches
        .iter()
        .filter_map(|n| filter::Biquad::notch(n.freq_hz, n.q, fs))
        .collect();
    let notched = filter::filtfilt(&grid.values, &sections);
    let copy = grid::Grid {
        values: notched,
        ..grid.clone()
    };
    let Some(v) = load(&copy) else { return out };
    let avg = moving_average(&v, ((0.1 * fs).round() as usize) | 1);
    let burn = grid.range(0.0, burn_end_s);
    let peak = avg[burn.clone()].iter().copied().fold(0.0, f64::max);
    // The middle of the burn: 20 to 80 % of it.
    let mid = grid.range(0.2 * burn_end_s, 0.8 * burn_end_s);
    if mid.len() < 8 || peak.is_nan() || peak <= 0.0 {
        return out;
    }
    let slow = moving_average(&v, ((0.5 * fs).round() as usize) | 1);
    let ripple =
        (mid.clone().map(|i| (v[i] - slow[i]).powi(2)).sum::<f64>() / mid.len() as f64).sqrt();
    out.ripple_kg = Some(round_to(ripple, 4));
    if let Some(bw) = bandwidth
        && ripple > t.broadband_share * peak
    {
        let f = (t.lowpass_bandwidth_factor * bw)
            .max(4.0 * bw)
            .max(2.0)
            .min(0.4 * fs);
        if f > 2.0 * bw {
            let f = round_to(f, 1);
            out.lowpass_hz = Some(f);
            out.reasons.push(format!(
                "Low-pass {f:.1} Hz: a ripple of {ripple:.2} kg RMS ({:.1} % of the peak load) is left in the middle of the burn over many frequencies, which notches cannot take out. It sits at {:.0} times the thrust's own bandwidth ({bw:.2} Hz), so the impulse is kept.",
                100.0 * ripple / peak,
                f / bw
            ));
        }
    }
    out
}
