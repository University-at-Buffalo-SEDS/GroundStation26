//! The oscillation review's signal processing on synthetic signals.
use super::dsp::*;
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
}

fn sine(n: usize, fs: f64, f: f64, amplitude: f64) -> Vec<f64> {
    (0..n)
        .map(|i| amplitude * (2.0 * PI * f * i as f64 / fs).sin())
        .collect()
}

#[test]
fn fft_matches_a_direct_dft() {
    let mut noise = Noise::new(3);
    let x: Vec<f64> = (0..64).map(|_| noise.next(1.0)).collect();
    let (mut re, mut im) = (x.clone(), vec![0.0; 64]);
    fft(&mut re, &mut im);
    for k in 0..64 {
        let (mut r, mut i) = (0.0, 0.0);
        for (n, v) in x.iter().enumerate() {
            let a = -2.0 * PI * (k * n) as f64 / 64.0;
            r += v * a.cos();
            i += v * a.sin();
        }
        assert!(
            (re[k] - r).abs() < 1e-9 && (im[k] - i).abs() < 1e-9,
            "bin {k}"
        );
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
fn welch_reads_a_sine_amplitude_and_reports_its_resolution() {
    let fs = 1000.0;
    let x = sine(8192, fs, 125.0, 2.0); // exactly on a bin of a 1024 segment
    let segment = segment_for(x.len(), fs, None).unwrap();
    assert_eq!(segment, 2048);
    let s = welch(&x, fs, 1024).unwrap();
    assert!((s.resolution_hz - fs / 1024.0).abs() < 1e-12);
    assert_eq!(s.segments, (8192 - 1024) / 512 + 1);
    let k = s
        .amplitude
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .unwrap()
        .0;
    assert!((s.freqs_hz[k] - 125.0).abs() < 1e-9);
    assert!((s.amplitude[k] - 2.0).abs() < 0.02, "{}", s.amplitude[k]);
    // A wanted resolution picks the segment; too short a window gives none.
    assert_eq!(segment_for(8192, fs, Some(0.5)), Some(2048));
    assert_eq!(segment_for(8192, fs, Some(0.1)), Some(8192));
    assert_eq!(segment_for(MIN_WINDOW_SAMPLES - 1, fs, None), None);
    assert_eq!(segment_for(MIN_WINDOW_SAMPLES, fs, None), Some(32));
    assert!(welch(&x[..100], fs, 128).is_none());
}

#[test]
fn a_sine_in_noise_is_found_within_the_resolution() {
    let fs = 1000.0;
    let mut noise = Noise::new(11);
    let x: Vec<f64> = sine(6000, fs, 37.3, 1.5)
        .into_iter()
        .map(|v| v + noise.next(0.5))
        .collect();
    let s = welch(&x, fs, 1024).unwrap();
    let rules = PeakRules {
        min_hz: 3.0,
        max_hz: 475.0,
        prominence_db: 10.0,
        floor_halfwidth_hz: 5.0,
        max_peaks: 8,
    };
    let found = peaks(&s, &rules);
    assert_eq!(found.len(), 1, "{found:?}");
    let p = &found[0];
    assert!((p.freq_hz - 37.3).abs() < s.resolution_hz, "{}", p.freq_hz);
    // The interpolated amplitude corrects most of the scalloping loss.
    assert!((p.amplitude - 1.5).abs() < 0.1, "{}", p.amplitude);
    let width = p.width_hz.unwrap();
    assert!(
        width > s.resolution_hz && width < 3.0 * s.resolution_hz,
        "{width}"
    );
    assert!(p.q.unwrap() > 8.0);
}

#[test]
fn silence_and_plain_noise_have_no_peaks() {
    let fs = 1000.0;
    let rules = PeakRules {
        min_hz: 3.0,
        max_hz: 475.0,
        prominence_db: 10.0,
        floor_halfwidth_hz: 5.0,
        max_peaks: 8,
    };
    let flat = vec![12.5; 4096];
    assert!(peaks(&welch(&flat, fs, 512).unwrap(), &rules).is_empty());
    let mut noise = Noise::new(5);
    let x: Vec<f64> = (0..8192).map(|_| noise.next(1.0)).collect();
    assert!(peaks(&welch(&x, fs, 1024).unwrap(), &rules).is_empty());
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
    let s = welch(&y[500..n - 500], fs, 1024).unwrap();
    let bin = (37.0 / s.resolution_hz).round() as usize;
    assert!(s.amplitude[bin] < 0.05, "{}", s.amplitude[bin]);
    // A low-pass keeps a constant level exactly and starts without a step.
    let level = vec![50.0; 400];
    let lp = filtfilt(&level, &[Biquad::lowpass(20.0, fs).unwrap()]);
    assert!(lp.iter().all(|v| (v - 50.0).abs() < 1e-9));
    // Filters at or above Nyquist are refused.
    assert!(Biquad::notch(500.0, 10.0, fs).is_none());
    assert!(Biquad::lowpass(600.0, fs).is_none());
    assert!(Biquad::notch(37.0, 0.0, fs).is_none());
}

#[test]
fn detrend_removes_a_line() {
    let x: Vec<f64> = (0..100).map(|i| 3.0 + 0.5 * i as f64).collect();
    assert!(detrend(&x).iter().all(|v| v.abs() < 1e-9));
}
