//! Apogee planner (docs/apogee-planner.md): target apogee + weather + motor
//! fit + vehicle -> N2O fill mass and supercharge pressure targets, applied to
//! the fill targets only on an explicit, logged operator approval.
//!
//! Nothing here actuates anything.
use crate::auth::{AuthPrincipal, Permission};
use crate::state::AppState;
use crate::types::FlightState;
use axum::{
    Json,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// The pure models live in the flight predictor crate (docs/flight-predictor.md).
pub(crate) use flight_predictor::{flight, hybrid, hybrid_fit, motor, n2o};
#[path = "apogee_planner/open_meteo.rs"]
mod open_meteo;
/// The predictor's weather types plus the station's forecast fetch.
pub(crate) mod weather {
    pub(crate) use super::open_meteo::*;
    pub(crate) use flight_predictor::weather::*;
}
#[cfg(test)]
#[path = "apogee_planner/hybrid_fit_tests.rs"]
mod hybrid_fit_tests;
#[path = "apogee_planner/ork.rs"]
pub(crate) mod ork;
#[path = "apogee_planner/ork_sims.rs"]
pub(crate) mod ork_sims;
#[cfg(test)]
#[path = "apogee_planner/planning_tests.rs"]
pub(crate) mod planning_tests;
#[path = "apogee_planner/solver.rs"]
pub(crate) mod solver;
#[cfg(test)]
#[path = "apogee_planner/tests.rs"]
pub(crate) mod tests;

pub(crate) mod compute;
mod routes;
pub(crate) use compute::*;
pub(crate) use routes::*;

const DIR: &str = "apogee_planner";
const SETTINGS_FILE: &str = "settings.json";
const WEATHER_FILE: &str = "weather_cache.json";
const VEHICLE_FILE: &str = "vehicle_import.json";
/// The imported `.ork` itself, kept so the drawn geometry (crate::vehicle_geometry) is regenerated at startup.
const VEHICLE_ORK_FILE: &str = "vehicle_import.ork";
const CALIBRATION_FILE: &str = "flight_calibration.json";
const APPLIED_FILE: &str = "applied.json";
const APPLIED_LOG: &str = "applied.jsonl";
const FIT_HISTORY_FILE: &str = "fit_history.json";
/// Optional trained residual hyperparameters (tools/flight_profile/hybrid_residual.py).
const RESIDUAL_FILE: &str = "residual_model.json";
/// A plan older than this must be recomputed before it can be applied.
pub(crate) const PLAN_MAX_AGE_MS: i64 = 30 * 60 * 1000;
const MAX_ORK_BYTES: usize = 32 * 1024 * 1024;
const FT: f64 = 0.3048;
/// The run tank's measured volume (the flight predictor's constant).
pub use flight_predictor::DEFAULT_TANK_VOLUME_L;
/// The volume assumed before the tank was measured, the default of settings version 0.
const ASSUMED_TANK_VOLUME_L: f64 = 12.0;
/// 1: the default tank volume is the measured one (`Settings::migrate`).
const SETTINGS_VERSION: u32 = 1;

// ------------------------------------------------------------ settings

fn physics_model() -> String {
    "physics".into()
}

fn yes() -> bool {
    true
}

fn landing_samples() -> u32 {
    50
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub target_apogee_m: f64,
    pub display_unit: String,
    pub weather_source: String,
    pub online_weather_enabled: bool,
    pub launch_time_ms: Option<i64>,
    pub manual_weather: weather::ManualWeather,
    pub tank_temp_c: Option<f64>,
    pub tank_volume_l: f64,
    pub min_ullage_frac: f64,
    pub min_fill_kg: f64,
    pub meop_psi: f64,
    pub nominal_supercharge_psi: Option<f64>,
    /// `physics` (the hybrid motor model, docs/hybrid-motor-model.md) or `scaling` (the measured curve
    /// scaled by the fitted impulse per kg, the fallback).
    #[serde(default = "physics_model")]
    pub motor_model: String,
    /// The archive fires the motor is fitted from: None uses the most recent
    /// valid fire only (accepted, not excluded, not simulated, a burn
    /// detected; newest by ignition time); a list uses these ids (each still
    /// has to be valid).
    #[serde(default)]
    pub fit_fire_ids: Option<Vec<String>>,
    /// Use the flight computer's barometer on the pad (a fresh reading) as the
    /// surface pressure instead of the forecast's or the standard one; an
    /// explicit manual pressure still wins.
    #[serde(default = "yes")]
    pub use_station_pressure: bool,
    /// Monte Carlo flights for the plan's landing zone (0: trajectory only).
    #[serde(default = "landing_samples")]
    pub landing_samples: u32,
    /// Settings written before the version existed read as 0 (not the current default).
    #[serde(default)]
    pub version: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            target_apogee_m: 10_000.0 * FT,
            display_unit: "ft".into(),
            weather_source: "manual".into(),
            online_weather_enabled: false,
            launch_time_ms: None,
            manual_weather: Default::default(),
            tank_temp_c: None,
            tank_volume_l: DEFAULT_TANK_VOLUME_L,
            min_ullage_frac: 0.15,
            min_fill_kg: 3.0,
            meop_psi: 750.0,
            nominal_supercharge_psi: None,
            motor_model: physics_model(),
            fit_fire_ids: None,
            use_station_pressure: true,
            landing_samples: landing_samples(),
            version: SETTINGS_VERSION,
        }
    }
}

