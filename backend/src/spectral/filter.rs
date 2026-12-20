//! Zero-phase filtering: RBJ-cookbook biquad notches and a second-order
//! Butterworth low-pass, run forward and backward (as `filtfilt`) over a
//! series extended by its odd reflection, so the filtered copy has no phase
//! shift. FlightForge's `filter.rs` uses the same sections.
use std::f64::consts::PI;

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
