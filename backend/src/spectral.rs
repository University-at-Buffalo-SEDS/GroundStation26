//! Generic spectral analysis and filtering for recorded data
//! (docs/fft-analysis.md). The station's one FFT and filter
//! implementation: the load-cell FFT analysis of a burn
//! (`flight_review/oscillation.rs`) and its custom FFT runs use it, and
//! nothing else in the station carries a second copy.
//!
//! - [`fft`]: in-place radix-2 FFT; [`czt`]: any length (Bluestein) and the
//!   chirp-z zoom over a band.
//! - [`window`]: the windows with their coherent gain, ENBW and main-lobe
//!   width, computed from the window's own samples.
//! - [`estimate`]: single (zero-padded) periodograms, Welch averages with
//!   chi-squared confidence bands, multitaper (DPSS, [`dpss`]) and
//!   spectrograms, as sine amplitude and as one-sided PSD.
//! - [`cross`]: coherence, cross-spectrum phase and transfer function.
//! - [`peaks`]: peaks against a running-median floor.
//! - [`filter`]: zero-phase biquad notch and Butterworth low-pass.
//! - [`grid`]: a uniform time grid from recorded timestamps.
//!
//! Display and analysis only: everything works on copies of recorded data;
//! nothing here reads live data, sends a command or writes a recording.
use std::f64::consts::PI;

pub(crate) mod cross;
pub(crate) mod czt;
pub(crate) mod dpss;
pub(crate) mod estimate;
pub(crate) mod filter;
pub(crate) mod grid;
pub(crate) mod noise;
pub(crate) mod peaks;
pub(crate) mod window;

#[cfg(test)]
mod advanced_tests;
#[cfg(test)]
mod estimate_tests;
#[cfg(test)]
pub(crate) mod tests;

/// In-place radix-2 complex FFT (forward, no scaling). `re.len()` must be a
/// power of two and equal `im.len()`.
pub(crate) fn fft(re: &mut [f64], im: &mut [f64]) {
    transform(re, im, -1.0);
}

/// The DFT of any length in place: the radix-2 FFT for a power of two,
/// Bluestein's chirp-z otherwise (`czt::dft`).
pub(crate) fn dft_in_place(re: &mut [f64], im: &mut [f64]) {
    if re.len().is_power_of_two() {
        fft(re, im);
    } else {
        let (r, i) = czt::dft(re, im);
        re.copy_from_slice(&r);
        im.copy_from_slice(&i);
    }
}

/// The one-sided factor of bin `k` of an `size`-point transform: 1 at 0 Hz
/// and at Nyquist (an even size only), 2 elsewhere.
pub(crate) fn one_sided(k: usize, size: usize) -> f64 {
    if k == 0 || (size.is_multiple_of(2) && k == size / 2) {
        1.0
    } else {
        2.0
    }
}

/// The inverse of [`fft`], scaled by 1/n.
pub(crate) fn ifft(re: &mut [f64], im: &mut [f64]) {
    transform(re, im, 1.0);
    let n = re.len() as f64;
    for v in re.iter_mut().chain(im.iter_mut()) {
        *v /= n;
    }
}

fn transform(re: &mut [f64], im: &mut [f64], sign: f64) {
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
            let a = sign * 2.0 * PI * k as f64 / n as f64;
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

/// What is taken off a segment before it is windowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Detrend {
    None,
    Mean,
    /// The least-squares straight line (the default, as FlightForge).
    #[default]
    Linear,
}

impl Detrend {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Mean => "mean",
            Self::Linear => "linear",
        }
    }
}

/// `x` with its mean or least-squares line taken off.
pub(crate) fn detrend(x: &[f64], kind: Detrend) -> Vec<f64> {
    let n = x.len() as f64;
    if x.is_empty() || kind == Detrend::None {
        return x.to_vec();
    }
    let mean_x = x.iter().sum::<f64>() / n;
    if kind == Detrend::Mean || x.len() < 2 {
        return x.iter().map(|v| v - mean_x).collect();
    }
    let mean_i = (n - 1.0) / 2.0;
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

pub(crate) fn median(mut xs: Vec<f64>) -> Option<f64> {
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

/// `values` (one per frequency `i * step_hz`) held at their highest in even
/// steps of `out_step_hz` from 0 Hz up to `max_hz`: each output point is the
/// highest value within half a step of its frequency, so no peak is lost to
/// the thinning. Points are `[frequency of the step, value]`.
pub(crate) fn peak_hold(
    values: &[f64],
    step_hz: f64,
    out_step_hz: f64,
    max_hz: f64,
) -> Vec<[f64; 2]> {
    if values.is_empty() || step_hz.is_nan() || step_hz <= 0.0 {
        return Vec::new();
    }
    let out_step = out_step_hz.max(step_hz);
    let last = ((max_hz / out_step).floor() as usize)
        .min(((values.len() - 1) as f64 * step_hz / out_step) as usize);
    (0..=last)
        .map(|k| {
            let f = k as f64 * out_step;
            let lo = (((f - out_step / 2.0) / step_hz).ceil().max(0.0)) as usize;
            let hi = ((((f + out_step / 2.0) / step_hz).ceil()) as usize).min(values.len());
            let v = values[lo.min(values.len() - 1)..hi.max(lo + 1).min(values.len())]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            [f, v]
        })
        .collect()
}
