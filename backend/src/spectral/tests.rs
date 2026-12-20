//! The shared spectral code on synthetic signals (invented values only):
//! transforms, the time grid, detrending, peaks and the filters.
use super::estimate::{Request, estimate};
use super::filter::*;
use super::grid::*;
use super::peaks::*;
use super::window::{Window, WindowKind};
use super::*;
use std::f64::consts::PI;

/// A small deterministic noise source (uniform, zero mean, ±amplitude).
pub(crate) struct Noise(u64);
impl Noise {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(6364136223846793005).wrapping_add(1))
    }
    pub(crate) fn next(&mut self, amplitude: f64) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) * amplitude
    }
    /// Roughly Gaussian (the sum of twelve uniforms), standard deviation `sd`.
    pub(crate) fn gauss(&mut self, sd: f64) -> f64 {
        (0..12).map(|_| self.next(0.5)).sum::<f64>() * sd
    }
}

pub(crate) fn sine(n: usize, fs: f64, f: f64, amplitude: f64) -> Vec<f64> {
    (0..n)
        .map(|i| amplitude * (2.0 * PI * f * i as f64 / fs).sin())
        .collect()
}

fn direct_dft(x: &[f64]) -> Vec<(f64, f64)> {
    let n = x.len();
    (0..n)
        .map(|k| {
            let (mut r, mut i) = (0.0, 0.0);
            for (j, v) in x.iter().enumerate() {
                let a = -2.0 * PI * ((k * j) % n) as f64 / n as f64;
                r += v * a.cos();
                i += v * a.sin();
            }
            (r, i)
        })
        .collect()
}

#[test]
fn fft_and_any_length_dft_match_a_direct_dft() {
    let mut noise = Noise::new(3);
    for n in [64usize, 100, 37] {
        let x: Vec<f64> = (0..n).map(|_| noise.next(1.0)).collect();
        let want = direct_dft(&x);
        let (re, im) = czt::dft(&x, &vec![0.0; n]);
        for k in 0..n {
            assert!(
                (re[k] - want[k].0).abs() < 1e-9 && (im[k] - want[k].1).abs() < 1e-9,
                "n {n} bin {k}"
            );
        }
        if n.is_power_of_two() {
            let (mut r, mut i) = (x.clone(), vec![0.0; n]);
            fft(&mut r, &mut i);
            ifft(&mut r, &mut i);
            assert!(r.iter().zip(&x).all(|(a, b)| (a - b).abs() < 1e-12));
        }
    }
}

#[test]
fn even_timestamps_are_used_as_recorded() {
    let pts: Vec<(f64, f64)> = (0..1000).map(|i| (i as f64 * 0.001, i as f64)).collect();
    let g = uniform(&pts).unwrap();
    assert!(!g.resampled);
    assert_eq!(g.values.len(), 1000);
    assert!((g.sample_rate_hz() - 1000.0).abs() < 1e-6);
    assert_eq!(g.values[10], 10.0);
}

#[test]
fn uneven_timestamps_are_resampled_at_their_mean_rate() {
    // A 600 Hz converter logged on a millisecond clock: steps of 1 and 2 ms.
    let pts: Vec<(f64, f64)> = (0..6000)
        .map(|i| {
            let t = (i as f64 * 1000.0 / 600.0).round() / 1000.0;
            (t, (2.0 * PI * 37.0 * t).sin())
        })
        .collect();
    let g = uniform(&pts).unwrap();
    assert!(g.resampled);
    assert!(
        (g.sample_rate_hz() - 600.0).abs() < 1.0,
        "{}",
        g.sample_rate_hz()
    );
    assert_eq!(g.gaps, 0);
    // A gap of half a second is counted and bridged.
    let mut gapped: Vec<(f64, f64)> = (0..2000).map(|i| (i as f64 * 0.001, 1.0)).collect();
    gapped.retain(|(t, _)| !(0.5..1.0).contains(t));
    let g = uniform(&gapped).unwrap();
    assert!(g.resampled && g.gaps == 1 && (g.max_gap_s - 0.501).abs() < 1e-6);
    assert!(g.values.iter().all(|v| (*v - 1.0).abs() < 1e-12));
    // Duplicates are averaged, over-range markers and NaN left out.
    let odd = [
        (0.0, 1.0),
        (0.0, 3.0),
        (0.001, f64::INFINITY),
        (0.002, f64::NAN),
        (0.003, 4.0),
    ];
    let g = uniform(&odd).unwrap();
    assert_eq!(g.values.first(), Some(&2.0));
    assert!(uniform(&[(0.0, 1.0)]).is_none());
}

