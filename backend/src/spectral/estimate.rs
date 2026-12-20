//! Spectral estimates (docs/fft-analysis.md, "Estimates"): one periodogram
//! over the whole range, Welch averages of overlapping segments, or
//! Thomson's multitaper; each zero-padded, detrended and windowed, and
//! returned both as sine amplitude and as one-sided power spectral density.
//!
//! Scaling, with `X` the transform of the windowed segment and `w` the
//! window (each taper for multitaper, averaged):
//! - amplitude `c·√⟨|X|²⟩ / √⟨(Σw)²⟩`: a sine of amplitude A reads A
//!   (`c` = 2, but 1 at 0 Hz and the Nyquist frequency);
//! - PSD `c·⟨|X|²⟩ / (fs·⟨Σw²⟩)`, unit²/Hz: white noise reads its density
//!   and the PSD summed over frequency gives the mean square (Parseval).
//!
//! Welch's equivalent degrees of freedom take the window overlap into
//! account (Welch 1967); the chi-squared bands are `ν/χ²(ν, 1−α/2)` and
//! `ν/χ²(ν, α/2)` times the PSD.
use super::window::{Properties, Window};
use super::{Detrend, detrend, dft_in_place, dpss, one_sided};
use serde::{Deserialize, Serialize};

/// The longest transform, samples (2^22).
pub(crate) const MAX_FFT: usize = 1 << 22;
/// The shortest segment, samples.
pub(crate) const MIN_SEGMENT: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// One periodogram over the whole range.
    #[default]
    Single,
    /// The average of overlapping windowed segments.
    Welch,
    /// Thomson's multitaper (DPSS) over the whole range.
    Multitaper,
}

impl Method {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Welch => "welch",
            Self::Multitaper => "multitaper",
        }
    }
}

/// How multitaper combines its eigenspectra (FlightForge's choices).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Weighting {
    /// Plain mean: ν = 2K.
    Unweighted,
    /// Weighted by each taper's concentration λ: ν = 2(Σλ)²/Σλ².
    Eigenvalue,
    /// Thomson's adaptive weights `b_k = S/(λ_k·S + (1 − λ_k)·σ²)`, which
    /// keep the leakier higher tapers from raising the floor next to strong
    /// lines; ν per bin `2(Σb²λ)²/Σb⁴λ²` (the plan serves its median).
    #[default]
    Adaptive,
}

impl Weighting {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Unweighted => "unweighted",
            Self::Eigenvalue => "eigenvalue",
            Self::Adaptive => "adaptive",
        }
    }
}

/// How to estimate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Request {
    pub window: Window,
    pub method: Method,
    /// Welch: samples per segment (the whole range otherwise).
    pub segment: usize,
    /// Welch: overlap of the segments, 0 to 0.9.
    pub overlap: f64,
    /// Zero padding: the transform is `segment × pad` points (1 to 8), as
    /// FlightForge pads; any length (Bluestein when not a power of two).
    pub pad: usize,
    pub detrend: Detrend,
    /// Multitaper: time-bandwidth product and number of tapers.
    pub nw: f64,
    pub tapers: usize,
    pub weighting: Weighting,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            window: Window::default(),
            method: Method::Single,
            segment: 0,
            overlap: 0.5,
            pad: 4,
            detrend: Detrend::Linear,
            nw: 4.0,
            tapers: 7,
            weighting: Weighting::Adaptive,
        }
    }
}

/// What an estimate will be, before it is computed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub samples: usize,
    pub sample_rate_hz: f64,
    pub segment: usize,
    /// Samples between segment starts.
    pub hop: usize,
    pub averages: usize,
    pub fft_size: usize,
    /// One-sided bins, 0 Hz to Nyquist.
    pub bins: usize,
    /// `fs / segment`, Hz.
    pub resolution_hz: f64,
    pub enbw_bins: f64,
    /// `ENBW × fs / segment`, Hz: how close two equal peaks may be and still
    /// be told apart (about).
    pub effective_resolution_hz: f64,
    /// `fs / fft_size`, Hz.
    pub step_hz: f64,
    pub coherent_gain: f64,
    pub half_power_bins: f64,
    /// Equivalent degrees of freedom of each PSD value.
    pub dof: f64,
    pub window: String,
    pub method: String,
    pub detrend: String,
}

