//! The zero each calibration point is relative to
//! (docs/backend/calibration-rezero.md, "Points and the zero").
//!
//! A channel reads `base(raw) - base(zero_raw)`. A re-zero, an automatic zero
//! (tare) and a captured zero move only `zero_raw`; the points and the fit
//! are never rewritten, so no reading changes, for any fit type. Instead each
//! point keeps the zero it was captured against (`zero_raw_ref`), and a refit
//! and the calibration page use it moved into the current zero's reference:
//! `raw + (zero_raw - zero_raw_ref)`. A refit after any mix of re-zeros and
//! tares then keeps the calibration's slope.
//!
//! A point without `zero_raw_ref` (captured before it existed) is relative
//! to where the stored fit reads 0 (`fit_root`): the zero the fit itself
//! implies. Nothing is rewritten when a file loads. A point is stamped with
//! that reference only when its channel's fit or points are about to change
//! (`stamp_points`), because a new fit has a new root.
use super::*;

/// `base(raw)` in f64 (as `eval_channel_base`).
fn base(channel: &GenericCalibrationChannel, raw: f64) -> Option<f64> {
    let fit = channel.fit.as_ref();
    let poly = |degree: usize| -> Option<f64> {
        let meta = fit?;
        let x = raw - f64::from(meta.x0.unwrap_or(0.0));
        let terms = [
            meta.a?,
            meta.b?,
            meta.c.unwrap_or(0.0),
            meta.d.unwrap_or(0.0),
            meta.e.unwrap_or(0.0),
        ];
        Some(
            terms[..=degree]
                .iter()
                .fold(0.0, |acc, t| acc * x + f64::from(*t)),
        )
    };
    match fit.and_then(|f| f.fit_type.as_deref()) {
        Some("poly4") => poly(4),
        Some("poly3") => poly(3),
        Some("poly2") => poly(2),
        _ => {
            let m = f64::from(channel.linear.m?);
            Some(m * raw + f64::from(channel.linear.b.unwrap_or(0.0)))
        }
    }
    .filter(|v| v.is_finite())
}

/// Where the stored fit reads 0 near the channel's points and zero: the
/// reference of points without `zero_raw_ref`. Linear: `-b / m`. Polynomial:
/// the sign change nearest the zero within twice the span of the points and
/// the zero around them. None without one (a flat line, a curve that does not
/// cross 0 there).
pub fn fit_root(channel: &GenericCalibrationChannel) -> Option<f32> {
    let polynomial = channel
        .fit
        .as_ref()
        .and_then(|f| f.fit_type.as_deref())
        .is_some_and(|t| matches!(t, "poly2" | "poly3" | "poly4"));
    if !polynomial {
        let m = f64::from(channel.linear.m.filter(|m| m.is_finite() && *m != 0.0)?);
        let root = -f64::from(channel.linear.b.unwrap_or(0.0)) / m;
        return root.is_finite().then_some(root as f32);
    }
    let xs: Vec<f64> = channel
        .points
        .iter()
        .map(|p| f64::from(p.raw))
        .chain(channel.zero_raw.map(f64::from))
        .filter(|x| x.is_finite())
        .collect();
    let lo = xs.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if !lo.is_finite() {
        return None;
    }
    let near = channel.zero_raw.map_or((lo + hi) / 2.0, f64::from);
    let span = (hi - lo).max(f64::from(f32::EPSILON) * near.abs().max(1e-6));
    let (from, to) = (lo - 2.0 * span, hi + 2.0 * span);
    const STEPS: usize = 2000;
    let at = |i: usize| from + (to - from) * i as f64 / STEPS as f64;
    let mut best: Option<(f64, f64, f64)> = None;
    let mut previous = (at(0), base(channel, at(0))?);
    for i in 1..=STEPS {
        let x = at(i);
        let y = base(channel, x)?;
        if previous.1 == 0.0 || previous.1.signum() != y.signum() {
            let distance = ((previous.0 + x) / 2.0 - near).abs();
            if best.is_none_or(|(d, _, _)| distance < d) {
                best = Some((distance, previous.0, x));
            }
        }
        previous = (x, y);
    }
    let (_, mut a, mut b) = best?;
    let mut fa = base(channel, a)?;
    for _ in 0..100 {
        let mid = (a + b) / 2.0;
        let fm = base(channel, mid)?;
        if fm == 0.0 {
            return Some(mid as f32);
        }
        if fa.signum() == fm.signum() {
            (a, fa) = (mid, fm);
        } else {
            b = mid;
        }
    }
    Some(((a + b) / 2.0) as f32)
}

/// The zero `point`'s `raw` is relative to: its `zero_raw_ref`, else where
/// the stored fit reads 0. None when neither is known (then it is used as
/// stored).
pub fn point_reference(
    channel: &GenericCalibrationChannel,
    point: &CalibrationPoint,
) -> Option<f32> {
    point.zero_raw_ref.or_else(|| fit_root(channel))
}

/// `point` in the current zero's reference: `raw + (zero_raw - reference)`;
/// as stored without a zero or a reference.
pub fn mapped_raw(channel: &GenericCalibrationChannel, point: &CalibrationPoint) -> f32 {
    mapped_with(channel.zero_raw, point.raw, point_reference(channel, point))
}

fn mapped_with(zero: Option<f32>, raw: f32, reference: Option<f32>) -> f32 {
    match (zero, reference) {
        (Some(zero), Some(reference)) => {
            (f64::from(raw) + f64::from(zero) - f64::from(reference)) as f32
        }
        _ => raw,
    }
}

/// Gives every point without `zero_raw_ref` the reference it has now (where
/// the current fit reads 0, else the current zero), before the fit or the
/// points change: a new fit has a new root, and the points' reference must
/// not move with it.
pub fn stamp_points(channel: &mut GenericCalibrationChannel) {
    if channel.points.iter().all(|p| p.zero_raw_ref.is_some()) {
        return;
    }
    let Some(reference) = fit_root(channel).or(channel.zero_raw) else {
        return;
    };
    for point in &mut channel.points {
        point.zero_raw_ref.get_or_insert(reference);
    }
}

/// A saved channel (`incoming`, from an editor) whose points lack
/// `zero_raw_ref`: each point that is one of `previous`'s (same known value
/// and reading) takes the reference it had there, so a client that refits
/// without stamping cannot move them to the new fit's root.
pub fn stamp_from(
    previous: Option<&GenericCalibrationChannel>,
    incoming: &mut GenericCalibrationChannel,
) {
    let Some(previous) = previous else { return };
    for point in incoming
        .points
        .iter_mut()
        .filter(|p| p.zero_raw_ref.is_none())
    {
        if let Some(old) = previous.points.iter().find(|old| {
            old.raw.to_bits() == point.raw.to_bits()
                && old.expected.to_bits() == point.expected.to_bits()
        }) {
            point.zero_raw_ref = point_reference(previous, old);
        }
    }
}