#[test]
fn detrend_takes_off_the_mean_or_the_line() {
    let x: Vec<f64> = (0..100).map(|i| 3.0 + 0.5 * i as f64).collect();
    assert!(detrend(&x, Detrend::Linear).iter().all(|v| v.abs() < 1e-9));
    let m = detrend(&x, Detrend::Mean);
    assert!(m.iter().sum::<f64>().abs() < 1e-9 && (m[99] - m[0] - 49.5).abs() < 1e-9);
    assert_eq!(detrend(&x, Detrend::None), x);
}

#[test]
fn peak_hold_keeps_every_peak_in_even_steps() {
    // A spike between two output steps is kept at the nearer step.
    let mut v = vec![0.0; 1001];
    v[503] = 5.0;
    let held = peak_hold(&v, 0.01, 0.1, 9.0);
    assert_eq!(held.len(), 91);
    assert!((held[1][0] - 0.1).abs() < 1e-12);
    assert_eq!(held[50][1], 5.0);
    assert_eq!(held.iter().filter(|p| p[1] > 0.0).count(), 1);
    // A coarser spectrum than the step is passed through as it is.
    assert_eq!(peak_hold(&[1.0, 2.0, 3.0], 1.0, 0.1, 10.0).len(), 3);
}

fn rules() -> PeakRules {
    PeakRules {
        min_hz: 3.0,
        max_hz: 475.0,
        // About 5 times the local median (FlightForge's rule): a single
        // periodogram's noise passes 10 dB about once in a thousand bins.
        prominence_db: 14.0,
        floor_halfwidth_hz: 5.0,
        max_peaks: 8,
    }
}

fn analysis_spectrum(x: &[f64], fs: f64, kind: WindowKind) -> (estimate::Estimate, f64) {
    let window = Window::of(kind);
    let e = estimate(
        x,
        fs,
        &Request {
            window,
            ..Request::default()
        },
    )
    .unwrap();
    let own = window.half_power_bins() * fs / x.len() as f64;
    (e, own)
}

#[test]
fn a_sine_in_noise_is_found_with_its_amplitude_and_a_q_bound() {
    let fs = 1000.0;
    let mut noise = Noise::new(11);
    let x: Vec<f64> = sine(6000, fs, 37.3, 1.5)
        .into_iter()
        .map(|v| v + noise.next(0.5))
        .collect();
    for kind in [WindowKind::BlackmanHarris, WindowKind::Hann] {
        let (e, own) = analysis_spectrum(&x, fs, kind);
        let s = Spectrum {
            amplitude: &e.amplitude,
            step_hz: e.plan.step_hz,
            resolution_hz: e.plan.resolution_hz,
            window_width_hz: own,
        };
        let found = peaks(&s, &rules());
        assert_eq!(found.len(), 1, "{kind:?} {found:?}");
        let p = &found[0];
        assert!((p.freq_hz - 37.3).abs() < 0.02, "{}", p.freq_hz);
        assert!((p.amplitude - 1.5).abs() < 0.03, "{kind:?} {}", p.amplitude);
        // A steady sine is exactly as wide as the window's main lobe: the Q
        // is only a lower bound, f / that width.
        let w = p.width_hz.unwrap();
        assert!((w / own - 1.0).abs() < 0.1, "{kind:?} {w} vs {own}");
        assert!(p.q_lower_bound);
        assert!((p.q.unwrap() - p.freq_hz / own).abs() < 1e-9);
    }
}