/// The plan for `n` samples at `fs`, or why it cannot be done.
pub(crate) fn plan(n: usize, fs: f64, req: &Request) -> Result<Plan, String> {
    req.window.validate()?;
    if !(fs.is_finite() && fs > 0.0) {
        return Err("No sample rate.".into());
    }
    if n < MIN_SEGMENT {
        return Err(format!(
            "The range holds {n} samples; a spectrum needs at least {MIN_SEGMENT}."
        ));
    }
    if !(1..=8).contains(&req.pad) {
        return Err("Zero padding must be 1 to 8 times.".into());
    }
    let segment = match req.method {
        Method::Welch => {
            if req.segment < MIN_SEGMENT {
                return Err(format!(
                    "A Welch segment needs at least {MIN_SEGMENT} samples."
                ));
            }
            if req.segment > n {
                return Err(format!(
                    "The segment ({} samples) is longer than the range ({n} samples).",
                    req.segment
                ));
            }
            if !(req.overlap.is_finite() && (0.0..=0.9).contains(&req.overlap)) {
                return Err("The overlap must be 0 to 90 %.".into());
            }
            req.segment
        }
        _ => n,
    };
    if req.method == Method::Multitaper {
        if !(req.nw.is_finite() && (1.0..=20.0).contains(&req.nw)) {
            return Err("The multitaper NW must be 1 to 20.".into());
        }
        let most = (2.0 * req.nw).floor() as usize;
        if req.tapers < 1 || req.tapers > most {
            return Err(format!(
                "With NW {} use 1 to {most} tapers (K at most 2·NW; 2·NW − 1 keeps every taper well concentrated).",
                req.nw
            ));
        }
    }
    let fft_size = segment * req.pad;
    if fft_size > MAX_FFT {
        return Err(format!(
            "The transform would be {fft_size} points; at most {MAX_FFT}. Use a shorter range or less padding."
        ));
    }
    let hop = match req.method {
        // FlightForge's hop: the segment less the rounded overlap.
        Method::Welch => segment
            .saturating_sub((req.overlap * segment as f64).round() as usize)
            .max(1),
        _ => segment,
    };
    let averages = (n - segment) / hop + 1;
    let (enbw_bins, coherent_gain, half_power_bins, dof, window) = match req.method {
        Method::Multitaper => {
            let tapers = dpss::dpss(segment, req.nw, req.tapers);
            let mean_sum_sq = tapers
                .iter()
                .map(|t| t.iter().sum::<f64>().powi(2))
                .sum::<f64>()
                / tapers.len() as f64;
            let enbw = segment as f64 / mean_sum_sq.max(1e-300);
            let k = tapers.len() as f64;
            let dof = match req.weighting {
                Weighting::Eigenvalue => {
                    let l = dpss::concentrations(&tapers, req.nw);
                    let (s1, s2): (f64, f64) = (l.iter().sum(), l.iter().map(|v| v * v).sum());
                    2.0 * s1 * s1 / s2.max(1e-300)
                }
                // Adaptive: nominal until the data give the per-bin values.
                _ => 2.0 * k,
            };
            // The band ±W is the estimate's own width.
            (
                enbw,
                mean_sum_sq.sqrt() / segment as f64,
                2.0 * req.nw,
                dof,
                format!(
                    "DPSS multitaper (NW {}, K {}, {} weights)",
                    req.nw,
                    req.tapers,
                    req.weighting.label()
                ),
            )
        }
        _ => {
            let w = req.window.samples(segment);
            let p = Properties::of(&w, req.window.half_power_bins());
            let dof = welch_dof(&w, hop, averages);
            (
                p.enbw_bins,
                p.coherent_gain,
                p.half_power_bins,
                dof,
                req.window.name(),
            )
        }
    };
    let resolution_hz = fs / segment as f64;
    Ok(Plan {
        samples: n,
        sample_rate_hz: fs,
        segment,
        hop,
        averages,
        fft_size,
        bins: fft_size / 2 + 1,
        resolution_hz,
        enbw_bins,
        effective_resolution_hz: enbw_bins * resolution_hz,
        step_hz: fs / fft_size as f64,
        coherent_gain,
        half_power_bins,
        dof,
        window,
        method: req.method.label().into(),
        detrend: req.detrend.label().into(),
    })
}

/// Welch's equivalent degrees of freedom of `k` segments `hop` apart.
pub(crate) fn welch_dof(w: &[f64], hop: usize, k: usize) -> f64 {
    let sum_sq: f64 = w.iter().map(|v| v * v).sum();
    let mut denom = 1.0;
    for j in 1..k {
        let lag = j * hop;
        if lag >= w.len() {
            break;
        }
        let rho: f64 = (0..w.len() - lag).map(|i| w[i] * w[i + lag]).sum::<f64>() / sum_sq;
        denom += 2.0 * (1.0 - j as f64 / k as f64) * rho * rho;
    }
    2.0 * k as f64 / denom
}

