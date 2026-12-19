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
use crate::band::{self, ApogeeBand, Spread};
use crate::flight::{self, AscentState, DescentScale, DescentStart, Environment, Motor, Trace};
use crate::geo::{Origin, round};
use crate::predict::Model;
use crate::weather::{Site, Snapshot};
use serde::{Deserialize, Serialize};

/// Coast integration step (s) and the descent step (s).
const COAST_DT_S: f64 = 0.05;
/// The integration step (s) while the motor burns.
const BOOST_DT_S: f64 = 0.02;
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
    motor: Motor,
    motor_label: String,
    liftoff_tb_s: f64,
    /// How the thrust follows the back-pressure with altitude, in words
    /// (None: no nozzle exit area known, no correction).
    back_pressure: Option<String>,
}

/// The thrust's back-pressure correction with altitude,
/// F(h) = F_pad + (p_pad − p_ambient(h)) · A_exit, applied through
/// [`Motor::thrust_at`]. A physics motor carries its own exit area and the
/// pad pressure its curve was computed at; a measured or scaled curve gets
/// the exit area from its nozzle exit diameter (the vehicle model's) and the
/// pad pressure of the environment flown, so its curve counts as the pad
/// thrust. Without an exit diameter nothing is corrected and the reason is
/// returned.
// TODO(back-pressure): a motor with no exit diameter flies its curve
// unchanged; supply `exit_d` (or `exit_area_m2` and `pa_ref`) to correct it.
pub fn with_back_pressure(mut motor: Motor, env: &Environment) -> (Motor, Option<String>) {
    if motor.exit_area_m2 > 0.0 && motor.pa_ref > 0.0 {
        let text = format!(
            "nozzle exit {:.0} cm² (motor model), pad {:.1} kPa",
            motor.exit_area_m2 * 1e4,
            motor.pa_ref / 1000.0
        );
        return (motor, Some(text));
    }
    if motor.exit_d > 0.0 {
        let (_, p_pad, ..) = flight::atmosphere(env.site_msl_m, env.temp_offset_k, env.p_sl_pa);
        motor.exit_area_m2 = std::f64::consts::PI / 4.0 * motor.exit_d * motor.exit_d;
        motor.pa_ref = p_pad;
        let text = format!(
            "nozzle exit {:.0} mm (vehicle model), pad {:.1} kPa; the curve counts as the pad thrust",
            motor.exit_d * 1000.0,
            p_pad / 1000.0
        );
        return (motor, Some(text));
    }
    (motor, None)
}

/// The burn as measured at a sample: what the path flies through the rest of
/// the burn (from [`crate::boost::BoostTracker::boost`]).
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Boost {
    /// Motor time at the sample (s from ignition).
    pub motor_time_s: f64,
    /// The measured thrust over the motor model's (1: the model as it is).
    pub thrust_factor: f64,
    /// 1σ of that factor (a fraction): the band's thrust input.
    pub thrust_sigma: f64,
    /// `accelerometer` (the factor is measured) or `motor_model` (no accelerometer yet).
    pub thrust_source: &'static str,
}

/// 1σ of the rocket state a prediction starts from (the band's state inputs).
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct StateSigma {
    /// Altitude (m).
    pub alt_m: f64,
    /// Vertical rate (m/s).
    pub vu_mps: f64,
    /// Where these come from, in words.
    pub source: &'static str,
}

/// The drag coefficient's 1σ in flight (a fraction), as the ground band's
/// drag input (the vehicle model's Cd against OpenRocket, flight-predictor.md).
pub const DRAG_SIGMA: f64 = 0.08;

/// The live apogee: the predicted maximum altitude from the newest rocket
/// state, with its band. Advisory: a prediction, never a measurement.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LiveApogee {
    /// The sample's time (station clock ms): the prediction's data time.
    pub from_t_ms: i64,
    /// The predicted apogee (m above the site).
    pub apogee_m_agl: f64,
    /// The band: `confidence` (0.9), `low_m`, `high_m`, `sigma_m`, each input's share.
    pub band: ApogeeBand,
    /// `boost` (motor still burning), `coast` (climbing, burnt out) or
    /// `measured` (the climb has ended: the highest altitude reached).
    pub basis: String,
    /// When the model places apogee (station clock ms), while climbing.
    pub apogee_t_ms: Option<i64>,
    /// Seconds from the sample to that apogee.
    pub time_to_apogee_s: Option<f64>,
    /// The motor the burn was flown on (its label) and the burn as measured.
    pub motor: String,
    /// The thrust's back-pressure correction with altitude (None: none).
    pub back_pressure: Option<String>,
    pub boost: Option<Boost>,
    pub predicted: bool,
}

