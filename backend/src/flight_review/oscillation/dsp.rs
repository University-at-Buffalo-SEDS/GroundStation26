//! Signal processing for the load-cell oscillation review
//! (docs/loadcell-oscillation.md): a uniform grid from recorded timestamps,
//! a Welch amplitude spectrum (linear detrend, Hann window, 50 % overlap),
//! peak detection against a running-median noise floor, and zero-phase
//! (forward-backward) biquad notch and low-pass filters.
//!
//! The FFT is a plain radix-2 one: Welch segments are powers of two, so no
//! FFT crate (and no new dependency for offline, `--locked` builds) is
//! needed. Everything here works on copies; nothing is written back.
use std::f64::consts::PI;

/// A Welch window needs at least this many samples.
pub(crate) const MIN_WINDOW_SAMPLES: usize = 32;
/// Shortest and longest Welch segment (samples, powers of two).
pub(crate) const MIN_SEGMENT: usize = 32;
pub(crate) const MAX_SEGMENT: usize = 16_384;
/// Timestamps count as even when every step is within this fraction of the
/// median step; otherwise the series is resampled.
pub(crate) const EVEN_TOLERANCE: f64 = 0.01;
/// A step longer than this many median steps is a gap (bridged linearly).
pub(crate) const GAP_STEPS: f64 = 3.0;

/// In-place radix-2 complex FFT (forward, no scaling). `re.len()` must be a
/// power of two and equal `im.len()`.
pub(crate) fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    assert!(n.is_power_of_two() && im.len() == n, "fft length");
    if n < 2 {
        return;
    }
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    // One twiddle table for every stage (exact cos/sin, no recurrence drift).
    let twiddle: Vec<(f64, f64)> = (0..n / 2)
        .map(|k| {
            let a = -2.0 * PI * k as f64 / n as f64;
            (a.cos(), a.sin())
        })
        .collect();
    let mut len = 2;
    while len <= n {
        let half = len / 2;
        let stride = n / len;
        for start in (0..n).step_by(len) {
            for k in 0..half {
                let (wr, wi) = twiddle[k * stride];
                let (a, b) = (start + k, start + k + half);
                let tr = re[b] * wr - im[b] * wi;
                let ti = re[b] * wi + im[b] * wr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
}

/// A series on a uniform time grid.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Grid {
    pub start_s: f64,
    pub dt_s: f64,
    pub values: Vec<f64>,
    /// The timestamps were uneven (or had gaps) and the values were linearly
    /// interpolated onto the grid.
    pub resampled: bool,
    /// Longest step between recorded samples, s.
    pub max_gap_s: f64,
    /// Steps longer than [`GAP_STEPS`] median steps (bridged linearly).
    pub gaps: usize,
}

impl Grid {
    pub(crate) fn sample_rate_hz(&self) -> f64 {
        1.0 / self.dt_s
    }
    pub(crate) fn time(&self, i: usize) -> f64 {
        self.start_s + i as f64 * self.dt_s
    }
    /// Index range of the samples inside `[from_s, to_s]`.
    pub(crate) fn range(&self, from_s: f64, to_s: f64) -> std::ops::Range<usize> {
        let n = self.values.len();
        let lo = ((from_s - self.start_s) / self.dt_s).ceil().max(0.0) as usize;
        let hi = (((to_s - self.start_s) / self.dt_s).floor() + 1.0).max(0.0) as usize;
        lo.min(n)..hi.min(n).max(lo.min(n))
    }
    /// The samples as (t s, value) pairs.
    pub(crate) fn points(&self, values: &[f64]) -> Vec<(f64, f64)> {
        values
            .iter()
            .enumerate()
            .map(|(i, v)| (self.time(i), *v))
            .collect()
    }
}

fn median(mut xs: Vec<f64>) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    xs.sort_by(f64::total_cmp);
    let n = xs.len();
    Some(if n % 2 == 1 {
        xs[n / 2]
    } else {
        0.5 * (xs[n / 2 - 1] + xs[n / 2])
    })
}

