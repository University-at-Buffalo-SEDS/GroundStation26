//! Window corrections and the estimates' scaling on synthetic signals
//! (invented values only): a 1 N sine reads 1 N with every window, and the
//! PSD obeys Parseval.
use super::Detrend;
use super::estimate::*;
use super::tests::{Noise, sine};
use super::window::{ALL, Window, WindowKind};

fn top(e: &Estimate) -> (f64, f64) {
    let (k, a) = e
        .amplitude
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .unwrap();
    (e.freq(k), *a)
}

#[test]
fn a_1_n_sine_reads_1_n_with_every_window() {
    let fs = 1000.0;
    let x = sine(10_000, fs, 37.0, 1.0);
    for kind in ALL {
        let req = Request {
            window: Window::of(kind),
            pad: 8,
            ..Request::default()
        };
        let e = estimate(&x, fs, &req).unwrap();
        let (f, a) = top(&e);
        // Within half a resolution step (the flat-top's top is flat).
        assert!((f - 37.0).abs() < 0.05, "{kind:?} {f}");
        assert!((a - 1.0).abs() < 0.005, "{kind:?} reads {a}");
    }
    // Between bins without padding only the flat-top keeps the amplitude.
    // 8192 samples: no padding at all; the sine half way between two bins.
    let n = 8192;
    let x = sine(n, fs, 303.5 * fs / n as f64, 1.0);
    let flat = Request {
        window: Window::of(WindowKind::FlatTop),
        pad: 1,
        ..Request::default()
    };
    let (_, a) = top(&estimate(&x, fs, &flat).unwrap());
    assert!((a - 1.0).abs() < 0.002, "flat-top {a}");
    let rect = Request {
        window: Window::of(WindowKind::Rectangular),
        pad: 1,
        ..Request::default()
    };
    let (_, a) = top(&estimate(&x, fs, &rect).unwrap());
    assert!(
        a < 0.7,
        "a rectangular window loses about 36 % half way: {a}"
    );
}

/// The highest sidelobe in dB below the main lobe, from a 64-times padded
/// transform: past the −6 dB point, then down to the first null.
pub(super) fn highest_sidelobe_db(w: &[f64]) -> f64 {
    let size = (64 * w.len().max(16)).next_power_of_two();
    let (mut re, mut im) = (vec![0.0; size], vec![0.0; size]);
    re[..w.len()].copy_from_slice(w);
    super::fft(&mut re, &mut im);
    let mag: Vec<f64> = (0..size / 2).map(|k| re[k].hypot(im[k])).collect();
    let mut edge = 1;
    while edge + 1 < mag.len() && mag[edge] > 0.5 * mag[0] {
        edge += 1;
    }
    while edge + 1 < mag.len() && mag[edge + 1] <= mag[edge] {
        edge += 1;
    }
    20.0 * (mag[edge..].iter().copied().fold(0.0, f64::max) / mag[0]).log10()
}

