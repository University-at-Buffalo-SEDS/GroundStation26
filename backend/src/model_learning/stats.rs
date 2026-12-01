//! Small robust statistics for the model learning: a dense linear solve, the
//! median and MAD, and a prior-shrunk weighted mean with outlier rejection.
use serde::Serialize;

/// Solves `a x = b` (small, dense) by Gaussian elimination with partial
/// pivoting; None when the matrix is singular.
pub(crate) fn solve(a: &[Vec<f64>], b: &[f64]) -> Option<Vec<f64>> {
    let n = b.len();
    let mut m: Vec<Vec<f64>> = a
        .iter()
        .zip(b)
        .map(|(row, bi)| {
            let mut r = row.clone();
            r.push(*bi);
            r
        })
        .collect();
    for c in 0..n {
        let p = (c..n).max_by(|i, j| m[*i][c].abs().total_cmp(&m[*j][c].abs()))?;
        if m[p][c].abs() < 1e-12 {
            return None;
        }
        m.swap(c, p);
        for r in 0..n {
            if r != c {
                let k = m[r][c] / m[c][c];
                for j in c..=n {
                    m[r][j] -= k * m[c][j];
                }
            }
        }
    }
    Some((0..n).map(|i| m[i][n] / m[i][i]).collect())
}

/// The inverse of a small dense matrix (column by column).
pub(crate) fn invert(a: &[Vec<f64>]) -> Option<Vec<Vec<f64>>> {
    let n = a.len();
    let mut cols = Vec::with_capacity(n);
    for j in 0..n {
        let e: Vec<f64> = (0..n).map(|i| if i == j { 1.0 } else { 0.0 }).collect();
        cols.push(solve(a, &e)?);
    }
    Some(
        (0..n)
            .map(|i| (0..n).map(|j| cols[j][i]).collect())
            .collect(),
    )
}

pub(crate) fn median(v: &[f64]) -> f64 {
    if v.is_empty() {
        return f64::NAN;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    if n % 2 == 1 {
        s[n / 2]
    } else {
        0.5 * (s[n / 2 - 1] + s[n / 2])
    }
}

/// The median absolute deviation, scaled to a normal σ (1.4826).
pub(crate) fn mad(v: &[f64]) -> f64 {
    let m = median(v);
    1.4826 * median(&v.iter().map(|x| (x - m).abs()).collect::<Vec<_>>())
}

/// A robust z of each value against the median of the others (leave one out):
/// a single wild value cannot hide by moving the centre. `floor` keeps the
/// spread from collapsing when the others agree exactly.
pub(crate) fn loo_robust_z(v: &[f64], floor: f64) -> Vec<f64> {
    (0..v.len())
        .map(|i| {
            let others: Vec<f64> = v
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, x)| *x)
                .collect();
            let spread = mad(&others).max(floor);
            (v[i] - median(&others)) / spread
        })
        .collect()
}

/// One observation's fate in a shrunk estimate.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub(crate) struct Rejection {
    pub index: usize,
    pub reason: String,
}

/// A scalar estimated from a prior and observations.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub(crate) struct Shrunk {
    pub prior: f64,
    pub prior_sigma: f64,
    pub mean: f64,
    pub sigma: f64,
    /// Indices of the observations used.
    pub used: Vec<usize>,
    pub rejected: Vec<Rejection>,
    /// Whether the posterior was clamped to the plausible range.
    pub clamped: bool,
}

/// Robust z above which an observation is rejected (with 3 or more).
pub(crate) const OUTLIER_Z: f64 = 3.5;

/// The posterior mean of a scalar: the prior (mean, σ) and the observations
/// (value, σ), inverse-variance weighted. Guards, in order: a value outside
/// `plausible` is rejected (a broken dataset, not a measurement); with three
/// or more values, one more than [`OUTLIER_Z`] robust σ from the median of
/// the others is rejected; the result is clamped to `plausible`. The prior
/// keeps one dataset from moving the estimate further than its weight allows.
pub(crate) fn shrink(
    prior: (f64, f64),
    obs: &[(f64, f64)],
    plausible: (f64, f64),
    what: &str,
) -> Shrunk {
    let mut rejected = Vec::new();
    let mut keep: Vec<usize> = Vec::new();
    for (i, (x, s)) in obs.iter().enumerate() {
        if !x.is_finite() || !s.is_finite() || *s <= 0.0 {
            rejected.push(Rejection {
                index: i,
                reason: format!("{what}: not a number"),
            });
        } else if *x < plausible.0 || *x > plausible.1 {
            rejected.push(Rejection {
                index: i,
                reason: format!(
                    "{what} {x:.3} is outside the plausible {:.3}..{:.3}: a data problem, not a measurement",
                    plausible.0, plausible.1
                ),
            });
        } else {
            keep.push(i);
        }
    }
    if keep.len() >= 3 {
        let vals: Vec<f64> = keep.iter().map(|i| obs[*i].0).collect();
        let floor = median(&keep.iter().map(|i| obs[*i].1).collect::<Vec<_>>());
        let z = loo_robust_z(&vals, floor);
        let mut kept = Vec::new();
        for (k, i) in keep.iter().enumerate() {
            if z[k].abs() > OUTLIER_Z {
                rejected.push(Rejection {
                    index: *i,
                    reason: format!(
                        "{what} {:.3} is {:.1} robust σ from the median of the others: an outlier",
                        obs[*i].0,
                        z[k].abs()
                    ),
                });
            } else {
                kept.push(*i);
            }
        }
        keep = kept;
    }
    let (mut wsum, mut xsum) = (1.0 / prior.1.powi(2), prior.0 / prior.1.powi(2));
    for i in &keep {
        let w = 1.0 / obs[*i].1.powi(2);
        wsum += w;
        xsum += w * obs[*i].0;
    }
    let raw = xsum / wsum;
    let mean = raw.clamp(plausible.0, plausible.1);
    rejected.sort_by_key(|r| r.index);
    Shrunk {
        prior: prior.0,
        prior_sigma: prior.1,
        mean,
        sigma: wsum.powf(-0.5),
        used: keep,
        rejected,
        clamped: (mean - raw).abs() > 1e-12,
    }
}

/// A straight-line least-squares fit y = a + b x: (a, b, residual sd).
pub(crate) fn line(xs: &[f64], ys: &[f64]) -> Option<(f64, f64, f64)> {
    let n = xs.len();
    if n < 3 {
        return None;
    }
    let mx = xs.iter().sum::<f64>() / n as f64;
    let my = ys.iter().sum::<f64>() / n as f64;
    let sxx: f64 = xs.iter().map(|x| (x - mx).powi(2)).sum();
    if sxx <= 0.0 {
        return None;
    }
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| (x - mx) * (y - my)).sum();
    let b = sxy / sxx;
    let a = my - b * mx;
    let rss: f64 = xs
        .iter()
        .zip(ys)
        .map(|(x, y)| (y - a - b * x).powi(2))
        .sum();
    Some((a, b, (rss / (n - 2) as f64).sqrt()))
}