/// The series on a uniform grid. The sample rate comes from the timestamps:
/// the median step when the steps are even (within [`EVEN_TOLERANCE`]),
/// else the mean step leaving out gaps, and the values are then linearly
/// interpolated onto that grid (`resampled`). Non-finite values (over-range
/// markers) are left out first; samples at the same time are averaged.
/// None with fewer than two distinct times.
pub(crate) fn uniform(points: &[(f64, f64)]) -> Option<Grid> {
    let mut pts: Vec<(f64, f64)> = points
        .iter()
        .copied()
        .filter(|(t, v)| t.is_finite() && v.is_finite())
        .collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    // Average duplicate timestamps (ms-resolution clocks at high rates).
    let mut merged: Vec<(f64, f64, u32)> = Vec::with_capacity(pts.len());
    for (t, v) in pts {
        match merged.last_mut() {
            Some((lt, sum, n)) if (*lt - t).abs() < 1e-9 => {
                *sum += v;
                *n += 1;
            }
            _ => merged.push((t, v, 1)),
        }
    }
    let pts: Vec<(f64, f64)> = merged
        .into_iter()
        .map(|(t, sum, n)| (t, sum / f64::from(n)))
        .collect();
    if pts.len() < 2 {
        return None;
    }
    let steps: Vec<f64> = pts.windows(2).map(|w| w[1].0 - w[0].0).collect();
    let typical = median(steps.clone())?;
    if typical <= 0.0 {
        return None;
    }
    let max_gap_s = steps.iter().copied().fold(0.0, f64::max);
    let gaps = steps.iter().filter(|s| **s > GAP_STEPS * typical).count();
    let even = steps
        .iter()
        .all(|s| (s - typical).abs() <= EVEN_TOLERANCE * typical);
    if even {
        return Some(Grid {
            start_s: pts[0].0,
            dt_s: typical,
            values: pts.iter().map(|p| p.1).collect(),
            resampled: false,
            max_gap_s,
            gaps: 0,
        });
    }
    let inside: Vec<f64> = steps
        .iter()
        .copied()
        .filter(|s| *s <= GAP_STEPS * typical)
        .collect();
    let dt = if inside.is_empty() {
        typical
    } else {
        inside.iter().sum::<f64>() / inside.len() as f64
    };
    let (start, end) = (pts[0].0, pts[pts.len() - 1].0);
    let n = ((end - start) / dt).floor() as usize + 1;
    let mut values = Vec::with_capacity(n);
    let mut j = 0usize;
    for i in 0..n {
        let t = start + i as f64 * dt;
        while j + 2 < pts.len() && pts[j + 1].0 <= t {
            j += 1;
        }
        let (a, b) = (pts[j], pts[(j + 1).min(pts.len() - 1)]);
        let v = if b.0 > a.0 {
            let f = ((t - a.0) / (b.0 - a.0)).clamp(0.0, 1.0);
            a.1 + f * (b.1 - a.1)
        } else {
            a.1
        };
        values.push(v);
    }
    Some(Grid {
        start_s: start,
        dt_s: dt,
        values,
        resampled: true,
        max_gap_s,
        gaps,
    })
}

/// Removes the least-squares straight line.
pub(crate) fn detrend(x: &[f64]) -> Vec<f64> {
    let n = x.len() as f64;
    if x.len() < 2 {
        return x.iter().map(|_| 0.0).collect();
    }
    let mean_i = (n - 1.0) / 2.0;
    let mean_x = x.iter().sum::<f64>() / n;
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for (i, v) in x.iter().enumerate() {
        let di = i as f64 - mean_i;
        sxy += di * (v - mean_x);
        sxx += di * di;
    }
    let slope = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    x.iter()
        .enumerate()
        .map(|(i, v)| v - mean_x - slope * (i as f64 - mean_i))
        .collect()
}

/// The periodic Hann window (as for spectral analysis).
pub(crate) fn hann(n: usize) -> Vec<f64> {
    (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / n as f64).cos())
        .collect()
}

/// A one-sided amplitude spectrum.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Spectrum {
    pub sample_rate_hz: f64,
    pub segment: usize,
    pub segments: usize,
    /// Bin spacing, Hz (sample rate / segment).
    pub resolution_hz: f64,
    pub freqs_hz: Vec<f64>,
    /// Amplitude of a sine at each bin, in the signal's unit (a sine of
    /// amplitude A at a bin centre reads A).
    pub amplitude: Vec<f64>,
}

/// The Welch segment length: from `resolution_hz` when given (the power of
/// two at or above sample rate / resolution), else the largest power of two
/// that fits about seven 50 %-overlapping segments in the window; always
/// within [`MIN_SEGMENT`]..[`MAX_SEGMENT`] and at most the window. None when
/// the window holds fewer than [`MIN_WINDOW_SAMPLES`].
pub(crate) fn segment_for(n: usize, fs: f64, resolution_hz: Option<f64>) -> Option<usize> {
    if n < MIN_WINDOW_SAMPLES {
        return None;
    }
    let fits = prev_power_of_two(n);
    let wanted = match resolution_hz.filter(|r| r.is_finite() && *r > 0.0) {
        Some(r) => ((fs / r).ceil().max(1.0) as usize).next_power_of_two(),
        None => prev_power_of_two(n / 4).max(MIN_SEGMENT),
    };
    Some(wanted.clamp(MIN_SEGMENT, MAX_SEGMENT).min(fits))
}