/// FlightForge's reference figures (Harris 1978, Nuttall 1981, Albrecht
/// 2001, Heinzel et al. 2002), pinned at the same length and form (4096
/// samples, periodic), so the two give the same corrections.
#[test]
fn window_figures_match_flightforge_and_the_published_values() {
    let n = 4096;
    let pi = std::f64::consts::PI;
    // ENBW, bins.
    for (window, want, tol) in [
        (Window::of(WindowKind::Rectangular), 1.0, 1e-12),
        (Window::of(WindowKind::Hann), 1.5, 1e-12),
        (Window::of(WindowKind::Hamming), 1.362_83, 1e-5),
        (Window::of(WindowKind::BlackmanHarris), 2.004_35, 1e-5),
        (Window::of(WindowKind::BlackmanHarris7), 2.631_9, 2e-4),
        (Window::of(WindowKind::BlackmanNuttall), 1.976_11, 1e-5),
        (Window::of(WindowKind::FlatTop), 3.883_2, 1e-4),
        (
            Window {
                kaiser_beta: 3.0 * pi,
                ..Window::of(WindowKind::Kaiser)
            },
            1.80,
            0.01,
        ),
        (
            Window {
                sidelobe_db: 60.0,
                ..Window::of(WindowKind::DolphChebyshev)
            },
            1.51,
            0.01,
        ),
        (
            Window {
                sidelobe_db: 80.0,
                ..Window::of(WindowKind::DolphChebyshev)
            },
            1.73,
            0.01,
        ),
    ] {
        let p = window.properties(n);
        assert!(
            (p.enbw_bins - want).abs() <= tol * want,
            "{}: ENBW {} bins, want {want}",
            window.name(),
            p.enbw_bins
        );
    }
    // Coherent gain and the half-power main lobe (Harris).
    for (kind, gain, lobe) in [
        (WindowKind::Rectangular, 1.0, 0.89),
        (WindowKind::Hann, 0.5, 1.44),
        (WindowKind::Hamming, 0.54, 1.30),
        (WindowKind::BlackmanHarris, 0.36, 1.90),
        (WindowKind::BlackmanNuttall, 0.3636, 1.87),
        (WindowKind::BlackmanHarris7, 0.271, 2.48),
        (WindowKind::FlatTop, 1.0 / 4.767_43, 3.84),
    ] {
        let p = Window::of(kind).properties(n);
        assert!(
            (p.coherent_gain - gain).abs() < 0.005,
            "{kind:?} gain {}",
            p.coherent_gain
        );
        assert!(
            (p.half_power_bins - lobe).abs() < 0.015,
            "{kind:?} lobe {}",
            p.half_power_bins
        );
    }
    // Highest sidelobes, dB.
    for (kind, want, tol) in [
        (WindowKind::Rectangular, -13.26, 0.05),
        (WindowKind::Hann, -31.47, 0.05),
        (WindowKind::Hamming, -42.68, 0.05),
        (WindowKind::BlackmanHarris, -92.0, 0.1),
        (WindowKind::BlackmanNuttall, -98.17, 0.05),
        (WindowKind::FlatTop, -90.2, 0.1),
    ] {
        let got = highest_sidelobe_db(&Window::of(kind).samples(n));
        assert!((got - want).abs() < tol, "{kind:?}: {got} dB, want {want}");
    }
    let b7 = highest_sidelobe_db(&Window::of(WindowKind::BlackmanHarris7).samples(256));
    assert!(b7 < -160.0, "{b7}");
    // Periodic: the first n of the symmetric n + 1; Dolph-Chebyshev symmetric.
    let hann = Window::of(WindowKind::Hann);
    assert_eq!(hann.samples(8), hann.symmetric(9)[..8].to_vec());
    let d = Window::of(WindowKind::DolphChebyshev).samples(9);
    assert!((d[0] - d[8]).abs() < 1e-12);
    // Kaiser with β 0 is rectangular.
    let k0 = Window {
        kaiser_beta: 0.0,
        ..Window::of(WindowKind::Kaiser)
    };
    assert!(k0.samples(64).iter().all(|v| (v - 1.0).abs() < 1e-12));
}

#[test]
fn parseval_holds_for_the_psd_with_every_window_and_method() {
    let fs = 1000.0;
    let n = 20_000;
    let mut noise = Noise::new(21);
    let sd = 0.4;
    let x: Vec<f64> = sine(n, fs, 61.0, 1.0)
        .into_iter()
        .map(|v| v + noise.gauss(sd))
        .collect();
    let mean_square = 0.5 + sd * sd;
    for kind in ALL {
        let window = Window::of(kind);
        for (method, tolerance) in [(Method::Single, 0.05), (Method::Welch, 0.05)] {
            let req = Request {
                window,
                method,
                segment: 2048,
                detrend: Detrend::Mean,
                ..Request::default()
            };
            let e = estimate(&x, fs, &req).unwrap();
            let total: f64 = e.psd.iter().sum::<f64>() * e.plan.step_hz;
            assert!(
                (total / mean_square - 1.0).abs() < tolerance,
                "{kind:?} {method:?}: {total} vs {mean_square}"
            );
            // Amplitude and PSD agree: A²/2 = PSD · ENBW (Hz) at the sine.
            let k = (61.0 / e.plan.step_hz).round() as usize;
            let enbw_hz = e.plan.enbw_bins * e.plan.sample_rate_hz / e.plan.segment as f64;
            let a = e.amplitude[k];
            assert!(
                (a * a / 2.0 / (e.psd[k] * enbw_hz) - 1.0).abs() < 1e-9,
                "{kind:?}"
            );
        }
    }
    // The identity itself is exact for one periodogram: Σ PSD·df = Σ(x·w)²/Σw².
    let window = Window::of(WindowKind::BlackmanHarris);
    let req = Request {
        window,
        detrend: Detrend::None,
        ..Request::default()
    };
    let e = estimate(&x[..4000], fs, &req).unwrap();
    let w = window.samples(4000);
    let want = x[..4000]
        .iter()
        .zip(&w)
        .map(|(a, b)| (a * b).powi(2))
        .sum::<f64>()
        / w.iter().map(|v| v * v).sum::<f64>();
    let got = e.psd.iter().sum::<f64>() * e.plan.step_hz;
    assert!((got / want - 1.0).abs() < 1e-9, "{got} {want}");
}