impl Predictor {
    /// One predictor per flight: the model's vehicle over the site and weather.
    pub fn new(model: &Model, site: Site, weather: &Snapshot) -> Self {
        let cfg = model.vehicle.clone();
        let env = weather.environment(
            cfg.environment.wind_shear_exponent,
            cfg.environment.wind_profile_cap,
        );
        let (motor, back_pressure) =
            with_back_pressure(Motor::from_config(&cfg.motor, flight::THRUST_CSV), &env);
        let mut p = Self {
            liftoff_tb_s: 0.0,
            back_pressure,
            motor,
            motor_label: "vehicle model motor".into(),
            cfg,
            env,
            origin: Origin {
                lat_deg: site.lat_deg,
                lon_deg: site.lon_deg,
                alt_msl_m: site.alt_msl_m,
            },
        };
        p.liftoff_tb_s = flight::liftoff_motor_time(&p.cfg, &p.env, &p.motor);
        p
    }

    /// The hook for a better motor: the burn the path flies from now on (the
    /// station's predicted motor for the loaded fill; a refined motor model
    /// when one is supplied). `label` says which, in the outputs.
    pub fn set_motor(&mut self, motor: Motor, label: impl Into<String>) {
        if motor.t.len() < 2 || motor.impulse <= 0.0 {
            return;
        }
        let (motor, back_pressure) = with_back_pressure(motor, &self.env);
        self.motor = motor;
        self.back_pressure = back_pressure;
        self.motor_label = label.into();
        self.liftoff_tb_s = flight::liftoff_motor_time(&self.cfg, &self.env, &self.motor);
    }

    /// The motor the burn is flown on, and its label.
    pub fn motor(&self) -> (&Motor, &str) {
        (&self.motor, &self.motor_label)
    }

    /// The back-pressure correction the burn flies, in words (None: none).
    pub fn back_pressure(&self) -> Option<&str> {
        self.back_pressure.as_deref()
    }

    /// The vehicle model the predictor flies.
    pub fn config(&self) -> &flight::Config {
        &self.cfg
    }

    /// The motor time (s from ignition) at liftoff, the flight model's.
    pub fn liftoff_motor_time_s(&self) -> f64 {
        self.liftoff_tb_s
    }

