//! The burn's phase durations against the burn's conditions
//! (docs/model-learning.md, "Burn phases").
//!
//! For each accepted fire with detected phases (`burn_report/phases.rs`) the
//! physics motor predicts the liquid burn (ignition to the liquid running
//! out) and the vapour burn (the liquid running out to burnout) for that
//! fire's fill, N2O temperature and tank pressure. The measured-over-model
//! ratio of each is regressed on the standardised conditions with the
//! impulse correction's machinery (`motor_fit::fit_with`): ridge priors,
//! Huber reweighting, the gate, the outlier rejection and the held
//! conditions. Durations get wider priors and bounds than the impulse: the
//! model's vapour tail is the least certain part of the burn.
use super::motor_fit::{self, Conditions, FireObs, FitConfig, MotorCorrection, MotorFitReport};
use crate::apogee_planner::hybrid;
use serde::{Deserialize, Serialize};

/// ln(measured / model) beyond this is a detection or data problem (×2 / ÷2).
const GATE_LN: f64 = 0.69;
/// The largest correction a duration ever gets (×1.65 / ÷1.65).
pub(crate) const MAX_ABS_LN: f64 = 0.5;
/// A phase's own timing uncertainty besides the transition's (s): burnout
/// and ignition on a 0.05-0.1 s grid.
const TIMING_SIGMA_S: f64 = 0.05;

const LIQUID: FitConfig = FitConfig {
    prior_b0: 0.25,
    prior_b: 0.10,
    model_floor: 0.05,
    gate_ln: GATE_LN,
    max_b0: MAX_ABS_LN,
    max_b: 0.25,
    what: "liquid burn time",
    gate_reason: "a detection or data problem (a missed knee, a partial burn), not a condition effect",
};
const VAPOR: FitConfig = FitConfig {
    what: "vapour burn time",
    ..LIQUID
};

/// The learned phase-duration corrections (multipliers on the physics
/// motor's liquid and vapour burn times against the burn's conditions).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PhaseCorrection {
    pub liquid: Option<MotorCorrection>,
    pub vapor: Option<MotorCorrection>,
}

impl PhaseCorrection {
    fn factor(c: Option<&MotorCorrection>, cond: &Conditions) -> f64 {
        c.map_or(1.0, |c| c.ln_raw(cond).clamp(-MAX_ABS_LN, MAX_ABS_LN).exp())
    }
    /// The liquid and vapour burn time multipliers for a burn's conditions.
    pub fn factors(&self, cond: &Conditions) -> (f64, f64) {
        (
            Self::factor(self.liquid.as_ref(), cond),
            Self::factor(self.vapor.as_ref(), cond),
        )
    }
    pub(crate) fn fires(&self) -> usize {
        self.liquid
            .as_ref()
            .map_or(0, |c| c.fires)
            .max(self.vapor.as_ref().map_or(0, |c| c.fires))
    }
}

/// The model burn's liquid and vapour burn times, s: ignition (thrust 5 %
/// of peak) to the liquid running out, and from there to burnout (5 %).
pub(crate) fn model_phases(burn: &hybrid::Burn) -> Option<(f64, f64)> {
    let s = &burn.samples;
    let peak = s.iter().map(|x| x.thrust).fold(0.0, f64::max);
    let on = s.iter().find(|x| x.thrust >= 0.05 * peak)?.t;
    let off = s.iter().rev().find(|x| x.thrust >= 0.05 * peak)?.t;
    let liquid_end = burn.summary.liquid_end_s;
    (peak > 0.0 && liquid_end > on && off >= liquid_end)
        .then(|| (liquid_end - on, off - liquid_end))
}

/// One accepted fire's measured phases against the model's.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PhaseObs {
    pub id: String,
    pub label: String,
    pub cond: Conditions,
    pub liquid_s: Option<f64>,
    pub vapor_s: Option<f64>,
    /// The transition's uncertainty, s.
    pub sigma_s: f64,
    pub model_liquid_s: f64,
    pub model_vapor_s: f64,
}

pub(crate) struct PhaseFitReport {
    pub liquid: MotorFitReport,
    pub vapor: MotorFitReport,
}

impl PhaseFitReport {
    pub(crate) fn correction(&self) -> Option<PhaseCorrection> {
        let take = |r: &MotorFitReport| (r.correction.fires > 0).then(|| r.correction.clone());
        let c = PhaseCorrection {
            liquid: take(&self.liquid),
            vapor: take(&self.vapor),
        };
        (c.liquid.is_some() || c.vapor.is_some()).then_some(c)
    }
}

/// Fits both durations.
pub(crate) fn fit(obs: &[PhaseObs]) -> PhaseFitReport {
    let sigma = |o: &PhaseObs| (o.sigma_s.powi(2) + TIMING_SIGMA_S.powi(2)).sqrt();
    let as_fire = |o: &PhaseObs, measured: Option<f64>, model: f64| FireObs {
        id: o.id.clone(),
        label: o.label.clone(),
        cond: o.cond.clone(),
        measured_ns: measured.unwrap_or(0.0),
        sigma_ns: sigma(o),
        model_ns: model,
    };
    let liquid: Vec<FireObs> = obs
        .iter()
        .filter(|o| o.liquid_s.is_some())
        .map(|o| as_fire(o, o.liquid_s, o.model_liquid_s))
        .collect();
    let vapor: Vec<FireObs> = obs
        .iter()
        .filter(|o| o.vapor_s.is_some())
        .map(|o| as_fire(o, o.vapor_s, o.model_vapor_s))
        .collect();
    PhaseFitReport {
        liquid: motor_fit::fit_with(&liquid, &LIQUID),
        vapor: motor_fit::fit_with(&vapor, &VAPOR),
    }
}
