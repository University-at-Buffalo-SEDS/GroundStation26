//! What the flight itself tells the estimate (docs/flight-plans.md,
//! "In-flight data"): the winds the rocket drifted with under its canopies,
//! its measured descent rate, the FC barometer's altitude when no GPS fix
//! arrives, and a forecast refreshed during the flight. Real data always wins
//! over the model: measured layers replace the forecast where the rocket has
//! been, and correct it (fading with distance) where it has not.
use crate::apogee_planner::flight::{self, WindProfile, wind_vector};
use serde_json::{Value, json};

/// Horizontal motion under a canopy: one GPS-derived velocity at a height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DriftObs {
    pub t_ms: i64,
    pub h_agl: f64,
    pub ve: f64,
    pub vn: f64,
    pub vu: f64,
}

/// Wind layers are this thick.
pub(crate) const LAYER_M: f64 = 150.0;
/// A measured correction fades over this distance outside the measured layers
/// (forecast errors are correlated over a kilometre or two of height).
pub(crate) const FADE_M: f64 = 1500.0;
/// Under a canopy the rocket falls at least this fast and at most this fast (m/s):
/// faster is ballistic, slower is the coast around apogee.
const CANOPY_VU: (f64, f64) = (-80.0, -2.0);
/// The forecast is refreshed in flight when older than this (online weather on).
pub(crate) const IN_FLIGHT_REFRESH_MS: i64 = 10 * 60_000;
/// And no more often than this.
pub(crate) const IN_FLIGHT_RETRY_MS: i64 = 5 * 60_000;

/// The steady canopy observations: falling at a canopy's rate, with the
/// vertical speed settled (under 1.5 m/s² against the observation before, and
/// that one settled too). This leaves out the coast's own horizontal speed
/// around apogee and the deployment transients, when the rocket does not yet
/// drift with the air.
pub(crate) fn steady(obs: &[DriftObs]) -> Vec<DriftObs> {
    let mut sorted = obs.to_vec();
    sorted.sort_by_key(|o| o.t_ms);
    let mut out = Vec::new();
    let mut prev: Option<(DriftObs, bool)> = None;
    for o in sorted {
        let settled = prev.is_some_and(|(p, _)| {
            let dt = (o.t_ms - p.t_ms) as f64 / 1000.0;
            (0.5..=3.0).contains(&dt) && ((o.vu - p.vu) / dt).abs() < 1.5
        });
        let canopy = o.vu > CANOPY_VU.0 && o.vu < CANOPY_VU.1;
        if settled && canopy && prev.is_some_and(|(_, s)| s) {
            out.push(o);
        }
        prev = Some((o, settled && canopy));
    }
    out
}

/// Measured wind layers from the steady canopy observations: (height AGL,
/// east, north, observations), ascending.
pub(crate) fn layers(obs: &[DriftObs]) -> Vec<(f64, f64, f64, usize)> {
    let mut bins: std::collections::BTreeMap<i64, (f64, f64, usize)> = Default::default();
    for o in steady(obs).iter().filter(|o| o.h_agl > 0.0) {
        let k = (o.h_agl / LAYER_M).floor() as i64;
        let b = bins.entry(k).or_insert((0.0, 0.0, 0));
        b.0 += o.ve;
        b.1 += o.vn;
        b.2 += 1;
    }
    bins.into_iter()
        .filter(|(_, b)| b.2 >= 2)
        .map(|(k, b)| {
            (
                (k as f64 + 0.5) * LAYER_M,
                b.0 / b.2 as f64,
                b.1 / b.2 as f64,
                b.2,
            )
        })
        .collect()
}

fn from_vector(e: f64, n: f64) -> (f64, f64) {
    (
        (e * e + n * n).sqrt(),
        (-e).atan2(-n).to_degrees().rem_euclid(360.0),
    )
}

