//! Spectral peaks against a running-median floor (docs/fft-analysis.md,
//! "Peaks"). Works on a zero-padded amplitude spectrum: a peak is the
//! highest point within one resolution step on each side, its height is
//! measured against the median of the spectrum around it, its frequency is
//! interpolated on the log amplitude, and its half-power width is judged
//! against the window's own main lobe (a pure sine is that wide): the width
//! beyond it, `√(w² − w_window²)`, gives the Q. A peak no wider than about
//! the main lobe gets the lower bound `f / w_window` and `q_lower_bound`.
use super::median;

/// Peak detection thresholds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PeakRules {
    pub min_hz: f64,
    pub max_hz: f64,
    pub prominence_db: f64,
    /// The floor is the median over ± this many Hz (at least eight main-lobe
    /// widths each side).
    pub floor_halfwidth_hz: f64,
    pub max_peaks: usize,
}

/// One spectral peak.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Peak {
    pub bin: usize,
    pub freq_hz: f64,
    pub amplitude: f64,
    pub floor: f64,
    /// Height above the floor, dB (20·log10 of the amplitude ratio).
    pub prominence_db: f64,
    /// Measured width at half power (amplitude / √2), Hz; None when the
    /// peak does not fall that far within the floor span.
    pub width_hz: Option<f64>,
    /// The width beyond the window's own main lobe, Hz.
    pub excess_width_hz: Option<f64>,
    pub q: Option<f64>,
    /// The peak is no wider than the window's main lobe: Q is at least `q`.
    pub q_lower_bound: bool,
}

/// The spectrum the peaks are looked for in.
pub(crate) struct Spectrum<'a> {
    pub amplitude: &'a [f64],
    /// Hz between values.
    pub step_hz: f64,
    /// `fs / samples`, Hz.
    pub resolution_hz: f64,
    /// The window's half-power main-lobe width, Hz.
    pub window_width_hz: f64,
}

/// The median of `a` over `±h` values around each of `at`.
fn floor_at(a: &[f64], at: usize, h: usize) -> f64 {
    let lo = at.saturating_sub(h);
    let hi = (at + h + 1).min(a.len());
    median(a[lo..hi].to_vec()).unwrap_or(0.0)
}

/// The dominant peaks, most prominent first.
pub(crate) fn peaks(s: &Spectrum, rules: &PeakRules) -> Vec<Peak> {
    let a = s.amplitude;
    let n = a.len();
    if n < 5 || s.step_hz.is_nan() || s.step_hz <= 0.0 {
        return Vec::new();
    }
    let pad = ((s.resolution_hz / s.step_hz).round() as usize).max(1);
    let own = s.window_width_hz.max(s.resolution_hz);
    let h = ((rules.floor_halfwidth_hz.max(8.0 * own)) / s.step_hz).round() as usize;
    let lo = ((rules.min_hz / s.step_hz).ceil() as usize).max(1);
    let hi = ((rules.max_hz / s.step_hz).floor() as usize).min(n - 2);
    let mut found: Vec<Peak> = Vec::new();
    if lo > hi {
        return found;
    }
    for k in lo..=hi {
        if a[k].is_nan()
            || a[k] <= 0.0
            || a[k] <= a[k - 1]
            || a[k] < a[k + 1]
            || a[k - 1].is_nan()
            || a[k + 1].is_nan()
        {
            continue;
        }
        let near = &a[k.saturating_sub(pad)..(k + pad + 1).min(n)];
        if near.iter().any(|x| *x > a[k]) {
            continue;
        }
        let floor = floor_at(a, k, h);
        if floor.is_nan() || floor <= 0.0 {
            continue;
        }
        let height = 20.0 * (a[k] / floor).log10();
        if height.is_nan() || height < rules.prominence_db {
            continue;
        }
        let (l, c, r) = (
            a[k - 1].max(1e-300).ln(),
            a[k].ln(),
            a[k + 1].max(1e-300).ln(),
        );
        let denom = l - 2.0 * c + r;
        let p = if denom < 0.0 {
            (0.5 * (l - r) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        let freq_hz = (k as f64 + p) * s.step_hz;
        let amplitude = (c - 0.25 * (l - r) * p).exp().max(a[k]);
        let width_hz = half_power_width(a, k, h).map(|w| w * s.step_hz);
        let (excess, q, bound) = match width_hz {
            Some(w) if w > 1.1 * own => {
                let e = (w * w - own * own).sqrt();
                (Some(e), Some(freq_hz / e), false)
            }
            Some(_) => (Some(0.0), Some(freq_hz / own), true),
            None => (None, None, false),
        };
        found.push(Peak {
            bin: k,
            freq_hz,
            amplitude,
            floor,
            prominence_db: 20.0 * (amplitude / floor).log10(),
            width_hz,
            excess_width_hz: excess,
            q,
            q_lower_bound: bound,
        });
    }
    // The strongest of peaks closer than three main lobes (or their widths).
    found.sort_by(|x, y| y.prominence_db.total_cmp(&x.prominence_db));
    let mut kept: Vec<Peak> = Vec::new();
    for p in found {
        let apart = |k: &Peak| {
            let room = (k.width_hz.unwrap_or(own) + p.width_hz.unwrap_or(own)).max(3.0 * own);
            (k.freq_hz - p.freq_hz).abs() > room
        };
        if kept.iter().all(apart) {
            kept.push(p);
        }
        if kept.len() >= rules.max_peaks {
            break;
        }
    }
    kept
}

/// Width (in values) where the amplitude falls to peak / √2 on both sides,
/// linearly interpolated; None if it does not within `limit` values.
fn half_power_width(a: &[f64], k: usize, limit: usize) -> Option<f64> {
    let level = a[k] / 2f64.sqrt();
    let mut left = None;
    for i in (k.saturating_sub(limit)..k).rev() {
        if a[i] <= level {
            let f = (level - a[i]) / (a[i + 1] - a[i]);
            left = Some(i as f64 + f);
            break;
        }
    }
    let mut right = None;
    for i in k + 1..(k + limit + 1).min(a.len()) {
        if a[i] <= level {
            let f = (a[i - 1] - level) / (a[i - 1] - a[i]);
            right = Some(i as f64 - 1.0 + f);
            break;
        }
    }
    Some(right? - left?)
}
