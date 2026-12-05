//! One prediction run: plain serde inputs and a versioned model in, plain
//! serde outputs out. The station's background predictor and the
//! `flight-predict` CLI call [`run`] with the same types.
//!
//! - `pre_fill_targets`: the fill mass target for the target apogee (at the
//!   given supercharge, which is the pressure target), with its flight.
//! - `post_fill_estimate`: the apogee and landing zone the loaded fill gives
//!   (actual mass, tank pressure and temperature). Both carry a small Monte
//!   Carlo (wind and motor impulse) for the bands and the 95 % landing ellipse.
//!   The motor model runs once per run, never per telemetry packet.
//! - `post_landing`: where the rocket is (`drift`): the rocket GPS while it is
//!   fresh, else a surface-wind drift from the last good fix.
//! - `in_flight`: the path predictor (`inflight::Predictor`) does the
//!   per-packet work; a run in this stage only carries the landing area.
use crate::flight::{self, Config};
use crate::geo::{Ellipse, Origin, Rng, round};
use crate::motor::{self, MotorFit};
use crate::weather::{Site, Snapshot};
use crate::{drift, flight::fly};
use serde::{Deserialize, Serialize};

pub const MODEL_FORMAT: &str = "seds.flight_predictor.model";
pub const MODEL_VERSION: u32 = 1;
pub const RESULT_FORMAT: &str = "seds.flight_predictor.result";
pub const LABEL: &str = "Prediction (model estimate, not a measurement)";
const CHI2_95: f64 = 5.991;
const MAX_SAMPLES: u32 = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Before the fill: the fill mass and pressure targets for the target apogee.
    #[default]
    PreFillTargets,
    /// After the fill, before the fire: the apogee the loaded fill gives.
    PostFillEstimate,
    /// In flight (the path predictor, `inflight`); a run here carries the landing area.
    InFlight,
    /// After landing: where the rocket is (`drift`).
    PostLanding,
}

/// The model a run flies. The station exports its own (`GET
/// /api/live_prediction/model`): its vehicle, its motor fit and tank.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Model {
    pub format: String,
    pub version: u32,
    /// Where the model came from (e.g. "GroundStation26 export 2026-12-05").
    pub source: String,
    pub vehicle: Config,
    pub motor_fit: MotorFit,
    pub tank_volume_l: f64,
    /// The largest fill the solver may pick (kg).
    pub max_fill_kg: f64,
    /// Flight model step (s).
    pub dt_s: f64,
    /// 1σ of the surface wind speed (fraction) and direction (deg) in the Monte Carlo.
    pub wind_sigma_rel: f64,
    pub wind_dir_sigma_deg: f64,
}

impl Default for Model {
    fn default() -> Self {
        let vehicle = Config::reference();
        Self {
            format: MODEL_FORMAT.into(),
            version: MODEL_VERSION,
            source: "flight_predictor reference (committed vehicle and 2026-11-16 fire)".into(),
            vehicle,
            motor_fit: MotorFit::fit(&[motor::FitPoint::reference()]),
            tank_volume_l: crate::DEFAULT_TANK_VOLUME_L,
            max_fill_kg: 10.0,
            dt_s: 0.01,
            wind_sigma_rel: 0.25,
            wind_dir_sigma_deg: 20.0,
        }
    }
}

impl Model {
    /// Refuses a model of another format or a newer version.
    pub fn check(&self) -> Result<(), String> {
        if self.format != MODEL_FORMAT {
            return Err(format!(
                "Not a flight predictor model (format {:?}).",
                self.format
            ));
        }
        if self.version == 0 || self.version > MODEL_VERSION {
            return Err(format!(
                "Model version {} is not supported (this predictor reads up to {MODEL_VERSION}).",
                self.version
            ));
        }
        Ok(())
    }
}

