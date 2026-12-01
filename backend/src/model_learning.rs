//! Continuous learning for the flight planner (docs/model-learning.md).
//!
//! The station keeps learning from what it measures: accepted test fires refit
//! the motor's dependence on the burn's conditions (N2O temperature, tank
//! pressure, ambient temperature and pressure, fill mass), and accepted flown
//! flights refine the drag against Mach, the descent rates, the deployment
//! timing and the landing dispersion. Every refit is a **versioned candidate**
//! with its provenance (which fires and flights), the data it rejected and
//! why, its fit quality and how it changes the predictions; nothing reaches a
//! plan until an operator accepts it, and any earlier version can be made
//! active again. With no accepted version the planner flies its base models,
//! exactly as before.
//!
//! Guards against one bad dataset: a dataset must be reviewed (accepted) to
//! enter; values outside a plausible range are rejected; with three or more
//! datasets a value far from the others is rejected as an outlier; every
//! estimate is shrunk toward the base model (a prior worth several datasets);
//! the motor correction holds any condition the fires do not span; every
//! learned number is clamped; and a candidate that moves the reference
//! predictions by more than 10 % needs an explicit confirmation to accept.
use crate::apogee_planner::{self as planner, flight, solver, weather};
use crate::state::AppState;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

mod flight_fit;
mod motor_fit;
mod phase_fit;
pub(crate) mod recorder;
mod routes;
mod stats;
#[cfg(test)]
mod tests;

pub(crate) use flight_fit::FlightRecord;
#[cfg(test)]
pub(crate) use flight_fit::record_from_igt;
pub(crate) use motor_fit::{Conditions, MotorCorrection};
pub(crate) use phase_fit::{PhaseCorrection, model_phases as burn_phases};
pub(crate) use routes::routes;

pub(crate) const DIR: &str = "model_learning";
const STORE_FILE: &str = "models.json";
const FLIGHTS_DIR: &str = "flights";
const MAX_VERSIONS: usize = 50;
/// A candidate that moves a reference prediction by more than this needs an
/// explicit confirmation to accept.
pub(crate) const LARGE_CHANGE: f64 = 0.10;
static LOCK: Mutex<()> = Mutex::new(());

/// Learned recovery values (None: the vehicle's own).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LearnedRecovery {
    pub drogue_descent_mps: Option<f64>,
    pub main_descent_mps: Option<f64>,
    pub drogue_delay_after_apogee_s: Option<f64>,
    pub main_deploy_alt_agl_m: Option<f64>,
}

/// What a model version changes in the planner's models.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LearnedParams {
    /// Impulse multiplier against the burn's conditions.
    pub motor: Option<MotorCorrection>,
    /// Drag multiplier against Mach ([Mach, multiplier], ascending).
    pub cd_mach: Vec<[f64; 2]>,
    pub recovery: LearnedRecovery,
    /// Multiplies the landing dispersion's wind uncertainty (1: as modelled).
    pub dispersion_scale: Option<f64>,
    /// Liquid and vapour burn time multipliers against the burn's conditions.
    pub phases: Option<PhaseCorrection>,
}

