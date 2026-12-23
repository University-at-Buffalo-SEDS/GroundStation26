//! The advanced estimates on synthetic signals (invented values only):
//! multitaper, coherence, the zoom FFT, the noise floors and the
//! parametric windows.
use super::cross::{canonical_phase_deg, coherence_threshold, cross};
use super::czt::zoom;
use super::estimate::*;
use super::noise::adc_floor;
use super::tests::{Noise, sine};
use super::window::{Window, WindowKind};
use super::{Detrend, dpss::dpss, fft};

#[test]
fn dpss_tapers_are_orthonormal_and_concentrated() {
    let t = dpss(512, 4.0, 7);
    for i in 0..7 {
        for j in 0..7 {
            let dot: f64 = t[i].iter().zip(&t[j]).map(|(a, b)| a * b).sum();
            let want = if i == j { 1.0 } else { 0.0 };
            assert!((dot - want).abs() < 1e-8, "{i},{j}: {dot}");
        }
    }
    // Even tapers are symmetric and sum positive; odd ones antisymmetric.
    assert!(t[0].iter().sum::<f64>() > 0.0 && (t[0][10] - t[0][501]).abs() < 1e-9);
    assert!((t[1][10] + t[1][501]).abs() < 1e-9 && t[1][100] > 0.0);
    // The first taper keeps almost all its energy within ±W = 4/512 cycles per sample.
    let size = 8192;
    let (mut re, mut im) = (vec![0.0; size], vec![0.0; size]);
    re[..512].copy_from_slice(&t[0]);
    fft(&mut re, &mut im);
    let energy: Vec<f64> = re.iter().zip(&im).map(|(a, b)| a * a + b * b).collect();
    let band = (4.0 / 512.0 * size as f64) as usize;
    let inside: f64 =
        energy[..=band].iter().sum::<f64>() + energy[size - band..].iter().sum::<f64>();
    assert!(inside / energy.iter().sum::<f64>() > 0.9999);
}

#[test]
fn multitaper_reads_the_amplitude_and_cuts_the_variance_by_k() {
    let fs = 1000.0;
    let x = sine(8000, fs, 50.0, 1.0);
    let req = Request {
        method: Method::Multitaper,
        nw: 4.0,
        tapers: 7,
        weighting: Weighting::Unweighted,
        ..Request::default()
    };
    let e = estimate(&x, fs, &req).unwrap();
    let k = (50.0 / e.plan.step_hz).round() as usize;
    assert!((e.amplitude[k] - 1.0).abs() < 0.01, "{}", e.amplitude[k]);
    assert_eq!(e.plan.dof, 14.0);
    for weighting in [Weighting::Eigenvalue, Weighting::Adaptive] {
        let e = estimate(&x, fs, &Request { weighting, ..req }).unwrap();
        assert!(
            (e.amplitude[k] - 1.0).abs() < 0.01,
            "{weighting:?} {}",
            e.amplitude[k]
        );
    }
    // White noise: the mean PSD is the density, its spread about 1/√K.
    let mut noise = Noise::new(31);
    let x: Vec<f64> = (0..8192).map(|_| noise.gauss(1.0)).collect();
    for (tapers, weighting) in [
        (1usize, Weighting::Unweighted),
        (7, Weighting::Unweighted),
        (7, Weighting::Eigenvalue),
        (7, Weighting::Adaptive),
    ] {
        let req = Request {
            method: Method::Multitaper,
            nw: 4.0,
            tapers,
            pad: 1,
            weighting,
            ..Request::default()
        };
        let e = estimate(&x, fs, &req).unwrap();
        // Every eighth bin: well apart for the 2W = 1 Hz band.
        let vals: Vec<f64> = e.psd[20..e.psd.len() - 20]
            .iter()
            .step_by(16)
            .copied()
            .collect();
        let mean = vals.iter().sum::<f64>() / vals.len() as f64;
        let var = vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / vals.len() as f64;
        assert!(
            (mean * fs / 2.0 - 1.0).abs() < 0.08,
            "K {tapers} mean {mean}"
        );
        let rel = var / (mean * mean);
        let want = 1.0 / tapers as f64;
        assert!(
            rel > 0.7 * want && rel < 1.4 * want,
            "K {tapers}: relative variance {rel}"
        );
    }
}