/// What the rocket's last fix and the post-landing estimate need.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Recovery {
    pub last_fix: Option<drift::Fix>,
    /// The station's rocket-position staleness threshold (ms).
    pub stale_after_ms: i64,
    /// The loss-of-signal prediction's landing (lat, lon, t_ms), if any.
    pub predicted_landing: Option<(f64, f64, i64)>,
}

/// Where one input came from and how old it was when the run used it: the
/// same snapshot drives the computation and what viewers see.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputSource {
    /// e.g. "forecast (Open-Meteo)", "manual entry", "loadcell (calibrated fill mass)",
    /// "not available".
    pub source: String,
    pub age_s: Option<f64>,
    /// The assumption the model makes when the value is missing.
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Inputs {
    pub stage: Stage,
    /// Station clock (ms): stamps the result, ages the fixes.
    pub now_ms: i64,
    pub site: Site,
    pub weather: Snapshot,
    /// N₂O temperature (°C).
    pub tank_temp_c: f64,
    /// The fill on board now (kg), if known.
    pub fill_kg: Option<f64>,
    /// Supercharge (tank) pressure (psig): the pressure target and the
    /// pressure the current fill flies.
    pub supercharge_psi: f64,
    pub target_apogee_m: Option<f64>,
    pub samples: u32,
    pub seed: u64,
    pub recovery: Recovery,
    /// Per input name (`fill_kg`, `supercharge_psi`, `tank_temp_c`, `weather`,
    /// `winds_aloft`, ...): its source and age.
    pub sources: std::collections::BTreeMap<String, InputSource>,
    /// The weather's sources in detail (surface values and winds-aloft layers
    /// each with source and age, the source states): what the station's
    /// precedence chose (`sources::resolve`). None: the snapshot as given.
    pub weather_detail: Option<crate::sources::WeatherDetail>,
}