impl LearnedParams {
    /// The vehicle with the learned drag and recovery. A learned drag table
    /// replaces the single flight-calibration drag scale (it was learned from
    /// the same flights).
    pub(crate) fn apply_cfg(&self, cfg: &mut flight::Config) {
        if !self.cd_mach.is_empty() {
            cfg.aero.cd_mach = self.cd_mach.clone();
            cfg.aero.cd_scale = 1.0;
        }
        let r = &self.recovery;
        let rc = &mut cfg.recovery;
        if let Some(v) = r.drogue_descent_mps {
            rc.drogue_descent_mps = v;
        }
        if let Some(v) = r.main_descent_mps {
            rc.main_descent_mps = v;
        }
        if let Some(v) = r.drogue_delay_after_apogee_s {
            rc.drogue_delay_after_apogee_s = v;
        }
        if let Some(v) = r.main_deploy_alt_agl_m {
            rc.main_deploy_alt_agl_m = v;
        }
    }
    /// The planner's inputs with this version applied.
    pub(crate) fn apply_input(&self, input: &mut solver::Input) {
        self.apply_cfg(&mut input.cfg);
        input.motor_correction = self.motor.clone();
        input.phase_correction = self.phases.clone();
        input.dispersion_scale = self.dispersion_scale.unwrap_or(1.0);
    }
    /// The components it learned, in words.
    pub(crate) fn components(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(m) = &self.motor {
            let fitted: Vec<&str> = motor_fit::FEATURES
                .iter()
                .zip(&m.fitted)
                .filter(|(_, f)| **f)
                .map(|(f, _)| f.1)
                .collect();
            out.push(format!(
                "motor impulse correction from {} fire(s){}",
                m.fires,
                if fitted.is_empty() {
                    String::new()
                } else {
                    format!(" (conditions: {})", fitted.join(", "))
                }
            ));
        }
        if let Some(p) = &self.phases {
            out.push(format!("burn phase durations from {} fire(s)", p.fires()));
        }
        if !self.cd_mach.is_empty() {
            out.push(format!("drag against Mach ({} points)", self.cd_mach.len()));
        }
        let r = &self.recovery;
        for (v, name) in [
            (r.drogue_descent_mps, "drogue rate"),
            (r.main_descent_mps, "main rate"),
            (r.drogue_delay_after_apogee_s, "drogue delay"),
            (r.main_deploy_alt_agl_m, "main altitude"),
        ] {
            if v.is_some() {
                out.push(name.into());
            }
        }
        if let Some(k) = self.dispersion_scale {
            out.push(format!("landing dispersion x{k:.2}"));
        }
        out
    }
}

/// Data that did not enter a version, and why.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RejectedData {
    pub id: String,
    pub component: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Provenance {
    pub fires: Vec<String>,
    pub flights: Vec<String>,
    pub rejected: Vec<RejectedData>,
    /// The base models it corrects: the motor model and the vehicle.
    pub motor_model: String,
    pub vehicle_source: String,
}

/// One learned model version. `status`: `candidate` (awaiting review),
/// `active` (the planner flies it), `superseded` (was active), `rejected`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelVersion {
    pub version: u32,
    pub status: String,
    pub created_ms: i64,
    pub created_by: Option<String>,
    pub reviewed_by: Option<String>,
    pub reviewed_ms: Option<i64>,
    pub notes: String,
    pub params: LearnedParams,
    pub provenance: Provenance,
    /// Fit quality per component (see docs/model-learning.md).
    pub quality: Value,
    /// Guards that held or limited something, in words.
    pub guards: Vec<String>,
    /// Reference predictions with the active version and with this one.
    pub changes: Value,
    pub large_change: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    pub versions: Vec<ModelVersion>,
}

impl Store {
    pub(crate) fn active(&self) -> Option<&ModelVersion> {
        self.versions.iter().find(|v| v.status == "active")
    }
    pub(crate) fn candidate(&self) -> Option<&ModelVersion> {
        self.versions.iter().rev().find(|v| v.status == "candidate")
    }
}

pub(crate) fn data_dir(state: &AppState) -> PathBuf {
    crate::fire_archive::data_dir(state)
}

fn dir_in(data: &Path) -> PathBuf {
    data.join(DIR)
}

