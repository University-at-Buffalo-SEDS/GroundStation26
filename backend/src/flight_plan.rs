//! Manual flight and burn simulations, kept as versioned "flight plan"
//! documents (docs/flight-plans.md).
//!
//! A plan flies the apogee planner's own models (crate::apogee_planner: the
//! flight model ported from tools/flight_profile, the hybrid or impulse-scaling
//! motor, the weather snapshot) with the operator's inputs. It records the
//! trajectory, events, thrust and burn curves and landing point, and a small
//! Monte Carlo landing dispersion. Plans are stored on the station, exported
//! as CSV/JSON and played in the replay engine as a predicted recording.
//!
//! Nothing here actuates anything or changes a setting: it is read-only
//! computation, allowed in every station mode.
use crate::apogee_planner::{self as planner, flight, hybrid, motor, solver, weather};
use crate::auth::{AuthPrincipal, Permission};
use crate::state::AppState;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path as UrlPath, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod provider_motor;
mod simulation;
mod storage_routes;
pub(crate) use provider_motor::{BurnSource, FLIGHTFORGE_MODEL, Station};
pub(crate) use simulation::*;
pub(crate) use storage_routes::*;

pub(crate) const FORMAT: &str = "gs26.flight_plan";
pub(crate) const VERSION: u32 = 1;
const DIR: &str = "flight_plans";
pub(crate) const MAX_PLANS: usize = 50;
pub(crate) const MAX_SAMPLES: u32 = 500;
const DEFAULT_SAMPLES: u32 = 50;
/// Points sampled for an ascent / a descent (s).
const ASCENT_EVERY_S: f64 = 0.05;
const DESCENT_EVERY_S: f64 = 0.5;
/// χ² (2 dof) at 95 %: the ellipse scale is √5.991.
const CHI2_95: f64 = 5.991;

// Geometry and random numbers live in the flight predictor crate.
pub(crate) use flight_predictor::geo::{Ellipse, Origin, Rng, distance_bearing, round};