#[test]
fn chi_squared_quantiles_and_welch_bands() {
    // Abramowitz & Stegun 26.4, the same table FlightForge pins.
    for (p, nu, want) in [
        (0.95, 2.0, 5.991_465),
        (0.025, 10.0, 3.246_973),
        (0.975, 10.0, 20.483_177),
        (0.5, 1.0, 0.454_936),
        (0.05, 30.0, 18.492_66),
        (0.99, 100.0, 135.806_7),
    ] {
        let got = chi2_quantile(p, nu);
        assert!((got / want - 1.0).abs() < 2e-6, "chi2({p}, {nu}) = {got}");
    }
    // Two degrees of freedom is an exponential.
    assert!((chi2_quantile(0.3, 2.0) / (-2.0 * 0.7f64.ln()) - 1.0).abs() < 1e-10);
    assert!(chi2_quantile(1.5, 2.0).is_nan());
    // Hann segments overlapping by half: ρ = 1/6, about 1.89 dof per segment.
    let w = Window::of(WindowKind::Hann).samples(1024);
    let dof = welch_dof(&w, 512, 100);
    assert!((dof / 100.0 - 1.89).abs() < 0.02, "{dof}");
    assert_eq!(welch_dof(&w, 1024, 10), 20.0);
    // About 95 % of white-noise PSD values fall inside their 95 % band.
    let fs = 1000.0;
    let mut noise = Noise::new(8);
    let x: Vec<f64> = (0..65_536).map(|_| noise.gauss(1.0)).collect();
    let req = Request {
        method: Method::Welch,
        segment: 1024,
        overlap: 0.5,
        ..Request::default()
    };
    let e = estimate(&x, fs, &req).unwrap();
    let (lo, hi) = confidence_factors(e.plan.dof, 0.95);
    let truth = 2.0 / fs;
    let inside = e.psd[1..e.psd.len() - 1]
        .iter()
        .filter(|p| truth >= *p * lo && truth <= *p * hi)
        .count() as f64
        / (e.psd.len() - 2) as f64;
    assert!((inside - 0.95).abs() < 0.03, "{inside}");
}

#[test]
fn impossible_settings_are_refused_with_the_reason() {
    let fs = 1000.0;
    let welch = |segment, overlap| Request {
        method: Method::Welch,
        segment,
        overlap,
        ..Request::default()
    };
    assert!(
        plan(1000, fs, &welch(2000, 0.5))
            .unwrap_err()
            .contains("longer than the range")
    );
    assert!(
        plan(1000, fs, &welch(256, 0.95))
            .unwrap_err()
            .contains("overlap")
    );
    assert!(
        plan(10, fs, &Request::default())
            .unwrap_err()
            .contains("at least")
    );
    assert!(
        plan(
            1000,
            fs,
            &Request {
                pad: 9,
                ..Request::default()
            }
        )
        .is_err()
    );
    let mt = Request {
        method: Method::Multitaper,
        nw: 3.0,
        tapers: 7,
        ..Request::default()
    };
    assert!(plan(1000, fs, &mt).unwrap_err().contains("1 to 6 tapers"));
    let p = plan(10_000, fs, &welch(1000, 0.5)).unwrap();
    assert_eq!(
        (p.averages, p.hop, p.fft_size, p.bins),
        (19, 500, 4000, 2001)
    );
    assert!((p.resolution_hz - 1.0).abs() < 1e-12);
    assert!((p.effective_resolution_hz - p.enbw_bins).abs() < 1e-12);
}