pub(crate) fn load_store(data: &Path) -> Store {
    std::fs::read(dir_in(data).join(STORE_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("partial");
    std::fs::write(&tmp, bytes)?;
    std::fs::File::open(&tmp)?.sync_all()?;
    std::fs::rename(tmp, path)
}

fn save_store(data: &Path, store: &Store) -> std::io::Result<()> {
    write_atomic(
        &dir_in(data).join(STORE_FILE),
        &serde_json::to_vec_pretty(store).unwrap_or_default(),
    )
}

/// The active version (number, parameters), if an operator accepted one.
pub(crate) fn active(state: &AppState) -> Option<(u32, LearnedParams)> {
    active_in(&data_dir(state))
}

pub(crate) fn active_in(data: &Path) -> Option<(u32, LearnedParams)> {
    load_store(data)
        .active()
        .map(|v| (v.version, v.params.clone()))
}

/// A burn's conditions for the motor correction, from a plan's inputs.
pub(crate) fn plan_conditions(
    fill_kg: f64,
    tank_c: f64,
    psi: f64,
    snap: &weather::Snapshot,
) -> Conditions {
    let pv = planner::n2o::vapour_pressure_psig(tank_c);
    let ambient_pa = snap
        .surface_pressure_pa
        .unwrap_or_else(|| flight::atmosphere(snap.site.alt_msl_m, 0.0, 101_325.0).1);
    Conditions {
        n2o_temp_c: Some(tank_c),
        tank_psi: Some(psi.max(pv)),
        ambient_c: Some(snap.surface_temp_c),
        ambient_kpa: Some(ambient_pa / 1000.0),
        fill_kg: Some(fill_kg),
    }
}

// ------------------------------------------------------------ flights

fn flights_dir(data: &Path) -> PathBuf {
    dir_in(data).join(FLIGHTS_DIR)
}

pub(crate) fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn load_flights(data: &Path) -> Vec<FlightRecord> {
    let mut out: Vec<FlightRecord> = std::fs::read_dir(flights_dir(data))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
        .collect();
    out.sort_by(|a, b| a.created_ms.cmp(&b.created_ms).then(a.id.cmp(&b.id)));
    out
}

pub(crate) fn load_flight(data: &Path, id: &str) -> Option<FlightRecord> {
    if !safe_id(id) {
        return None;
    }
    serde_json::from_slice(&std::fs::read(flights_dir(data).join(format!("{id}.json"))).ok()?).ok()
}

pub(crate) fn save_flight(data: &Path, rec: &FlightRecord) -> std::io::Result<()> {
    if !safe_id(&rec.id) {
        return Err(std::io::Error::other("invalid flight id"));
    }
    let _guard = LOCK.lock().unwrap();
    write_atomic(
        &flights_dir(data).join(format!("{}.json", rec.id)),
        &serde_json::to_vec_pretty(rec).unwrap_or_default(),
    )
}

/// A flight's summary for lists (no samples).
pub(crate) fn flight_summary(r: &FlightRecord) -> Value {
    json!({
        "id": r.id, "label": r.label, "source": r.source, "created_ms": r.created_ms,
        "simulated": r.simulated, "samples": r.samples.len(), "events": r.events,
        "landing_en_m": r.landing_en_m, "predicted": r.predicted, "review": r.review,
        "in_fit": r.usable(),
    })
}

// ------------------------------------------------------------ candidate

/// A fire's conditions as the motor sees them: the N2O temperature (the
/// record's, else the saturation temperature of a self-pressurised tank's
/// pressure, else ambient) and the tank pressure.
fn fire_conditions(
    f: &crate::fire_archive::FitInput,
    base: &solver::Input,
) -> (Conditions, f64, f64) {
    let tank_c = f
        .tank_temp_c
        .or_else(|| {
            // Self-pressurised: the tank pressure is the vapour pressure.
            f.tank_psi_at_ignition
                .filter(|_| f.supercharge_psi.is_none())
                .map(|p| planner::n2o::saturation_temperature_c((p + 14.696) * 6894.757))
        })
        .or(f.ambient_c)
        .unwrap_or(base.tank_c);
    let psi = f
        .supercharge_psi
        .or(f.tank_psi_at_ignition)
        .unwrap_or_else(|| planner::n2o::vapour_pressure_psig(tank_c));
    (
        Conditions {
            n2o_temp_c: Some(tank_c),
            tank_psi: Some(psi),
            ambient_c: f.ambient_c,
            ambient_kpa: f.ambient_pa.map(|p| p / 1000.0),
            fill_kg: Some(f.fill_kg),
        },
        tank_c,
        psi,
    )
}

/// The fires' observations against the base motor model.
fn fire_observations(
    inputs: &[crate::fire_archive::FitInput],
    base: &solver::Input,
) -> Vec<motor_fit::FireObs> {
    inputs
        .iter()
        .map(|f| {
            let (cond, tank_c, psi) = fire_conditions(f, base);
            let fm = match &base.physics {
                Some(pm) => planner::motor::physics_motor_for_fill(
                    &base.cfg,
                    pm,
                    f.fill_kg,
                    tank_c,
                    psi,
                    base.tank_volume_l,
                    1.0,
                ),
                None => planner::motor::motor_for_fill(
                    &base.cfg,
                    &base.fit,
                    f.fill_kg,
                    tank_c,
                    psi,
                    base.tank_volume_l,
                    1.0,
                ),
            };
            motor_fit::FireObs {
                id: f.id.clone(),
                label: f.label.clone(),
                cond,
                measured_ns: f.impulse_ns,
                sigma_ns: f.impulse_sigma_ns,
                model_ns: fm.impulse_ns,
            }
        })
        .collect()
}

/// The fires' detected phases against the physics motor's, and the fires
/// that could not enter (no phases, no physics motor).
fn phase_observations(
    inputs: &[crate::fire_archive::FitInput],
    base: &solver::Input,
) -> (Vec<phase_fit::PhaseObs>, Vec<RejectedData>) {
    let mut obs = Vec::new();
    let mut rejected = Vec::new();
    for f in inputs {
        let reject = |reason: &str| RejectedData {
            id: f.id.clone(),
            component: "phases".into(),
            reason: reason.into(),
        };
        let Some(p) = f.phases.as_ref().filter(|p| p.liquid_burn_s.is_some()) else {
            rejected.push(reject("no liquid→vapour transition detected"));
            continue;
        };
        let (cond, tank_c, psi) = fire_conditions(f, base);
        let Some((ml, mv)) = base.model_phases(f.fill_kg, tank_c, psi) else {
            rejected.push(reject("no physics motor to predict its phases"));
            continue;
        };
        obs.push(phase_fit::PhaseObs {
            id: f.id.clone(),
            label: f.label.clone(),
            cond,
            liquid_s: p.liquid_burn_s.filter(|v| *v > 0.0),
            vapor_s: p.vapor_burn_s.filter(|v| *v > 0.0),
            sigma_s: p.transition_sigma_s.unwrap_or(0.1),
            model_liquid_s: ml,
            model_vapor_s: mv,
        });
    }
    (obs, rejected)
}

/// Learns the phase-duration correction: the parameters, the quality, the
/// rejected fires and the guards.
pub(crate) fn learn_phases(
    obs: &[phase_fit::PhaseObs],
) -> (
    Option<PhaseCorrection>,
    Value,
    Vec<RejectedData>,
    Vec<String>,
) {
    let report = phase_fit::fit(obs);
    let mut rejected = Vec::new();
    let mut guards = Vec::new();
    let mut quality = serde_json::Map::new();
    for (name, label, r) in [
        ("liquid", "liquid burn", &report.liquid),
        ("vapor", "vapour burn", &report.vapor),
    ] {
        for (id, reason) in &r.rejected {
            rejected.push(RejectedData {
                id: id.clone(),
                component: format!("phases.{name}"),
                reason: reason.clone(),
            });
        }
        guards.extend(r.held.iter().map(|h| format!("{label}: {h}")));
        let per_fire: Vec<Value> = r
            .used
            .iter()
            .map(|q| {
                let o = obs.iter().find(|o| o.id == q.id);
                let (measured, model) = o.map_or((None, None), |o| {
                    if name == "liquid" {
                        (o.liquid_s, Some(o.model_liquid_s))
                    } else {
                        (o.vapor_s, Some(o.model_vapor_s))
                    }
                });
                json!({"id": q.id, "label": q.label, "measured_s": measured.map(|v| flight_fit::round(v, 3)),
                       "model_s": model.map(|v| flight_fit::round(v, 3)),
                       "before_pct": flight_fit::round(q.before_pct, 2), "after_pct": flight_fit::round(q.after_pct, 2),
                       "z": flight_fit::round(q.z, 3)})
            })
            .collect();
        quality.insert(name.into(), json!({
            "fires": r.used.len(),
            "rms_before_pct": flight_fit::round(r.rms_before_pct, 2),
            "rms_after_pct": flight_fit::round(r.rms_after_pct, 2),
            "intercept_pct": flight_fit::round((r.correction.coef[0].exp() - 1.0) * 100.0, 2),
            "coefficients": motor_fit::FEATURES.iter().enumerate().map(|(j, f)| json!({
                "condition": f.0, "label": f.1,
                "effect_pct": flight_fit::round((r.correction.coef[j + 1].exp() - 1.0) * 100.0, 2),
                "sigma_pct": flight_fit::round(r.correction.sigma[j + 1] * 100.0, 2),
                "fitted": r.correction.fitted[j],
            })).collect::<Vec<_>>(),
            "per_fire": per_fire,
            "held": r.held,
        }));
    }
    (
        report.correction(),
        Value::Object(quality),
        rejected,
        guards,
    )
}

/// Learns a parameter set from fires and flights against the base models.
/// Pure: the candidate route and the tests call it.
pub(crate) fn learn(
    fires: &[motor_fit::FireObs],
    flights: &[FlightRecord],
    base_cfg: &flight::Config,
) -> (LearnedParams, Value, Vec<RejectedData>, Vec<String>) {
    let mut rejected = Vec::new();
    let mut guards = Vec::new();
    let mut params = LearnedParams::default();
    let motor = motor_fit::fit(fires);
    for (id, reason) in &motor.rejected {
        rejected.push(RejectedData {
            id: id.clone(),
            component: "motor".into(),
            reason: reason.clone(),
        });
    }
    guards.extend(motor.held.iter().cloned());
    if motor.correction.fires > 0 {
        params.motor = Some(motor.correction.clone());
    }
    let ff = flight_fit::aggregate(flights, base_cfg);
    for (id, component, reason) in &ff.rejected {
        rejected.push(RejectedData {
            id: id.clone(),
            component: component.clone(),
            reason: reason.clone(),
        });
    }
    let r = &mut params.recovery;
    let take =
        |s: &Option<stats::Shrunk>| s.as_ref().filter(|s| !s.used.is_empty()).map(|s| s.mean);
    r.drogue_descent_mps = take(&ff.drogue_rate);
    r.main_descent_mps = take(&ff.main_rate);
    r.drogue_delay_after_apogee_s = take(&ff.drogue_delay);
    r.main_deploy_alt_agl_m = take(&ff.main_alt);
    params.cd_mach = ff
        .cd_bins
        .iter()
        .filter(|(_, s)| !s.used.is_empty())
        .map(|(m, s)| [*m, flight_fit::round(s.mean, 4)])
        .collect();
    params.dispersion_scale = ff.dispersion_scale;
    for (name, s) in [
        ("drogue rate", &ff.drogue_rate),
        ("main rate", &ff.main_rate),
        ("drogue delay", &ff.drogue_delay),
        ("main altitude", &ff.main_alt),
    ] {
        if let Some(s) = s
            && s.clamped
        {
            guards.push(format!("{name}: clamped to its plausible range"));
        }
    }
    let shrunk = |s: &Option<stats::Shrunk>| {
        s.as_ref().map(|s| {
            json!({"prior": flight_fit::round(s.prior, 3), "prior_sigma": flight_fit::round(s.prior_sigma, 3),
                   "value": flight_fit::round(s.mean, 3), "sigma": flight_fit::round(s.sigma, 3),
                   "flights": s.used.len(), "rejected": s.rejected.len(), "clamped": s.clamped})
        })
    };
    let quality = json!({
        "motor": {
            "fires": motor.used.len(),
            "rms_before_pct": flight_fit::round(motor.rms_before_pct, 2),
            "rms_after_pct": flight_fit::round(motor.rms_after_pct, 2),
            "chi2_reduced": motor.chi2_reduced.map(|c| flight_fit::round(c, 3)),
            "coefficients": motor_fit::FEATURES.iter().enumerate().map(|(j, f)| json!({
                "condition": f.0, "label": f.1, "per": format!("{} {}", f.3, ["°C", "psi", "°C", "kPa", "kg"][j]),
                "effect_pct": flight_fit::round((motor.correction.coef[j + 1].exp() - 1.0) * 100.0, 2),
                "sigma_pct": flight_fit::round(motor.correction.sigma[j + 1] * 100.0, 2),
                "fitted": motor.correction.fitted[j],
            })).collect::<Vec<_>>(),
            "intercept_pct": flight_fit::round((motor.correction.coef[0].exp() - 1.0) * 100.0, 2),
            "per_fire": motor.used,
            "held": motor.held,
        },
        "recovery": {
            "drogue_descent_mps": shrunk(&ff.drogue_rate),
            "main_descent_mps": shrunk(&ff.main_rate),
            "drogue_delay_after_apogee_s": shrunk(&ff.drogue_delay),
            "main_deploy_alt_agl_m": shrunk(&ff.main_alt),
        },
        "drag": ff.cd_bins.iter().map(|(m, s)| json!({"mach": m, "estimate": shrunk(&Some(s.clone()))})).collect::<Vec<_>>(),
        "dispersion": {"scale": ff.dispersion_scale.map(|k| flight_fit::round(k, 3)), "flights": ff.dispersion_flights,
                       "landing_bias_en_m": ff.landing_bias_en_m.map(|b| [flight_fit::round(b[0], 1), flight_fit::round(b[1], 1)])},
        "flights": ff.observations.iter().map(flight_fit::obs_json).collect::<Vec<_>>(),
    });
    (params, quality, rejected, guards)
}

/// Reference predictions for a parameter set: a fixed fill flown on the
/// planner's weather, 15 °C colder and 15 °C warmer (apogee, impulse,
/// landing drift).
fn reference_predictions(base: &solver::Input, params: Option<&LearnedParams>) -> Vec<Value> {
    let fill = 6.0_f64.clamp(base.min_fill_kg, 10.0);
    let psi = base.nominal_supercharge_psi.min(base.max_supercharge_psi);
    [("planned weather", 0.0), ("15 °C colder", -15.0), ("15 °C warmer", 15.0)]
        .iter()
        .map(|(label, dt)| {
            let mut input = base.clone();
            input.dt = 0.002;
            input.tank_c += dt;
            input.weather.surface_temp_c += dt;
            for l in &mut input.weather.levels {
                if let Some(t) = l.temp_c.as_mut() {
                    *t += dt;
                }
            }
            if let Some(p) = params {
                p.apply_input(&mut input);
            }
            let (r, impulse) = solver::predict_fill(&input, fill, psi);
            let (liquid, vapor) = input
                .predicted_phases(fill, input.tank_c, psi)
                .map_or((None, None), |(l, v)| (Some(flight_fit::round(l, 3)), Some(flight_fit::round(v, 3))));
            json!({"case": label, "fill_kg": fill, "supercharge_psi": psi,
                   "apogee_m": flight_fit::round(r.apogee_m, 1), "impulse_ns": flight_fit::round(impulse, 1),
                   "drift_m": flight_fit::round(r.drift_m, 1),
                   "liquid_burn_s": liquid, "vapor_burn_s": vapor})
        })
        .collect()
}

/// Active against candidate, case by case, and whether any moves more than [`LARGE_CHANGE`].
fn changes(
    base: &solver::Input,
    active: Option<&LearnedParams>,
    cand: &LearnedParams,
) -> (Value, bool) {
    let before = reference_predictions(base, active);
    let after = reference_predictions(base, Some(cand));
    let mut large = false;
    let rows: Vec<Value> = before
        .iter()
        .zip(&after)
        .map(|(b, a)| {
            let rel = |k: &str| {
                let (x, y) = (b[k].as_f64().unwrap_or(0.0), a[k].as_f64().unwrap_or(0.0));
                if x.abs() > 1.0 { (y - x) / x } else { 0.0 }
            };
            let (da, di) = (rel("apogee_m"), rel("impulse_ns"));
            large |= da.abs() > LARGE_CHANGE || di.abs() > LARGE_CHANGE;
            json!({"case": b["case"], "before": b, "after": a,
                   "apogee_change_pct": flight_fit::round(da * 100.0, 2), "impulse_change_pct": flight_fit::round(di * 100.0, 2),
                   "drift_change_m": flight_fit::round(a["drift_m"].as_f64().unwrap_or(0.0) - b["drift_m"].as_f64().unwrap_or(0.0), 1)})
        })
        .collect();
    (
        json!({"against": if active.is_some() { "active version" } else { "base models" }, "cases": rows}),
        large,
    )
}

/// Computes a new candidate from the accepted fires and flights and stores it
/// (an older candidate is set aside as `rejected`, "replaced").
pub(crate) fn build_candidate(
    state: &AppState,
    by: Option<String>,
) -> Result<ModelVersion, (StatusCode, String)> {
    let data = data_dir(state);
    let prepared = planner::prepare_base(state)?;
    let base = &prepared.input;
    let inputs = crate::fire_archive::fit_inputs(state);
    let fires = fire_observations(&inputs, base);
    let flights: Vec<FlightRecord> = load_flights(&data)
        .into_iter()
        .filter(FlightRecord::usable)
        .collect();
    if fires.is_empty() && flights.is_empty() {
        return Err((
            StatusCode::CONFLICT,
            "Nothing to learn from: no accepted fire or flight.".into(),
        ));
    }
    let base_cfg = planner::flight_config_base(state);
    let (mut params, mut quality, mut rejected, mut guards) = learn(&fires, &flights, &base_cfg);
    let (phase_obs, phase_rejected) = phase_observations(&inputs, base);
    let (phases, phase_quality, more_rejected, phase_guards) = learn_phases(&phase_obs);
    params.phases = phases;
    quality["phases"] = phase_quality;
    rejected.extend(phase_rejected);
    rejected.extend(more_rejected);
    guards.extend(phase_guards);
    let _guard = LOCK.lock().unwrap();
    let mut store = load_store(&data);
    let active = store.active().map(|v| v.params.clone());
    let (changes, large) = changes(base, active.as_ref(), &params);
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    for v in store
        .versions
        .iter_mut()
        .filter(|v| v.status == "candidate")
    {
        v.status = "rejected".into();
        v.notes = format!("{} (replaced by a newer candidate)", v.notes)
            .trim()
            .to_string();
    }
    let version = store.versions.iter().map(|v| v.version).max().unwrap_or(0) + 1;
    let cand = ModelVersion {
        version,
        status: "candidate".into(),
        created_ms: now,
        created_by: by,
        params,
        provenance: Provenance {
            fires: fires.iter().map(|f| f.id.clone()).collect(),
            flights: flights.iter().map(|f| f.id.clone()).collect(),
            rejected,
            motor_model: prepared.settings_motor_model(),
            vehicle_source: prepared.vehicle_source.clone(),
        },
        quality,
        guards,
        changes,
        large_change: large,
        ..Default::default()
    };
    store.versions.push(cand.clone());
    trim(&mut store);
    save_store(&data, &store).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("The candidate was not saved: {e}"),
        )
    })?;
    Ok(cand)
}

