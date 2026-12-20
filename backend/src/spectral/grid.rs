//! A uniform time grid from recorded timestamps: the sample rate comes
//! from the timestamps, uneven ones are linearly resampled and gaps are
//! bridged (and counted).
use super::median;

/// Timestamps count as even when every step is within this fraction of the
/// median step; otherwise the series is resampled.
pub(crate) const EVEN_TOLERANCE: f64 = 0.01;
/// A step longer than this many median steps is a gap (bridged linearly).
pub(crate) const GAP_STEPS: f64 = 3.0;

/// A series on a uniform time grid.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Grid {
    pub start_s: f64,
    pub dt_s: f64,
    pub values: Vec<f64>,
    /// The timestamps were uneven (or had gaps) and the values were linearly
    /// interpolated onto the grid.
    pub resampled: bool,
    /// Longest step between recorded samples, s.
    pub max_gap_s: f64,
    /// Steps longer than [`GAP_STEPS`] median steps (bridged linearly).
    pub gaps: usize,
}

impl Grid {
    pub(crate) fn sample_rate_hz(&self) -> f64 {
        1.0 / self.dt_s
    }
    pub(crate) fn time(&self, i: usize) -> f64 {
        self.start_s + i as f64 * self.dt_s
    }
    /// Index range of the samples inside `[from_s, to_s]`.
    pub(crate) fn range(&self, from_s: f64, to_s: f64) -> std::ops::Range<usize> {
        let n = self.values.len();
        let lo = ((from_s - self.start_s) / self.dt_s).ceil().max(0.0) as usize;
        let hi = (((to_s - self.start_s) / self.dt_s).floor() + 1.0).max(0.0) as usize;
        lo.min(n)..hi.min(n).max(lo.min(n))
    }
    /// The samples as (t s, value) pairs.
    pub(crate) fn points(&self, values: &[f64]) -> Vec<(f64, f64)> {
        values
            .iter()
            .enumerate()
            .map(|(i, v)| (self.time(i), *v))
            .collect()
    }
}

/// The series on a uniform grid. The sample rate comes from the timestamps:
/// the median step when the steps are even (within [`EVEN_TOLERANCE`]),
/// else the mean step leaving out gaps, and the values are then linearly
/// interpolated onto that grid (`resampled`). Non-finite values (over-range
/// markers) are left out first; samples at the same time are averaged.
/// None with fewer than two distinct times.
pub(crate) fn uniform(points: &[(f64, f64)]) -> Option<Grid> {
    let mut pts: Vec<(f64, f64)> = points
        .iter()
        .copied()
        .filter(|(t, v)| t.is_finite() && v.is_finite())
        .collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    // Average duplicate timestamps (ms-resolution clocks at high rates).
    let mut merged: Vec<(f64, f64, u32)> = Vec::with_capacity(pts.len());
    for (t, v) in pts {
        match merged.last_mut() {
            Some((lt, sum, n)) if (*lt - t).abs() < 1e-9 => {
                *sum += v;
                *n += 1;
            }
            _ => merged.push((t, v, 1)),
        }
    }
    let pts: Vec<(f64, f64)> = merged
        .into_iter()
        .map(|(t, sum, n)| (t, sum / f64::from(n)))
        .collect();
    if pts.len() < 2 {
        return None;
    }
    let steps: Vec<f64> = pts.windows(2).map(|w| w[1].0 - w[0].0).collect();
    let typical = median(steps.clone())?;
    if typical <= 0.0 {
        return None;
    }
    let max_gap_s = steps.iter().copied().fold(0.0, f64::max);
    let gaps = steps.iter().filter(|s| **s > GAP_STEPS * typical).count();
    let even = steps
        .iter()
        .all(|s| (s - typical).abs() <= EVEN_TOLERANCE * typical);
    if even {
        return Some(Grid {
            start_s: pts[0].0,
            dt_s: typical,
            values: pts.iter().map(|p| p.1).collect(),
            resampled: false,
            max_gap_s,
            gaps: 0,
        });
    }
    let inside: Vec<f64> = steps
        .iter()
        .copied()
        .filter(|s| *s <= GAP_STEPS * typical)
        .collect();
    let dt = if inside.is_empty() {
        typical
    } else {
        inside.iter().sum::<f64>() / inside.len() as f64
    };
    let (start, end) = (pts[0].0, pts[pts.len() - 1].0);
    let n = ((end - start) / dt).floor() as usize + 1;
    let mut values = Vec::with_capacity(n);
    let mut j = 0usize;
    for i in 0..n {
        let t = start + i as f64 * dt;
        while j + 2 < pts.len() && pts[j + 1].0 <= t {
            j += 1;
        }
        let (a, b) = (pts[j], pts[(j + 1).min(pts.len() - 1)]);
        let v = if b.0 > a.0 {
            let f = ((t - a.0) / (b.0 - a.0)).clamp(0.0, 1.0);
            a.1 + f * (b.1 - a.1)
        } else {
            a.1
        };
        values.push(v);
    }
    Some(Grid {
        start_s: start,
        dt_s: dt,
        values,
        resampled: true,
        max_gap_s,
        gaps,
    })
}