/// FlightForge's figures: DPSS concentrations for NW = 4 (docs/spectral.md)
/// and Thomson's adaptive weights keeping the floor next to a strong line.
#[test]
fn dpss_concentrations_and_adaptive_weights_match_flightforge() {
    let t = dpss(4096, 4.0, 9);
    let l = super::dpss::concentrations(&t, 4.0);
    for (i, (got, want, tol)) in l
        .iter()
        .zip([
            (1.0 - 3e-10, 1e-9),
            (1.0 - 3e-8, 1e-7),
            (1.0 - 1.2e-6, 2e-7),
            (1.0 - 3.2e-5, 2e-6),
            (0.99941, 2e-5),
            (0.99250, 2e-4),
            (0.93665, 5e-4),
            (0.699, 2e-3),
            (0.299, 2e-3),
        ])
        .map(|(g, (w, t))| (g, w, t))
        .enumerate()
    {
        assert!((got - want).abs() < tol, "λ{i} = {got}, want {want}");
    }
    // A 1000-unit line over 1e-3 noise: the adaptive floor far from it stays
    // near the true level, and the total power is right.
    let fs = 1000.0;
    let n = 8192;
    let mut noise = Noise::new(5);
    let x: Vec<f64> = sine(n, fs, 100.0, 1000.0)
        .into_iter()
        .map(|v| v + noise.gauss(1e-3))
        .collect();
    let req = Request {
        method: Method::Multitaper,
        pad: 1,
        detrend: Detrend::Mean,
        ..Request::default()
    };
    let e = estimate(&x, fs, &req).unwrap();
    let band: Vec<f64> = (0..e.psd.len())
        .filter(|k| (300.0..=400.0).contains(&e.freq(*k)))
        .map(|k| e.psd[k])
        .collect();
    let floor = band.iter().sum::<f64>() / band.len() as f64;
    let level = 1e-6 / (fs / 2.0);
    assert!(floor < 3.0 * level, "adaptive floor {floor} vs {level}");
    let total = e.psd.iter().sum::<f64>() * e.plan.step_hz;
    assert!(
        (total / (1000.0f64.powi(2) / 2.0) - 1.0).abs() < 0.01,
        "{total}"
    );
}

#[test]
fn coherence_is_one_for_identical_signals_and_near_zero_for_independent_noise() {
    let fs = 1000.0;
    let mut noise = Noise::new(41);
    let x: Vec<f64> = (0..32_768).map(|_| noise.gauss(1.0)).collect();
    let y: Vec<f64> = (0..32_768).map(|_| noise.gauss(1.0)).collect();
    let req = Request {
        method: Method::Welch,
        segment: 1024,
        overlap: 0.0,
        ..Request::default()
    };
    let same = cross(&x, &x, fs, &req).unwrap();
    assert!(same.coherence[1..].iter().all(|c| (c - 1.0).abs() < 1e-9));
    assert!(same.phase_deg.iter().all(|p| p.abs() < 1e-6));
    let none = cross(&x, &y, fs, &req).unwrap();
    let mean = none.coherence.iter().sum::<f64>() / none.coherence.len() as f64;
    // Independent noise over 32 averages: about 1/32.
    assert!(mean < 0.06, "{mean}");
    assert!(coherence_threshold(32.0, 0.95) > mean);
    // FlightForge's threshold figures: 1 − 0.05^(1/(n−1)).
    assert!((coherence_threshold(10.0, 0.95) - 0.283_13).abs() < 1e-4);
    assert!((coherence_threshold(2.0, 0.95) - 0.95).abs() < 1e-12);
    assert_eq!(coherence_threshold(1.0, 0.95), 1.0);
    // y = 2·x delayed by 3 samples: |H| = 2, phase −360·f·3/fs degrees.
    let delayed: Vec<f64> = (0..x.len())
        .map(|i| if i >= 3 { 2.0 * x[i - 3] } else { 0.0 })
        .collect();
    let c = cross(&x, &delayed, fs, &req).unwrap();
    for f in [50.0, 100.0] {
        let k = (f / c.plan.step_hz).round() as usize;
        assert!((c.transfer[k] - 2.0).abs() < 0.05, "{}", c.transfer[k]);
        let want = -360.0 * f * 3.0 / fs;
        assert!(
            (c.phase_deg[k] - want).abs() < 2.0,
            "{} vs {want}",
            c.phase_deg[k]
        );
    }
    // Every phase is in (−180, 180]: −180 is written 180, −0 is 0.
    assert!(c.phase_deg.iter().all(|p| *p > -180.0 && *p <= 180.0));
    assert_eq!(canonical_phase_deg(-180.0), 180.0);
    assert_eq!(canonical_phase_deg(180.0), 180.0);
    assert_eq!(canonical_phase_deg(-540.0), 180.0);
    assert_eq!(canonical_phase_deg(190.0), -170.0);
    assert!(canonical_phase_deg(-0.0).is_sign_positive());
    assert_eq!(canonical_phase_deg(-179.5), -179.5);
    // One segment says nothing and is refused.
    let single = Request::default();
    assert!(
        cross(&x, &y, fs, &single)
            .unwrap_err()
            .contains("two averages")
    );
}