fn prev_power_of_two(n: usize) -> usize {
    if n == 0 {
        0
    } else {
        1 << (usize::BITS - 1 - n.leading_zeros())
    }
}

/// Welch's method: segments of `segment` samples with 50 % overlap, each
/// linearly detrended and Hann-windowed; the bin powers are averaged and
/// returned as sine amplitudes. None when `segment` is not a power of two
/// or longer than `x`.
pub(crate) fn welch(x: &[f64], fs: f64, segment: usize) -> Option<Spectrum> {
    if !segment.is_power_of_two() || segment < 4 || segment > x.len() || !(fs > 0.0) {
        return None;
    }
    let step = segment / 2;
    let count = (x.len() - segment) / step + 1;
    let window = hann(segment);
    let gain: f64 = window.iter().sum();
    let bins = segment / 2 + 1;
    let mut power = vec![0.0; bins];
    let (mut re, mut im) = (vec![0.0; segment], vec![0.0; segment]);
    for s in 0..count {
        let part = detrend(&x[s * step..s * step + segment]);
        for i in 0..segment {
            re[i] = part[i] * window[i];
            im[i] = 0.0;
        }
        fft(&mut re, &mut im);
        for (k, p) in power.iter_mut().enumerate() {
            *p += re[k] * re[k] + im[k] * im[k];
        }
    }
    let amplitude = power
        .iter()
        .enumerate()
        .map(|(k, p)| {
            let scale = if k == 0 || k == bins - 1 { 1.0 } else { 2.0 };
            (p / count as f64).sqrt() * scale / gain
        })
        .collect();
    let resolution_hz = fs / segment as f64;
    Some(Spectrum {
        sample_rate_hz: fs,
        segment,
        segments: count,
        resolution_hz,
        freqs_hz: (0..bins).map(|k| k as f64 * resolution_hz).collect(),
        amplitude,
    })
}

/// Peak detection thresholds (docs/loadcell-oscillation.md section 3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PeakRules {
    pub min_hz: f64,
    pub max_hz: f64,
    pub prominence_db: f64,
    /// The noise floor is the running median over ± this many Hz (at least
    /// 8 bins each side).
    pub floor_halfwidth_hz: f64,
    pub max_peaks: usize,
}

/// One spectral peak.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Peak {
    pub bin: usize,
    /// Interpolated between bins (log-parabolic fit).
    pub freq_hz: f64,
    pub amplitude: f64,
    pub floor: f64,
    /// Height above the noise floor, dB (20·log10 of the amplitude ratio).
    pub prominence_db: f64,
    /// Width at half power (amplitude / √2), Hz; None when the peak does
    /// not fall that far before the floor window ends.
    pub width_hz: Option<f64>,
    pub q: Option<f64>,
}

/// The running-median noise floor of a spectrum.
pub(crate) fn noise_floor(s: &Spectrum, halfwidth_hz: f64) -> Vec<f64> {
    let n = s.amplitude.len();
    let h = ((halfwidth_hz / s.resolution_hz).round() as usize).max(8);
    (0..n)
        .map(|k| {
            let lo = k.saturating_sub(h);
            let hi = (k + h + 1).min(n);
            median(s.amplitude[lo..hi].to_vec()).unwrap_or(0.0)
        })
        .collect()
}

/// The dominant peaks, strongest (most prominent) first.
pub(crate) fn peaks(s: &Spectrum, rules: &PeakRules) -> Vec<Peak> {
    let a = &s.amplitude;
    let n = a.len();
    if n < 5 {
        return Vec::new();
    }
    let floor = noise_floor(s, rules.floor_halfwidth_hz);
    let h = ((rules.floor_halfwidth_hz / s.resolution_hz).round() as usize).max(8);
    let mut found: Vec<Peak> = Vec::new();
    for k in 1..n - 1 {
        let f = s.freqs_hz[k];
        if f < rules.min_hz || f > rules.max_hz {
            continue;
        }
        if !(a[k] > a[k - 1] && a[k] >= a[k + 1]) || !(floor[k] > 0.0) {
            continue;
        }
        let prominence_db = 20.0 * (a[k] / floor[k]).log10();
        if !(prominence_db >= rules.prominence_db) {
            continue;
        }
        // Log-parabolic interpolation (near exact for a Hann main lobe).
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
        let freq_hz = (k as f64 + p) * s.resolution_hz;
        let amplitude = (c - 0.25 * (l - r) * p).exp();
        let width_hz = half_power_width(a, k, h).map(|w| w * s.resolution_hz);
        found.push(Peak {
            bin: k,
            freq_hz,
            amplitude,
            floor: floor[k],
            prominence_db: 20.0 * (amplitude / floor[k]).log10(),
            width_hz,
            q: width_hz.filter(|w| *w > 0.0).map(|w| freq_hz / w),
        });
    }
    // Keep the strongest of peaks closer than 3 bins (one main lobe).
    found.sort_by(|x, y| y.prominence_db.total_cmp(&x.prominence_db));
    let mut kept: Vec<Peak> = Vec::new();
    for p in found {
        if kept.iter().all(|k| k.bin.abs_diff(p.bin) > 3) {
            kept.push(p);
        }
        if kept.len() >= rules.max_peaks {
            break;
        }
    }
    kept
}

