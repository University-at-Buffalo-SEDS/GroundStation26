//! In-flight predicted path, refined per telemetry sample
//! (docs/flight-predictor.md, "In flight").
//!
//! [`Predictor::update`] takes the newest rocket state and flies only what is
//! ahead of it with a coarse, bounded integration: a point-mass coast to
//! apogee (when still climbing), then the drogue and main descents drifting
//! with the wind, to the ground. The vehicle, the environment and the aero are
//! built once per predictor and reused by every update. Each path starts at
//! the sample's own state (time, position), so a viewer joins it to the flown
//! track without a gap; the real track always wins behind that point.
use crate::flight::{self, DescentScale, DescentStart, Environment, Trace};
use crate::geo::{Origin, round};
use crate::predict::Model;
use crate::weather::{Site, Snapshot};
use serde::{Deserialize, Serialize};

/// Coast integration step (s) and the descent step (s).
const COAST_DT_S: f64 = 0.05;
const DESCENT_DT_S: f64 = 0.1;
/// A path point every this long (s) while coasting / descending.
const COAST_EVERY_S: f64 = 0.5;
const DESCENT_EVERY_S: f64 = 2.0;
/// No coast runs longer than this (s): bounds an update's work.
const MAX_COAST_S: f64 = 60.0;

/// The rocket's phase as the station knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Motor burning or coasting up (no canopy).
    Ascent,
    Drogue,
    Main,
    Landed,
}

/// One rocket state (station clock ms; velocity m/s, east/north/up).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub t_ms: i64,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_msl_m: f64,
    pub ve_mps: f64,
    pub vn_mps: f64,
    pub vu_mps: f64,
    pub phase: Phase,
}

/// A predicted path point: station clock ms, WGS-84 degrees, metres MSL.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PathPoint {
    pub t_ms: i64,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_msl_m: f64,
    /// `ascent`, `drogue`, `main` or `landed`.
    pub phase: String,
}

/// A predicted event (`apogee`, `drogue`, `main`, `landing`) where the model places it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PathEvent {
    pub kind: String,
    pub t_ms: i64,
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_msl_m: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prediction {
    /// The sample this prediction starts from (`path[0]` is that state).
    pub from_t_ms: i64,
    pub path: Vec<PathPoint>,
    pub events: Vec<PathEvent>,
    pub apogee_m_agl: Option<f64>,
    pub landing: Option<PathEvent>,
    pub predicted: bool,
}

pub struct Predictor {
    cfg: flight::Config,
    env: Environment,
    origin: Origin,
    mass_kg: f64,
}

impl Predictor {
    /// One predictor per flight: the model's vehicle over the site and weather.
    pub fn new(model: &Model, site: Site, weather: &Snapshot) -> Self {
        let cfg = model.vehicle.clone();
        let env = weather.environment(
            cfg.environment.wind_shear_exponent,
            cfg.environment.wind_profile_cap,
        );
        Self {
            mass_kg: cfg.vehicle.dry_mass_kg,
            cfg,
            env,
            origin: Origin {
                lat_deg: site.lat_deg,
                lon_deg: site.lon_deg,
                alt_msl_m: site.alt_msl_m,
            },
        }
    }

    /// Flies the next updates through `weather` (the blended profile of the
    /// moment: flight-track winds, gated barometer). Cheap: the environment
    /// only, the vehicle and aero stay.
    pub fn set_weather(&mut self, weather: &Snapshot) {
        self.env = weather.environment(
            self.cfg.environment.wind_shear_exponent,
            self.cfg.environment.wind_profile_cap,
        );
    }

    /// The environment the updates fly (the barometer fusion converts with it).
    pub fn environment(&self) -> &Environment {
        &self.env
    }

    /// The motor's burn time (s) from the model's thrust curve.
    pub fn burn_s(&self) -> f64 {
        flight::Motor::from_config(&self.cfg.motor, flight::THRUST_CSV).burn_s()
    }

    fn point(&self, t_ms: i64, e: f64, n: f64, h: f64, phase: &'static str) -> PathPoint {
        let (lat, lon) = self.origin.lat_lon(e, n);
        PathPoint {
            t_ms,
            lat_deg: round(lat, 7),
            lon_deg: round(lon, 7),
            alt_msl_m: round(self.origin.alt_msl_m + h.max(0.0), 1),
            phase: phase.into(),
        }
    }