// ------------------------------------------------------------ request

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct WeatherRequest {
    /// `planner` (the planner's current source), `manual` or `cached`.
    pub source: Option<String>,
    pub manual: Option<weather::ManualWeather>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct LaunchRequest {
    pub rail_length_m: Option<f64>,
    pub tilt_deg: Option<f64>,
    pub azimuth_deg: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct DispersionRequest {
    pub samples: Option<u32>,
    pub seed: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct Request {
    /// `flight` (default) or `burn`.
    pub kind: Option<String>,
    pub label: Option<String>,
    pub fill_kg: Option<f64>,
    pub target_apogee_m: Option<f64>,
    pub supercharge_psi: Option<f64>,
    pub tank_temp_c: Option<f64>,
    pub motor_model: Option<String>,
    pub weather: Option<WeatherRequest>,
    pub launch: Option<LaunchRequest>,
    pub site: Option<weather::Site>,
    pub dispersion: Option<DispersionRequest>,
    /// `motor_model: "curve"`: the thrust curve to fly, `t_s,thrust_n` lines
    /// (a header and comments are skipped), flown as given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thrust_curve_csv: Option<String>,
}

/// The motor models a plan (and a Simulator run) can fly, as the station
/// offers them: `id` (the request's `motor_model`), `label`, `description`,
/// `needs_curve` (the request carries `thrust_curve_csv`) and `default`
/// (the apogee planner's setting). A new `flight_predictor::motor::MotorModel`
/// is listed here and built in `simulation::build_motor`; clients list what
/// is served and hard-code none. With FlightForge as the station's motor
/// provider (`offer`), its model (`flightforge`, provider_motor.rs) is
/// listed after them.
pub(crate) fn motor_models(state: &AppState, offer: &crate::motor_provider::Offer) -> Vec<Value> {
    let setting = planner::settings_snapshot(state).motor_model;
    let missing = planner::hybrid::loaded().err();
    let mut models: Vec<Value> = MOTOR_MODELS
        .iter()
        .map(|(id, label, description, needs_curve)| {
            let mut entry = json!({"id": id, "label": label, "description": description, "needs_curve": needs_curve, "default": *id == setting});
            // A run of it is refused with the same reason.
            if let Some(why) = missing.as_ref().filter(|_| *id == "physics") {
                entry["label"] = format!("{label} (unavailable)").into();
                entry["description"] = why.as_str().into();
            }
            entry
        })
        .collect();
    models.extend(provider_motor::model_entry(offer));
    models
}

/// `(id, label, description, needs_curve)`.
pub(crate) const MOTOR_MODELS: &[(&str, &str, &str, bool)] = &[
    (
        "physics",
        "Predicted curve: physics model",
        "The hybrid motor model calibrated to the static fires (tank, chamber and grain simulated for this fill, with the learned correction): thrust, tank pressure and N2O mass over the burn.",
        false,
    ),
    (
        "scaling",
        "Measured curve, impulse-scaled",
        "The 2026-11-16 static fire's measured thrust curve scaled to the impulse fitted for this fill and tank pressure. Thrust only.",
        false,
    ),
    (
        "curve",
        "Thrust curve (CSV)",
        "A thrust curve you supply (t_s,thrust_n lines), flown as given. Thrust only; the propellant is the fill plus its fuel.",
        true,
    ),
];

/// The longest curve and the most samples a supplied thrust curve may have.
const CURVE_MAX_S: f64 = 60.0;
const CURVE_MAX_POINTS: usize = 20_000;

/// A supplied thrust curve: at least two samples, time increasing from 0
/// up to 60 s, thrust within 0..200 kN.
pub(crate) fn parse_thrust_curve(csv: &str) -> Result<(Vec<f64>, Vec<f64>), String> {
    if csv.len() > 2_000_000 {
        return Err("The thrust curve is limited to 2 MB.".into());
    }
    let (t, f) = flight::parse_curve(csv);
    if t.len() < 2 {
        return Err("The thrust curve needs at least two t_s,thrust_n lines.".into());
    }
    if t.len() > CURVE_MAX_POINTS {
        return Err(format!(
            "The thrust curve is limited to {CURVE_MAX_POINTS} samples."
        ));
    }
    if t.windows(2).any(|w| w[1] <= w[0]) || t[0] < 0.0 || t[t.len() - 1] > CURVE_MAX_S {
        return Err(format!(
            "The thrust curve's times must increase from 0 to at most {CURVE_MAX_S} s."
        ));
    }
    if f.iter().any(|x| !x.is_finite() || *x > 200_000.0) || f.iter().all(|x| *x <= 0.0) {
        return Err("The thrust curve's thrust must be 0..200000 N and not all zero.".into());
    }
    Ok((t, f))
}

fn bad(text: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, text.into())
}

fn in_range(
    name: &str,
    v: Option<f64>,
    lo: f64,
    hi: f64,
    unit: &str,
) -> Result<(), (StatusCode, String)> {
    match v {
        Some(x) if !x.is_finite() || x < lo || x > hi => {
            Err(bad(format!("{name} must be within {lo}..{hi} {unit}.")))
        }
        _ => Ok(()),
    }
}

impl Request {
    pub(crate) fn validate(&self) -> Result<(), (StatusCode, String)> {
        if !matches!(self.kind.as_deref(), None | Some("flight") | Some("burn")) {
            return Err(bad("kind must be flight or burn."));
        }
        if self.label.as_ref().is_some_and(|l| l.chars().count() > 80) {
            return Err(bad("The label is limited to 80 characters."));
        }
        in_range("Fill", self.fill_kg, 0.1, 50.0, "kg")?;
        in_range(
            "Target apogee",
            self.target_apogee_m,
            30.0,
            30_000.0,
            "m AGL",
        )?;
        in_range("Supercharge", self.supercharge_psi, 0.0, 2000.0, "psi")?;
        in_range("Tank temperature", self.tank_temp_c, -40.0, 35.0, "°C")?;
        if let Some(m) = self.motor_model.as_deref()
            && m != FLIGHTFORGE_MODEL
            && !MOTOR_MODELS.iter().any(|(id, ..)| *id == m)
        {
            let mut ids: Vec<&str> = MOTOR_MODELS.iter().map(|m| m.0).collect();
            ids.push(FLIGHTFORGE_MODEL);
            return Err(bad(format!(
                "motor_model must be one of {}.",
                ids.join(", ")
            )));
        }
        if self.motor_model.as_deref() == Some("curve") {
            parse_thrust_curve(self.thrust_curve_csv.as_deref().unwrap_or("")).map_err(bad)?;
        }
        if let Some(w) = &self.weather {
            if !matches!(
                w.source.as_deref(),
                None | Some("planner") | Some("manual") | Some("cached")
            ) {
                return Err(bad("weather.source must be planner, manual or cached."));
            }
            if let Some(m) = &w.manual {
                m.validate().map_err(bad)?;
            }
        }
        if let Some(l) = &self.launch {
            in_range("Rail length", l.rail_length_m, 0.5, 30.0, "m")?;
            in_range("Rail tilt", l.tilt_deg, 0.0, 20.0, "°")?;
            in_range("Rail azimuth", l.azimuth_deg, 0.0, 360.0, "°")?;
        }
        if let Some(s) = &self.site {
            in_range("Site latitude", Some(s.lat_deg), -89.0, 89.0, "°")?;
            in_range("Site longitude", Some(s.lon_deg), -180.0, 180.0, "°")?;
            in_range("Site altitude", Some(s.alt_msl_m), -500.0, 6000.0, "m MSL")?;
        }
        if let Some(d) = &self.dispersion
            && d.samples.is_some_and(|n| n > MAX_SAMPLES)
        {
            return Err(bad(format!("At most {MAX_SAMPLES} dispersion samples.")));
        }
        Ok(())
    }
}

/// The request as it would run now: every field filled from the planner's
/// settings, the vehicle and the station's launch site.
pub(crate) fn defaults(state: &AppState) -> Request {
    let s = planner::settings_snapshot(state);
    let cfg = flight::Config::reference();
    Request {
        kind: Some("flight".into()),
        label: None,
        fill_kg: None,
        target_apogee_m: Some(s.target_apogee_m),
        supercharge_psi: s.nominal_supercharge_psi.or_else(|| {
            Some(f64::from(
                state
                    .fill_targets
                    .lock()
                    .unwrap()
                    .nitrous
                    .target_pressure_psi,
            ))
        }),
        tank_temp_c: s.tank_temp_c,
        motor_model: Some(s.motor_model.clone()),
        weather: Some(WeatherRequest {
            source: Some("planner".into()),
            manual: Some(s.manual_weather.clone()),
        }),
        launch: Some(LaunchRequest {
            rail_length_m: Some(cfg.launch.rail_length_m),
            tilt_deg: Some(cfg.launch.tilt_deg),
            azimuth_deg: Some(cfg.launch.azimuth_deg),
        }),
        site: Some(planner::launch_site(state)),
        dispersion: Some(DispersionRequest {
            samples: Some(DEFAULT_SAMPLES),
            seed: Some(1),
        }),
        thrust_curve_csv: None,
    }
}

// ------------------------------------------------------------ plan

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Event {
    pub kind: String,
    pub t_s: f64,
    pub e_m: f64,
    pub n_m: f64,
    pub u_m: f64,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_msl_m: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Point {
    pub t_s: f64,
    pub phase: String,
    pub e_m: f64,
    pub n_m: f64,
    pub u_m: f64,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_msl_m: f64,
    pub ve_mps: f64,
    pub vn_mps: f64,
    pub vu_mps: f64,
    pub attitude_q: Option<[f64; 4]>,
}

/// Inputs to a computation, resolved (what `run` flies).
pub(crate) struct Resolved {
    pub request: Request,
    pub kind: String,
    pub label: String,
    pub prepared: planner::Prepared,
    pub fill_kg: f64,
    pub supercharge_psi: f64,
    pub samples: u32,
    pub seed: u64,
    pub origin: Origin,
    pub warnings: Vec<String>,
}

pub(crate) fn resolve(
    state: &AppState,
    request: &Request,
    now_ms: i64,
) -> Result<Resolved, (StatusCode, String)> {
    request.validate()?;
    let mut settings = planner::settings_snapshot(state);
    if let Some(w) = &request.weather {
        match w.source.as_deref() {
            Some("manual") => {
                settings.weather_source = "manual".into();
                if let Some(m) = &w.manual {
                    settings.manual_weather = m.clone();
                }
            }
            Some("cached") => settings.weather_source = "cached".into(),
            _ => {}
        }
    }
    if let Some(t) = request.tank_temp_c {
        settings.tank_temp_c = Some(t);
    }
    if let Some(m) = &request.motor_model {
        // A supplied curve flies the scaling model's vehicle and tank; the
        // provider's burn keeps the planner's model for the fill it solves,
        // the scaling model when the physics model's data files are absent
        // (FlightForge needs none of them).
        match m.as_str() {
            "curve" => settings.motor_model = "scaling".into(),
            FLIGHTFORGE_MODEL => {
                if settings.motor_model == "physics" && hybrid::loaded().is_err() {
                    settings.motor_model = "scaling".into();
                }
            }
            _ => settings.motor_model = m.clone(),
        }
    }
    if let Some(p) = request.supercharge_psi {
        settings.nominal_supercharge_psi = Some(p);
    }
    if let Some(t) = request.target_apogee_m {
        settings.target_apogee_m = t;
    }
    let overrides = planner::Overrides {
        settings,
        site: request.site,
        now_ms: Some(now_ms),
        launch_plan: !request
            .weather
            .as_ref()
            .is_some_and(|w| matches!(w.source.as_deref(), Some("manual" | "cached"))),
    };
    let mut prepared = planner::prepare_with(state, Some(&overrides))?;
    let mut warnings = std::mem::take(&mut prepared.extra_warnings);
    if let Some(l) = &request.launch {
        let launch = &mut prepared.input.cfg.launch;
        launch.rail_length_m = l.rail_length_m.unwrap_or(launch.rail_length_m);
        launch.tilt_deg = l.tilt_deg.unwrap_or(launch.tilt_deg);
        launch.azimuth_deg = l.azimuth_deg.unwrap_or(launch.azimuth_deg);
    }
    let kind = request.kind.clone().unwrap_or_else(|| "flight".into());
    let (fill_kg, supercharge_psi) = match request.fill_kg {
        Some(fill) => {
            let lim = solver::limits(&prepared.input);
            if fill > lim.max_fill_kg + 1e-9 {
                warnings.push(format!(
                    "The {fill:.2} kg fill is above the {:.2} kg the run tank holds with {:.0} % ullage at {:.0} °C.",
                    lim.max_fill_kg,
                    prepared.input.min_ullage * 100.0,
                    prepared.input.tank_c + solver::WARM_MARGIN_C
                ));
            }
            (
                fill,
                request
                    .supercharge_psi
                    .unwrap_or(prepared.input.nominal_supercharge_psi),
            )
        }
        None => {
            let solution = solver::solve(&prepared.input);
            if solution.status != "ok" {
                warnings.push(format!(
                    "The planner cannot reach {:.0} m ({}): flying its closest fill.",
                    solution.target_apogee_m, solution.status
                ));
            }
            warnings.extend(solution.warnings.iter().cloned());
            (solution.fill_mass_kg, solution.supercharge_psi)
        }
    };
    let site = request.site.unwrap_or_else(|| planner::launch_site(state));
    let origin = Origin {
        lat_deg: site.lat_deg,
        lon_deg: site.lon_deg,
        alt_msl_m: prepared.input.weather.site.alt_msl_m,
    };
    let dispersion = request.dispersion.clone().unwrap_or_default();
    let label = request
        .label
        .clone()
        .filter(|l| !l.trim().is_empty())
        .unwrap_or_else(|| format!("{fill_kg:.2} kg, {supercharge_psi:.0} psi"));
    Ok(Resolved {
        request: request.clone(),
        kind,
        label,
        prepared,
        fill_kg,
        supercharge_psi,
        samples: if request.kind.as_deref() == Some("burn") {
            0
        } else {
            dispersion
                .samples
                .unwrap_or(DEFAULT_SAMPLES)
                .min(MAX_SAMPLES)
        },
        seed: dispersion.seed.unwrap_or(1),
        origin,
        warnings,
    })
}

#[cfg(test)]
#[path = "flight_plan_tests.rs"]
mod tests;
