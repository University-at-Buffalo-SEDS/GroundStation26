//! Polynomial fits, channel refits, calibrated values and history calibration.

use super::*;

pub(super) fn fit_line(xs: &[f64], ys: &[f64]) -> Result<(f64, f64), String> {
    let n = xs.len() as f64;
    let sx: f64 = xs.iter().sum();
    let sy: f64 = ys.iter().sum();
    let sxx: f64 = xs.iter().map(|x| x * x).sum();
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let denom = n * sxx - sx * sx;
    if denom.abs() < 1e-18 {
        return Err("degenerate points for linear fit".to_string());
    }
    let m = (n * sxy - sx * sy) / denom;
    let b = (sy - m * sx) / n;
    Ok((m, b))
}
pub(super) fn fit_line_through_zero(xs: &[f64], ys: &[f64]) -> Result<f64, String> {
    let denom: f64 = xs.iter().map(|x| x * x).sum();
    if denom.abs() < 1e-18 {
        return Err("degenerate points for linear-zero fit".to_string());
    }
    Ok(xs.iter().zip(ys).map(|(x, y)| x * y).sum::<f64>() / denom)
}
pub(super) fn fit_poly2(xs: &[f64], ys: &[f64]) -> Result<(f64, f64, f64), String> {
    let n = xs.len() as f64;
    let sx: f64 = xs.iter().sum();
    let sx2: f64 = xs.iter().map(|x| x * x).sum();
    let sx3: f64 = xs.iter().map(|x| x * x * x).sum();
    let sx4: f64 = xs.iter().map(|x| x * x * x * x).sum();
    let sy: f64 = ys.iter().sum();
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let sx2y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * y).sum();

    let a11 = sx4;
    let a12 = sx3;
    let a13 = sx2;
    let a21 = sx3;
    let mut a22 = sx2;
    let mut a23 = sx;
    let a31 = sx2;
    let mut a32 = sx;
    let mut a33 = n;
    let b1 = sx2y;
    let mut b2 = sxy;
    let mut b3 = sy;

    if a11.abs() < 1e-18 {
        return Err("degenerate points for poly2 fit".to_string());
    }
    let f21 = a21 / a11;
    let f31 = a31 / a11;
    a22 -= f21 * a12;
    a23 -= f21 * a13;
    b2 -= f21 * b1;
    a32 -= f31 * a12;
    a33 -= f31 * a13;
    b3 -= f31 * b1;

    if a22.abs() < 1e-18 {
        return Err("degenerate points for poly2 fit".to_string());
    }
    let f32 = a32 / a22;
    a33 -= f32 * a23;
    b3 -= f32 * b2;
    if a33.abs() < 1e-18 {
        return Err("degenerate points for poly2 fit".to_string());
    }

    let c = b3 / a33;
    let b = (b2 - a23 * c) / a22;
    let a = (b1 - a12 * b - a13 * c) / a11;
    Ok((a, b, c))
}
pub(super) fn fit_poly2_through_zero(xs: &[f64], ys: &[f64]) -> Result<(f64, f64), String> {
    let sx2: f64 = xs.iter().map(|x| x * x).sum();
    let sx3: f64 = xs.iter().map(|x| x * x * x).sum();
    let sx4: f64 = xs.iter().map(|x| x * x * x * x).sum();
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let sx2y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * y).sum();
    let det = sx4 * sx2 - sx3 * sx3;
    if det.abs() < 1e-18 {
        return Err("degenerate points for poly2-zero fit".to_string());
    }
    let a = (sx2y * sx2 - sxy * sx3) / det;
    let b = (sx4 * sxy - sx3 * sx2y) / det;
    Ok((a, b))
}
pub(super) fn solve_linear_system(
    mut a: Vec<Vec<f64>>,
    mut b: Vec<f64>,
) -> Result<Vec<f64>, String> {
    let n = a.len();
    if n == 0 || b.len() != n || a.iter().any(|row| row.len() != n) {
        return Err("invalid linear system dimensions".to_string());
    }
    for i in 0..n {
        let mut pivot = i;
        let mut max_abs = a[i][i].abs();
        for (r, row) in a.iter().enumerate().skip(i + 1) {
            let v = row[i].abs();
            if v > max_abs {
                max_abs = v;
                pivot = r;
            }
        }
        if max_abs < 1e-18 {
            return Err("degenerate system".to_string());
        }
        if pivot != i {
            a.swap(i, pivot);
            b.swap(i, pivot);
        }
        let pivot_val = a[i][i];
        for item in a[i].iter_mut().skip(i) {
            *item /= pivot_val;
        }
        b[i] /= pivot_val;
        for r in 0..n {
            if r == i {
                continue;
            }
            let factor = a[r][i];
            if factor.abs() < 1e-18 {
                continue;
            }
            let pivot_tail = a[i][i..].to_vec();
            for (dest, pivot_entry) in a[r].iter_mut().skip(i).zip(pivot_tail.iter()) {
                *dest -= factor * *pivot_entry;
            }
            b[r] -= factor * b[i];
        }
    }
    Ok(b)
}
pub(super) fn fit_poly3(xs: &[f64], ys: &[f64]) -> Result<(f64, f64, f64, f64), String> {
    let sx: f64 = xs.iter().sum();
    let sx2: f64 = xs.iter().map(|x| x * x).sum();
    let sx3: f64 = xs.iter().map(|x| x * x * x).sum();
    let sx4: f64 = xs.iter().map(|x| x * x * x * x).sum();
    let sx5: f64 = xs.iter().map(|x| x * x * x * x * x).sum();
    let sx6: f64 = xs.iter().map(|x| x * x * x * x * x * x).sum();
    let sy: f64 = ys.iter().sum();
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let sx2y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * y).sum();
    let sx3y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * x * y).sum();

    let a = vec![
        vec![sx6, sx5, sx4, sx3],
        vec![sx5, sx4, sx3, sx2],
        vec![sx4, sx3, sx2, sx],
        vec![sx3, sx2, sx, xs.len() as f64],
    ];
    let b = vec![sx3y, sx2y, sxy, sy];
    let sol = solve_linear_system(a, b)?;
    Ok((sol[0], sol[1], sol[2], sol[3]))
}
pub(super) fn fit_poly3_through_zero(xs: &[f64], ys: &[f64]) -> Result<(f64, f64, f64), String> {
    let sx2: f64 = xs.iter().map(|x| x * x).sum();
    let sx3: f64 = xs.iter().map(|x| x * x * x).sum();
    let sx4: f64 = xs.iter().map(|x| x * x * x * x).sum();
    let sx5: f64 = xs.iter().map(|x| x * x * x * x * x).sum();
    let sx6: f64 = xs.iter().map(|x| x * x * x * x * x * x).sum();
    let sxy: f64 = xs.iter().zip(ys).map(|(x, y)| x * y).sum();
    let sx2y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * y).sum();
    let sx3y: f64 = xs.iter().zip(ys).map(|(x, y)| x * x * x * y).sum();

    let a = vec![
        vec![sx6, sx5, sx4],
        vec![sx5, sx4, sx3],
        vec![sx4, sx3, sx2],
    ];
    let b = vec![sx3y, sx2y, sxy];
    let sol = solve_linear_system(a, b)?;
    Ok((sol[0], sol[1], sol[2]))
}
pub(super) fn fit_poly_degree(xs: &[f64], ys: &[f64], degree: usize) -> Result<Vec<f64>, String> {
    if xs.len() <= degree {
        return Err(format!(
            "need at least {} points for poly{degree} fit",
            degree + 1
        ));
    }
    let n = degree + 1;
    let mut a = vec![vec![0.0; n]; n];
    let mut b = vec![0.0; n];
    for (row, row_values) in a.iter_mut().enumerate().take(n) {
        for (col, slot) in row_values.iter_mut().enumerate().take(n) {
            let power = (2 * degree).saturating_sub(row + col) as i32;
            *slot = xs.iter().map(|x| x.powi(power)).sum();
        }
        let power = degree.saturating_sub(row) as i32;
        b[row] = xs.iter().zip(ys).map(|(x, y)| x.powi(power) * y).sum();
    }
    solve_linear_system(a, b)
}
pub(super) fn fit_poly4(xs: &[f64], ys: &[f64]) -> Result<(f64, f64, f64, f64, f64), String> {
    let sol = fit_poly_degree(xs, ys, 4)?;
    Ok((sol[0], sol[1], sol[2], sol[3], sol[4]))
}
pub(super) fn fit_poly4_through_zero(
    xs: &[f64],
    ys: &[f64],
) -> Result<(f64, f64, f64, f64), String> {
    if xs.len() < 4 {
        return Err("need at least 4 points for poly4-zero fit".to_string());
    }
    let a = vec![
        vec![
            xs.iter().map(|x| x.powi(8)).sum(),
            xs.iter().map(|x| x.powi(7)).sum(),
            xs.iter().map(|x| x.powi(6)).sum(),
            xs.iter().map(|x| x.powi(5)).sum(),
        ],
        vec![
            xs.iter().map(|x| x.powi(7)).sum(),
            xs.iter().map(|x| x.powi(6)).sum(),
            xs.iter().map(|x| x.powi(5)).sum(),
            xs.iter().map(|x| x.powi(4)).sum(),
        ],
        vec![
            xs.iter().map(|x| x.powi(6)).sum(),
            xs.iter().map(|x| x.powi(5)).sum(),
            xs.iter().map(|x| x.powi(4)).sum(),
            xs.iter().map(|x| x.powi(3)).sum(),
        ],
        vec![
            xs.iter().map(|x| x.powi(5)).sum(),
            xs.iter().map(|x| x.powi(4)).sum(),
            xs.iter().map(|x| x.powi(3)).sum(),
            xs.iter().map(|x| x.powi(2)).sum(),
        ],
    ];
    let b = vec![
        xs.iter().zip(ys).map(|(x, y)| x.powi(4) * y).sum(),
        xs.iter().zip(ys).map(|(x, y)| x.powi(3) * y).sum(),
        xs.iter().zip(ys).map(|(x, y)| x.powi(2) * y).sum(),
        xs.iter().zip(ys).map(|(x, y)| x * y).sum(),
    ];
    let sol = solve_linear_system(a, b)?;
    Ok((sol[0], sol[1], sol[2], sol[3]))
}
pub(super) fn sse_line(xs: &[f64], ys: &[f64], m: f64, b: f64) -> f64 {
    xs.iter()
        .zip(ys)
        .map(|(x, y)| {
            let e = y - (m * x + b);
            e * e
        })
        .sum()
}
pub(super) fn sse_poly2(xs: &[f64], ys: &[f64], a: f64, b: f64, c: f64) -> f64 {
    xs.iter()
        .zip(ys)
        .map(|(x, y)| {
            let e = y - (a * x * x + b * x + c);
            e * e
        })
        .sum()
}
pub(super) fn sse_poly3(xs: &[f64], ys: &[f64], a: f64, b: f64, c: f64, d: f64) -> f64 {
    xs.iter()
        .zip(ys)
        .map(|(x, y)| {
            let e = y - (a * x * x * x + b * x * x + c * x + d);
            e * e
        })
        .sum()
}
pub(super) fn sse_poly4(xs: &[f64], ys: &[f64], a: f64, b: f64, c: f64, d: f64, e0: f64) -> f64 {
    xs.iter()
        .zip(ys)
        .map(|(x, y)| {
            let e = y - (a * x.powi(4) + b * x.powi(3) + c * x * x + d * x + e0);
            e * e
        })
        .sum()
}
pub(super) fn aic(sse: f64, n: usize, k: usize) -> f64 {
    if n == 0 {
        return f64::INFINITY;
    }
    let s = sse.max(1e-18);
    (n as f64) * (s / n as f64).ln() + 2.0 * (k as f64)
}
pub fn refit_channel(
    cfg: &mut LoadcellCalibrationFile,
    channel: CalibrationChannel,
    mode: FitMode,
) -> Result<(), String> {
    // The points keep the reference they have under the current fit.
    let CalibrationChannel::Custom(key) = &channel;
    if let Some(entry) = cfg.extra_channels.get_mut(key) {
        stamp_points(entry);
    }
    let pts = points_for_channel(cfg, &channel);
    if pts.len() < 2 {
        return Err("need at least 2 points".to_string());
    }

    let xs: Vec<f64> = pts.iter().map(|(x, _)| *x).collect();
    let ys: Vec<f64> = pts.iter().map(|(_, y)| *y).collect();
    let zero_hint = zero_raw(&channel, cfg)
        .map(|v| v as f64)
        .or_else(|| pts.iter().find(|(_, y)| y.abs() < 1e-9).map(|(x, _)| *x));

    let mut candidates: Vec<(FitMode, f64)> = Vec::new();

    let (lin_m, lin_b) = fit_line(&xs, &ys)?;
    candidates.push((
        FitMode::Linear,
        aic(sse_line(&xs, &ys, lin_m, lin_b), xs.len(), 2),
    ));

    let mut lin0_m = None;
    if let Some(x0) = zero_hint {
        let xs_shift: Vec<f64> = xs.iter().map(|x| x - x0).collect();
        let m = fit_line_through_zero(&xs_shift, &ys)?;
        lin0_m = Some((m, x0));
        candidates.push((
            FitMode::LinearZero,
            aic(sse_line(&xs_shift, &ys, m, 0.0), xs_shift.len(), 1),
        ));
    }

    let mut poly2 = None;
    if xs.len() >= 3 {
        let (a, b, c) = fit_poly2(&xs, &ys)?;
        poly2 = Some((a, b, c));
        candidates.push((
            FitMode::Poly2,
            aic(sse_poly2(&xs, &ys, a, b, c), xs.len(), 3),
        ));
    }

    let mut poly2_zero = None;
    if let Some(x0) = zero_hint
        && xs.len() >= 2
    {
        let xs_shift: Vec<f64> = xs.iter().map(|x| x - x0).collect();
        let (a, b) = fit_poly2_through_zero(&xs_shift, &ys)?;
        poly2_zero = Some((a, b, x0));
        candidates.push((
            FitMode::Poly2Zero,
            aic(sse_poly2(&xs_shift, &ys, a, b, 0.0), xs_shift.len(), 2),
        ));
    }

    let mut poly3 = None;
    if xs.len() >= 4 {
        let (a, b, c, d) = fit_poly3(&xs, &ys)?;
        poly3 = Some((a, b, c, d));
        candidates.push((
            FitMode::Poly3,
            aic(sse_poly3(&xs, &ys, a, b, c, d), xs.len(), 4),
        ));
    }

    let mut poly3_zero = None;
    if let Some(x0) = zero_hint
        && xs.len() >= 3
    {
        let xs_shift: Vec<f64> = xs.iter().map(|x| x - x0).collect();
        let (a, b, c) = fit_poly3_through_zero(&xs_shift, &ys)?;
        poly3_zero = Some((a, b, c, x0));
        candidates.push((
            FitMode::Poly3Zero,
            aic(sse_poly3(&xs_shift, &ys, a, b, c, 0.0), xs_shift.len(), 3),
        ));
    }

    let mut poly4 = None;
    if xs.len() >= 5 {
        let (a, b, c, d, e) = fit_poly4(&xs, &ys)?;
        poly4 = Some((a, b, c, d, e));
        candidates.push((
            FitMode::Poly4,
            aic(sse_poly4(&xs, &ys, a, b, c, d, e), xs.len(), 5),
        ));
    }

    let mut poly4_zero = None;
    if let Some(x0) = zero_hint
        && xs.len() >= 4
    {
        let xs_shift: Vec<f64> = xs.iter().map(|x| x - x0).collect();
        let (a, b, c, d) = fit_poly4_through_zero(&xs_shift, &ys)?;
        poly4_zero = Some((a, b, c, d, x0));
        candidates.push((
            FitMode::Poly4Zero,
            aic(
                sse_poly4(&xs_shift, &ys, a, b, c, d, 0.0),
                xs_shift.len(),
                4,
            ),
        ));
    }

    let chosen = if mode == FitMode::Best {
        candidates
            .iter()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(m, _)| *m)
            .ok_or_else(|| "no fit candidates".to_string())?
    } else {
        mode
    };

    match chosen {
        FitMode::Best => unreachable!(),
        FitMode::Linear => {
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(lin_m as f32);
            lin_slot.b = Some(lin_b as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("linear".to_string()),
                x0: None,
                ..FitMeta::default()
            });
        }
        FitMode::LinearZero => {
            let (m, x0) = lin0_m.ok_or_else(|| "linear_zero fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(m as f32);
            lin_slot.b = Some((-m * x0) as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("linear".to_string()),
                x0: Some(x0 as f32),
                ..FitMeta::default()
            });
        }
        FitMode::Poly2 => {
            let (a, b, c) = poly2.ok_or_else(|| "poly2 fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(b as f32);
            lin_slot.b = Some(c as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly2".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(c as f32),
                d: None,
                x0: None,
                ..FitMeta::default()
            });
        }
        FitMode::Poly2Zero => {
            let (a, b, x0) = poly2_zero.ok_or_else(|| "poly2_zero fit unavailable".to_string())?;
            let m_lin = a + b;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(m_lin as f32);
            lin_slot.b = Some((-m_lin * x0) as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly2".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(0.0),
                d: Some(0.0),
                x0: Some(x0 as f32),
                ..FitMeta::default()
            });
        }
        FitMode::Poly3 => {
            let (a, b, c, d) = poly3.ok_or_else(|| "poly3 fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(c as f32);
            lin_slot.b = Some(d as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly3".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(c as f32),
                d: Some(d as f32),
                x0: None,
                ..FitMeta::default()
            });
        }
        FitMode::Poly3Zero => {
            let (a, b, c, x0) =
                poly3_zero.ok_or_else(|| "poly3_zero fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(c as f32);
            lin_slot.b = Some((-c * x0) as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly3".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(c as f32),
                d: Some(0.0),
                x0: Some(x0 as f32),
                ..FitMeta::default()
            });
        }
        FitMode::Poly4 => {
            let (a, b, c, d, e) = poly4.ok_or_else(|| "poly4 fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(d as f32);
            lin_slot.b = Some(e as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly4".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(c as f32),
                d: Some(d as f32),
                e: Some(e as f32),
                x0: None,
            });
        }
        FitMode::Poly4Zero => {
            let (a, b, c, d, x0) =
                poly4_zero.ok_or_else(|| "poly4_zero fit unavailable".to_string())?;
            let lin_slot = channel_linear_mut(cfg, &channel);
            lin_slot.m = Some(d as f32);
            lin_slot.b = Some((-d * x0) as f32);
            *fit_meta_mut(cfg, &channel) = Some(FitMeta {
                fit_type: Some("poly4".to_string()),
                a: Some(a as f32),
                b: Some(b as f32),
                c: Some(c as f32),
                d: Some(d as f32),
                e: Some(0.0),
                x0: Some(x0 as f32),
            });
        }
    }
    sync_extra_channels_into_legacy(cfg);
    Ok(())
}
pub(super) fn eval_channel_base(
    linear: &ChannelLinear,
    fit: Option<&FitMeta>,
    raw: f32,
) -> Option<f32> {
    let fit_type = fit.and_then(|f| f.fit_type.as_deref());
    if let Some(meta) = fit {
        let x = raw - meta.x0.unwrap_or(0.0);
        if fit_type == Some("poly4") {
            let a = meta.a?;
            let b = meta.b?;
            let c = meta.c.unwrap_or(0.0);
            let d = meta.d.unwrap_or(0.0);
            let e = meta.e.unwrap_or(0.0);
            return Some(a * x.powi(4) + b * x.powi(3) + c * x * x + d * x + e);
        }
        if fit_type == Some("poly3") {
            let a = meta.a?;
            let b = meta.b?;
            let c = meta.c.unwrap_or(0.0);
            let d = meta.d.unwrap_or(0.0);
            return Some(a * x * x * x + b * x * x + c * x + d);
        }
        if fit_type == Some("poly2") {
            let a = meta.a?;
            let b = meta.b?;
            let c = meta.c.unwrap_or(0.0);
            return Some(a * x * x + b * x + c);
        }
    }
    let m = linear.m?;
    let b = linear.b.unwrap_or(0.0);
    Some(m * raw + b)
}
pub(super) fn eval_channel_with_zero(
    linear: &ChannelLinear,
    fit: Option<&FitMeta>,
    zero_raw: Option<f32>,
    raw: f32,
) -> Option<f32> {
    let base = eval_channel_base(linear, fit, raw)?;
    let zero_offset = zero_raw
        .and_then(|zero| eval_channel_base(linear, fit, zero))
        .unwrap_or(0.0);
    Some(base - zero_offset)
}
/// A generic channel evaluated at `raw`: base(raw) - base(zero_raw).
/// None when it has no usable fit or the result is not finite.
pub fn eval_generic_channel(channel: &GenericCalibrationChannel, raw: f32) -> Option<f32> {
    eval_channel_with_zero(&channel.linear, channel.fit.as_ref(), channel.zero_raw, raw)
        .filter(|v| v.is_finite())
}
pub(super) fn calibrated_channel_value(
    cfg: &LoadcellCalibrationFile,
    channel_key: &str,
    raw: f32,
) -> Option<f32> {
    match channel_key {
        "ch1" => eval_channel_with_zero(&cfg.ch1, cfg.ch1_fit.as_ref(), cfg.ch1_zero_raw, raw),
        "iadc" => eval_channel_with_zero(&cfg.iadc, cfg.iadc_fit.as_ref(), cfg.iadc_zero_raw, raw),
        _ => cfg.extra_channels.get(channel_key).and_then(|channel| {
            eval_channel_with_zero(&channel.linear, channel.fit.as_ref(), channel.zero_raw, raw)
        }),
    }
}
pub fn calibrated_weight_kg(
    cfg: &LoadcellCalibrationFile,
    sensor_id: &str,
    raw: f32,
) -> Option<f32> {
    match sensor_id {
        "KG1000" => calibrated_channel_value(cfg, "ch1", raw),
        "KG50" => calibrated_channel_value(cfg, "kg50", raw).or_else(|| {
            (cfg.kg50_input == Kg50Input::Amp2 && !cfg.extra_channels.contains_key("kg50"))
                .then_some(raw)
        }),
        _ => None,
    }
}
pub fn calibrated_sensor_value(
    cfg: &LoadcellCalibrationFile,
    sensor_id: &str,
    raw: f32,
) -> Option<f32> {
    match sensor_id {
        RAW_LOADCELL_DATA_TYPE_1000KG | RAW_LOADCELL_DATA_TYPE_50KG => {
            calibrated_weight_kg(cfg, sensor_id, raw)
        }
        RAW_PRESSURE_TRANSDUCER_DATA_TYPE => calibrated_channel_value(cfg, "iadc", raw),
        _ => None,
    }
}
/// Polynomial coefficients shared with DAQ SD logging: c0..c4, x0, tare.
pub fn kg50_daq_coefficients(cfg: &LoadcellCalibrationFile) -> Result<[f32; 7], String> {
    let Some(channel) = cfg.extra_channels.get("kg50") else {
        return Ok([0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    };
    let mut c = [0.0; 7];
    let fit = channel.fit.as_ref();
    let degree = match fit.and_then(|f| f.fit_type.as_deref()) {
        Some("poly4") => 4,
        Some("poly3") => 3,
        Some("poly2") => 2,
        _ => 1,
    };
    if degree == 1 {
        c[0] = channel.linear.b.unwrap_or(0.0);
        c[1] = channel.linear.m.unwrap_or(1.0);
    } else if let Some(fit) = fit {
        let terms = [fit.a, fit.b, fit.c, fit.d, fit.e];
        if terms[0].is_none() || terms[1].is_none() {
            return Err("50 kg polynomial calibration is incomplete".into());
        }
        for i in 0..=degree {
            c[degree - i] = terms[i].unwrap_or(0.0);
        }
        c[5] = fit.x0.unwrap_or(0.0);
    }
    if let Some(zero) = channel.zero_raw {
        c[6] = eval_channel_base(&channel.linear, channel.fit.as_ref(), zero)
            .ok_or("50 kg tare calibration is incomplete")?;
    }
    if !c.iter().all(|v| v.is_finite()) {
        return Err("50 kg calibration contains a non-finite coefficient".into());
    }
    Ok(c)
}
pub fn active_fill_target_mass_kg(cfg: &FillTargetsConfig, flight_state: FlightState) -> f32 {
    let target_mass_kg = if matches!(
        flight_state,
        FlightState::PreFill | FlightState::FillTest | FlightState::NitrogenFill
    ) {
        cfg.nitrogen.target_mass_kg
    } else {
        cfg.nitrous.target_mass_kg
    };
    normalized_mass_target(target_mass_kg)
}
pub fn fill_percent(target_mass_kg: f32, weight_kg: f32) -> f32 {
    ((weight_kg / normalized_mass_target(target_mass_kg)) * 100.0).clamp(0.0, 100.0)
}
pub(super) fn normalized_mass_target(target_mass_kg: f32) -> f32 {
    if target_mass_kg.abs() < 0.0001 {
        if target_mass_kg.is_sign_negative() {
            -0.0001
        } else {
            0.0001
        }
    } else {
        target_mass_kg
    }
}
impl HistoryCalibration {
    pub fn new(
        cfg: LoadcellCalibrationFile,
        targets: &FillTargetsConfig,
        flight: FlightState,
    ) -> Self {
        Self {
            cfg,
            temperatures: BTreeMap::new(),
            processing: Default::default(),
            fill_source: targets.fill_source,
            target_kg: active_fill_target_mass_kg(targets, flight),
        }
    }
    pub fn project(&mut self, row: crate::types::TelemetryRow) -> Vec<crate::types::TelemetryRow> {
        let source = crate::telemetry_provenance::source(&row);
        let rows = self.project_inner(row);
        for row in &rows {
            crate::telemetry_provenance::note(row, source);
        }
        rows
    }
    pub(super) fn project_inner(
        &mut self,
        row: crate::types::TelemetryRow,
    ) -> Vec<crate::types::TelemetryRow> {
        if matches!(
            row.data_type.as_str(),
            DERIVED_WEIGHT_DATA_TYPE
                | DERIVED_WEIGHT_50_DATA_TYPE
                | DERIVED_PRESSURE_TRANSDUCER_CALIBRATED_DATA_TYPE
                | DERIVED_FILL_PERCENT_DATA_TYPE
        ) {
            return Vec::new();
        }
        if row.data_type == "DAQ_ADC_TEMPERATURE" {
            if let Some(value) = row
                .values
                .first()
                .copied()
                .flatten()
                .filter(|v| v.is_finite() && (-40.0..=125.0).contains(v))
            {
                self.temperatures
                    .insert(row.sender_id.clone(), (row.timestamp_ms, value));
            } else {
                self.temperatures.remove(&row.sender_id);
            }
        }
        let sensor = match row.data_type.as_str() {
            "KG1000" => "KG1000",
            "KG50" => "KG50",
            "IADC"
            | crate::telemetry_schema::OX_TANK_PRESSURE
            | crate::telemetry_schema::LEGACY_FUEL_TANK_PRESSURE => "IADC",
            _ => return vec![row],
        };
        let kind = match sensor {
            "KG1000" => DERIVED_WEIGHT_DATA_TYPE,
            "KG50" => DERIVED_WEIGHT_50_DATA_TYPE,
            _ => DERIVED_PRESSURE_TRANSDUCER_CALIBRATED_DATA_TYPE,
        };
        let temp = self
            .temperatures
            .get(&row.sender_id)
            .and_then(|(ts, value)| {
                (row.timestamp_ms >= *ts && row.timestamp_ms - ts <= 2000).then_some(*value)
            });
        let value = row
            .values
            .first()
            .copied()
            .flatten()
            .filter(|volts| {
                !(daq_rails_apply() && loadcell_volts_at_rail_for(&self.cfg, sensor, *volts))
            })
            .and_then(|raw| temperature_corrected_raw(&self.cfg, sensor, raw, temp))
            .map(|raw| {
                self.processing
                    .filter(&self.cfg, &row.sender_id, sensor, row.timestamp_ms, raw)
            })
            .and_then(|raw| calibrated_sensor_value(&self.cfg, sensor, raw))
            .filter(|v| v.is_finite());
        if value.is_none() {
            self.processing.filter(
                &self.cfg,
                &row.sender_id,
                sensor,
                row.timestamp_ms,
                f32::NAN,
            );
        }
        let mut derived = row.clone();
        derived.data_type = kind.into();
        derived.values = vec![value];
        let mut result = vec![row, derived];
        if sensor == self.fill_source.sensor() {
            let mut fill = result[1].clone();
            fill.data_type = DERIVED_FILL_PERCENT_DATA_TYPE.into();
            let mass = if sensor == "KG50" && !self.cfg.extra_channels.contains_key("kg50") {
                None
            } else {
                value.map(|v| self.fill_source.mass(v))
            };
            fill.values = vec![mass.map(|mass| fill_percent(self.target_kg, mass))];
            result.push(fill);
        }
        result
    }
}