#[test]
fn a_damped_ring_has_its_own_width_beyond_the_main_lobe() {
    // A resonance ringing down with Q 20 at 40 Hz, kept up by noise: its
    // −3 dB width is 2 Hz, far wider than a 4096-sample window's main lobe.
    let fs = 1000.0;
    let n = 60_000;
    let (f0, q) = (40.0, 20.0);
    let mut noise = Noise::new(4);
    let input: Vec<f64> = (0..n).map(|_| noise.gauss(1.0)).collect();
    // A two-pole resonator driven by the noise.
    let r = (-PI * f0 / q / fs).exp();
    let c = 2.0 * r * (2.0 * PI * f0 / fs).cos();
    let mut y = vec![0.0; n];
    for i in 2..n {
        y[i] = input[i] + c * y[i - 1] - r * r * y[i - 2];
    }
    let window = Window::of(WindowKind::BlackmanHarris);
    let req = Request {
        window,
        method: estimate::Method::Welch,
        segment: 4096,
        overlap: 0.5,
        ..Request::default()
    };
    let e = estimate(&y, fs, &req).unwrap();
    let own = window.half_power_bins() * fs / 4096.0;
    let s = Spectrum {
        amplitude: &e.amplitude,
        step_hz: e.plan.step_hz,
        resolution_hz: e.plan.resolution_hz,
        window_width_hz: own,
    };
    let p = peaks(
        &s,
        &PeakRules {
            floor_halfwidth_hz: 30.0,
            ..rules()
        },
    )
    .into_iter()
    .next()
    .unwrap();
    assert!((p.freq_hz - f0).abs() < 0.3, "{p:?}");
    assert!(!p.q_lower_bound);
    let got = p.q.unwrap();
    assert!((got - q).abs() / q < 0.25, "Q {got}");
}

#[test]
fn silence_and_plain_noise_have_no_peaks() {
    let fs = 1000.0;
    let flat = vec![12.5; 4096];
    let (e, own) = analysis_spectrum(&flat, fs, WindowKind::BlackmanHarris);
    let s = Spectrum {
        amplitude: &e.amplitude,
        step_hz: e.plan.step_hz,
        resolution_hz: e.plan.resolution_hz,
        window_width_hz: own,
    };
    assert!(peaks(&s, &rules()).is_empty());
    let mut noise = Noise::new(5);
    let x: Vec<f64> = (0..8192).map(|_| noise.next(1.0)).collect();
    let req = Request {
        method: estimate::Method::Welch,
        segment: 1024,
        ..Request::default()
    };
    let e = estimate(&x, fs, &req).unwrap();
    let own = Window::default().half_power_bins() * fs / 1024.0;
    let s = Spectrum {
        amplitude: &e.amplitude,
        step_hz: e.plan.step_hz,
        resolution_hz: e.plan.resolution_hz,
        window_width_hz: own,
    };
    assert!(peaks(&s, &rules()).is_empty());
}

#[test]
fn a_notch_removes_its_frequency_and_keeps_the_rest_in_phase() {
    let fs = 1000.0;
    let n = 5000;
    let slow = sine(n, fs, 2.0, 100.0);
    let hum = sine(n, fs, 37.0, 3.0);
    let x: Vec<f64> = slow.iter().zip(&hum).map(|(a, b)| a + b).collect();
    let before = x.clone();
    let y = filtfilt(&x, &[Biquad::notch(37.0, 10.0, fs).unwrap()]);
    assert_eq!(x, before, "the input is never changed");
    assert_eq!(y.len(), n);
    // Away from the edges the hum is gone and the slow part is untouched
    // (zero phase: no delay).
    let worst = (500..n - 500)
        .map(|i| (y[i] - slow[i]).abs())
        .fold(0.0, f64::max);
    assert!(worst < 0.15, "{worst}");
    let (e, _) = analysis_spectrum(&y[500..n - 500], fs, WindowKind::BlackmanHarris);
    let bin = (37.0 / e.plan.step_hz).round() as usize;
    assert!(e.amplitude[bin] < 0.05, "{}", e.amplitude[bin]);
    // A low-pass keeps a constant level exactly and starts without a step.
    let level = vec![50.0; 400];
    let lp = filtfilt(&level, &[Biquad::lowpass(20.0, fs).unwrap()]);
    assert!(lp.iter().all(|v| (v - 50.0).abs() < 1e-9));
    // Filters at or above Nyquist are refused.
    assert!(Biquad::notch(500.0, 10.0, fs).is_none());
    assert!(Biquad::lowpass(600.0, fs).is_none());
    assert!(Biquad::notch(37.0, 0.0, fs).is_none());
}