impl Settings {
    /// Brings settings stored by an older station up to date; returns what changed.
    ///
    /// Version 0 stored the assumed 12 L default for the tank volume. Nobody had a
    /// measured volume then, so a stored 12 L is that untouched default (an
    /// administrator could not have entered it as a measurement) and becomes the
    /// measured volume. Any other stored volume was set by an administrator and is kept.
    fn migrate(&mut self) -> Option<String> {
        if self.version >= SETTINGS_VERSION {
            return None;
        }
        self.version = SETTINGS_VERSION;
        if self.tank_volume_l == ASSUMED_TANK_VOLUME_L {
            self.tank_volume_l = DEFAULT_TANK_VOLUME_L;
            return Some(format!(
                "Apogee planner: the run tank volume setting was the old assumed {ASSUMED_TANK_VOLUME_L} L default; it is now the measured {DEFAULT_TANK_VOLUME_L} L (967.45 in³)."
            ));
        }
        Some(format!(
            "Apogee planner: kept the administrator's run tank volume setting of {} L.",
            self.tank_volume_l
        ))
    }

    fn validate(&self) -> Result<(), String> {
        if !(30.0..=30_000.0).contains(&self.target_apogee_m) {
            return Err("Target apogee must be within 30..30000 m AGL.".into());
        }
        if !matches!(self.display_unit.as_str(), "ft" | "m") {
            return Err("Display unit must be ft or m.".into());
        }
        if !matches!(
            self.weather_source.as_str(),
            "manual" | "open_meteo" | "cached" | "auto"
        ) {
            return Err("Weather source must be auto, manual, open_meteo or cached.".into());
        }
        if self.landing_samples > crate::flight_plan::MAX_SAMPLES {
            return Err(format!(
                "At most {} landing-zone samples.",
                crate::flight_plan::MAX_SAMPLES
            ));
        }
        if let Some(ids) = &self.fit_fire_ids {
            if ids.is_empty() {
                return Err(
                    "Pick at least one fire for the motor fit (or use every accepted fire).".into(),
                );
            }
            if ids.len() > 200 || ids.iter().any(|i| i.is_empty() || i.len() > 120) {
                return Err("Invalid fire selection.".into());
            }
        }
        if !matches!(self.motor_model.as_str(), "physics" | "scaling") {
            return Err("Motor model must be physics or scaling.".into());
        }
        self.manual_weather.validate()?;
        if let Some(t) = self.tank_temp_c {
            if !(-40.0..=35.0).contains(&t) {
                return Err("Tank temperature must be within -40..35 °C.".into());
            }
        }
        if !(1.0..=200.0).contains(&self.tank_volume_l) {
            return Err("Tank volume must be within 1..200 L.".into());
        }
        if !(0.05..=0.5).contains(&self.min_ullage_frac) {
            return Err("Minimum ullage must be within 5..50 %.".into());
        }
        if !(0.5..=100.0).contains(&self.min_fill_kg) {
            return Err("Minimum fill must be within 0.5..100 kg.".into());
        }
        if !(100.0..=2000.0).contains(&self.meop_psi) {
            return Err("MEOP must be within 100..2000 psi.".into());
        }
        if let Some(p) = self.nominal_supercharge_psi {
            if !(0.0..=2000.0).contains(&p) {
                return Err("Nominal supercharge must be within 0..2000 psi.".into());
            }
        }
        Ok(())
    }
}

