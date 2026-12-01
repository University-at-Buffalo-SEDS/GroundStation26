//! The motor's condition dependence: the residual of the measured impulse
//! against the station's motor model, regressed on the burn's conditions
//! (docs/model-learning.md, "Motor").
//!
//! `ln(I_measured / I_model) = b0 + Σ b_j x_j`, with `x_j` the standardised
//! conditions (N2O temperature, tank pressure, ambient temperature and
//! pressure, fill mass). Weighted by each fire's impulse σ plus a model floor,
//! ridge priors on every coefficient, Huber reweighting, and three guards:
//! a fire more than ±47 % (ln 1.6) off the model is rejected as a data problem;
//! with four or more fires the worst residual beyond 3.5 σ is rejected and the
//! fit repeated; a condition the fires do not span (fewer than 3 fires with it,
//! or a spread under half its scale) is held at the prior instead of fitted.
use super::stats;
use serde::{Deserialize, Serialize};

/// (key, label, centre, scale): the standardised condition is (x − centre) / scale.
pub(crate) const FEATURES: [(&str, &str, f64, f64); 5] = [
    ("n2o_temp_c", "N2O temperature", 15.0, 10.0),
    ("tank_psi", "tank pressure", 600.0, 150.0),
    ("ambient_c", "ambient temperature", 15.0, 10.0),
    ("ambient_kpa", "ambient pressure", 90.0, 5.0),
    ("fill_kg", "fill mass", 6.0, 2.0),
];
/// Prior σ of the intercept and of each condition coefficient (ln units).
const PRIOR_B0: f64 = 0.10;
const PRIOR_B: f64 = 0.05;
/// The model's own scatter added to each fire's impulse σ (relative).
const MODEL_FLOOR: f64 = 0.02;
/// |ln(measured/model)| above this is a data problem (60 % / −37 %).
pub(crate) const GATE_LN: f64 = 0.47;
/// Coefficient bounds after the fit (ln units per standardised unit) and the
/// largest correction the factor ever applies.
const MAX_B0: f64 = 0.25;
const MAX_B: f64 = 0.15;
pub(crate) const MAX_ABS_LN: f64 = 0.25;
const HUBER_K: f64 = 2.0;

/// The fit's priors, gate and bounds, and how its rejections read: the
/// impulse's ([`IMPULSE`]) or a burn phase duration's (`phase_fit.rs`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FitConfig {
    pub prior_b0: f64,
    pub prior_b: f64,
    pub model_floor: f64,
    pub gate_ln: f64,
    pub max_b0: f64,
    pub max_b: f64,
    /// What is measured ("impulse", "liquid burn time") and what a gated
    /// fire most likely is.
    pub what: &'static str,
    pub gate_reason: &'static str,
}

pub(crate) const IMPULSE: FitConfig = FitConfig {
    prior_b0: PRIOR_B0,
    prior_b: PRIOR_B,
    model_floor: MODEL_FLOOR,
    gate_ln: GATE_LN,
    max_b0: MAX_B0,
    max_b: MAX_B,
    what: "impulse",
    gate_reason: "a data problem (load-cell calibration, a partial burn), not a condition effect",
};

/// A burn's conditions; a missing one counts as the centre (no effect).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Conditions {
    pub n2o_temp_c: Option<f64>,
    pub tank_psi: Option<f64>,
    pub ambient_c: Option<f64>,
    pub ambient_kpa: Option<f64>,
    pub fill_kg: Option<f64>,
}

impl Conditions {
    pub(crate) fn raw(&self) -> [Option<f64>; 5] {
        [
            self.n2o_temp_c,
            self.tank_psi,
            self.ambient_c,
            self.ambient_kpa,
            self.fill_kg,
        ]
    }
    /// The standardised conditions (0 where missing).
    pub(crate) fn x(&self) -> [f64; 5] {
        let raw = self.raw();
        std::array::from_fn(|j| {
            raw[j]
                .filter(|v| v.is_finite())
                .map_or(0.0, |v| (v - FEATURES[j].2) / FEATURES[j].3)
        })
    }
}

/// One accepted fire against the model.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct FireObs {
    pub id: String,
    pub label: String,
    pub cond: Conditions,
    pub measured_ns: f64,
    pub sigma_ns: f64,
    pub model_ns: f64,
}

/// The learned impulse correction.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MotorCorrection {
    /// b0 then one coefficient per [`FEATURES`] entry (ln units).
    pub coef: Vec<f64>,
    pub sigma: Vec<f64>,
    /// Whether each condition was fitted (false: held at the prior, 0).
    pub fitted: Vec<bool>,
    pub fires: usize,
}