/// Width (in bins) where the amplitude falls to peak / √2 on both sides,
/// linearly interpolated; None if it does not within `limit` bins.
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

/// A normalised biquad (a0 = 1), run in transposed direct form II.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Biquad {
    pub b: [f64; 3],
    pub a: [f64; 2],
    /// Samples the section takes to settle (for the edge padding).
    pub settle: usize,
}

impl Biquad {
    /// A notch at `f0` Hz with quality `q` (−3 dB bandwidth f0/q), RBJ
    /// cookbook. None unless 0 < f0 < Nyquist and q > 0.
    pub(crate) fn notch(f0: f64, q: f64, fs: f64) -> Option<Self> {
        if !(f0 > 0.0 && f0 < fs / 2.0 && q > 0.0) {
            return None;
        }
        let w0 = 2.0 * PI * f0 / fs;
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        let c = -2.0 * w0.cos();
        Some(Self {
            b: [1.0 / a0, c / a0, 1.0 / a0],
            a: [c / a0, (1.0 - alpha) / a0],
            // Envelope time constant q/(π f0); three of them.
            settle: (3.0 * q / (PI * f0) * fs).ceil() as usize,
        })
    }
    /// A second-order Butterworth low-pass at `fc` Hz (Q = 1/√2), RBJ
    /// cookbook. None unless 0 < fc < Nyquist.
    pub(crate) fn lowpass(fc: f64, fs: f64) -> Option<Self> {
        if !(fc > 0.0 && fc < fs / 2.0) {
            return None;
        }
        let w0 = 2.0 * PI * fc / fs;
        let alpha = w0.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        let cos = w0.cos();
        let a0 = 1.0 + alpha;
        Some(Self {
            b: [
                (1.0 - cos) / 2.0 / a0,
                (1.0 - cos) / a0,
                (1.0 - cos) / 2.0 / a0,
            ],
            a: [-2.0 * cos / a0, (1.0 - alpha) / a0],
            settle: (3.0 * fs / fc).ceil() as usize,
        })
    }
    /// Gain at DC.
    fn dc_gain(&self) -> f64 {
        (self.b[0] + self.b[1] + self.b[2]) / (1.0 + self.a[0] + self.a[1])
    }
    /// Filters `x`, starting in the steady state of its first sample (no
    /// start-up step).
    pub(crate) fn run(&self, x: &[f64]) -> Vec<f64> {
        let Some(&x0) = x.first() else {
            return Vec::new();
        };
        let g = self.dc_gain();
        let mut z1 = (g - self.b[0]) * x0;
        let mut z2 = (self.b[2] - self.a[1] * g) * x0;
        x.iter()
            .map(|&v| {
                let y = self.b[0] * v + z1;
                z1 = self.b[1] * v - self.a[0] * y + z2;
                z2 = self.b[2] * v - self.a[1] * y;
                y
            })
            .collect()
    }
}

/// Zero-phase filtering: the sections forward, then backward, over the
/// series extended at both ends by its odd reflection (as `filtfilt`). The
/// result has the input's length; the input is not changed.
pub(crate) fn filtfilt(x: &[f64], sections: &[Biquad]) -> Vec<f64> {
    let n = x.len();
    if sections.is_empty() || n < 2 {
        return x.to_vec();
    }
    let pad = sections
        .iter()
        .map(|s| s.settle)
        .max()
        .unwrap_or(0)
        .max(6)
        .min(n - 1);
    let mut y = Vec::with_capacity(n + 2 * pad);
    for i in (1..=pad).rev() {
        y.push(2.0 * x[0] - x[i]);
    }
    y.extend_from_slice(x);
    for i in 1..=pad {
        y.push(2.0 * x[n - 1] - x[n - 1 - i]);
    }
    for s in sections {
        y = s.run(&y);
    }
    y.reverse();
    for s in sections {
        y = s.run(&y);
    }
    y.reverse();
    y[pad..pad + n].to_vec()
}