// ------------------------------------------------------------ plans

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Targets {
    pub nitrous_target_mass_kg: f64,
    pub nitrous_target_pressure_psi: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FitSummary {
    pub c_ref_ns_per_kg: f64,
    pub n: f64,
    pub sigma_c_rel: f64,
    pub fires: usize,
    #[serde(default)]
    pub fire_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Plan {
    pub id: String,
    pub computed_ms: i64,
    pub computed_by: Option<String>,
    #[serde(flatten)]
    pub solution: solver::Solution,
    pub weather: weather::Snapshot,
    pub weather_age_s: f64,
    pub vehicle_source: String,
    pub motor_fit: FitSummary,
    pub current_targets: Targets,
    pub cd_scale: f64,
    pub tank_temp_c: f64,
    pub station_mode: String,
    /// Hash of the inputs; an apply needs the inputs unchanged.
    pub inputs_hash: String,
    pub settings: Settings,
    /// `physics` or `scaling`: the motor the plan flew.
    #[serde(default)]
    pub motor_model: String,
    /// The hybrid motor fit the physics motor used (its values, the fires and their fit quality).
    #[serde(default)]
    pub physics_fit: Option<hybrid_fit::PhysicsFit>,
    /// The flight grain of the physics motor and whether the learned residual was on.
    #[serde(default)]
    pub flight_grain: Option<String>,
    #[serde(default)]
    pub residual_active: bool,
    /// The plan flown as a flight plan: its id (the trajectory, the map
    /// overlay and the exports are that plan's), the landing point and the
    /// 95 % landing ellipse of the Monte Carlo over wind, temperature, motor,
    /// fill, drag and the deployments.
    #[serde(default)]
    pub landing_zone: Option<Value>,
    /// The accepted learned model version the plan flew (docs/model-learning.md);
    /// absent: the base models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learned_model: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Applied {
    pub plan: Plan,
    pub applied_ms: i64,
    pub applied_by: Option<String>,
    pub previous_targets: Targets,
    pub new_targets: Targets,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CalibrationPoint {
    pub at_ms: i64,
    pub cd_scale: f64,
    pub predicted_m: f64,
    pub actual_m: f64,
    #[serde(default)]
    pub plan_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FlightCalibration {
    pub points: Vec<CalibrationPoint>,
}

impl FlightCalibration {
    /// The drag scale's relative 1σ from the flights and how many there are:
    /// none, (None, 0); one, 5 %; more, their scatter (docs/flight-predictor.md).
    pub fn drag_sigma(&self) -> (Option<f64>, usize) {
        let n = self.points.len();
        match n {
            0 => (None, 0),
            1 => (Some(0.05), 1),
            _ => {
                let mean = self.cd_scale();
                let var = self
                    .points
                    .iter()
                    .map(|p| (p.cd_scale / mean - 1.0).powi(2))
                    .sum::<f64>()
                    / (n - 1) as f64;
                (Some(var.sqrt()), n)
            }
        }
    }
    pub fn cd_scale(&self) -> f64 {
        if self.points.is_empty() {
            1.0
        } else {
            self.points.iter().map(|p| p.cd_scale).sum::<f64>() / self.points.len() as f64
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FitHistory {
    pub at_ms: i64,
    pub c_ref_ns_per_kg: f64,
    pub n: f64,
    pub sigma_c_rel: f64,
    pub fires: usize,
    pub fire_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct VehicleImport {
    pub imported_ms: i64,
    pub file_name: Option<String>,
    pub imported: ork::Imported,
}

// ------------------------------------------------------------ runtime

#[derive(Default)]
struct Inner {
    data_dir: Option<PathBuf>,
    settings: Settings,
    weather_cache: Option<weather::Snapshot>,
    vehicle: Option<VehicleImport>,
    geometry: Option<Arc<crate::vehicle_geometry::Geometry>>,
    calibration: FlightCalibration,
    last_plan: Option<Plan>,
    applied: Option<Applied>,
    fit_history: Vec<FitHistory>,
    /// When the station last asked the forecast service (rate limit) and
    /// whether a request is running now.
    last_fetch_attempt_ms: Option<i64>,
    fetch_in_flight: bool,
    /// The last fetch's failure, shown with the cached snapshot.
    last_fetch_error: Option<String>,
    /// The vehicle's .ork stored simulations flown by the station's model
    /// (computed once per vehicle).
    ork_check: Option<Arc<Vec<ork_sims::Comparison>>>,
    /// The planned ascent (flight plan id, points) for the loss-of-signal estimate.
    ascent_cache: Option<(String, PlannedAscent)>,
}

/// The planned powered and coasting ascent: (t s, east, north, up m, boosting).
pub(crate) type PlannedAscent = Arc<Vec<(f64, [f64; 3], bool)>>;

#[derive(Default)]
pub(crate) struct Runtime {
    inner: Mutex<Inner>,
}

fn rt(state: &AppState) -> &Runtime {
    &state.igt.apogee_planner
}

fn read_json<T: serde::de::DeserializeOwned>(dir: &Path, name: &str) -> Option<T> {
    serde_json::from_slice(&std::fs::read(dir.join(DIR).join(name)).ok()?).ok()
}

fn write_json<T: Serialize>(dir: &Path, name: &str, value: &T) -> std::io::Result<()> {
    use std::io::Write;
    let folder = dir.join(DIR);
    std::fs::create_dir_all(&folder)?;
    let path = folder.join(name);
    let tmp = path.with_extension("pending");
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(value).unwrap_or_default())?;
    file.sync_all()?;
    std::fs::rename(tmp, path)
}

fn append_log(dir: &Path, value: &Value) -> std::io::Result<()> {
    use std::io::Write;
    let folder = dir.join(DIR);
    std::fs::create_dir_all(&folder)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(folder.join(APPLIED_LOG))?;
    writeln!(file, "{}", serde_json::to_string(value).unwrap_or_default())?;
    file.sync_all()
}

pub(crate) fn load(state: &AppState, dir: PathBuf) {
    let mut inner = rt(state).inner.lock().unwrap();
    inner.settings = read_json::<Settings>(&dir, SETTINGS_FILE)
        .filter(|s| s.validate().is_ok())
        .unwrap_or_default();
    if let Some(note) = inner.settings.migrate() {
        log::info!("{note}");
        if let Err(e) = write_json(&dir, SETTINGS_FILE, &inner.settings) {
            log::warn!(
                "Apogee planner: the migrated settings were not saved ({e}); they are migrated again at the next start."
            );
        }
    }
    inner.weather_cache = read_json(&dir, WEATHER_FILE);
    inner.vehicle = read_json(&dir, VEHICLE_FILE);
    inner.geometry = inner
        .vehicle
        .as_ref()
        .and_then(|v| imported_geometry(&dir, v.file_name.as_deref()));
    inner.calibration = read_json(&dir, CALIBRATION_FILE).unwrap_or_default();
    inner.applied = read_json(&dir, APPLIED_FILE);
    inner.fit_history = read_json(&dir, FIT_HISTORY_FILE).unwrap_or_default();
    inner.data_dir = Some(dir);
}

/// The drawn geometry of the imported `.ork` (an import from before the file was kept has none).
fn imported_geometry(
    dir: &Path,
    file_name: Option<&str>,
) -> Option<Arc<crate::vehicle_geometry::Geometry>> {
    let bytes = std::fs::read(dir.join(DIR).join(VEHICLE_ORK_FILE)).ok()?;
    match crate::vehicle_geometry::generate(&bytes, "import", file_name.unwrap_or("vehicle.ork")) {
        Ok(g) => Some(Arc::new(g)),
        Err(e) => {
            log::warn!(
                "Apogee planner: the imported .ork's geometry could not be generated ({e}); the default design is drawn."
            );
            None
        }
    }
}

/// The geometry of the planner's imported vehicle, if one is imported.
pub(crate) fn vehicle_geometry(state: &AppState) -> Option<Arc<crate::vehicle_geometry::Geometry>> {
    rt(state).inner.lock().unwrap().geometry.clone()
}

/// The vehicle the station flies: vehicle.json with the imported .ork's
/// vehicle and recovery (when one is imported) and the flight drag scale.
/// With the accepted learned model version (docs/model-learning.md): its drag
/// table and recovery.
pub(crate) fn flight_config(state: &AppState) -> flight::Config {
    let mut cfg = flight_config_base(state);
    if let Some((_, p)) = crate::model_learning::active(state) {
        p.apply_cfg(&mut cfg);
    }
    cfg
}

/// The vehicle without any learned model version (the learning's prior).
pub(crate) fn flight_config_base(state: &AppState) -> flight::Config {
    let inner = rt(state).inner.lock().unwrap();
    let mut cfg = flight::Config::reference();
    if let Some(v) = &inner.vehicle {
        cfg.vehicle = v.imported.vehicle.clone();
        if let Some(r) = v.imported.recovery.as_ref().and_then(|r| r.config.clone()) {
            cfg.recovery = r;
        }
    }
    cfg.aero.cd_scale = inner.calibration.cd_scale();
    cfg
}

/// The applied plan's predicted landing point (lat, lon, alt MSL) and when the
/// plan was applied, for the watch's recovery targets before a flight.
pub(crate) fn predicted_landing(state: &AppState) -> Option<(f64, f64, f64, i64)> {
    let inner = rt(state).inner.lock().unwrap();
    let a = inner.applied.as_ref()?;
    let l = &a.plan.landing_zone.as_ref()?["landing"];
    Some((
        l["lat_deg"].as_f64()?,
        l["lon_deg"].as_f64()?,
        l["alt_msl_m"].as_f64()?,
        a.applied_ms,
    ))
}

/// The applied plan, if any (the flight recorder keeps its predictions with the flight).
pub(crate) fn applied_plan(state: &AppState) -> Option<Plan> {
    rt(state)
        .inner
        .lock()
        .unwrap()
        .applied
        .as_ref()
        .map(|a| a.plan.clone())
}

/// The ascent of the applied plan (else the last plan) as flown by its flight
/// plan: the loss-of-signal estimate seeds a mid-boost cut from it.
pub(crate) fn planned_ascent(state: &AppState) -> Option<PlannedAscent> {
    let id = {
        let inner = rt(state).inner.lock().unwrap();
        let plan = inner
            .applied
            .as_ref()
            .map(|a| &a.plan)
            .or(inner.last_plan.as_ref())?;
        let id = plan.landing_zone.as_ref()?["flight_plan_id"]
            .as_str()?
            .to_string();
        if let Some((cached, a)) = &inner.ascent_cache
            && *cached == id
        {
            return Some(a.clone());
        }
        id
    };
    let doc = crate::flight_plan::load(&crate::flight_plan::directory(state), &id)?;
    let points: Vec<(f64, [f64; 3], bool)> = doc["points"]
        .as_array()?
        .iter()
        .filter(|p| matches!(p["phase"].as_str(), Some("boost" | "coast")))
        .filter_map(|p| {
            Some((
                p["t_s"].as_f64()?,
                [p["e_m"].as_f64()?, p["n_m"].as_f64()?, p["u_m"].as_f64()?],
                p["phase"] == "boost",
            ))
        })
        .collect();
    if points.len() < 3 {
        return None;
    }
    let a = Arc::new(points);
    rt(state).inner.lock().unwrap().ascent_cache = Some((id, a.clone()));
    Some(a)
}

pub(crate) fn data_dir_of(state: &AppState) -> Option<PathBuf> {
    rt(state).inner.lock().unwrap().data_dir.clone()
}

fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

fn actor(principal: &AuthPrincipal) -> Option<String> {
    principal.username.clone()
}

fn site(state: &AppState) -> weather::Site {
    let s = crate::launch_site::configured(state).unwrap_or(crate::launch_site::COMPILED_DEFAULT);
    weather::Site {
        lat_deg: s.lat_deg,
        lon_deg: s.lon_deg,
        alt_msl_m: s.alt_msl_m,
    }
}

/// The selected valid archive fires as fit points (the predictor's reference
/// point when there is none).
fn fit_points(state: &AppState) -> Vec<motor::FitPoint> {
    let selection = rt(state)
        .inner
        .lock()
        .unwrap()
        .settings
        .fit_fire_ids
        .clone();
    fit_points_from(selected_fires(crate::fire_archive::fit_inputs(state), selection.as_deref()).0)
}

/// The eligible fires narrowed to the selection (None: the most recent one
/// only), and a warning for each selected id that is not eligible (not
/// accepted, excluded, simulated, no burn or deleted).
pub(crate) fn selected_fires(
    eligible: Vec<crate::fire_archive::FitInput>,
    selection: Option<&[String]>,
) -> (Vec<crate::fire_archive::FitInput>, Vec<String>) {
    let Some(ids) = selection else {
        return (most_recent(eligible).into_iter().collect(), Vec::new());
    };
    let warnings = ids
        .iter()
        .filter(|id| !eligible.iter().any(|f| &f.id == *id))
        .map(|id| format!("Selected fire {id} is not usable for the fit (not accepted, excluded, simulated, no burn or missing): left out."))
        .collect();
    let chosen: Vec<_> = eligible
        .into_iter()
        .filter(|f| ids.contains(&f.id))
        .collect();
    (chosen, warnings)
}

/// The newest fire by ignition time (a fire without one counts as oldest;
/// ties keep the archive's newest-first order).
pub(crate) fn most_recent(
    eligible: Vec<crate::fire_archive::FitInput>,
) -> Option<crate::fire_archive::FitInput> {
    let mut best: Option<crate::fire_archive::FitInput> = None;
    for f in eligible {
        if best.as_ref().is_none_or(|b| f.fire_ms > b.fire_ms) {
            best = Some(f);
        }
    }
    best
}

pub(crate) fn fit_points_from(inputs: Vec<crate::fire_archive::FitInput>) -> Vec<motor::FitPoint> {
    let points: Vec<motor::FitPoint> = inputs
        .into_iter()
        .map(|f| motor::FitPoint {
            mean_pressure_pa: motor::mean_pressure_for_fire(
                f.tank_psi_at_ignition,
                f.supercharge_psi,
                f.ambient_c,
                f.fill_kg,
            ),
            id: f.id,
            label: f.label,
            fill_kg: f.fill_kg,
            impulse_ns: f.impulse_ns,
            impulse_sigma_ns: f.impulse_sigma_ns,
        })
        .collect();
    if points.is_empty() {
        vec![motor::FitPoint::reference()]
    } else {
        points
    }
}

fn fnv(text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn current_targets(state: &AppState) -> Targets {
    let t = state.fill_targets.lock().unwrap().nitrous.clone();
    Targets {
        nitrous_target_mass_kg: f64::from(t.target_mass_kg),
        nitrous_target_pressure_psi: f64::from(t.target_pressure_psi),
    }
}

/// The pressure limit for the supercharge target and where it came from.
fn pressure_limit(state: &AppState, settings: &Settings) -> (f64, Vec<String>) {
    let cfg = state.gse.lock().unwrap().engine.config.clone();
    let mut limit = settings.meop_psi;
    let mut sources = vec![format!("planner MEOP {:.0} psi", settings.meop_psi)];
    if let Some(c) = cfg.pressure_ceiling_psi {
        let v = f64::from(c - cfg.turbocharge_pressure_deadband_psi);
        sources.push(format!(
            "GSE pressure ceiling {c:.0} psi minus the {:.0} psi supercharge deadband",
            cfg.turbocharge_pressure_deadband_psi
        ));
        limit = limit.min(v);
    }
    let relief = f64::from(cfg.overpressure_relief_psi) - 50.0;
    sources.push(format!(
        "overpressure relief {:.0} psi minus 50 psi",
        cfg.overpressure_relief_psi
    ));
    limit = limit.min(relief);
    if let Some(r) = cfg.tank_rating_psi {
        sources.push(format!("tank rating {r:.0} psi"));
        limit = limit.min(f64::from(r));
    }
    (limit, sources)
}

/// The regulator set pressures the plan must respect, from the station
/// parameters (Settings > Ground Station > Equipment): the N2 supply is the N2
/// regulator's set pressure, never above the N2 bottle
/// (`station_parameters::n2_supply_psi`), and the N2O regulator's set
/// pressure; and whether the tank is supercharged (GSE Turbocharge
/// configured, `supply_warnings::supercharge`), which picks the regulator
/// that caps the tank pressure target (`supply_warnings::tank_rule`). The
/// one place the planner reads them; they are part of the plan's inputs
/// hash, so changing one makes a computed plan stale.
pub(crate) fn regulators(state: &AppState) -> solver::Regulators {
    use crate::station_parameters::{self as sp, N2_BOTTLE_PSI, N2_REGULATOR_SET_PSI};
    let values = sp::current();
    let n2 = sp::n2_supply_psi(&values);
    let source = if values.get(N2_BOTTLE_PSI) < values.get(N2_REGULATOR_SET_PSI) {
        format!(
            "station parameters; the N2 bottle ({} psi) is below the N2 regulator set pressure",
            sp::supply_warnings::psi(values.get(N2_BOTTLE_PSI))
        )
    } else {
        "station parameters".to_string()
    };
    solver::Regulators {
        n2_psi: Some(n2).filter(|v| v.is_finite()),
        n2o_psi: Some(values.get(sp::N2O_REGULATOR_SET_PSI)).filter(|v| v.is_finite()),
        source,
        supercharge: sp::supply_warnings::supercharge(state),
    }
}

/// The station's supply warnings the plan's nitrous targets would raise once
/// applied (`station_parameters::supply_warnings`, word for word, with the
/// same supercharge rule): only the nitrous set point changes, so only its
/// warning is new here; the others are the station's own and are already
/// shown with the station parameters.
pub(crate) fn supply_warnings_if_applied(
    supercharge_psi: f64,
    supercharge: Option<bool>,
) -> Vec<String> {
    use crate::station_parameters::{self as sp, supply_warnings};
    let targets = supply_warnings::Targets {
        n2o_fill_psi: Some(supercharge_psi),
        supercharge,
        ..Default::default()
    };
    supply_warnings::warnings(&sp::current(), &targets)
        .into_iter()
        .map(|w| w.message)
        .collect()
}

/// The GSE Launch mass window (None when it is not a valid window) and the
/// fill tolerance.
fn launch_window(state: &AppState) -> (Option<[f64; 2]>, f64) {
    let cfg = state.gse.lock().unwrap().engine.config.clone();
    let window = cfg.validate_launch_mass_window().ok().map(|_| {
        [
            f64::from(cfg.launch_mass_min_kg),
            f64::from(cfg.launch_mass_max_kg),
        ]
    });
    (window, f64::from(cfg.fill_tolerance_kg).max(0.0))
}

/// The flight computer's barometer pressure on the pad (Pa) and its age (s):
/// the newest BAROMETER_DATA from the FC within 2 minutes, before Launch only.
fn station_pressure(state: &AppState, now: i64) -> Option<(f64, f64)> {
    let flight = state.local_flight_state_snapshot();
    if !matches!(
        flight,
        FlightState::Startup
            | FlightState::Idle
            | FlightState::PreFill
            | FlightState::FillTest
            | FlightState::NitrogenFill
            | FlightState::NitrousFill
            | FlightState::Armed
    ) {
        return None;
    }
    let cache = state.recent_telemetry_cache.lock().unwrap();
    let row = cache
        .iter()
        .rev()
        .find(|r| r.data_type == "BAROMETER_DATA" && r.sender_id != "GS")?;
    let p = f64::from((*row.values.get(crate::telemetry_schema::baro::PRESSURE_PA)?)?);
    let age = (now - row.timestamp_ms) as f64 / 1000.0;
    ((50_000.0..=110_000.0).contains(&p) && (-5.0..=120.0).contains(&age))
        .then_some((p, age.max(0.0)))
}

pub(crate) struct Prepared {
    pub(crate) physics_fit: Option<hybrid_fit::PhysicsFit>,
    pub(crate) residual_active: bool,
    pub(crate) input: solver::Input,
    pub(crate) vehicle_source: String,
    fit: motor::MotorFit,
    targets: Targets,
    cd_scale: f64,
    hash: String,
    weather_age_s: f64,
    settings: Settings,
    pub(crate) extra_warnings: Vec<String>,
    /// The learned model version applied (None: the base models).
    pub(crate) learned: Option<(u32, crate::model_learning::LearnedParams)>,
}

impl Prepared {
    pub(crate) fn settings_motor_model(&self) -> String {
        self.settings.motor_model.clone()
    }
}

/// What a manual flight simulation changes in the planner's inputs: its own
/// copy of the settings (weather, tank, motor model) and launch site.
pub(crate) struct Overrides {
    pub(crate) settings: Settings,
    pub(crate) site: Option<weather::Site>,
    /// The computation's clock (the plan's creation time).
    pub(crate) now_ms: Option<i64>,
    /// Fly the launch plan's weather when one is set (docs/launch-weather.md);
    /// false when the run asked for the manual or cached weather itself.
    pub(crate) launch_plan: bool,
}

fn prepare(state: &AppState) -> Result<Prepared, (StatusCode, String)> {
    prepare_with(state, None)
}

/// The planner's current settings (a manual simulation passes a modified copy).
pub(crate) fn settings_snapshot(state: &AppState) -> Settings {
    rt(state).inner.lock().unwrap().settings.clone()
}

/// The settings a prepared input was built from.
pub(crate) fn settings_snapshot_of(p: &Prepared) -> Settings {
    p.settings.clone()
}

/// The planner's launch site.
pub(crate) fn launch_site(state: &AppState) -> weather::Site {
    site(state)
}

/// Why an apply is refused now, or None.
pub(crate) fn apply_refusal(state: &AppState) -> Option<String> {
    use crate::station_mode::Mode;
    let mode = crate::runtime_mode::current();
    if matches!(mode, Mode::TestFire | Mode::Testing) {
        return Some(format!(
            "Apply is available only in Normal, Integrated ground test and HITL modes. {} mode plans no flight, so the planner never changes the fill targets here (compute is still available).",
            crate::runtime_mode::label(mode)
        ));
    }
    if crate::rrls::is_rrls() {
        return Some("Fill targets are set at the primary ground station.".into());
    }
    let flight = state.local_flight_state_snapshot();
    if !matches!(flight, FlightState::Idle | FlightState::PreFill) {
        return Some(format!(
            "Fill targets can be set from a plan only before the fill starts (Idle or PreFill); the flight state is {flight:?}."
        ));
    }
    let gse = state.gse.lock().unwrap();
    use gse_sequence::Phase as P;
    let fill_phase = matches!(
        gse.engine.status.phase,
        P::FillSetup | P::Filling | P::PauseSetup | P::Paused | P::Turbocharge
    );
    if gse.engine.active() || fill_phase {
        return Some(
            "A GSE sequence (fill, supercharge or test) is running: wait for it to finish.".into(),
        );
    }
    None
}

/// "2026-11-30 17:42 UTC".
pub(crate) fn utc_text(ms: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .map(|t| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02} UTC",
                t.year(),
                u8::from(t.month()),
                t.day(),
                t.hour(),
                t.minute()
            )
        })
        .unwrap_or_else(|_| format!("{ms} ms"))
}

/// Why this plan's targets cannot be written now (beyond the station gate and
/// the inputs check): unreachable, stale, a tank pressure target above the
/// regulator that caps it (the station's supercharge rule: the N2 regulator
/// when supercharged or not known, else the N2O regulator), or a fill whose
/// cutoff band leaves the Launch mass window. A plan is never clamped on
/// apply: it is refused with the reason.
pub(crate) fn plan_refusal(state: &AppState, plan: &Plan, now: i64) -> Result<(), String> {
    if plan.solution.status != "ok" {
        return Err("The target is not reachable; this plan cannot be applied.".into());
    }
    if now - plan.computed_ms > PLAN_MAX_AGE_MS {
        return Err("The plan is more than 30 minutes old: compute it again.".into());
    }
    let regs = regulators(state);
    if let Some(r) = regs.tank_cap().0
        && plan.solution.supercharge_psi > r + 1e-9
    {
        return Err(format!(
            "{} Raise the regulator setting and compute again, or set the targets by hand.",
            crate::station_parameters::supply_warnings::tank_message(
                "The plan's tank pressure target",
                plan.solution.supercharge_psi.round(),
                r,
                regs.supercharge
            )
        ));
    }
    let planned = &plan.solution.limits.regulators;
    if planned.supercharge != regs.supercharge {
        let text = |v: Option<bool>| match v {
            Some(true) => "supercharged",
            Some(false) => "not supercharged",
            None => "unknown",
        };
        return Err(format!(
            "Supercharge was switched since this plan was computed (tank {} -> {}): compute it again.",
            text(planned.supercharge),
            text(regs.supercharge)
        ));
    }
    if planned.n2_psi != regs.n2_psi || planned.n2o_psi != regs.n2o_psi {
        let text = |v: Option<f64>| {
            v.map_or("unset".to_string(), |v| {
                format!("{} psi", crate::station_parameters::supply_warnings::psi(v))
            })
        };
        return Err(format!(
            "The regulator set pressures changed since this plan was computed (N2 {} -> {}, N2O {} -> {}): compute it again.",
            text(planned.n2_psi),
            text(regs.n2_psi),
            text(planned.n2o_psi),
            text(regs.n2o_psi)
        ));
    }
    let (window, tol) = launch_window(state);
    if let Some([lo, hi]) = window {
        let fill = plan.solution.fill_mass_kg;
        if fill - tol < lo - 1e-9 || fill + tol > hi + 1e-9 {
            return Err(format!(
                "The plan's fill ({fill:.2} kg ± {tol:.2} kg cutoff tolerance) is outside the {lo:.2}..{hi:.2} kg Launch mass window: compute it again."
            ));
        }
    }
    Ok(())
}

/// What "Set as fill targets" would write for the last plan, and why it is
/// refused now if it is (shown in the confirmation before the operator applies).
pub(crate) fn apply_preview(state: &AppState) -> Value {
    let plan = rt(state).inner.lock().unwrap().last_plan.clone();
    let Some(plan) = plan else { return Value::Null };
    let current = current_targets(state);
    let refusal = apply_refusal(state).or_else(|| plan_refusal(state, &plan, now_ms()).err());
    json!({
        "plan_id": plan.id,
        "computed_ms": plan.computed_ms,
        "from": current,
        "to": Targets {
            nitrous_target_mass_kg: plan.solution.fill_mass_kg,
            nitrous_target_pressure_psi: plan.solution.supercharge_psi,
        },
        "warnings": plan.solution.warnings,
        "supply_warnings": supply_warnings_if_applied(
            plan.solution.supercharge_psi,
            crate::station_parameters::supply_warnings::supercharge(state),
        ),
        "basis": format!(
            "Plan {} computed by {}: target {:.0} m AGL, {} weather, {}, motor {} from {} fire(s).",
            plan.id,
            plan.computed_by.clone().unwrap_or_else(|| "unknown".into()),
            plan.solution.target_apogee_m,
            plan.weather.provider,
            plan.vehicle_source,
            plan.motor_model,
            plan.physics_fit.as_ref().map_or(plan.motor_fit.fires, |f| f.fire_ids.len()),
        ),
        "allowed": refusal.is_none(),
        "refusal": refusal,
        "changes_only": ["nitrous.target_mass_kg", "nitrous.target_pressure_psi"],
    })
}

/// Writes the plan's fill targets through the manual-edit path.
pub(crate) fn apply(
    state: &AppState,
    principal: &AuthPrincipal,
    plan_id: &str,
) -> Result<Applied, (StatusCode, String)> {
    if principal.anonymous || !principal.permissions.send_commands {
        return Err((
            StatusCode::FORBIDDEN,
            "Applying a plan needs permission to send commands.".into(),
        ));
    }
    if let Some(reason) = apply_refusal(state) {
        return Err((StatusCode::CONFLICT, reason));
    }
    let plan = rt(state)
        .inner
        .lock()
        .unwrap()
        .last_plan
        .clone()
        .ok_or((StatusCode::CONFLICT, "Compute a plan first.".to_string()))?;
    if plan.id != plan_id {
        return Err((
            StatusCode::CONFLICT,
            "That plan is no longer the latest: review the new plan.".into(),
        ));
    }
    plan_refusal(state, &plan, now_ms()).map_err(|e| (StatusCode::CONFLICT, e))?;
    let now = now_ms();
    let fresh = prepare(state)?;
    if fresh.hash != plan.inputs_hash {
        return Err((StatusCode::CONFLICT, "The settings, weather, vehicle or limits changed since this plan was computed: compute it again.".into()));
    }
    let previous = current_targets(state);
    let mut cfg = state.fill_targets.lock().unwrap().clone();
    cfg.nitrous.target_mass_kg = plan.solution.fill_mass_kg as f32;
    cfg.nitrous.target_pressure_psi = plan.solution.supercharge_psi as f32;
    let saved = crate::web::save_fill_targets(state, cfg)?;
    let applied = Applied {
        plan: plan.clone(),
        applied_ms: now,
        applied_by: actor(principal),
        previous_targets: previous,
        new_targets: Targets {
            nitrous_target_mass_kg: f64::from(saved.nitrous.target_mass_kg),
            nitrous_target_pressure_psi: f64::from(saved.nitrous.target_pressure_psi),
        },
    };
    let who = applied
        .applied_by
        .clone()
        .unwrap_or_else(|| "unknown".into());
    let text = format!(
        "Apogee plan applied by {who}: N2O fill target {:.2} -> {:.2} kg, supercharge {:.0} -> {:.0} psi for {:.0} m ({:.0} ft) AGL; predicted {:.0} m ({:.0}..{:.0}), {} weather, plan {}.",
        previous.nitrous_target_mass_kg,
        applied.new_targets.nitrous_target_mass_kg,
        previous.nitrous_target_pressure_psi,
        applied.new_targets.nitrous_target_pressure_psi,
        plan.solution.target_apogee_m,
        plan.solution.target_apogee_m / FT,
        plan.solution.apogee_m,
        plan.solution.apogee_band_m[0],
        plan.solution.apogee_band_m[1],
        plan.weather.provider,
        plan.id,
    );
    log::info!("{text}");
    crate::web::persist_message_db_only(state, text);
    let mut inner = rt(state).inner.lock().unwrap();
    if let Some(dir) = inner.data_dir.clone() {
        let _ = write_json(&dir, APPLIED_FILE, &applied);
        let _ = append_log(
            &dir,
            &json!({"event": "applied", "at_ms": now, "by": applied.applied_by, "applied": applied}),
        );
    }
    inner.applied = Some(applied.clone());
    Ok(applied)
}