impl MotorCorrection {
    /// b0 + Σ b_j x_j, unclamped.
    pub(crate) fn ln_raw(&self, c: &Conditions) -> f64 {
        let x = c.x();
        let mut v = self.coef.first().copied().unwrap_or(0.0);
        for j in 0..5 {
            v += self.coef.get(j + 1).copied().unwrap_or(0.0) * x[j];
        }
        v
    }
    fn ln(&self, c: &Conditions) -> f64 {
        self.ln_raw(c).clamp(-MAX_ABS_LN, MAX_ABS_LN)
    }
    /// The impulse multiplier for a burn's conditions.
    pub fn factor(&self, c: &Conditions) -> f64 {
        self.ln(c).exp()
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub(crate) struct FireQuality {
    pub id: String,
    pub label: String,
    /// (measured − model) / model, before and after the correction, %.
    pub before_pct: f64,
    pub after_pct: f64,
    pub z: f64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub(crate) struct MotorFitReport {
    pub correction: MotorCorrection,
    pub used: Vec<FireQuality>,
    /// (fire id, reason).
    pub rejected: Vec<(String, String)>,
    /// Conditions held at the prior, with the reason.
    pub held: Vec<String>,
    pub rms_before_pct: f64,
    pub rms_after_pct: f64,
    /// Σ z² / (n − fitted parameters), when there are more fires than parameters.
    pub chi2_reduced: Option<f64>,
}

fn pct(ln: f64) -> f64 {
    (ln.exp() - 1.0) * 100.0
}

fn rms(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    (v.iter().map(|x| x * x).sum::<f64>() / v.len() as f64).sqrt()
}

/// Weighted ridge least squares with Huber reweighting on `cols` (0 = the
/// intercept, j = condition j-1). Returns (coefficients, covariance diagonal).
fn ridge(
    rows: &[([f64; 5], f64, f64)],
    cols: &[usize],
    cfg: &FitConfig,
) -> Option<(Vec<f64>, Vec<f64>, Vec<f64>)> {
    let p = cols.len();
    let feat = |x: &[f64; 5], c: usize| if c == 0 { 1.0 } else { x[c - 1] };
    let mut huber = vec![1.0; rows.len()];
    let mut beta = vec![0.0; p];
    let mut cov = vec![0.0; p];
    for _ in 0..12 {
        let mut a = vec![vec![0.0; p]; p];
        let mut b = vec![0.0; p];
        for (k, c) in cols.iter().enumerate() {
            a[k][k] += 1.0 / if *c == 0 { cfg.prior_b0 } else { cfg.prior_b }.powi(2);
        }
        for (i, (x, r, s)) in rows.iter().enumerate() {
            let w = huber[i] / (s * s);
            for (k, ck) in cols.iter().enumerate() {
                let fk = feat(x, *ck);
                b[k] += w * fk * r;
                for (l, cl) in cols.iter().enumerate() {
                    a[k][l] += w * fk * feat(x, *cl);
                }
            }
        }
        beta = stats::solve(&a, &b)?;
        cov = stats::invert(&a)?
            .iter()
            .enumerate()
            .map(|(k, row)| row[k].max(0.0))
            .collect();
        for (i, (x, r, s)) in rows.iter().enumerate() {
            let e = r - cols
                .iter()
                .enumerate()
                .map(|(k, c)| beta[k] * feat(x, *c))
                .sum::<f64>();
            let u = (e / s).abs();
            huber[i] = if u <= HUBER_K { 1.0 } else { HUBER_K / u };
        }
    }
    let resid = rows
        .iter()
        .map(|(x, r, _)| {
            r - cols
                .iter()
                .enumerate()
                .map(|(k, c)| beta[k] * feat(x, *c))
                .sum::<f64>()
        })
        .collect();
    Some((beta, cov, resid))
}

/// Fits the correction to the fires (see the module docs for the guards).
pub(crate) fn fit(obs: &[FireObs]) -> MotorFitReport {
    fit_with(obs, &IMPULSE)
}

/// [`fit`] with another quantity's priors, gate and bounds: `measured_ns`,
/// `sigma_ns` and `model_ns` then hold that quantity.
pub(crate) fn fit_with(obs: &[FireObs], cfg: &FitConfig) -> MotorFitReport {
    let mut rejected = Vec::new();
    let mut keep: Vec<&FireObs> = Vec::new();
    for o in obs {
        if !(o.measured_ns > 0.0 && o.model_ns > 0.0) {
            rejected.push((
                o.id.clone(),
                format!("no {} or no model prediction for its conditions", cfg.what),
            ));
            continue;
        }
        let r = (o.measured_ns / o.model_ns).ln();
        if r.abs() > cfg.gate_ln {
            rejected.push((
                o.id.clone(),
                format!(
                    "measured {} {:+.0} % from the model: {}",
                    cfg.what,
                    pct(r),
                    cfg.gate_reason
                ),
            ));
        } else {
            keep.push(o);
        }
    }
    loop {
        let rows: Vec<([f64; 5], f64, f64)> = keep
            .iter()
            .map(|o| {
                let s = ((o.sigma_ns / o.measured_ns).powi(2) + cfg.model_floor.powi(2)).sqrt();
                (o.cond.x(), (o.measured_ns / o.model_ns).ln(), s)
            })
            .collect();
        let mut held = Vec::new();
        let mut cols = vec![0usize];
        for (j, (_, label, _, _)) in FEATURES.iter().enumerate() {
            let have: Vec<f64> = keep
                .iter()
                .filter(|o| o.cond.raw()[j].is_some_and(f64::is_finite))
                .map(|o| o.cond.x()[j])
                .collect();
            let spread = have.iter().copied().fold(f64::NEG_INFINITY, f64::max)
                - have.iter().copied().fold(f64::INFINITY, f64::min);
            if have.len() < 3 {
                held.push(format!(
                    "{label}: {} fire(s) record it (3 needed): held at no effect",
                    have.len()
                ));
            } else if spread < 0.5 {
                held.push(format!(
                    "{label}: the fires span {:.1} {} (at least {:.1} needed): held at no effect",
                    spread * FEATURES[j].3,
                    unit(j),
                    0.5 * FEATURES[j].3
                ));
            } else {
                cols.push(j + 1);
            }
        }
        let mut correction = MotorCorrection {
            coef: vec![0.0; 6],
            sigma: (0..6)
                .map(|k| if k == 0 { cfg.prior_b0 } else { cfg.prior_b })
                .collect(),
            fitted: vec![false; 5],
            fires: keep.len(),
        };
        let before: Vec<f64> = rows.iter().map(|r| r.1).collect();
        let mut after = before.clone();
        if !rows.is_empty()
            && let Some((beta, cov, resid)) = ridge(&rows, &cols, cfg)
        {
            for (k, c) in cols.iter().enumerate() {
                let lim = if *c == 0 { cfg.max_b0 } else { cfg.max_b };
                correction.coef[*c] = beta[k].clamp(-lim, lim);
                correction.sigma[*c] = cov[k].sqrt();
                if *c > 0 {
                    correction.fitted[*c - 1] = true;
                }
            }
            after = resid;
            // The worst outlier (four or more fires) is dropped and the fit repeated.
            if keep.len() >= 4 {
                let (worst, z) = after
                    .iter()
                    .zip(&rows)
                    .map(|(e, r)| (e / r.2).abs())
                    .enumerate()
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                    .unwrap_or((0, 0.0));
                if z > stats::OUTLIER_Z {
                    rejected.push((keep[worst].id.clone(), format!(
                        "residual {:+.1} % is {z:.1} σ from the fit of the other fires: an outlier",
                        pct(after[worst])
                    )));
                    keep.remove(worst);
                    continue;
                }
            }
        }
        let used: Vec<FireQuality> = keep
            .iter()
            .enumerate()
            .map(|(i, o)| FireQuality {
                id: o.id.clone(),
                label: o.label.clone(),
                before_pct: pct(before[i]),
                after_pct: pct(after[i]),
                z: after[i] / rows[i].2,
            })
            .collect();
        let dof = keep.len() as i64 - cols.len() as i64;
        let chi2 = (dof > 0).then(|| used.iter().map(|q| q.z * q.z).sum::<f64>() / dof as f64);
        return MotorFitReport {
            correction,
            rms_before_pct: rms(&before.iter().map(|x| pct(*x)).collect::<Vec<_>>()),
            rms_after_pct: rms(&after.iter().map(|x| pct(*x)).collect::<Vec<_>>()),
            used,
            rejected,
            held,
            chi2_reduced: chi2,
        };
    }
}

fn unit(j: usize) -> &'static str {
    ["°C", "psi", "°C", "kPa", "kg"][j]
}
