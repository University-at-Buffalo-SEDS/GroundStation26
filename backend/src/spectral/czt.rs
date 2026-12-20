//! Transforms of any length and the zoom FFT: the chirp-z transform by
//! Bluestein's method (one radix-2 convolution), which evaluates the DFT at
//! `m` frequencies `f1, f1 + df, …` with any spacing `df`. Over a narrow
//! band this samples the spectrum far finer than a plain FFT of the same
//! data would, without padding the whole spectrum.
use super::{fft, ifft};
use std::f64::consts::PI;

/// `X_k = Σ_n x_n · e^{−j2π n (f1 + k·df) / fs}` for `k = 0..m`, of the
/// complex series `(re, im)`.
pub(crate) fn czt(
    re: &[f64],
    im: &[f64],
    f1: f64,
    df: f64,
    m: usize,
    fs: f64,
) -> (Vec<f64>, Vec<f64>) {
    let n = re.len();
    if n == 0 || m == 0 {
        return (vec![0.0; m], vec![0.0; m]);
    }
    let size = (n + m - 1).next_power_of_two();
    // W^(k²/2) with W = e^{−j2π df/fs}: angle −π·df/fs·k². When 2·fs/df is
    // whole (a plain DFT), k² is reduced modulo it first, which keeps the
    // angle small and exact.
    let period = 2.0 * fs / df;
    let whole = (period - period.round()).abs() < 1e-9 && (1.0..1e15).contains(&period);
    let chirp = |k: usize| -> (f64, f64) {
        let k2 = if whole {
            ((k as u128 * k as u128) % period.round() as u128) as f64
        } else {
            (k as f64) * (k as f64)
        };
        let a = -PI * df / fs * k2;
        (a.cos(), a.sin())
    };
    let w_a = 2.0 * PI * f1 / fs;
    let (mut ar, mut ai) = (vec![0.0; size], vec![0.0; size]);
    for i in 0..n {
        // x_n · A^{−n} · W^{n²/2}, A = e^{j2π f1/fs}.
        let (cr, ci) = chirp(i);
        let (sr, si) = ((-w_a * i as f64).cos(), (-w_a * i as f64).sin());
        let (pr, pi) = (cr * sr - ci * si, cr * si + ci * sr);
        ar[i] = re[i] * pr - im[i] * pi;
        ai[i] = re[i] * pi + im[i] * pr;
    }
    // The kernel W^{−k²/2} for k = −(n−1)..(m−1), wrapped.
    let (mut br, mut bi) = (vec![0.0; size], vec![0.0; size]);
    for k in 0..m.max(n) {
        let (cr, ci) = chirp(k);
        if k < m {
            br[k] = cr;
            bi[k] = -ci;
        }
        if k > 0 && k < n {
            br[size - k] = cr;
            bi[size - k] = -ci;
        }
    }
    fft(&mut ar, &mut ai);
    fft(&mut br, &mut bi);
    for i in 0..size {
        let (r, j) = (ar[i] * br[i] - ai[i] * bi[i], ar[i] * bi[i] + ai[i] * br[i]);
        ar[i] = r;
        ai[i] = j;
    }
    ifft(&mut ar, &mut ai);
    let mut out_r = Vec::with_capacity(m);
    let mut out_i = Vec::with_capacity(m);
    for k in 0..m {
        let (cr, ci) = chirp(k);
        out_r.push(ar[k] * cr - ai[k] * ci);
        out_i.push(ar[k] * ci + ai[k] * cr);
    }
    (out_r, out_i)
}

/// The forward DFT of any length (`czt` over the whole circle).
pub(crate) fn dft(re: &[f64], im: &[f64]) -> (Vec<f64>, Vec<f64>) {
    let n = re.len();
    if n.is_power_of_two() {
        let (mut r, mut i) = (re.to_vec(), im.to_vec());
        fft(&mut r, &mut i);
        return (r, i);
    }
    czt(re, im, 0.0, 1.0, n, n as f64)
}

/// A zoom spectrum over one band, scaled as [`super::estimate`] scales.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Zoom {
    pub freqs_hz: Vec<f64>,
    pub amplitude: Vec<f64>,
    pub psd: Vec<f64>,
    pub step_hz: f64,
    pub resolution_hz: f64,
    pub enbw_bins: f64,
    pub window: String,
}

/// The most points of a zoom spectrum.
pub(crate) const MAX_ZOOM_POINTS: usize = 16_384;

/// The zoom spectrum of `x` (detrended, windowed, the whole range) at
/// `points` frequencies from `f1` to `f2` Hz.
pub(crate) fn zoom(
    x: &[f64],
    fs: f64,
    window: super::window::Window,
    kind: super::Detrend,
    (f1, f2): (f64, f64),
    points: usize,
) -> Result<Zoom, String> {
    window.validate()?;
    if !(f1.is_finite() && f2.is_finite() && f1 >= 0.0 && f2 > f1 && f2 <= fs / 2.0) {
        return Err(format!(
            "The zoom band must lie between 0 and {:.1} Hz (half the sample rate) and end above its start.",
            fs / 2.0
        ));
    }
    if !(16..=MAX_ZOOM_POINTS).contains(&points) {
        return Err(format!(
            "A zoom spectrum has 16 to {MAX_ZOOM_POINTS} points."
        ));
    }
    if x.len() < super::estimate::MIN_SEGMENT {
        return Err("Too few samples for a spectrum.".into());
    }
    let w = window.samples(x.len());
    let props = super::window::Properties::of(&w, f64::NAN);
    let part = super::detrend(x, kind);
    let re: Vec<f64> = part.iter().zip(&w).map(|(a, b)| a * b).collect();
    let im = vec![0.0; re.len()];
    let df = (f2 - f1) / (points - 1) as f64;
    let (xr, xi) = czt(&re, &im, f1, df, points, fs);
    let side = |f: f64| if f <= 0.0 || f >= fs / 2.0 { 1.0 } else { 2.0 };
    let freqs_hz: Vec<f64> = (0..points).map(|k| f1 + k as f64 * df).collect();
    let amplitude = freqs_hz
        .iter()
        .enumerate()
        .map(|(k, f)| side(*f) * xr[k].hypot(xi[k]) / props.sum)
        .collect();
    let psd = freqs_hz
        .iter()
        .enumerate()
        .map(|(k, f)| side(*f) * (xr[k] * xr[k] + xi[k] * xi[k]) / (fs * props.sum_sq))
        .collect();
    Ok(Zoom {
        freqs_hz,
        amplitude,
        psd,
        step_hz: df,
        resolution_hz: fs / x.len() as f64,
        enbw_bins: props.enbw_bins,
        window: window.name(),
    })
}
