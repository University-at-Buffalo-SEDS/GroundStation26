//! Spectral windows and their corrections (docs/fft-analysis.md, "Windows").
//!
//! Every window is the periodic (DFT-even) form, the first `n` samples of the
//! symmetric window of `n + 1`: cosine sums then have exact nulls at whole
//! bins and their published ENBW. Dolph-Chebyshev alone is symmetric, which
//! keeps its sidelobes exactly at the level asked for (the periodic form
//! drops an end spike and lets them rise a few dB). These are FlightForge's
//! conventions (`flightforge_fire::spectral::window`), so the two give the
//! same numbers for the same data. Every correction is computed from the
//! window's own samples, so a parametric window (Kaiser β, Dolph-Chebyshev
//! sidelobe level) is corrected exactly for its parameter:
//!
//! - coherent gain `Σw / n`: a sine of amplitude A reads `2·|X| / Σw = A`;
//! - ENBW `n·Σw² / (Σw)²` bins: the one-sided PSD `2·|X|² / (fs·Σw²)` of
//!   white noise reads its true density, and Parseval holds;
//! - the half-power (−3 dB) main-lobe width in bins, from the window's own
//!   zero-padded transform: a pure sine's peak is this wide, so peak widths
//!   and Q are judged against it.
use super::{czt, fft};
use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    Rectangular,
    Hann,
    Hamming,
    /// 4-term Blackman-Harris (−92 dB sidelobes): the analysis default.
    #[default]
    BlackmanHarris,
    /// 4-term Blackman-Nuttall (−98 dB sidelobes).
    BlackmanNuttall,
    /// 7-term Blackman-Harris (about −180 dB sidelobes).
    BlackmanHarris7,
    /// Heinzel's HFT90D flat-top: amplitude to within 0.004 dB anywhere
    /// between bins (ENBW 3.883 bins, −90.2 dB sidelobes).
    FlatTop,
    /// Kaiser with shape β.
    Kaiser,
    /// Dolph-Chebyshev with equal sidelobes at the given level.
    DolphChebyshev,
}

/// Every window, the plain ones first.
pub(crate) const ALL: [WindowKind; 9] = [
    WindowKind::BlackmanHarris,
    WindowKind::BlackmanNuttall,
    WindowKind::Hann,
    WindowKind::Hamming,
    WindowKind::FlatTop,
    WindowKind::Rectangular,
    WindowKind::BlackmanHarris7,
    WindowKind::Kaiser,
    WindowKind::DolphChebyshev,
];

pub(crate) const DEFAULT_KAISER_BETA: f64 = 12.0;
pub(crate) const DEFAULT_SIDELOBE_DB: f64 = 120.0;

const BLACKMAN_HARRIS: [f64; 4] = [0.35875, 0.48829, 0.14128, 0.01168];
const BLACKMAN_NUTTALL: [f64; 4] = [0.3635819, 0.4891775, 0.1365995, 0.0106411];
const BLACKMAN_HARRIS_7: [f64; 7] = [
    0.271_051_400_693_42,
    0.433_297_939_234_48,
    0.218_122_999_543_11,
    0.065_925_446_388_03,
    0.010_811_742_098_37,
    0.000_776_584_825_22,
    0.000_013_887_217_35,
];
/// HFT90D (Heinzel, Rüdiger and Schilling 2002), scaled to a peak of 1 by
/// `cosine_sum`.
const HFT90D: [f64; 5] = [1.0, 1.942_604, 1.340_318, 0.440_811, 0.043_097];

impl WindowKind {
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Rectangular => "rectangular",
            Self::Hann => "hann",
            Self::Hamming => "hamming",
            Self::BlackmanHarris => "blackman_harris",
            Self::BlackmanNuttall => "blackman_nuttall",
            Self::BlackmanHarris7 => "blackman_harris_7",
            Self::FlatTop => "flat_top",
            Self::Kaiser => "kaiser",
            Self::DolphChebyshev => "dolph_chebyshev",
        }
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Rectangular => "Rectangular",
            Self::Hann => "Hann",
            Self::Hamming => "Hamming",
            Self::BlackmanHarris => "Blackman-Harris (4-term)",
            Self::BlackmanNuttall => "Blackman-Nuttall (4-term)",
            Self::BlackmanHarris7 => "Blackman-Harris (7-term)",
            Self::FlatTop => "Flat-top (HFT90D)",
            Self::Kaiser => "Kaiser",
            Self::DolphChebyshev => "Dolph-Chebyshev",
        }
    }
    /// Shown under "Advanced" in the custom FFT panel.
    pub(crate) fn advanced(self) -> bool {
        matches!(
            self,
            Self::BlackmanHarris7 | Self::Kaiser | Self::DolphChebyshev
        )
    }
}

