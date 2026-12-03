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

mod simulation;
mod storage_routes;
pub(crate) use simulation::*;
pub(crate) use storage_routes::*;

pub(crate) const FORMAT: &str = "gs26.flight_plan";
pub(crate) const VERSION: u32 = 1;
const DIR: &str = "flight_plans";
pub(crate) const MAX_PLANS: usize = 50;
pub(crate) const MAX_SAMPLES: u32 = 500;
const DEFAULT_SAMPLES: u32 = 50;
/// Mean Earth radius, as the UI's replay scene uses.
pub(crate) const EARTH_RADIUS_M: f64 = 6_371_008.8;
/// Points sampled for an ascent / a descent (s).
const ASCENT_EVERY_S: f64 = 0.05;
const DESCENT_EVERY_S: f64 = 0.5;
/// χ² (2 dof) at 95 %: the ellipse scale is √5.991.
const CHI2_95: f64 = 5.991;

// ------------------------------------------------------------ geometry

/// Local tangent plane: ENU metres from an origin to latitude/longitude.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Origin {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_msl_m: f64,
}

impl Origin {
    pub(crate) fn lat_lon(&self, e: f64, n: f64) -> (f64, f64) {
        let lat = self.lat_deg + (n / EARTH_RADIUS_M).to_degrees();
        let lon = self.lon_deg
            + (e / (EARTH_RADIUS_M * self.lat_deg.to_radians().cos().max(1e-6))).to_degrees();
        (lat, lon)
    }
    pub(crate) fn en(&self, lat: f64, lon: f64) -> (f64, f64) {
        let n = (lat - self.lat_deg).to_radians() * EARTH_RADIUS_M;
        let e = (lon - self.lon_deg).to_radians()
            * EARTH_RADIUS_M
            * self.lat_deg.to_radians().cos().max(1e-6);
        (e, n)
    }
}

pub(crate) fn round(x: f64, places: i32) -> f64 {
    let k = 10f64.powi(places);
    let r = (x * k).round() / k;
    if r == 0.0 { 0.0 } else { r }
}

/// Great-circle distance (m) and initial bearing (deg from north) from a to b.
pub(crate) fn distance_bearing(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> (f64, f64) {
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let dp = p2 - p1;
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    let d = 2.0 * EARTH_RADIUS_M * a.sqrt().atan2((1.0 - a).sqrt());
    let y = dl.sin() * p2.cos();
    let x = p1.cos() * p2.sin() - p1.sin() * p2.cos() * dl.cos();
    (d, y.atan2(x).to_degrees().rem_euclid(360.0))
}

/// A 2D Gaussian summary of points (east, north m): mean, and the ellipse
/// holding `chi2` of the mass (semi-axes m, major axis bearing deg).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Ellipse {
    pub e: f64,
    pub n: f64,
    pub semi_major_m: f64,
    pub semi_minor_m: f64,
    pub major_bearing_deg: f64,
}

impl Ellipse {
    pub(crate) fn of(points: &[(f64, f64)], chi2: f64) -> Option<Self> {
        if points.len() < 3 {
            return None;
        }
        let k = points.len() as f64;
        let (me, mn) = points
            .iter()
            .fold((0.0, 0.0), |a, p| (a.0 + p.0 / k, a.1 + p.1 / k));
        let (mut a, mut b, mut c) = (0.0, 0.0, 0.0);
        for p in points {
            let (de, dn) = (p.0 - me, p.1 - mn);
            a += de * de;
            b += de * dn;
            c += dn * dn;
        }
        let d = k - 1.0;
        Some(Self::from_covariance(me, mn, a / d, b / d, c / d, chi2))
    }
    /// From a covariance [[ee, en], [en, nn]].
    pub(crate) fn from_covariance(e: f64, n: f64, ee: f64, en: f64, nn: f64, chi2: f64) -> Self {
        let mid = (ee + nn) / 2.0;
        let r = (((ee - nn) / 2.0).powi(2) + en * en).sqrt();
        let (l1, l2) = ((mid + r).max(0.0), (mid - r).max(0.0));
        // Angle of the major axis from east, counter-clockwise.
        let theta = 0.5 * (2.0 * en).atan2(ee - nn);
        Self {
            e,
            n,
            semi_major_m: (l1 * chi2).sqrt(),
            semi_minor_m: (l2 * chi2).sqrt(),
            major_bearing_deg: (90.0 - theta.to_degrees()).rem_euclid(180.0),
        }
    }
    /// A closed ring (first point not repeated) of `k` points, [lat, lon].
    pub(crate) fn polygon(&self, origin: &Origin, k: usize) -> Vec<[f64; 2]> {
        let b = self.major_bearing_deg.to_radians();
        // Unit vectors (east, north) of the major and minor axes.
        let (ue, un) = (b.sin(), b.cos());
        let (ve, vn) = (un, -ue);
        (0..k)
            .map(|i| {
                let phi = 2.0 * std::f64::consts::PI * i as f64 / k as f64;
                let (x, y) = (
                    self.semi_major_m * phi.cos(),
                    self.semi_minor_m.max(0.5) * phi.sin(),
                );
                let (lat, lon) = origin.lat_lon(self.e + x * ue + y * ve, self.n + x * un + y * vn);
                [round(lat, 7), round(lon, 7)]
            })
            .collect()
    }
}

// ------------------------------------------------------------ random numbers

/// SplitMix64 with Box-Muller normals: small, deterministic per seed.
pub(crate) struct Rng(u64, Option<f64>);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15, None)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub(crate) fn uniform(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }
    pub(crate) fn normal(&mut self) -> f64 {
        if let Some(z) = self.1.take() {
            return z;
        }
        let (u1, u2) = (self.uniform(), self.uniform());
        let r = (-2.0 * u1.ln()).sqrt();
        let a = 2.0 * std::f64::consts::PI * u2;
        self.1 = Some(r * a.sin());
        r * a.cos()
    }
}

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
    fn validate(&self) -> Result<(), (StatusCode, String)> {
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
        if !matches!(
            self.motor_model.as_deref(),
            None | Some("physics") | Some("scaling")
        ) {
            return Err(bad("motor_model must be physics or scaling."));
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
        settings.motor_model = m.clone();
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