/// A spectrum: one value per bin `i · plan.step_hz`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Estimate {
    pub plan: Plan,
    /// Sine amplitude, the signal's unit.
    pub amplitude: Vec<f64>,
    /// One-sided PSD, unit²/Hz.
    pub psd: Vec<f64>,
}

impl Estimate {
    pub(crate) fn freq(&self, i: usize) -> f64 {
        i as f64 * self.plan.step_hz
    }
}

/// The averaged `|X|²` of the windowed, detrended segments, one-sided.
fn power(x: &[f64], tapers: &[Vec<f64>], plan: &Plan, kind: Detrend) -> Vec<f64> {
    let size = plan.fft_size;
    let bins = plan.bins;
    let mut out = vec![0.0; bins];
    let (mut re, mut im) = (vec![0.0; size], vec![0.0; size]);
    let mut count = 0usize;
    for s in 0..plan.averages {
        let part = detrend(&x[s * plan.hop..s * plan.hop + plan.segment], kind);
        for taper in tapers {
            re.iter_mut().for_each(|v| *v = 0.0);
            im.iter_mut().for_each(|v| *v = 0.0);
            for i in 0..plan.segment {
                re[i] = part[i] * taper[i];
            }
            dft_in_place(&mut re, &mut im);
            for (k, p) in out.iter_mut().enumerate() {
                *p += re[k] * re[k] + im[k] * im[k];
            }
            count += 1;
        }
    }
    out.iter_mut().for_each(|p| *p /= count.max(1) as f64);
    out
}

/// Multitaper `|X|²` per bin combined over the tapers as `req.weighting`
/// says, and the degrees of freedom (adaptive: the median over the bins).
fn multitaper_power(x: &[f64], tapers: &[Vec<f64>], plan: &Plan, req: &Request) -> (Vec<f64>, f64) {
    let size = plan.fft_size;
    let bins = plan.bins;
    let part = detrend(&x[..plan.segment], req.detrend);
    let eigen: Vec<Vec<f64>> = tapers
        .iter()
        .map(|t| {
            let (mut re, mut im) = (vec![0.0; size], vec![0.0; size]);
            for i in 0..plan.segment {
                re[i] = part[i] * t[i];
            }
            dft_in_place(&mut re, &mut im);
            (0..bins).map(|k| re[k] * re[k] + im[k] * im[k]).collect()
        })
        .collect();
    let k = eigen.len();
    let lambda = dpss::concentrations(tapers, req.nw);
    match req.weighting {
        Weighting::Unweighted => (
            (0..bins)
                .map(|f| eigen.iter().map(|e| e[f]).sum::<f64>() / k as f64)
                .collect(),
            2.0 * k as f64,
        ),
        Weighting::Eigenvalue => {
            let s1: f64 = lambda.iter().sum();
            let s2: f64 = lambda.iter().map(|l| l * l).sum();
            (
                (0..bins)
                    .map(|f| {
                        eigen
                            .iter()
                            .zip(&lambda)
                            .map(|(e, l)| l * e[f])
                            .sum::<f64>()
                            / s1
                    })
                    .collect(),
                2.0 * s1 * s1 / s2.max(1e-300),
            )
        }
        Weighting::Adaptive => {
            // σ²: the record's variance on the same |X|² scale (Σv² = 1).
            let sigma2 = part.iter().map(|v| v * v).sum::<f64>() / part.len() as f64;
            let mut out = Vec::with_capacity(bins);
            let mut dofs = Vec::with_capacity(bins);
            for f in 0..bins {
                let mut s = if k >= 2 {
                    0.5 * (eigen[0][f] + eigen[1][f])
                } else {
                    eigen[0][f]
                };
                let mut b = vec![1.0; k];
                if sigma2 > 0.0 {
                    for _ in 0..100 {
                        let (mut num, mut den) = (0.0, 0.0);
                        for j in 0..k {
                            b[j] = s / (lambda[j] * s + (1.0 - lambda[j]) * sigma2);
                            let d2 = lambda[j] * b[j] * b[j];
                            num += d2 * eigen[j][f];
                            den += d2;
                        }
                        let next = if den > 0.0 { num / den } else { 0.0 };
                        let done = (next - s).abs() <= 1e-12 * next.abs().max(f64::MIN_POSITIVE);
                        s = next;
                        if done {
                            break;
                        }
                    }
                }
                let num: f64 = b.iter().zip(&lambda).map(|(b, l)| b * b * l).sum();
                let den: f64 = b.iter().zip(&lambda).map(|(b, l)| b.powi(4) * l * l).sum();
                out.push(s);
                dofs.push(if den > 0.0 {
                    2.0 * num * num / den
                } else {
                    2.0 * k as f64
                });
            }
            let dof = super::median(dofs).unwrap_or(2.0 * k as f64);
            (out, dof)
        }
    }
}