#[test]
fn the_zoom_fft_resolves_two_close_sines() {
    let fs = 1000.0;
    let n = 20_000;
    let x: Vec<f64> = sine(n, fs, 40.0, 1.0)
        .iter()
        .zip(sine(n, fs, 40.3, 0.5))
        .map(|(a, b)| a + b)
        .collect();
    let z = zoom(
        &x,
        fs,
        Window::of(WindowKind::BlackmanHarris),
        Detrend::Linear,
        (39.0, 41.5),
        2501,
    )
    .unwrap();
    assert!((z.step_hz - 0.001).abs() < 1e-12);
    let a = &z.amplitude;
    let maxima: Vec<usize> = (1..a.len() - 1)
        .filter(|&k| a[k] > a[k - 1] && a[k] >= a[k + 1] && a[k] > 0.2)
        .collect();
    assert_eq!(maxima.len(), 2, "{maxima:?}");
    let (f1, f2) = (z.freqs_hz[maxima[0]], z.freqs_hz[maxima[1]]);
    assert!(
        (f1 - 40.0).abs() < 0.005 && (f2 - 40.3).abs() < 0.005,
        "{f1} {f2}"
    );
    assert!((a[maxima[0]] - 1.0).abs() < 0.01 && (a[maxima[1]] - 0.5).abs() < 0.01);
    let dip = a[maxima[0]..maxima[1]]
        .iter()
        .copied()
        .fold(f64::MAX, f64::min);
    assert!(dip < 0.1, "{dip}");
    assert!(
        zoom(
            &x,
            fs,
            Window::default(),
            Detrend::Linear,
            (100.0, 600.0),
            100
        )
        .is_err()
    );
}

#[test]
fn the_adc_floor_arithmetic_and_measured_quantisation_noise_agree() {
    // FlightForge's 24-bit figures: span 1 at 1 kHz.
    let q = adc_floor(1.0, 24.0, 1000.0, 1.0, 1).unwrap();
    assert_eq!(q.lsb, 1.0 / 16_777_216.0);
    assert!((q.rms / 1.720_637_885_301_19e-8 - 1.0).abs() < 1e-12);
    assert!((q.psd / 5.921_189_464_667_501e-19 - 1.0).abs() < 1e-12);
    // MCP3564R, ±2.4 V reference: 4.8 V span, 286 nV LSB.
    let m = adc_floor(4.8, 24.0, 1000.0, 1.0, 1).unwrap();
    assert!((m.lsb / 2.861_022_9e-7 - 1.0).abs() < 1e-7);
    let f = adc_floor(1000.0, 24.0, 1000.0, 2.0, 10_000).unwrap();
    let lsb = 1000.0 / 16_777_216.0;
    assert!((f.lsb - lsb).abs() < 1e-18);
    assert!((f.rms - lsb / 12f64.sqrt()).abs() < 1e-18);
    assert!((f.psd - f.rms * f.rms * 2.0 / 1000.0).abs() < 1e-24);
    assert!((f.amplitude - 2.0 * f.rms * (2.0f64 / 10_000.0).sqrt()).abs() < 1e-18);
    assert!(adc_floor(0.0, 24.0, 1000.0, 2.0, 100).is_none());
    // A signal of nothing but rounding to whole steps reads that floor.
    let fs = 1000.0;
    let step = 0.01;
    let x: Vec<f64> = sine(16_384, fs, 13.7, 3.3)
        .iter()
        .map(|v| (v / step).round() * step - v)
        .collect();
    let req = Request {
        method: Method::Welch,
        segment: 1024,
        detrend: Detrend::Mean,
        ..Request::default()
    };
    let e = estimate(&x, fs, &req).unwrap();
    let floor = adc_floor(
        step * 2f64.powi(12),
        12.0,
        fs,
        e.plan.enbw_bins,
        e.plan.segment,
    )
    .unwrap();
    let mean_psd = e.psd[1..e.psd.len() - 1].iter().sum::<f64>() / (e.psd.len() - 2) as f64;
    assert!(
        (mean_psd / floor.psd - 1.0).abs() < 0.1,
        "{mean_psd} vs {}",
        floor.psd
    );
    let mean_sq_amp = e.amplitude[1..e.amplitude.len() - 1]
        .iter()
        .map(|a| a * a)
        .sum::<f64>()
        / (e.amplitude.len() - 2) as f64;
    assert!((mean_sq_amp.sqrt() / floor.amplitude - 1.0).abs() < 0.1);
}

#[test]
fn dolph_chebyshev_sidelobes_sit_at_their_level() {
    for at in [60.0, 100.0] {
        let w = Window {
            sidelobe_db: at,
            ..Window::of(WindowKind::DolphChebyshev)
        };
        for n in [63usize, 64] {
            let s = w.samples(n);
            assert!(
                (s[0] - s[n - 1]).abs() < 1e-9
                    && (s.iter().copied().fold(0.0, f64::max) - 1.0).abs() < 1e-12
            );
            let size = 16_384;
            let (mut re, mut im) = (vec![0.0; size], vec![0.0; size]);
            re[..n].copy_from_slice(&s);
            fft(&mut re, &mut im);
            let mag: Vec<f64> = re.iter().zip(&im).map(|(a, b)| a.hypot(*b)).collect();
            let peak = mag[0];
            // Past the main lobe (first null), the highest sidelobe.
            let first_null = (1..size / 2).find(|&k| mag[k] < mag[k + 1]).unwrap();
            let side = mag[first_null..size / 2]
                .iter()
                .copied()
                .fold(0.0, f64::max);
            let db = 20.0 * (side / peak).log10();
            assert!((db + at).abs() < 1.0, "n {n} at {at}: {db}");
        }
    }
}