/// The forecast profile with the measured layers. Each layer pulls the
/// forecast toward its measurement by the weight a measurement of that many
/// observations deserves against the forecast's own error:
/// `w = σ_f² / (σ_f² + σ_g² / n_eff)`, with σ_f the forecast wind σ, σ_g the
/// gusts and `n_eff` the observations over the gusts' 2.5 s correlation. Outside
/// the measured span the correction of the layers within 600 m of its edge
/// (count-weighted: gusts average out, a forecast bias stays) carries on,
/// fading over [`FADE_M`].
pub(crate) fn blend(
    wind: &WindProfile,
    layers: &[(f64, f64, f64, usize)],
    forecast_sigma_mps: f64,
    gust_sigma_mps: f64,
) -> WindProfile {
    let (Some(lo), Some(hi)) = (layers.first(), layers.last()) else {
        return wind.clone();
    };
    let sf2 = forecast_sigma_mps.max(0.5).powi(2);
    let sg2 = gust_sigma_mps.max(0.3).powi(2);
    let weight = |n: usize| sf2 / (sf2 + sg2 / (n as f64 / 2.5).max(1.0));
    let raw = |l: &(f64, f64, f64, usize)| {
        let (e, n) = wind.at(l.0);
        (l.1 - e, l.2 - n)
    };
    let pull = |l: &(f64, f64, f64, usize)| {
        let (de, dn) = raw(l);
        let w = weight(l.3);
        (w * de, w * dn)
    };
    let edge = |near: f64| {
        let (mut e, mut n, mut k) = (0.0, 0.0, 0usize);
        for l in layers.iter().filter(|l| (l.0 - near).abs() <= 600.0) {
            let c = raw(l);
            e += c.0 * l.3 as f64;
            n += c.1 * l.3 as f64;
            k += l.3;
        }
        let w = weight(k);
        (w * e / (k.max(1) as f64), w * n / (k.max(1) as f64))
    };
    let (dlo, dhi) = (edge(lo.0), edge(hi.0));
    let at = |h: f64| -> (f64, f64) {
        let (fe, fn_) = wind.at(h);
        if h < lo.0 {
            let k = (-(lo.0 - h) / FADE_M).exp();
            (fe + dlo.0 * k, fn_ + dlo.1 * k)
        } else if h > hi.0 {
            let k = (-(h - hi.0) / FADE_M).exp();
            (fe + dhi.0 * k, fn_ + dhi.1 * k)
        } else {
            for w in layers.windows(2) {
                if h <= w[1].0 {
                    let x = (h - w[0].0) / (w[1].0 - w[0].0).max(1e-9);
                    let (a, b) = (pull(&w[0]), pull(&w[1]));
                    return (fe + a.0 + (b.0 - a.0) * x, fn_ + a.1 + (b.1 - a.1) * x);
                }
            }
            let a = pull(lo);
            (fe + a.0, fn_ + a.1)
        }
    };
    let mut heights: Vec<f64> = wind
        .levels
        .iter()
        .map(|l| l.0)
        .chain(layers.iter().map(|l| l.0))
        .chain((1..=6).map(|i| lo.0 - i as f64 * FADE_M / 3.0))
        .chain((1..=6).map(|i| hi.0 + i as f64 * FADE_M / 3.0))
        .filter(|h| *h > 10.0)
        .collect();
    heights.sort_by(f64::total_cmp);
    heights.dedup_by(|a, b| (*a - *b).abs() < 1.0);
    let mut out = wind.clone();
    out.levels = heights
        .iter()
        .map(|h| {
            let (e, n) = at(*h);
            (*h, e, n)
        })
        .collect();
    // The surface wind takes the faded low correction too (the power law below 10 m).
    let k = (-(lo.0 - 10.0).max(0.0) / FADE_M).exp();
    let (se, sn) = wind_vector(wind.surface_mps, wind.from_deg);
    let (sp, from) = from_vector(se + dlo.0 * k, sn + dlo.1 * k);
    out.surface_mps = sp;
    out.from_deg = from;
    out
}

/// The measured descent rate against the model's at the newest observations
/// (the last 10 s before `t_ms`, under one canopy): the factor the remaining
/// descent flies (clamped 0.6..1.6), the measured and the model rate.
pub(crate) fn rate_scale(
    cfg: &flight::Config,
    env: &flight::Environment,
    obs: &[DriftObs],
    t_ms: i64,
    main_open: bool,
) -> Option<(f64, f64, f64)> {
    let settled = steady(obs);
    let recent: Vec<&DriftObs> = settled
        .iter()
        .filter(|o| o.t_ms <= t_ms && t_ms - o.t_ms <= 10_000)
        .collect();
    if recent.len() < 3 {
        return None;
    }
    let r = &cfg.recovery;
    let rho =
        |h: f64| flight::atmosphere(env.site_msl_m + h.max(0.0), env.temp_offset_k, env.p_sl_pa).2;
    let mut ratios = Vec::new();
    for o in &recent {
        let model = if main_open {
            r.main_descent_mps * (rho(0.0) / rho(o.h_agl)).sqrt()
        } else {
            r.drogue_descent_mps * (rho(r.drogue_rate_ref_alt_agl_m) / rho(o.h_agl)).sqrt()
        };
        ratios.push((-o.vu / model, -o.vu, model));
    }
    ratios.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mid = ratios[ratios.len() / 2];
    Some((mid.0.clamp(0.6, 1.6), mid.1, mid.2))
}

/// The barometer re-anchors the altitude when it is newer than the fix: (time,
/// altitude AGL, vertical rate from the last 3 s when there are enough samples).
pub(crate) fn baro_anchor(
    baro: &std::collections::VecDeque<(i64, f64)>,
    fix_t_ms: i64,
) -> Option<(i64, f64, Option<f64>)> {
    let last = *baro.back()?;
    if last.0 - fix_t_ms < 1_000 {
        return None;
    }
    let w: Vec<&(i64, f64)> = baro.iter().filter(|b| last.0 - b.0 <= 3_000).collect();
    let rate = if w.len() >= 3 {
        let xs: Vec<f64> = w.iter().map(|b| (b.0 - last.0) as f64 / 1000.0).collect();
        let ys: Vec<f64> = w.iter().map(|b| b.1).collect();
        let n = xs.len() as f64;
        let (mx, my) = (xs.iter().sum::<f64>() / n, ys.iter().sum::<f64>() / n);
        let sxx: f64 = xs.iter().map(|x| (x - mx).powi(2)).sum();
        (sxx > 0.0).then(|| {
            xs.iter()
                .zip(&ys)
                .map(|(x, y)| (x - mx) * (y - my))
                .sum::<f64>()
                / sxx
        })
    } else {
        None
    };
    Some((last.0, last.1, rate))
}

/// The weather item of the estimate's basis.
pub(crate) fn weather_basis(
    snap: &crate::apogee_planner::weather::Snapshot,
    choice: &str,
    now: i64,
) -> Value {
    // Manual weather has no fetch: its times are just "now".
    let fetched = (snap.provider != "manual").then_some(snap.fetched_ms);
    json!({
        "kind": "weather", "provider": snap.provider, "choice": choice,
        "fetched_ms": fetched, "valid_time_ms": fetched.map(|_| snap.valid_time_ms),
        "age_s": fetched.map(|t| (now - t).max(0) / 1000),
    })
}