    fn event(&self, kind: &'static str, p: &PathPoint) -> PathEvent {
        PathEvent {
            kind: kind.into(),
            t_ms: p.t_ms,
            lat_deg: p.lat_deg,
            lon_deg: p.lon_deg,
            alt_msl_m: p.alt_msl_m,
        }
    }

    /// The path ahead of `s`, to the ground.
    pub fn update(&mut self, s: &Sample) -> Prediction {
        let (e0, n0) = self.origin.en(s.lat_deg, s.lon_deg);
        let h0 = s.alt_msl_m - self.origin.alt_msl_m;
        let mut path = vec![self.point(s.t_ms, e0, n0, h0, phase_name(s.phase))];
        let mut events = Vec::new();
        let mut apogee = None;
        if s.phase == Phase::Landed || h0 <= 0.5 {
            let landing = self.event("landing", &path[0]);
            return Prediction {
                from_t_ms: s.t_ms,
                path,
                events: vec![landing.clone()],
                apogee_m_agl: None,
                landing: Some(landing),
                predicted: true,
            };
        }
        let (mut e, mut n, mut h, mut t) = (e0, n0, h0, 0.0_f64);
        let mut drogue_in = None;
        let mut main_open = s.phase == Phase::Main;
        if s.phase == Phase::Ascent {
            let (mut pos, mut vel) = ([e0, n0, h0], [s.ve_mps, s.vn_mps, s.vu_mps]);
            while vel[2] > 0.0 && t < MAX_COAST_S {
                let (p, v, dt) = flight::coast_to_apogee(
                    &self.cfg,
                    &self.env,
                    self.mass_kg,
                    pos,
                    vel,
                    COAST_DT_S,
                    COAST_EVERY_S,
                );
                if dt <= 0.0 {
                    break;
                }
                (pos, vel) = (p, v);
                t += dt;
                path.push(self.point(
                    s.t_ms + (t * 1000.0) as i64,
                    pos[0],
                    pos[1],
                    pos[2],
                    "ascent",
                ));
            }
            (e, n, h) = (pos[0], pos[1], pos[2]);
            apogee = Some(round(h, 1));
            let last = path.last().unwrap().clone();
            events.push(self.event("apogee", &last));
            drogue_in = Some(self.cfg.recovery.drogue_delay_after_apogee_s);
            main_open = false;
        }
        let mut trace = Trace::new(COAST_EVERY_S, DESCENT_EVERY_S);
        trace.t_offset = 0.0;
        let end = flight::descend(
            &self.cfg,
            &self.env,
            DescentStart {
                e,
                n,
                h,
                t,
                drogue_in_s: drogue_in,
                main_open,
            },
            DescentScale::default(),
            DESCENT_DT_S,
            Some(&mut trace),
        );
        for p in &trace.points {
            if p.t <= t {
                continue;
            }
            let phase = match p.phase {
                "main" => "main",
                "landed" => "landed",
                _ => "drogue",
            };
            path.push(self.point(
                s.t_ms + (p.t * 1000.0) as i64,
                p.pos[0],
                p.pos[1],
                p.pos[2],
                phase,
            ));
        }
        for (kind, et, pos) in &trace.events {
            let kind = match *kind {
                "drogue" => "drogue",
                "main" => "main",
                _ => continue,
            };
            let p = self.point(s.t_ms + (et * 1000.0) as i64, pos[0], pos[1], pos[2], kind);
            events.push(self.event(kind, &p));
        }
        let ground = self.point(
            s.t_ms + (end.t * 1000.0) as i64,
            end.e,
            end.n,
            0.0,
            "landed",
        );
        let landing = self.event("landing", &ground);
        if path.last().is_none_or(|p| p.t_ms < ground.t_ms) {
            path.push(ground);
        }
        events.push(landing.clone());
        events.sort_by_key(|e| e.t_ms);
        Prediction {
            from_t_ms: s.t_ms,
            path,
            events,
            apogee_m_agl: apogee,
            landing: Some(landing),
            predicted: true,
        }
    }
}

fn phase_name(p: Phase) -> &'static str {
    match p {
        Phase::Ascent => "ascent",
        Phase::Drogue => "drogue",
        Phase::Main => "main",
        Phase::Landed => "landed",
    }
}
