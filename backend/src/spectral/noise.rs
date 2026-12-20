//! Noise-floor arithmetic (docs/fft-analysis.md, "Noise floors"): the
//! quantisation floor of an ADC with `bits` over a full-scale span (in the
//! signal's unit) at a sample rate, as a PSD and as the amplitude a bin of
//! a windowed spectrum reads from that noise alone.
//!
//! - one step (LSB) = span / 2^bits; quantisation noise RMS = LSB / √12;
//! - one-sided PSD = RMS² · 2 / fs (unit²/Hz), flat to the Nyquist frequency;
//! - expected amplitude per bin = 2 · RMS · √(ENBW / n) for `n` samples
//!   (the noise power a window of ENBW bins lets through, read as a sine).
//!
//! Entering fewer bits (the ADC's effective or noise-free bits) gives its
//! noise floor instead of the ideal quantisation floor.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdcFloor {
    pub bits: f64,
    pub span: f64,
    pub lsb: f64,
    pub rms: f64,
    /// unit²/Hz
    pub psd: f64,
    /// unit, per bin
    pub amplitude: f64,
}

/// The floor, or None for a span or bit count no ADC has.
pub(crate) fn adc_floor(
    span: f64,
    bits: f64,
    fs: f64,
    enbw_bins: f64,
    n: usize,
) -> Option<AdcFloor> {
    if !(span.is_finite() && span > 0.0 && (1.0..=32.0).contains(&bits) && fs > 0.0 && n > 0) {
        return None;
    }
    let lsb = span / 2f64.powf(bits);
    let rms = lsb / 12f64.sqrt();
    Some(AdcFloor {
        bits,
        span,
        lsb,
        rms,
        psd: rms * rms * 2.0 / fs,
        amplitude: 2.0 * rms * (enbw_bins / n as f64).sqrt(),
    })
}