/// The estimate of `x` sampled at `fs`.
pub(crate) fn estimate(x: &[f64], fs: f64, req: &Request) -> Result<Estimate, String> {
    let plan = plan(x.len(), fs, req)?;
    let tapers = match req.method {
        Method::Multitaper => dpss::dpss(plan.segment, req.nw, req.tapers),
        _ => vec![req.window.samples(plan.segment)],
    };
    let mean_sum_sq = tapers
        .iter()
        .map(|t| t.iter().sum::<f64>().powi(2))
        .sum::<f64>()
        / tapers.len() as f64;
    let mean_energy = tapers
        .iter()
        .map(|t| t.iter().map(|v| v * v).sum::<f64>())
        .sum::<f64>()
        / tapers.len() as f64;
    let mut plan = plan;
    let p = if req.method == Method::Multitaper {
        let (p, dof) = multitaper_power(x, &tapers, &plan, req);
        plan.dof = dof;
        p
    } else {
        power(x, &tapers, &plan, req.detrend)
    };
    let side = |k: usize| one_sided(k, plan.fft_size);
    let amplitude = p
        .iter()
        .enumerate()
        .map(|(k, v)| side(k) * (v / mean_sum_sq.max(1e-300)).sqrt())
        .collect();
    let psd = p
        .iter()
        .enumerate()
        .map(|(k, v)| side(k) * v / (fs * mean_energy.max(1e-300)))
        .collect();
    Ok(Estimate {
        plan,
        amplitude,
        psd,
    })
}

/// ln Γ(x) (Lanczos, g = 7, about 1e-15 relative).
pub(crate) fn ln_gamma(x: f64) -> f64 {
    const C: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if x < 0.5 {
        let pi = std::f64::consts::PI;
        return pi.ln() - (pi * x).sin().abs().ln() - ln_gamma(1.0 - x);
    }
    let x = x - 1.0;
    let t = x + 7.5;
    let a = C
        .iter()
        .enumerate()
        .skip(1)
        .fold(C[0], |a, (i, c)| a + c / (x + i as f64));
    0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + a.ln()
}

/// The regularised lower incomplete gamma P(a, x): its series below
/// `a + 1`, the continued fraction for Q above (modified Lentz).
pub(crate) fn gamma_p(a: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    let front = -x + a * x.ln() - ln_gamma(a);
    if x < a + 1.0 {
        let (mut ap, mut del) = (a, 1.0 / a);
        let mut sum = del;
        for _ in 0..10_000 {
            ap += 1.0;
            del *= x / ap;
            sum += del;
            if del.abs() < sum.abs() * 1e-17 {
                break;
            }
        }
        (sum.ln() + front).exp().min(1.0)
    } else {
        const TINY: f64 = 1e-300;
        let mut b = x + 1.0 - a;
        let mut c = 1.0 / TINY;
        let mut d = 1.0 / b;
        let mut h = d;
        for i in 1..10_000 {
            let an = -(i as f64) * (i as f64 - a);
            b += 2.0;
            d = an * d + b;
            if d.abs() < TINY {
                d = TINY;
            }
            c = b + an / c;
            if c.abs() < TINY {
                c = TINY;
            }
            d = 1.0 / d;
            let del = d * c;
            h *= del;
            if (del - 1.0).abs() < 1e-17 {
                break;
            }
        }
        (1.0 - front.exp() * h).max(0.0)
    }
}

/// The chi-squared quantile with `nu` (any positive real) degrees of
/// freedom: bisection on `P(nu/2, x/2)` to about 1e-13 relative, as
/// FlightForge computes it. NaN outside (0, 1).
pub(crate) fn chi2_quantile(p: f64, nu: f64) -> f64 {
    if !(p > 0.0 && p < 1.0 && nu.is_finite() && nu > 0.0) {
        return f64::NAN;
    }
    let cdf = |x: f64| gamma_p(0.5 * nu, 0.5 * x);
    let (mut lo, mut hi) = (0.0, nu.max(1.0));
    while cdf(hi) < p {
        lo = hi;
        hi *= 2.0;
    }
    for _ in 0..200 {
        let mid = 0.5 * (lo + hi);
        if cdf(mid) < p {
            lo = mid;
        } else {
            hi = mid;
        }
        if hi - lo <= 1e-13 * hi {
            break;
        }
    }
    0.5 * (lo + hi)
}