/// Keeps the newest versions (the active one always).
fn trim(store: &mut Store) {
    while store.versions.len() > MAX_VERSIONS {
        match store.versions.iter().position(|v| v.status != "active") {
            Some(i) => {
                store.versions.remove(i);
            }
            None => break,
        }
    }
}

/// Accepts a version: it becomes the active one (a candidate, or an earlier
/// version to roll back to). A large change needs `confirm_large_change`.
pub(crate) fn accept(
    data: &Path,
    version: u32,
    by: Option<String>,
    notes: &str,
    confirm_large_change: bool,
    now: i64,
) -> Result<ModelVersion, (StatusCode, String)> {
    let _guard = LOCK.lock().unwrap();
    let mut store = load_store(data);
    let i = store
        .versions
        .iter()
        .position(|v| v.version == version)
        .ok_or((
            StatusCode::NOT_FOUND,
            format!("No model version {version}."),
        ))?;
    let v = &store.versions[i];
    if v.status == "active" {
        return Err((
            StatusCode::CONFLICT,
            format!("Version {version} is already active."),
        ));
    }
    if v.status == "rejected" && v.reviewed_by.is_none() && v.notes.contains("replaced") {
        return Err((
            StatusCode::CONFLICT,
            format!("Version {version} was replaced by a newer candidate; compute a new one."),
        ));
    }
    if v.large_change && !confirm_large_change {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "Version {version} moves a reference prediction by more than {:.0} %: review its changes and accept with confirm_large_change.",
                LARGE_CHANGE * 100.0
            ),
        ));
    }
    for o in store.versions.iter_mut().filter(|o| o.status == "active") {
        o.status = "superseded".into();
    }
    let v = &mut store.versions[i];
    v.status = "active".into();
    v.reviewed_by = by;
    v.reviewed_ms = Some(now);
    if !notes.is_empty() {
        v.notes = notes.to_string();
    }
    let out = v.clone();
    save_store(data, &store)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}")))?;
    Ok(out)
}