    /// The vehicle's mass at motor time `tb` (kg).
    pub fn mass_at(&self, tb: f64) -> f64 {
        self.cfg.vehicle.dry_mass_kg
            + flight::prop_on_board(&self.cfg, &self.motor, tb.min(self.motor.burn_s()))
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

    /// The motor's burn time (s) from the thrust curve flown.
    pub fn burn_s(&self) -> f64 {
        self.motor.burn_s()
    }

    /// The measured thrust over the model's at motor time `tb`: the axial
    /// specific force `f_axial` (m/s², the accelerometer's) times the mass,
    /// plus the drag at `speed_mps` and `h_agl_m`, over the model's thrust
    /// there. None while the model's thrust is under a quarter of its peak
    /// (the start and the tail-off say little), or for a nonsensical reading.
    pub fn thrust_ratio(&self, tb: f64, f_axial: f64, speed_mps: f64, h_agl_m: f64) -> Option<f64> {
        let peak = self.motor.f.iter().cloned().fold(0.0, f64::max);
        let (_, p_air, rho, a_snd, mu) = flight::atmosphere(
            self.env.site_msl_m + h_agl_m.max(0.0),
            self.env.temp_offset_k,
            self.env.p_sl_pa,
        );
        let model = self.motor.thrust_at(tb, p_air);
        if !(f_axial.is_finite() && speed_mps.is_finite()) || model < 0.25 * peak {
            return None;
        }
        let (aref, len) = flight::reference_area_length(&self.cfg);
        let v = speed_mps.max(0.0);
        let cd = flight::drag_coefficient_with(
            &self.cfg,
            self.motor.exit_d,
            v / a_snd,
            rho * v.max(0.1) * len / mu,
            true,
        );
        let thrust = self.mass_at(tb) * f_axial + 0.5 * rho * v * v * cd * aref;
        Some(thrust / model)
    }

    /// Seconds from liftoff for the vertical rate to reach `vu_mps` on the
    /// model's burn (no drag; a liftoff time from a climb-rate crossing when
    /// no accelerometer shows it).
    pub fn time_to_climb_rate(&self, vu_mps: f64) -> f64 {
        let g = flight::gravity(self.env.site_lat_deg, self.env.site_msl_m);
        let (mut v, mut t) = (0.0, 0.0);
        while v < vu_mps && t < 5.0 {
            let tb = self.liftoff_tb_s + t;
            v += (self.motor.thrust(tb) / self.mass_at(tb) - g) * 0.005;
            t += 0.005;
        }
        t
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

    /// The path ahead of `s`, to the ground (no burn left).
    pub fn update(&mut self, s: &Sample) -> Prediction {
        self.update_with(s, None)
    }

    /// The climb from `s` to its apogee: through the rest of the burn when
    /// `boost` says it burns, then the coast. Calls `each` every
    /// [`COAST_EVERY_S`] with (seconds from `s`, position).
    fn climb(
        &self,
        s: &Sample,
        boost: Option<&Boost>,
        thrust_k: f64,
        cd_scale: f64,
        vu_offset: f64,
        mut each: impl FnMut(f64, [f64; 3]),
    ) -> ([f64; 3], f64) {
        let (e0, n0) = self.origin.en(s.lat_deg, s.lon_deg);
        let h0 = s.alt_msl_m - self.origin.alt_msl_m;
        let tb0 = boost.map_or(f64::INFINITY, |b| b.motor_time_s);
        let k = boost.map_or(1.0, |b| b.thrust_factor) * thrust_k;
        let mut st = AscentState {
            pos: [e0, n0, h0],
            vel: [s.ve_mps, s.vn_mps, s.vu_mps + vu_offset],
            tb: tb0,
        };
        let mut t = 0.0_f64;
        while t < MAX_COAST_S {
            let burning = st.tb < self.motor.burn_s();
            if !burning && st.vel[2] <= 0.0 {
                break;
            }
            let dt = if burning { BOOST_DT_S } else { COAST_DT_S };
            let (next, flown) = flight::ascend(
                &self.cfg,
                &self.env,
                &self.motor,
                k,
                cd_scale,
                st,
                dt,
                COAST_EVERY_S,
            );
            if flown <= 0.0 {
                break;
            }
            st = next;
            t += flown;
            each(t, st.pos);
        }
        (st.pos, t)
    }

    /// The apogee alone from `s` (m above the site), for the band.
    fn apogee_from(
        &self,
        s: &Sample,
        boost: Option<&Boost>,
        k: f64,
        cd: f64,
        dvu: f64,
    ) -> (f64, f64) {
        let (pos, t) = self.climb(s, boost, k, cd, dvu, |_, _| {});
        (pos[2], t)
    }

    /// The live apogee from `s` with its band: the state's altitude and
    /// vertical rate (`sigma`), the drag ([`DRAG_SIGMA`]) and, while the motor
    /// burns, the thrust (`boost.thrust_sigma`), each flown at ±z·σ
    /// ([`band::compute`], 90 %). `highest_agl_m` is the highest altitude
    /// measured so far: no apogee is below it, and once the climb has ended
    /// (descending, or a canopy out) the apogee is that altitude, with the
    /// altitude's σ as its band.
    pub fn apogee(
        &self,
        s: &Sample,
        boost: Option<&Boost>,
        sigma: &StateSigma,
        highest_agl_m: Option<f64>,
    ) -> LiveApogee {
        let h0 = s.alt_msl_m - self.origin.alt_msl_m;
        let floor = highest_agl_m.unwrap_or(f64::NEG_INFINITY).max(h0);
        let burning = boost.is_some_and(|b| b.motor_time_s < self.motor.burn_s());
        let boost = boost.filter(|_| burning);
        let climbing = s.phase == Phase::Ascent && (burning || s.vu_mps > 0.0);
        let alt_spread = Spread::new("altitude", "Altitude now", sigma.alt_m, "m", sigma.source);
        let (nominal, t_apo, basis) = if climbing {
            let (a, t) = self.apogee_from(s, boost, 1.0, 1.0, 0.0);
            (a, Some(t), if burning { "boost" } else { "coast" })
        } else {
            (floor, None, "measured")
        };
        let mut spreads = vec![alt_spread];
        if climbing {
            spreads.push(Spread::new(
                "climb_rate",
                "Climb rate now",
                sigma.vu_mps,
                "m/s",
                sigma.source,
            ));
            spreads.push(Spread::new(
                "drag",
                "Drag",
                DRAG_SIGMA,
                "fraction",
                "vehicle model against OpenRocket",
            ));
            if let Some(b) = boost {
                spreads.push(Spread::new(
                    "thrust",
                    "Thrust (rest of the burn)",
                    b.thrust_sigma,
                    "fraction",
                    if b.thrust_source == "accelerometer" {
                        "motor model scaled to the measured acceleration"
                    } else {
                        "motor model (no accelerometer)"
                    },
                ));
            }
        }
        let mut fly = |key: &str, d: f64| -> f64 {
            match key {
                "altitude" => nominal + d,
                "climb_rate" => self.apogee_from(s, boost, 1.0, 1.0, d).0,
                "drag" => self.apogee_from(s, boost, 1.0, (1.0 + d).max(0.1), 0.0).0,
                "thrust" => self.apogee_from(s, boost, (1.0 + d).max(0.0), 1.0, 0.0).0,
                _ => nominal,
            }
        };
        let mut b = band::compute(&spreads, nominal, band::CONFIDENCE, &mut fly);
        // Nothing below what was measured: the floor lifts the apogee, and the
        // band's low end to the measured peak less its own altitude error
        // (the peak is a noisy reading too).
        let apogee = round(nominal.max(floor), 1);
        let z = band::z_for(band::CONFIDENCE);
        b.low_m = round(b.low_m.max(floor - z * sigma.alt_m).min(apogee), 1);
        b.high_m = round(b.high_m.max(apogee), 1);
        b.nominal_m = apogee;
        LiveApogee {
            from_t_ms: s.t_ms,
            apogee_m_agl: apogee,
            band: b,
            basis: basis.into(),
            apogee_t_ms: t_apo.map(|t| s.t_ms + (t * 1000.0) as i64),
            time_to_apogee_s: t_apo.map(|t| round(t, 1)),
            motor: self.motor_label.clone(),
            back_pressure: self.back_pressure.clone(),
            boost: boost.copied(),
            predicted: true,
        }
    }

    /// The path ahead of `s`, to the ground: through the rest of the burn
    /// first when `boost` says the motor still burns.
    pub fn update_with(&mut self, s: &Sample, boost: Option<&Boost>) -> Prediction {
        let (e0, n0) = self.origin.en(s.lat_deg, s.lon_deg);
        let h0 = s.alt_msl_m - self.origin.alt_msl_m;
        let mut path = vec![self.point(s.t_ms, e0, n0, h0, phase_name(s.phase))];
        let mut events = Vec::new();
        let mut apogee = None;
        let burning = boost.is_some_and(|b| b.motor_time_s < self.motor.burn_s());
        if s.phase == Phase::Landed || (h0 <= 0.5 && !burning) {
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
            let mut pts = Vec::new();
            let (pos, flown) = self.climb(s, boost, 1.0, 1.0, 0.0, |dt, p| pts.push((dt, p)));
            for (dt, p) in pts {
                path.push(self.point(s.t_ms + (dt * 1000.0) as i64, p[0], p[1], p[2], "ascent"));
            }
            t = flown;
            (e, n, h) = (pos[0], pos[1], pos[2]);
            apogee = Some(round(h.max(h0), 1));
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