/// The factors that give the lower and upper `level` (e.g. 0.95)
/// confidence limits of a PSD value with `dof` degrees of freedom.
pub(crate) fn confidence_factors(dof: f64, level: f64) -> (f64, f64) {
    let alpha = 1.0 - level;
    (
        dof / chi2_quantile(1.0 - alpha / 2.0, dof),
        dof / chi2_quantile(alpha / 2.0, dof).max(1e-300),
    )
}

/// A spectrogram: amplitude in dB (20·log10 of the sine amplitude in the
/// signal's unit) per time column and frequency row.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Spectrogram {
    /// Window centres, s (on the caller's time axis).
    pub times_s: Vec<f64>,
    /// Row frequencies, Hz (each row the highest of the bins it covers).
    pub freqs_hz: Vec<f64>,
    /// `db[column][row]`, 0.1 dB steps.
    pub db: Vec<Vec<f32>>,
    pub db_min: f64,
    pub db_max: f64,
    pub window: String,
    pub segment_s: f64,
    pub overlap: f64,
    pub resolution_hz: f64,
    pub enbw_bins: f64,
}

/// The spectrogram of `x` (first sample at `t0_s`): `segment_s` windows
/// overlapping by `overlap`, at most `max_rows` frequency rows and
/// `max_columns` time columns. None when `x` is shorter than a window.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spectrogram(
    x: &[f64],
    fs: f64,
    t0_s: f64,
    window: Window,
    segment_s: f64,
    overlap: f64,
    max_rows: usize,
    max_columns: usize,
) -> Option<Spectrogram> {
    let segment = ((segment_s * fs).round() as usize).max(MIN_SEGMENT);
    if segment > x.len() || max_rows == 0 || max_columns == 0 {
        return None;
    }
    let req = Request {
        window,
        method: Method::Welch,
        segment,
        overlap,
        pad: 1,
        detrend: Detrend::Linear,
        ..Request::default()
    };
    let plan = plan(x.len(), fs, &req).ok()?;
    let hop = plan
        .hop
        .max((x.len() - segment) / max_columns.max(1) + 1)
        .max(1);
    let w = window.samples(segment);
    let sum: f64 = w.iter().sum();
    let size = plan.fft_size;
    let bins = size / 2 + 1;
    let per_row = bins.div_ceil(max_rows).max(1);
    let rows = bins.div_ceil(per_row);
    let (mut re, mut im) = (vec![0.0; size], vec![0.0; size]);
    let mut out = Spectrogram {
        freqs_hz: (0..rows)
            .map(|r| r as f64 * per_row as f64 * fs / size as f64)
            .collect(),
        window: window.name(),
        segment_s: segment as f64 / fs,
        overlap: 1.0 - hop as f64 / segment as f64,
        resolution_hz: fs / segment as f64,
        enbw_bins: plan.enbw_bins,
        db_min: f64::MAX,
        db_max: f64::MIN,
        ..Spectrogram::default()
    };
    let mut start = 0;
    while start + segment <= x.len() {
        let part = detrend(&x[start..start + segment], Detrend::Linear);
        re.iter_mut().for_each(|v| *v = 0.0);
        im.iter_mut().for_each(|v| *v = 0.0);
        for i in 0..segment {
            re[i] = part[i] * w[i];
        }
        dft_in_place(&mut re, &mut im);
        let column: Vec<f32> = (0..rows)
            .map(|r| {
                let top = (r * per_row..((r + 1) * per_row).min(bins))
                    .map(|k| {
                        let side = one_sided(k, size);
                        side * re[k].hypot(im[k]) / sum
                    })
                    .fold(0.0, f64::max);
                let db = 20.0 * top.max(1e-12).log10();
                out.db_min = out.db_min.min(db);
                out.db_max = out.db_max.max(db);
                ((db * 10.0).round() / 10.0) as f32
            })
            .collect();
        out.times_s
            .push(t0_s + (start as f64 + segment as f64 / 2.0) / fs);
        out.db.push(column);
        start += hop;
    }
    out.db_min = (out.db_min * 10.0).floor() / 10.0;
    out.db_max = (out.db_max * 10.0).ceil() / 10.0;
    Some(out)
}