/// Rejects a candidate.
pub(crate) fn reject(
    data: &Path,
    version: u32,
    by: Option<String>,
    notes: &str,
    now: i64,
) -> Result<ModelVersion, (StatusCode, String)> {
    let _guard = LOCK.lock().unwrap();
    let mut store = load_store(data);
    let v = store
        .versions
        .iter_mut()
        .find(|v| v.version == version)
        .ok_or((
            StatusCode::NOT_FOUND,
            format!("No model version {version}."),
        ))?;
    if v.status != "candidate" {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "Version {version} is {}: only a candidate can be rejected (make another version active to replace an active one).",
                v.status
            ),
        ));
    }
    v.status = "rejected".into();
    v.reviewed_by = by;
    v.reviewed_ms = Some(now);
    v.notes = notes.to_string();
    let out = v.clone();
    save_store(data, &store)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}")))?;
    Ok(out)
}

/// Back to the base models: no version active.
pub(crate) fn deactivate(data: &Path) -> Result<Option<u32>, (StatusCode, String)> {
    let _guard = LOCK.lock().unwrap();
    let mut store = load_store(data);
    let mut was = None;
    for v in store.versions.iter_mut().filter(|v| v.status == "active") {
        v.status = "superseded".into();
        was = Some(v.version);
    }
    save_store(data, &store)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Not saved: {e}")))?;
    Ok(was)
}

/// A version's summary for lists.
pub(crate) fn version_summary(v: &ModelVersion) -> Value {
    json!({
        "version": v.version, "status": v.status, "created_ms": v.created_ms, "created_by": v.created_by,
        "reviewed_by": v.reviewed_by, "reviewed_ms": v.reviewed_ms, "notes": v.notes,
        "components": v.params.components(), "fires": v.provenance.fires.len(), "flights": v.provenance.flights.len(),
        "rejected": v.provenance.rejected.len(), "large_change": v.large_change,
    })
}

/// The planner's view of the learning: what is active, for the plan.
pub(crate) fn plan_note(version: u32, p: &LearnedParams) -> Value {
    json!({"version": version, "components": p.components()})
}