/// A window and its parameter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Window {
    pub kind: WindowKind,
    /// Kaiser β (0 to 50).
    pub kaiser_beta: f64,
    /// Dolph-Chebyshev sidelobe attenuation, dB (20 to 300).
    pub sidelobe_db: f64,
}

impl Default for Window {
    fn default() -> Self {
        Self::of(WindowKind::default())
    }
}

impl Window {
    pub(crate) fn of(kind: WindowKind) -> Self {
        Self {
            kind,
            kaiser_beta: DEFAULT_KAISER_BETA,
            sidelobe_db: DEFAULT_SIDELOBE_DB,
        }
    }
    /// Refuses a parameter no window can use.
    pub(crate) fn validate(&self) -> Result<(), String> {
        match self.kind {
            WindowKind::Kaiser
                if !(self.kaiser_beta.is_finite() && (0.0..=50.0).contains(&self.kaiser_beta)) =>
            {
                Err("Kaiser β must be 0 to 50.".into())
            }
            WindowKind::DolphChebyshev
                if !(self.sidelobe_db.is_finite()
                    && (20.0..=300.0).contains(&self.sidelobe_db)) =>
            {
                Err("The Dolph-Chebyshev sidelobe level must be 20 to 300 dB.".into())
            }
            _ => Ok(()),
        }
    }
    /// The name as shown and written in export headers ("Kaiser (β 12)").
    pub(crate) fn name(&self) -> String {
        match self.kind {
            WindowKind::Kaiser => format!("Kaiser (β {})", trim(self.kaiser_beta)),
            WindowKind::DolphChebyshev => {
                format!("Dolph-Chebyshev ({} dB sidelobes)", trim(self.sidelobe_db))
            }
            k => k.label().to_owned(),
        }
    }
    /// `n` samples of the window: periodic, Dolph-Chebyshev symmetric.
    pub(crate) fn samples(&self, n: usize) -> Vec<f64> {
        if n == 0 {
            return Vec::new();
        }
        if n == 1 {
            return vec![1.0];
        }
        if self.kind == WindowKind::DolphChebyshev {
            return self.symmetric(n);
        }
        let mut w = self.symmetric(n + 1);
        w.truncate(n);
        w
    }
    /// `n` samples of the symmetric form (`w[0] = w[n−1]`).
    pub(crate) fn symmetric(&self, n: usize) -> Vec<f64> {
        if n < 2 {
            return vec![1.0; n];
        }
        match self.kind {
            WindowKind::Rectangular => vec![1.0; n],
            WindowKind::Hann => cosine_sum(&[0.5, 0.5], n),
            WindowKind::Hamming => cosine_sum(&[0.54, 0.46], n),
            WindowKind::BlackmanHarris => cosine_sum(&BLACKMAN_HARRIS, n),
            WindowKind::BlackmanNuttall => cosine_sum(&BLACKMAN_NUTTALL, n),
            WindowKind::BlackmanHarris7 => cosine_sum(&BLACKMAN_HARRIS_7, n),
            WindowKind::FlatTop => cosine_sum(&HFT90D, n),
            WindowKind::Kaiser => kaiser(n, self.kaiser_beta),
            WindowKind::DolphChebyshev => chebyshev(n, self.sidelobe_db),
        }
    }
    /// The window's corrections for `n` samples.
    pub(crate) fn properties(&self, n: usize) -> Properties {
        Properties::of(&self.samples(n), self.half_power_bins())
    }
    /// The half-power main-lobe width in bins (of the unpadded transform),
    /// from a 512-sample copy of the window padded 64 times: the width in
    /// bins hardly depends on the length.
    pub(crate) fn half_power_bins(&self) -> f64 {
        const N: usize = 512;
        const PAD: usize = 64;
        let w = self.samples(N);
        let size = N * PAD;
        let (mut re, mut im) = (vec![0.0; size], vec![0.0; size]);
        re[..N].copy_from_slice(&w);
        fft(&mut re, &mut im);
        let peak = re[0].hypot(im[0]);
        let level = peak / 2f64.sqrt();
        let mut prev = peak;
        for k in 1..size / 2 {
            let a = re[k].hypot(im[k]);
            if a <= level {
                let frac = (prev - level) / (prev - a).max(1e-300);
                let half = (k as f64 - 1.0 + frac) / PAD as f64;
                return 2.0 * half;
            }
            prev = a;
        }
        f64::NAN
    }
}

