//! Discrete prolate spheroidal sequences (Slepian tapers) for Thomson's
//! multitaper estimate: the eigenvectors of the usual symmetric tridiagonal
//! matrix (diagonal `((n−1−2i)/2)²·cos 2πW`, off-diagonal `i(n−i)/2`,
//! `W = NW/n`) with the `K` largest eigenvalues, found by Sturm bisection and
//! inverse iteration. Each taper has unit energy; even tapers sum positive,
//! odd tapers start with a positive lobe (SciPy's convention).
use std::f64::consts::PI;

/// The first `k` tapers of length `n` with time-bandwidth `nw`.
pub(crate) fn dpss(n: usize, nw: f64, k: usize) -> Vec<Vec<f64>> {
    if n < 2 || k == 0 {
        return vec![vec![1.0 / (n.max(1) as f64).sqrt(); n]; k.min(1)];
    }
    let w = nw / n as f64;
    let c = (2.0 * PI * w).cos();
    let d: Vec<f64> = (0..n)
        .map(|i| {
            let h = (n as f64 - 1.0 - 2.0 * i as f64) / 2.0;
            h * h * c
        })
        .collect();
    // e[i] couples i−1 and i (e[0] unused).
    let e: Vec<f64> = (0..n).map(|i| (i as f64) * (n - i) as f64 / 2.0).collect();
    let (mut lo, mut hi) = (f64::MAX, f64::MIN);
    for i in 0..n {
        let r = e[i].abs() + e.get(i + 1).map_or(0.0, |v| v.abs());
        lo = lo.min(d[i] - r);
        hi = hi.max(d[i] + r);
    }
    let below = |x: f64| -> usize {
        let mut count = 0;
        let mut q = d[0] - x;
        if q < 0.0 {
            count += 1;
        }
        for i in 1..n {
            let prev = if q.abs() < 1e-300 { 1e-300 } else { q };
            q = d[i] - x - e[i] * e[i] / prev;
            if q < 0.0 {
                count += 1;
            }
        }
        count
    };
    let mid_index = (n as f64 - 1.0) / 2.0;
    (0..k.min(n))
        .map(|taper| {
            // The taper-th largest eigenvalue is index n−1−taper ascending.
            let j = n - 1 - taper;
            let (mut a, mut b) = (lo, hi);
            for _ in 0..200 {
                let m = 0.5 * (a + b);
                if below(m) <= j {
                    a = m;
                } else {
                    b = m;
                }
                if b - a <= 1e-14 * (a.abs() + b.abs()).max(1.0) {
                    break;
                }
            }
            let lambda = 0.5 * (a + b);
            let mut v: Vec<f64> = (0..n).map(|i| 1.0 + (i as f64 / n as f64)).collect();
            for _ in 0..4 {
                v = solve_shifted(&d, &e, lambda, &v);
                let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-300);
                v.iter_mut().for_each(|x| *x /= norm);
            }
            let flip = if taper % 2 == 0 {
                v.iter().sum::<f64>() < 0.0
            } else {
                v.iter()
                    .enumerate()
                    .map(|(i, x)| (mid_index - i as f64) * x)
                    .sum::<f64>()
                    < 0.0
            };
            if flip {
                v.iter_mut().for_each(|x| *x = -*x);
            }
            v
        })
        .collect()
}

/// Solves `(T − λI)·y = b` for the tridiagonal `T` (Thomas algorithm, with
/// vanishing pivots nudged: near an eigenvalue that is what inverse
/// iteration wants).
fn solve_shifted(d: &[f64], e: &[f64], lambda: f64, b: &[f64]) -> Vec<f64> {
    let n = d.len();
    let scale = d.iter().map(|v| v.abs()).fold(1.0, f64::max) * 1e-15;
    let mut c = vec![0.0; n];
    let mut y = vec![0.0; n];
    let mut piv = d[0] - lambda;
    if piv.abs() < scale {
        piv = scale;
    }
    c[0] = e.get(1).copied().unwrap_or(0.0) / piv;
    y[0] = b[0] / piv;
    for i in 1..n {
        piv = d[i] - lambda - e[i] * c[i - 1];
        if piv.abs() < scale {
            piv = scale;
        }
        c[i] = e.get(i + 1).copied().unwrap_or(0.0) / piv;
        y[i] = (b[i] - e[i] * y[i - 1]) / piv;
    }
    for i in (0..n - 1).rev() {
        y[i] -= c[i] * y[i + 1];
    }
    y
}

/// Each taper's concentration λ: the share of its energy within ±W
/// (`W = nw / n`), from its autocorrelation `r` through the sinc kernel,
/// `λ = 2W·r₀ + 2·Σ r_l·sin(2πWl)/(πl)` (FlightForge's construction; the
/// autocorrelation by FFT).
pub(crate) fn concentrations(tapers: &[Vec<f64>], nw: f64) -> Vec<f64> {
    tapers
        .iter()
        .map(|v| {
            let n = v.len();
            if n == 0 {
                return 0.0;
            }
            let w = nw / n as f64;
            let size = (2 * n).next_power_of_two();
            let (mut re, mut im) = (vec![0.0; size], vec![0.0; size]);
            re[..n].copy_from_slice(v);
            super::fft(&mut re, &mut im);
            for k in 0..size {
                re[k] = re[k] * re[k] + im[k] * im[k];
                im[k] = 0.0;
            }
            super::ifft(&mut re, &mut im);
            let mut lambda = 2.0 * w * re[0];
            for (lag, r) in re.iter().enumerate().take(n).skip(1) {
                lambda += 2.0 * r * (2.0 * PI * w * lag as f64).sin() / (PI * lag as f64);
            }
            lambda
        })
        .collect()
}
