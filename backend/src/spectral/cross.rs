//! Cross-spectral analysis of two signals on one time grid
//! (docs/fft-analysis.md, "Cross-spectrum"): averaged over Welch segments or
//! multitaper tapers, the magnitude-squared coherence
//! `|Sxy|² / (Sxx·Syy)` (1 where `y` follows `x` linearly, near 0 where they
//! are unrelated), the cross-spectrum phase `arg Sxy` (`Sxy = conj(X)·Y`, as
//! SciPy's `csd`: positive when `y` leads `x`) and the transfer function
//! magnitude `|H1| = |Sxy| / Sxx` (`y` per unit of `x`). Coherence needs at
//! least two averages: with one it is 1 everywhere and says nothing.
use super::estimate::{self, Method, Plan, Request};
use super::{detrend, dft_in_place, dpss};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Cross {
    pub plan: Plan,
    pub coherence: Vec<f64>,
    pub phase_deg: Vec<f64>,
    pub transfer: Vec<f64>,
}

/// The cross-spectrum of `y` against `x` (same length, same rate).
pub(crate) fn cross(x: &[f64], y: &[f64], fs: f64, req: &Request) -> Result<Cross, String> {
    if x.len() != y.len() {
        return Err("The two signals do not share one time grid.".into());
    }
    let plan = estimate::plan(x.len(), fs, req)?;
    let tapers = match req.method {
        Method::Multitaper => dpss::dpss(plan.segment, req.nw, req.tapers),
        _ => vec![req.window.samples(plan.segment)],
    };
    if plan.averages * tapers.len() < 2 {
        return Err(
            "Coherence needs at least two averages: use Welch with more than one segment, or multitaper with K of 2 or more."
                .into(),
        );
    }
    let size = plan.fft_size;
    let bins = plan.bins;
    let (mut sxx, mut syy) = (vec![0.0; bins], vec![0.0; bins]);
    let (mut sr, mut si) = (vec![0.0; bins], vec![0.0; bins]);
    let (mut xr, mut xi) = (vec![0.0; size], vec![0.0; size]);
    let (mut yr, mut yi) = (vec![0.0; size], vec![0.0; size]);
    for s in 0..plan.averages {
        let range = s * plan.hop..s * plan.hop + plan.segment;
        let (px, py) = (
            detrend(&x[range.clone()], req.detrend),
            detrend(&y[range], req.detrend),
        );
        for taper in &tapers {
            for v in [&mut xr, &mut xi, &mut yr, &mut yi] {
                v.iter_mut().for_each(|z| *z = 0.0);
            }
            for i in 0..plan.segment {
                xr[i] = px[i] * taper[i];
                yr[i] = py[i] * taper[i];
            }
            dft_in_place(&mut xr, &mut xi);
            dft_in_place(&mut yr, &mut yi);
            for k in 0..bins {
                sxx[k] += xr[k] * xr[k] + xi[k] * xi[k];
                syy[k] += yr[k] * yr[k] + yi[k] * yi[k];
                // conj(X)·Y
                sr[k] += xr[k] * yr[k] + xi[k] * yi[k];
                si[k] += xr[k] * yi[k] - xi[k] * yr[k];
            }
        }
    }
    let coherence = (0..bins)
        .map(|k| {
            let d = sxx[k] * syy[k];
            if d > 0.0 {
                ((sr[k] * sr[k] + si[k] * si[k]) / d).min(1.0)
            } else {
                0.0
            }
        })
        .collect();
    let phase_deg = (0..bins)
        .map(|k| canonical_phase_deg(si[k].atan2(sr[k]).to_degrees()))
        .collect();
    let transfer = (0..bins)
        .map(|k| {
            if sxx[k] > 0.0 {
                sr[k].hypot(si[k]) / sxx[k]
            } else {
                0.0
            }
        })
        .collect();
    Ok(Cross {
        plan,
        coherence,
        phase_deg,
        transfer,
    })
}

/// `deg` in the half-open range (−180, 180], with no negative zero: the
/// signs of zero imaginary parts (the DC and Nyquist bins of real signals)
/// differ between platforms' floating point, and `atan2(±0, x<0)` gives
/// ±180, the same angle written two ways. Applied again after rounding.
pub(crate) fn canonical_phase_deg(deg: f64) -> f64 {
    let w = deg.rem_euclid(360.0);
    (if w > 180.0 { w - 360.0 } else { w }) + 0.0
}

/// Coherence below this is indistinguishable from none at `level`
/// confidence with `averages` independent averages: `1 − (1−level)^(1/(n−1))`.
pub(crate) fn coherence_threshold(averages: f64, level: f64) -> f64 {
    if averages <= 1.0 {
        return 1.0;
    }
    1.0 - (1.0 - level).powf(1.0 / (averages - 1.0))
}