fn trim(v: f64) -> String {
    let t = format!("{v:.2}");
    t.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// What a window does to a spectrum.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Properties {
    /// `Σw / n`.
    pub coherent_gain: f64,
    /// `n·Σw² / (Σw)²`, bins.
    pub enbw_bins: f64,
    /// Half-power main-lobe width, bins.
    pub half_power_bins: f64,
    /// `Σw` and `Σw²`, for the amplitude and PSD scaling.
    pub sum: f64,
    pub sum_sq: f64,
}

impl Properties {
    pub(crate) fn of(w: &[f64], half_power_bins: f64) -> Self {
        let sum: f64 = w.iter().sum();
        let sum_sq: f64 = w.iter().map(|v| v * v).sum();
        let n = w.len().max(1) as f64;
        Self {
            coherent_gain: sum / n,
            enbw_bins: n * sum_sq / (sum * sum).max(1e-300),
            half_power_bins,
            sum,
            sum_sq,
        }
    }
}

/// `Σ (−1)^k a_k cos(2πk i / (n−1)) / Σ a_k`: symmetric, peak 1.
fn cosine_sum(a: &[f64], n: usize) -> Vec<f64> {
    let m = (n - 1) as f64;
    let peak: f64 = a.iter().sum();
    (0..n)
        .map(|i| {
            a.iter()
                .enumerate()
                .map(|(k, c)| {
                    let s = if k % 2 == 0 { 1.0 } else { -1.0 };
                    s * c * (2.0 * PI * k as f64 * i as f64 / m).cos()
                })
                .sum::<f64>()
                / peak
        })
        .collect()
}

/// The modified Bessel function I0 (power series; converges for any x).
pub(crate) fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, q) = (1.0, 1.0, x * x / 4.0);
    for k in 1..500 {
        term *= q / (k as f64 * k as f64);
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

fn kaiser(n: usize, beta: f64) -> Vec<f64> {
    let m = (n - 1) as f64;
    let d = bessel_i0(beta);
    (0..n)
        .map(|i| {
            let r = 2.0 * i as f64 / m - 1.0;
            bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / d
        })
        .collect()
}

/// Dolph-Chebyshev: the Chebyshev polynomial sampled in frequency and
/// transformed back (the usual construction, as SciPy's `chebwin`).
fn chebyshev(n: usize, at_db: f64) -> Vec<f64> {
    let order = (n - 1) as f64;
    let r = 10f64.powf(at_db / 20.0);
    let beta = (r.acosh() / order).cosh();
    let p: Vec<f64> = (0..n)
        .map(|k| {
            let x = beta * (PI * k as f64 / n as f64).cos();
            if x > 1.0 {
                (order * x.acosh()).cosh()
            } else if x < -1.0 {
                let s = if n % 2 == 1 { 1.0 } else { -1.0 };
                s * (order * (-x).acosh()).cosh()
            } else {
                (order * x.acos()).cos()
            }
        })
        .collect();
    let (re, im): (Vec<f64>, Vec<f64>) = if n % 2 == 1 {
        (p, vec![0.0; n])
    } else {
        p.iter()
            .enumerate()
            .map(|(k, v)| {
                let a = PI * k as f64 / n as f64;
                (v * a.cos(), v * a.sin())
            })
            .unzip()
    };
    let (w, _) = czt::dft(&re, &im);
    let w: Vec<f64> = if n % 2 == 1 {
        let half = n.div_ceil(2);
        let mut out: Vec<f64> = w[1..half].iter().rev().copied().collect();
        out.extend_from_slice(&w[..half]);
        out
    } else {
        let half = n / 2 + 1;
        let mut out: Vec<f64> = w[1..half].iter().rev().copied().collect();
        out.extend_from_slice(&w[1..half]);
        out
    };
    let top = w.iter().copied().fold(f64::MIN, f64::max);
    w.into_iter().map(|v| v / top).collect()
}