impl Default for Inputs {
    fn default() -> Self {
        let site = Site {
            lat_deg: 0.0,
            lon_deg: 0.0,
            alt_msl_m: 0.0,
        };
        Self {
            stage: Stage::PreFillTargets,
            now_ms: 0,
            weather: Snapshot::calm(site),
            site,
            tank_temp_c: 15.0,
            fill_kg: None,
            supercharge_psi: 750.0,
            target_apogee_m: None,
            samples: 40,
            seed: 1,
            recovery: Recovery::default(),
            sources: Default::default(),
            weather_detail: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Band {
    pub p05: f64,
    pub p95: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LandingZone {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub semi_major_m: f64,
    pub semi_minor_m: f64,
    pub major_bearing_deg: f64,
    pub confidence: f64,
    /// `[lat, lon]` ring.
    pub polygon: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FlightPrediction {
    pub fill_kg: f64,
    pub supercharge_psi: f64,
    pub apogee_m: f64,
    pub apogee_band_m: Option<Band>,
    pub time_to_apogee_s: f64,
    pub max_speed_mps: f64,
    pub rail_exit_mps: f64,
    /// The nominal landing (lat, lon) and its drift from the pad.
    pub landing_lat_deg: f64,
    pub landing_lon_deg: f64,
    pub drift_m: f64,
    pub drift_bearing_deg: f64,
    pub landing_zone: Option<LandingZone>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Targets {
    pub target_apogee_m: f64,
    pub fill_mass_kg: f64,
    pub pressure_psi: f64,
    pub reachable: bool,
    pub flight: FlightPrediction,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LandingArea {
    pub source: String,
    pub source_label: String,
    pub estimate: drift::Estimate,
    pub polygon: Vec<[f64; 2]>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Output {
    pub format: String,
    pub model_version: u32,
    pub model_source: String,
    pub stage: Stage,
    pub created_ms: i64,
    /// Always true: a model estimate, never a measurement or simulated telemetry.
    pub predicted: bool,
    pub label: String,
    pub targets: Option<Targets>,
    pub current_fill: Option<FlightPrediction>,
    pub landing_area: Option<LandingArea>,
    pub warnings: Vec<String>,
}

fn landing_of(origin: &Origin, drift_m: f64, bearing_deg: f64) -> (f64, f64) {
    let b = bearing_deg.to_radians();
    origin.lat_lon(drift_m * b.sin(), drift_m * b.cos())
}

fn fly_fill(
    model: &Model,
    inputs: &Inputs,
    weather: &Snapshot,
    fill_kg: f64,
    impulse_factor: f64,
) -> flight::FlightResult {
    let fm = motor::motor_for_fill(
        &model.vehicle,
        &model.motor_fit,
        fill_kg,
        inputs.tank_temp_c,
        inputs.supercharge_psi,
        model.tank_volume_l,
        impulse_factor,
    );
    let env = weather.environment(
        model.vehicle.environment.wind_shear_exponent,
        model.vehicle.environment.wind_profile_cap,
    );
    fly(&model.vehicle, &env, &fm.motor, model.dt_s)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let x = p * (sorted.len() - 1) as f64;
    let (i, f) = (x.floor() as usize, x - x.floor());
    let j = (i + 1).min(sorted.len() - 1);
    sorted[i] + (sorted[j] - sorted[i]) * f
}

/// The flight of `fill_kg` with its Monte Carlo bands.
pub fn flight_for(model: &Model, inputs: &Inputs, fill_kg: f64) -> FlightPrediction {
    let origin = Origin {
        lat_deg: inputs.site.lat_deg,
        lon_deg: inputs.site.lon_deg,
        alt_msl_m: inputs.site.alt_msl_m,
    };
    let nominal = fly_fill(model, inputs, &inputs.weather, fill_kg, 1.0);
    let (lat, lon) = landing_of(&origin, nominal.drift_m, nominal.drift_bearing_deg);
    let sigma_rel = motor::motor_for_fill(
        &model.vehicle,
        &model.motor_fit,
        fill_kg,
        inputs.tank_temp_c,
        inputs.supercharge_psi,
        model.tank_volume_l,
        1.0,
    )
    .sigma_rel;
    let samples = inputs.samples.min(MAX_SAMPLES);
    let mut rng = Rng::new(inputs.seed);
    let mut apogees = Vec::new();
    let mut points = Vec::new();
    for _ in 0..samples {
        let mut w = inputs.weather.clone();
        w.wind_mps = (w.wind_mps * (1.0 + model.wind_sigma_rel * rng.normal())).max(0.0);
        w.wind_from_deg =
            (w.wind_from_deg + model.wind_dir_sigma_deg * rng.normal()).rem_euclid(360.0);
        let k = (1.0 + sigma_rel * rng.normal()).max(0.5);
        let r = fly_fill(model, inputs, &w, fill_kg, k);
        apogees.push(r.apogee_m);
        let b = r.drift_bearing_deg.to_radians();
        points.push((r.drift_m * b.sin(), r.drift_m * b.cos()));
    }
    apogees.sort_by(f64::total_cmp);
    let band = (apogees.len() >= 3).then(|| Band {
        p05: round(percentile(&apogees, 0.05), 1),
        p95: round(percentile(&apogees, 0.95), 1),
    });
    let zone = Ellipse::of(&points, CHI2_95).map(|el| {
        let (clat, clon) = origin.lat_lon(el.e, el.n);
        LandingZone {
            lat_deg: round(clat, 7),
            lon_deg: round(clon, 7),
            semi_major_m: round(el.semi_major_m, 1),
            semi_minor_m: round(el.semi_minor_m, 1),
            major_bearing_deg: round(el.major_bearing_deg, 1),
            confidence: 0.95,
            polygon: el.polygon(&origin, 48),
        }
    });
    FlightPrediction {
        fill_kg: round(fill_kg, 3),
        supercharge_psi: round(inputs.supercharge_psi, 1),
        apogee_m: round(nominal.apogee_m, 1),
        apogee_band_m: band,
        time_to_apogee_s: round(nominal.apogee_s, 2),
        max_speed_mps: round(nominal.max_speed_mps, 1),
        rail_exit_mps: round(nominal.rail_exit_mps, 1),
        landing_lat_deg: round(lat, 7),
        landing_lon_deg: round(lon, 7),
        drift_m: round(nominal.drift_m, 1),
        drift_bearing_deg: round(nominal.drift_bearing_deg, 1),
        landing_zone: zone,
    }
}

/// The fill reaching `target_m` at the inputs' supercharge (bisection on the
/// nominal flight), and whether the model's fill range reaches it.
pub fn fill_for_apogee(model: &Model, inputs: &Inputs, target_m: f64) -> (f64, bool) {
    let apogee = |fill: f64| fly_fill(model, inputs, &inputs.weather, fill, 1.0).apogee_m;
    let (mut lo, mut hi) = (0.5, model.max_fill_kg.max(1.0));
    if apogee(hi) < target_m {
        return (hi, false);
    }
    if apogee(lo) > target_m {
        return (lo, false);
    }
    for _ in 0..30 {
        let mid = 0.5 * (lo + hi);
        if apogee(mid) < target_m {
            lo = mid;
        } else {
            hi = mid;
        }
        if hi - lo < 0.005 {
            break;
        }
    }
    (0.5 * (lo + hi), true)
}

/// The landing area now (post landing, or any stage with a last fix).
pub fn landing_area(inputs: &Inputs) -> Option<LandingArea> {
    let r = &inputs.recovery;
    let wind = drift::Wind {
        mps: inputs.weather.wind_mps,
        from_deg: inputs.weather.wind_from_deg,
    };
    let estimate = drift::estimate(
        r.last_fix.clone(),
        inputs.now_ms,
        r.stale_after_ms,
        wind,
        inputs.site.alt_msl_m,
        r.predicted_landing,
    )?;
    Some(LandingArea {
        source: estimate.source_kind().into(),
        source_label: estimate.source_label(),
        polygon: drift::circle(estimate.lat_deg, estimate.lon_deg, estimate.radius_m, 48),
        estimate,
    })
}

/// One prediction run.
pub fn run(model: &Model, inputs: &Inputs) -> Result<Output, String> {
    model.check()?;
    let mut warnings = Vec::new();
    let (targets, current_fill, landing) = match inputs.stage {
        Stage::PreFillTargets => {
            let Some(target) = inputs.target_apogee_m else {
                return Err("A target apogee is needed for the fill targets.".into());
            };
            let (fill, reachable) = fill_for_apogee(model, inputs, target);
            if !reachable {
                warnings.push(format!(
                    "The model's fill range (0.5–{:.1} kg at {:.0} psi) does not reach {target:.0} m: the closest fill is shown.",
                    model.max_fill_kg, inputs.supercharge_psi
                ));
            }
            let targets = Targets {
                target_apogee_m: target,
                fill_mass_kg: round(fill, 2),
                pressure_psi: round(inputs.supercharge_psi, 1),
                reachable,
                flight: flight_for(model, inputs, fill),
            };
            (Some(targets), None, None)
        }
        Stage::PostFillEstimate => {
            let Some(fill) = inputs.fill_kg.filter(|f| *f > 0.2) else {
                return Err("No loaded fill mass: nothing to estimate.".into());
            };
            (None, Some(flight_for(model, inputs, fill)), None)
        }
        Stage::InFlight | Stage::PostLanding => (None, None, landing_area(inputs)),
    };
    Ok(Output {
        format: RESULT_FORMAT.into(),
        model_version: model.version,
        model_source: model.source.clone(),
        stage: inputs.stage,
        created_ms: inputs.now_ms,
        predicted: true,
        label: LABEL.into(),
        targets,
        current_fill,
        landing_area: landing,
        warnings,
    })
}
