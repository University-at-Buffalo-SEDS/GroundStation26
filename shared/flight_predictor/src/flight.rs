//! Rust port of `tools/flight_profile/flightsim.py` (boost and coast to apogee)
//! plus a terminal-velocity descent for the landing drift.
//!
//! The ascent follows the Python model step for step (1 ms, the same
//! equations, gusts off) so the planner and the mock-flight generator agree;
//! `tests::reference_cases` checks them against fixtures/reference_cases.json.
use serde::{Deserialize, Serialize};

pub const G0: f64 = 9.80665;
const R_AIR: f64 = 287.05287;
const GAMMA: f64 = 1.4;
const R_EARTH: f64 = 6356766.0;

type V3 = [f64; 3];
type Q = [f64; 4];

// ------------------------------------------------------------ configuration

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Fins {
    pub count: f64,
    pub root_m: f64,
    pub tip_m: f64,
    pub span_m: f64,
    pub thickness_m: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Vehicle {
    pub length_m: f64,
    pub diameter_m: f64,
    pub dry_mass_kg: f64,
    pub nose_length_m: f64,
    pub fins: Fins,
    pub surface_roughness_m: f64,
    pub cn_alpha_per_rad: f64,
    pub static_margin_cal: f64,
    pub pitch_inertia_factor: f64,
    pub roll_rate_dps_per_mps: f64,
    pub roll_damping_length_m: f64,
    #[serde(default = "ccw")]
    pub roll_direction: String,
    /// Aft diameter of a boattail: base drag acts on this area, not the body's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boattail_aft_diameter_m: Option<f64>,
}
fn ccw() -> String {
    "ccw".into()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AeroCfg {
    pub protuberance_factor: f64,
    pub cd_extra: f64,
    pub transonic_wave_cd: f64,
    pub transonic_mach_start: f64,
    #[serde(default = "one")]
    pub cd_scale: f64,
    /// Learned drag multiplier against Mach: (Mach, multiplier) ascending,
    /// linear between points and flat outside (docs/model-learning.md). Empty:
    /// the build-up as it is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cd_mach: Vec<[f64; 2]>,
}
fn one() -> f64 {
    1.0
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct LaunchCfg {
    pub rail_length_m: f64,
    pub tilt_deg: f64,
    pub azimuth_deg: f64,
    /// Coulomb friction coefficient of the rail buttons on the rail: the friction force is this times
    /// the load across the rail ([`rail_normal_accel`]), only while on the launcher.
    #[serde(default)]
    pub rail_friction: f64,
}

/// The load per kg the rail buttons carry while on the launcher: the weight's component across the
/// rail plus the aerodynamic normal force of the cross-flow (the CNa force of the free flight, capped
/// at 15 deg), as a magnitude. Mirrored in tools/flight_profile/flightsim.py `rail_normal_accel` and
/// FirmwareSimulator native_plant.rs.
pub fn rail_normal_accel(
    rail_dir: [f64; 3],
    g: f64,
    vair: [f64; 3],
    qd: f64,
    aref: f64,
    cna: f64,
    mass: f64,
) -> f64 {
    let gpar = -g * rail_dir[2];
    let mut load = [
        -gpar * rail_dir[0],
        -gpar * rail_dir[1],
        -g - gpar * rail_dir[2],
    ];
    let vmag = norm(vair);
    if vmag > 0.5 {
        let vh = [vair[0] / vmag, vair[1] / vmag, vair[2] / vmag];
        let du = dot(rail_dir, vh);
        let nperp = [
            rail_dir[0] - du * vh[0],
            rail_dir[1] - du * vh[1],
            rail_dir[2] - du * vh[2],
        ];
        let sin_a = norm(nperp);
        let lim = 15.0_f64.to_radians().sin();
        let ks = if sin_a > lim {
            (lim / sin_a).min(1.0)
        } else {
            1.0
        };
        let fa = [0, 1, 2].map(|i| qd * aref * cna * nperp[i] * ks / mass);
        let fa_par = dot(fa, rail_dir);
        for i in 0..3 {
            load[i] += fa[i] - fa_par * rail_dir[i];
        }
    }
    norm(load)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AttitudeCfg {
    pub pad_roll_deg: f64,
    pub pitch_damping_ratio: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RecoveryCfg {
    pub drogue_delay_after_apogee_s: f64,
    pub drogue_descent_mps: f64,
    pub drogue_rate_ref_alt_agl_m: f64,
    pub main_deploy_alt_agl_m: f64,
    pub main_descent_mps: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MotorCfg {
    pub propellant_mass_kg: f64,
    pub residual_fraction: f64,
    pub nozzle_exit_diameter_m: f64,
    pub oscillation_amplitude: f64,
    pub oscillation_hz: f64,
    #[serde(default)]
    pub total_impulse_ns: Option<f64>,
    #[serde(default)]
    pub scale_propellant_with_impulse: bool,
    #[serde(default = "one")]
    pub impulse_scaling_thrust_exponent: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EnvironmentCfg {
    pub site_lat_deg: f64,
    pub site_lon_deg: f64,
    pub site_msl_m: f64,
    pub temp_offset_k: f64,
    pub wind_mps: f64,
    pub wind_from_deg: f64,
    pub wind_shear_exponent: f64,
    #[serde(default = "cap")]
    pub wind_profile_cap: f64,
    #[serde(default)]
    pub gust_sigma_mps: f64,
}
fn cap() -> f64 {
    1.4
}

/// The parts of `tools/flight_profile/vehicle.json` the planner flies.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Config {
    pub vehicle: Vehicle,
    pub motor: MotorCfg,
    pub aero: AeroCfg,
    pub launch: LaunchCfg,
    pub attitude: AttitudeCfg,
    pub recovery: RecoveryCfg,
    pub environment: EnvironmentCfg,
}

/// The committed copy of vehicle.json (tests check it matches tools/).
pub const VEHICLE_JSON: &str = include_str!("model/vehicle.json");
/// The committed copy of the measured thrust curve.
pub const THRUST_CSV: &str = include_str!("model/testfire_20261116.csv");

impl Config {
    pub fn reference() -> Self {
        serde_json::from_str(VEHICLE_JSON).expect("model/vehicle.json parses")
    }
}

// ------------------------------------------------------------ environment

/// Atmosphere: USSA-76 troposphere/tropopause with a uniform temperature offset
/// and a sea-level pressure. Returns (T K, p Pa, rho, a, mu).
pub fn atmosphere(h_msl: f64, temp_offset_k: f64, p_sl: f64) -> (f64, f64, f64, f64, f64) {
    let hg = R_EARTH * h_msl / (R_EARTH + h_msl);
    let t0 = 288.15 + temp_offset_k;
    let (t, p) = if hg < 11000.0 {
        let t = t0 - 0.0065 * hg;
        (t, p_sl * (t / t0).powf(G0 / (R_AIR * 0.0065)))
    } else {
        let t11 = t0 - 0.0065 * 11000.0;
        let p11 = p_sl * (t11 / t0).powf(G0 / (R_AIR * 0.0065));
        (t11, p11 * (-G0 * (hg - 11000.0) / (R_AIR * t11)).exp())
    };
    let rho = p / (R_AIR * t);
    let a = (GAMMA * R_AIR * t).sqrt();
    let mu = 1.458e-6 * t.powf(1.5) / (t + 110.4);
    (t, p, rho, a, mu)
}

pub fn gravity(lat_deg: f64, h_msl: f64) -> f64 {
    let s2 = lat_deg.to_radians().sin().powi(2);
    let g = 9.7803253359 * (1.0 + 0.00193185265241 * s2) / (1.0 - 0.00669437999013 * s2).sqrt();
    g - 3.086e-6 * h_msl
}

/// The atmosphere offsets that reproduce an observed surface temperature and
/// pressure at the site: (temperature offset K, sea-level pressure Pa).
pub fn atmosphere_for_surface(site_msl: f64, temp_c: f64, pressure_pa: Option<f64>) -> (f64, f64) {
    let hg = R_EARTH * site_msl / (R_EARTH + site_msl);
    let dt = (temp_c + 273.15) - (288.15 - 0.0065 * hg);
    let p_sl = match pressure_pa {
        Some(p) if p.is_finite() && p > 10_000.0 => {
            let t0 = 288.15 + dt;
            let t = t0 - 0.0065 * hg;
            p / (t / t0).powf(G0 / (R_AIR * 0.0065))
        }
        _ => 101325.0,
    };
    (dt, p_sl)
}

/// Mean wind (no gusts): the Python power law from 10 m, or, with levels,
/// the power law up to 10 m and linear interpolation (by components) through
/// the levels above.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct WindProfile {
    pub surface_mps: f64,
    pub from_deg: f64,
    pub shear_exp: f64,
    pub cap: f64,
    /// (height AGL m, east m/s, north m/s), ascending.
    pub levels: Vec<(f64, f64, f64)>,
}

pub fn wind_vector(speed: f64, from_deg: f64) -> (f64, f64) {
    let to = (from_deg + 180.0).to_radians();
    (speed * to.sin(), speed * to.cos())
}

impl WindProfile {
    pub fn power_law(surface_mps: f64, from_deg: f64, shear_exp: f64, cap: f64) -> Self {
        Self {
            surface_mps,
            from_deg,
            shear_exp,
            cap,
            levels: Vec::new(),
        }
    }
    pub fn at(&self, h_agl: f64) -> (f64, f64) {
        let (e, n) = wind_vector(self.surface_mps, self.from_deg);
        let prof = |h: f64| ((h.max(1.0) / 10.0).powf(self.shear_exp)).min(self.cap);
        if self.levels.is_empty() || h_agl <= 10.0 {
            let k = prof(h_agl);
            return (e * k, n * k);
        }
        let mut pts = vec![(10.0, e, n)];
        pts.extend(self.levels.iter().copied().filter(|l| l.0 > 10.0));
        if h_agl >= pts[pts.len() - 1].0 {
            let l = pts[pts.len() - 1];
            return (l.1, l.2);
        }
        for w in pts.windows(2) {
            let (a, b) = (w[0], w[1]);
            if h_agl <= b.0 {
                let x = (h_agl - a.0) / (b.0 - a.0);
                return (a.1 + (b.1 - a.1) * x, a.2 + (b.2 - a.2) * x);
            }
        }
        (e, n)
    }
    /// The whole profile turned clockwise by `deg` (wind from `from + deg`).
    pub fn rotated(&self, deg: f64) -> Self {
        let mut w = self.clone();
        w.from_deg = (w.from_deg + deg).rem_euclid(360.0);
        let (s, c) = deg.to_radians().sin_cos();
        for l in &mut w.levels {
            // Wind vectors point downwind; a clockwise turn of the source turns them clockwise too.
            let (e, n) = (l.1, l.2);
            l.1 = e * c + n * s;
            l.2 = -e * s + n * c;
        }
        w
    }
    pub fn scaled(&self, k: f64) -> Self {
        let mut w = self.clone();
        w.surface_mps *= k;
        for l in &mut w.levels {
            l.1 *= k;
            l.2 *= k;
        }
        w
    }
}

#[derive(Clone, Debug)]
pub struct Environment {
    pub site_msl_m: f64,
    pub site_lat_deg: f64,
    pub temp_offset_k: f64,
    pub p_sl_pa: f64,
    pub wind: WindProfile,
    /// Turbulence flown on top of the mean wind (the validation harness's
    /// "actual" flights); None for every prediction (gusts are a ±σ case there).
    pub gusts: Option<Gusts>,
}

/// Gauss-Markov gusts per axis (the first-order stand-in for the Dryden
/// spectrum `tools/flight_profile/flightsim.py` flies): σ, correlation time and
/// a seed, so an "actual" flight is repeatable.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gusts {
    pub sigma_mps: f64,
    pub tau_s: f64,
    pub seed: u64,
}

/// The running gust state of one flight.
#[derive(Clone, Debug)]
struct GustState {
    cfg: Gusts,
    g: V3,
    rng: u64,
}

impl GustState {
    fn new(cfg: Gusts) -> Self {
        Self {
            cfg,
            g: [0.0; 3],
            rng: cfg.seed ^ 0x9E37_79B9_7F4A_7C15,
        }
    }
    fn normal(&mut self) -> f64 {
        let mut u = || {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            ((self.rng >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        };
        let (a, b) = (u(), u());
        (-2.0 * a.ln()).sqrt() * (std::f64::consts::TAU * b).cos()
    }
    fn step(&mut self, dt: f64) {
        if self.cfg.sigma_mps <= 0.0 {
            return;
        }
        let k = (-dt / self.cfg.tau_s.max(0.05)).exp();
        let s = self.cfg.sigma_mps * (1.0 - k * k).sqrt();
        for i in 0..3 {
            let w = if i == 2 { 0.4 } else { 1.0 };
            self.g[i] = k * self.g[i] + w * s * self.normal();
        }
    }
    /// The gust at `h` AGL (faded in over the first 5 m, as flightsim.py).
    fn at(&self, h: f64) -> V3 {
        let k = (h.max(0.0) / 5.0).min(1.0);
        [self.g[0] * k, self.g[1] * k, self.g[2] * k]
    }
}

impl Environment {
    /// vehicle.json's own environment (the reference cases).
    /// The vehicle file's own environment (tests and offline checks).
    pub fn from_config(cfg: &Config) -> Self {
        let e = &cfg.environment;
        Self {
            site_msl_m: e.site_msl_m,
            site_lat_deg: e.site_lat_deg,
            temp_offset_k: e.temp_offset_k,
            p_sl_pa: 101325.0,
            wind: WindProfile::power_law(
                e.wind_mps,
                e.wind_from_deg,
                e.wind_shear_exponent,
                e.wind_profile_cap,
            ),
            gusts: None,
        }
    }
}

// ------------------------------------------------------------ motor

#[derive(Clone, Debug, Serialize)]
pub struct Motor {
    pub t: Vec<f64>,
    pub f: Vec<f64>,
    pub prop_kg: f64,
    pub exit_d: f64,
    pub osc_amp: f64,
    pub osc_hz: f64,
    pub impulse: f64,
    #[serde(skip)]
    cum: Vec<f64>,
    /// Physics motor (hybrid.rs): propellant left on the same time base (replaces the impulse-fraction mass
    /// model and the residual fraction) and the nozzle exit area with the ambient pressure the curve was
    /// computed at, so thrust gains (pa_ref - p) x exit area with altitude. Empty / 0 = the measured curve.
    #[serde(skip)]
    pub prop_curve: Vec<f64>,
    #[serde(skip)]
    pub exit_area_m2: f64,
    #[serde(skip)]
    pub pa_ref: f64,
}

pub fn parse_curve(csv: &str) -> (Vec<f64>, Vec<f64>) {
    let (mut t, mut f) = (Vec::new(), Vec::new());
    for line in csv.lines() {
        let line = line.trim();
        if !line.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            continue;
        }
        let mut it = line.split(',');
        if let (Some(a), Some(b)) = (it.next(), it.next()) {
            if let (Ok(a), Ok(b)) = (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
                t.push(a);
                f.push(b.max(0.0));
            }
        }
    }
    (t, f)
}

impl Motor {
    pub fn new(
        t: Vec<f64>,
        f: Vec<f64>,
        prop_kg: f64,
        exit_d: f64,
        osc_amp: f64,
        osc_hz: f64,
    ) -> Self {
        let mut m = Self {
            t,
            f,
            prop_kg,
            exit_d,
            osc_amp,
            osc_hz,
            impulse: 0.0,
            cum: Vec::new(),
            prop_curve: Vec::new(),
            exit_area_m2: 0.0,
            pa_ref: 0.0,
        };
        m.integrate();
        m
    }
    /// The motor exactly as `flightsim.Motor.load` builds it from `cfg.motor`.
    pub fn from_config(cfg: &MotorCfg, csv: &str) -> Self {
        let (t, f) = parse_curve(csv);
        let mut m = Self::new(
            t,
            f,
            cfg.propellant_mass_kg,
            cfg.nozzle_exit_diameter_m,
            cfg.oscillation_amplitude,
            cfg.oscillation_hz,
        );
        if let Some(target) = cfg.total_impulse_ns.filter(|x| *x > 0.0) {
            let k = target / m.impulse;
            let e = cfg.impulse_scaling_thrust_exponent;
            m = m.scaled(k.powf(e), k.powf(1.0 - e));
            if cfg.scale_propellant_with_impulse {
                m.prop_kg *= k;
            }
        }
        m
    }
    /// The same motor with every thrust sample times `k` (time base, propellant and nozzle unchanged).
    pub fn thrust_scaled(&self, k: f64) -> Self {
        let mut m = Self::new(
            self.t.clone(),
            self.f.iter().map(|x| x * k).collect(),
            self.prop_kg,
            self.exit_d,
            self.osc_amp,
            self.osc_hz,
        );
        m.prop_curve = self.prop_curve.clone();
        m.exit_area_m2 = self.exit_area_m2;
        m.pa_ref = self.pa_ref;
        m
    }
    /// Thrust axis times `a`, time axis times `b`.
    pub fn scaled(&self, a: f64, b: f64) -> Self {
        Self::new(
            self.t.iter().map(|x| x * b).collect(),
            self.f.iter().map(|x| x * a).collect(),
            self.prop_kg,
            self.exit_d,
            self.osc_amp,
            self.osc_hz,
        )
    }
    fn integrate(&mut self) {
        self.cum = vec![0.0];
        for i in 1..self.t.len() {
            let c =
                self.cum[i - 1] + 0.5 * (self.f[i] + self.f[i - 1]) * (self.t[i] - self.t[i - 1]);
            self.cum.push(c);
        }
        self.impulse = *self.cum.last().unwrap_or(&0.0);
    }
    pub fn burn_s(&self) -> f64 {
        *self.t.last().unwrap_or(&0.0)
    }
    fn index(&self, tb: f64) -> usize {
        // bisect_right(t, tb) - 1
        self.t.partition_point(|x| *x <= tb).saturating_sub(1)
    }
    pub fn thrust(&self, tb: f64) -> f64 {
        if tb <= 0.0 || tb >= self.burn_s() {
            return 0.0;
        }
        let i = self.index(tb);
        let k = (tb - self.t[i]) / (self.t[i + 1] - self.t[i]);
        let base = self.f[i] + (self.f[i + 1] - self.f[i]) * k;
        if self.osc_amp != 0.0 {
            base * (1.0 + self.osc_amp * (2.0 * std::f64::consts::PI * self.osc_hz * tb).sin())
        } else {
            base
        }
    }
    /// Thrust at ambient pressure `p_air` (the altitude term applies to a physics motor only).
    pub fn thrust_at(&self, tb: f64, p_air: f64) -> f64 {
        let f = self.thrust(tb);
        if f > 0.0 && self.exit_area_m2 > 0.0 {
            (f + (self.pa_ref - p_air) * self.exit_area_m2).max(0.0)
        } else {
            f
        }
    }
    /// Propellant left (physics motor).
    pub fn prop_left(&self, tb: f64) -> f64 {
        let n = self.prop_curve.len();
        if tb <= 0.0 {
            return self.prop_curve[0];
        }
        if tb >= self.burn_s() {
            return self.prop_curve[n - 1];
        }
        let i = self.index(tb);
        let k = (tb - self.t[i]) / (self.t[i + 1] - self.t[i]);
        self.prop_curve[i] + (self.prop_curve[i + 1] - self.prop_curve[i]) * k
    }
    pub fn burnt_fraction(&self, tb: f64) -> f64 {
        if tb <= 0.0 {
            return 0.0;
        }
        if tb >= self.burn_s() {
            return 1.0;
        }
        let i = self.index(tb);
        let k = (tb - self.t[i]) / (self.t[i + 1] - self.t[i]);
        let part =
            self.cum[i] + (self.f[i] + 0.5 * (self.f[i + 1] - self.f[i]) * k) * (tb - self.t[i]);
        part / self.impulse
    }
}

// ------------------------------------------------------------ aero

struct Aero {
    l: f64,
    aref: f64,
    s_body: f64,
    s_fins: f64,
    fin_tc: f64,
    fin_front: f64,
    fineness: f64,
    rough: f64,
    base_frac: f64,
    exit_frac: f64,
    k_prot: f64,
    cd_extra: f64,
    wave_peak: f64,
    m_crit: f64,
    cd_scale: f64,
    cd_mach: Vec<[f64; 2]>,
}

/// The learned multiplier at `mach` (1 without a table).
pub fn mach_factor(table: &[[f64; 2]], mach: f64) -> f64 {
    match table {
        [] => 1.0,
        [only] => only[1],
        _ => {
            if mach <= table[0][0] {
                return table[0][1];
            }
            for w in table.windows(2) {
                if mach <= w[1][0] {
                    let k = (mach - w[0][0]) / (w[1][0] - w[0][0]).max(1e-9);
                    return w[0][1] + (w[1][1] - w[0][1]) * k;
                }
            }
            table[table.len() - 1][1]
        }
    }
}

/// The vehicle's drag coefficient at a Mach and Reynolds number (coasting:
/// base drag on the full base area), with its scale and learned table.
pub fn drag_coefficient(cfg: &Config, mach: f64, re: f64) -> f64 {
    Aero::new(&cfg.vehicle, &cfg.aero, cfg.motor.nozzle_exit_diameter_m).cd(mach, re, false)
}

/// [`drag_coefficient`] for a motor with a nozzle exit of `exit_d_m`, while
/// it thrusts (the plume fills the nozzle exit's share of the base) or not.
pub fn drag_coefficient_with(
    cfg: &Config,
    exit_d_m: f64,
    mach: f64,
    re: f64,
    thrusting: bool,
) -> f64 {
    Aero::new(&cfg.vehicle, &cfg.aero, exit_d_m).cd(mach, re, thrusting)
}

/// The vehicle's reference area (m²) and length (m) for the drag equation.
pub fn reference_area_length(cfg: &Config) -> (f64, f64) {
    let d = cfg.vehicle.diameter_m;
    (std::f64::consts::PI * d * d / 4.0, cfg.vehicle.length_m)
}

impl Aero {
    fn new(v: &Vehicle, a: &AeroCfg, exit_d: f64) -> Self {
        let d = v.diameter_m;
        let l = v.length_m;
        let aref = std::f64::consts::PI * d * d / 4.0;
        let nose = v.nose_length_m;
        let s_body = std::f64::consts::PI * d * (l - nose) + 0.75 * std::f64::consts::PI * d * nose;
        let fin_area = 0.5 * (v.fins.root_m + v.fins.tip_m) * v.fins.span_m;
        Self {
            l,
            aref,
            s_body,
            s_fins: 2.0 * v.fins.count * fin_area,
            fin_tc: v.fins.thickness_m / v.fins.root_m,
            fin_front: v.fins.count * v.fins.thickness_m * v.fins.span_m / aref,
            fineness: l / d,
            rough: v.surface_roughness_m,
            base_frac: (v.boattail_aft_diameter_m.unwrap_or(d).min(d) / d).powi(2),
            exit_frac: (exit_d / d).powi(2),
            k_prot: a.protuberance_factor,
            cd_extra: a.cd_extra,
            wave_peak: a.transonic_wave_cd,
            m_crit: a.transonic_mach_start,
            cd_scale: a.cd_scale,
            cd_mach: a.cd_mach.clone(),
        }
    }
    fn base(m: f64) -> f64 {
        if m < 1.0 {
            0.12 + 0.13 * m * m
        } else {
            0.25 / m
        }
    }
    fn cd(&self, mach: f64, re: f64, thrusting: bool) -> f64 {
        let re = re.max(1e4);
        let cf_t = 1.0 / (1.50 * re.ln() - 5.6).powi(2);
        let cf_r = 0.032 * (self.rough / self.l).powf(0.2);
        let mut cf = cf_t.max(cf_r);
        cf *= if mach < 1.0 {
            1.0 - 0.1 * mach * mach
        } else {
            1.0 / (1.0 + 0.15 * mach * mach).powf(0.58)
        };
        let friction = cf
            * ((1.0 + 1.0 / (2.0 * self.fineness)) * self.s_body
                + (1.0 + 2.0 * self.fin_tc) * self.s_fins)
            / self.aref;
        let base = Self::base(mach)
            * if thrusting {
                (self.base_frac - self.exit_frac).max(0.0)
            } else {
                self.base_frac
            };
        let m = mach.min(0.9);
        let fin_le = ((1.0 - m * m).powf(-0.417) - 1.0) * self.fin_front;
        let fin_te = Self::base(mach) * self.fin_front;
        let x = (mach - self.m_crit) / 0.25;
        let xc = x.min(1.0);
        let wave = self.wave_peak
            * if x <= 0.0 {
                0.0
            } else {
                xc * xc * (3.0 - 2.0 * xc)
            };
        self.cd_scale
            * mach_factor(&self.cd_mach, mach)
            * (friction * self.k_prot + base + fin_le + fin_te + wave + self.cd_extra)
    }
}

// ------------------------------------------------------------ vectors

fn qmul(a: Q, b: Q) -> Q {
    [
        a[0] * b[0] - a[1] * b[1] - a[2] * b[2] - a[3] * b[3],
        a[0] * b[1] + a[1] * b[0] + a[2] * b[3] - a[3] * b[2],
        a[0] * b[2] - a[1] * b[3] + a[2] * b[0] + a[3] * b[1],
        a[0] * b[3] + a[1] * b[2] - a[2] * b[1] + a[3] * b[0],
    ]
}
fn qnorm(q: Q) -> Q {
    let n = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    [q[0] / n, q[1] / n, q[2] / n, q[3] / n]
}
fn qrot(q: Q, v: V3) -> V3 {
    let [w, x, y, z] = q;
    let tx = 2.0 * (y * v[2] - z * v[1]);
    let ty = 2.0 * (z * v[0] - x * v[2]);
    let tz = 2.0 * (x * v[1] - y * v[0]);
    [
        v[0] + w * tx + (y * tz - z * ty),
        v[1] + w * ty + (z * tx - x * tz),
        v[2] + w * tz + (x * ty - y * tx),
    ]
}
fn q_axis_angle(axis: V3, ang: f64) -> Q {
    let n = norm(axis);
    if n < 1e-12 || ang == 0.0 {
        return [1.0, 0.0, 0.0, 0.0];
    }
    let s = (ang / 2.0).sin() / n;
    [(ang / 2.0).cos(), axis[0] * s, axis[1] * s, axis[2] * s]
}
fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn norm(a: V3) -> f64 {
    dot(a, a).sqrt()
}
fn unit(a: V3) -> V3 {
    let n = norm(a);
    if n > 1e-12 {
        [a[0] / n, a[1] / n, a[2] / n]
    } else {
        [0.0, 0.0, 1.0]
    }
}

// ------------------------------------------------------------ flight

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct FlightResult {
    pub apogee_m: f64,
    /// From ignition.
    pub apogee_s: f64,
    pub liftoff_s: f64,
    pub rail_exit_mps: f64,
    pub burnout_s: f64,
    pub max_mach: f64,
    pub max_speed_mps: f64,
    /// Horizontal position at apogee (east, north m).
    pub apogee_en_m: (f64, f64),
    pub drift_m: f64,
    pub drift_bearing_deg: f64,
    pub descent_s: f64,
    /// Highest dynamic pressure off the pad up to apogee (Pa).
    #[serde(default)]
    pub max_q_pa: f64,
    /// Highest acceleration magnitude off the pad up to apogee (m/s², the
    /// trajectory's own, gravity included).
    #[serde(default)]
    pub max_accel_mps2: f64,
    /// Thrust over weight at rail exit (0 when it never leaves the rail).
    #[serde(default)]
    pub rail_exit_twr: f64,
}

#[derive(PartialEq, Clone, Copy)]
enum Phase {
    Pad,
    Rail,
    Boost,
    Coast,
}

/// One sampled state of a traced flight: time from ignition, ENU position and
/// velocity from the pad (m, m/s), the attitude (ENU quaternion w x y z) while
/// it is modelled (ascent), and the flight phase.
#[derive(Clone, Debug, PartialEq)]
pub struct TracePoint {
    pub t: f64,
    pub pos: V3,
    pub vel: V3,
    pub q: Option<Q>,
    pub phase: &'static str,
}

/// What a traced flight records: a point every `ascent_every_s` up to apogee
/// and every `descent_every_s` after it, and the events with their positions.
#[derive(Clone, Debug, Default)]
pub struct Trace {
    pub ascent_every_s: f64,
    pub descent_every_s: f64,
    pub points: Vec<TracePoint>,
    /// (kind, t from ignition, ENU position).
    pub events: Vec<(&'static str, f64, V3)>,
    /// Added to the descent's own clock for the points and events it records.
    pub t_offset: f64,
}

impl Trace {
    pub fn new(ascent_every_s: f64, descent_every_s: f64) -> Self {
        Self {
            ascent_every_s,
            descent_every_s,
            ..Default::default()
        }
    }
}

/// Flies to apogee (the Python ascent, gusts off), then the descent drift.
pub fn fly(cfg: &Config, env: &Environment, motor: &Motor, dt: f64) -> FlightResult {
    fly_traced(cfg, env, motor, dt, None)
}

/// `fly`, recording the trajectory into `trace` when given. The numbers are
/// the same with or without a trace.
pub fn fly_traced(
    cfg: &Config,
    env: &Environment,
    motor: &Motor,
    dt: f64,
    mut trace: Option<&mut Trace>,
) -> FlightResult {
    let v = &cfg.vehicle;
    let aero = Aero::new(v, &cfg.aero, motor.exit_d);
    let (site, lat, dtk, psl) = (
        env.site_msl_m,
        env.site_lat_deg,
        env.temp_offset_k,
        env.p_sl_pa,
    );
    let m_dry = v.dry_mass_kg;
    let resid = if motor.prop_curve.is_empty() {
        motor.prop_kg * cfg.motor.residual_fraction
    } else {
        motor.prop_curve[motor.prop_curve.len() - 1]
    };
    let m_burn = motor.prop_kg - resid;
    let l = v.length_m;
    let aref = aero.aref;
    let (cna, sm) = (v.cn_alpha_per_rad, v.static_margin_cal * v.diameter_m);
    let lau = &cfg.launch;
    let (tilt, az) = (lau.tilt_deg.to_radians(), lau.azimuth_deg.to_radians());
    let rail_dir = [tilt.sin() * az.sin(), tilt.sin() * az.cos(), tilt.cos()];
    let mut q: Q = if tilt != 0.0 {
        q_axis_angle(cross([0.0, 0.0, 1.0], rail_dir), tilt)
    } else {
        [1.0, 0.0, 0.0, 0.0]
    };
    q = qnorm(qmul(
        q,
        q_axis_angle([0.0, 0.0, 1.0], cfg.attitude.pad_roll_deg.to_radians()),
    ));
    let roll_sign = if v.roll_direction == "ccw" { 1.0 } else { -1.0 };
    let mut pos: V3 = [0.0; 3];
    let mut vel: V3 = [0.0; 3];
    let mut om: V3 = [0.0; 3];
    let mut p_roll = 0.0;
    let mut phase = Phase::Pad;
    let mut s_rail = 0.0;
    let mut t = 0.0_f64;
    let mut res = FlightResult::default();
    let mut step = 0u64;
    let mut gust = env.gusts.map(GustState::new);
    let every = trace
        .as_ref()
        .map_or(0, |tr| ((tr.ascent_every_s / dt).round() as u64).max(1));
    if let Some(tr) = trace.as_deref_mut() {
        tr.events.push(("ignition", 0.0, pos));
    }
    loop {
        if let Some(tr) = trace.as_deref_mut()
            && step % every == 0
        {
            let label = match phase {
                Phase::Pad => "pad",
                Phase::Rail | Phase::Boost => "boost",
                Phase::Coast => "coast",
            };
            tr.points.push(TracePoint {
                t,
                pos,
                vel,
                q: Some(q),
                phase: label,
            });
        }
        let h = pos[2];
        let (_, p_air, rho, a_snd, mu) = atmosphere(site + h.max(0.0), dtk, psl);
        let g = gravity(lat, site + h);
        let gvec = [0.0, 0.0, -g];
        let tb = t;
        let thrust = motor.thrust_at(tb, p_air);
        let mass = if motor.prop_curve.is_empty() {
            m_dry + resid + m_burn * (1.0 - motor.burnt_fraction(tb))
        } else {
            m_dry + motor.prop_left(tb)
        };
        let (we, wn) = env.wind.at(h);
        let gv = match gust.as_mut() {
            Some(g) => {
                g.step(dt);
                g.at(h)
            }
            None => [0.0; 3],
        };
        let vair = [vel[0] - we - gv[0], vel[1] - wn - gv[1], vel[2] - gv[2]];
        let vmag = norm(vair);
        let qd = 0.5 * rho * vmag * vmag;
        let mach = vmag / a_snd;
        let u = qrot(q, [0.0, 0.0, 1.0]);
        let mut acc = [0.0; 3];
        let mut torque = [0.0; 3];
        let inertia = mass * l * l / 12.0 * v.pitch_inertia_factor;
        if phase == Phase::Pad {
            // Breakaway: thrust beats the weight along the rail plus static friction on its cross-rail part.
            let across = (1.0 - rail_dir[2] * rail_dir[2]).max(0.0).sqrt();
            if thrust > mass * g * (rail_dir[2] + lau.rail_friction * across) {
                phase = Phase::Rail;
                res.liftoff_s = t;
                if let Some(tr) = trace.as_deref_mut() {
                    tr.events.push(("liftoff", t, pos));
                }
            }
        } else if phase == Phase::Rail {
            let cd = aero.cd(mach, rho * vmag * l / mu, thrust > 0.0);
            let drag = qd * aref * cd;
            let normal = rail_normal_accel(rail_dir, g, vair, qd, aref, cna, mass);
            let mut along = (thrust - drag) / mass - g * rail_dir[2] - lau.rail_friction * normal;
            let sp = dot(vel, rail_dir);
            if sp <= 0.0 && along < 0.0 {
                along = 0.0;
            }
            acc = [
                along * rail_dir[0],
                along * rail_dir[1],
                along * rail_dir[2],
            ];
            s_rail += sp * dt;
            if s_rail >= lau.rail_length_m {
                phase = Phase::Boost;
                res.rail_exit_mps = sp;
                res.rail_exit_twr = thrust / (mass * g);
                if let Some(tr) = trace.as_deref_mut() {
                    tr.events.push(("rail_exit", t, pos));
                }
            }
        }
        if matches!(phase, Phase::Boost | Phase::Coast) {
            let thrusting = thrust > 0.0;
            if phase == Phase::Boost && tb >= motor.burn_s() {
                phase = Phase::Coast;
                res.burnout_s = t;
                if let Some(tr) = trace.as_deref_mut() {
                    tr.events.push(("burnout", t, pos));
                }
            }
            let vh = if vmag > 0.5 { unit(vair) } else { u };
            let re = rho * vmag.max(0.1) * l / mu;
            let cd = aero.cd(mach, re, thrusting);
            let drag = [
                -qd * aref * cd * vh[0],
                -qd * aref * cd * vh[1],
                -qd * aref * cd * vh[2],
            ];
            let du = dot(u, vh);
            let nperp = [u[0] - du * vh[0], u[1] - du * vh[1], u[2] - du * vh[2]];
            let sin_a = norm(nperp);
            let lim = 15.0_f64.to_radians().sin();
            let ks = if sin_a > lim {
                (lim / sin_a).min(1.0)
            } else {
                1.0
            };
            for i in 0..3 {
                let normal = qd * aref * cna * nperp[i] * ks;
                acc[i] = (thrust * u[i] + drag[i] + normal) / mass + gvec[i];
            }
            let k = qd * aref * cna * sm;
            let ax = cross(u, vh);
            let c_damp = 2.0 * cfg.attitude.pitch_damping_ratio * (k.max(0.0) * inertia).sqrt();
            for i in 0..3 {
                torque[i] = k * ax[i] - c_damp * om[i];
            }
            let p_eq = roll_sign * v.roll_rate_dps_per_mps.to_radians() * vmag;
            let tau_r = v.roll_damping_length_m / vmag.max(5.0);
            p_roll += (p_eq - p_roll) * (dt / tau_r).min(1.0);
            if vel[2] <= 0.0 && t > 1.0 {
                res.apogee_s = t;
                res.apogee_m = h;
                res.apogee_en_m = (pos[0], pos[1]);
                if let Some(tr) = trace.as_deref_mut() {
                    tr.points.push(TracePoint {
                        t,
                        pos,
                        vel,
                        q: Some(q),
                        phase: "coast",
                    });
                    tr.events.push(("apogee", t, pos));
                }
                break;
            }
        }
        if matches!(phase, Phase::Boost | Phase::Coast) {
            for i in 0..3 {
                om[i] += torque[i] / inertia * dt;
            }
            let un = qrot(q, [0.0, 0.0, 1.0]);
            let par = dot(om, un);
            for i in 0..3 {
                om[i] -= par * un[i];
            }
        }
        let un = qrot(q, [0.0, 0.0, 1.0]);
        let omega = [
            om[0] + p_roll * un[0],
            om[1] + p_roll * un[1],
            om[2] + p_roll * un[2],
        ];
        if phase != Phase::Pad {
            let wn = norm(omega);
            if wn > 0.0 {
                q = qnorm(qmul(q_axis_angle(omega, wn * dt), q));
            }
            for i in 0..3 {
                vel[i] += acc[i] * dt;
                pos[i] += vel[i] * dt;
            }
        }
        res.max_mach = res.max_mach.max(mach);
        res.max_speed_mps = res.max_speed_mps.max(norm(vel));
        if phase != Phase::Pad {
            res.max_q_pa = res.max_q_pa.max(qd);
            res.max_accel_mps2 = res.max_accel_mps2.max(norm(acc));
        }
        step += 1;
        t = (step as f64) * dt;
        if t > 400.0 || (phase == Phase::Pad && t > motor.burn_s() + 1.0) {
            // Never lifted off (thrust below weight) or a runaway.
            res.apogee_s = t;
            break;
        }
    }
    descent(cfg, env, &mut res, trace);
    res
}

/// Where a descent starts: ENU position (m from the pad, `h` AGL), the time
/// (from ignition), the drogue delay still to run (None: the drogue is already
/// out) and whether the main is already open.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DescentStart {
    pub e: f64,
    pub n: f64,
    pub h: f64,
    pub t: f64,
    pub drogue_in_s: Option<f64>,
    pub main_open: bool,
}

/// Descent rates and wind multipliers for one descent (1.0 = the vehicle's).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DescentScale {
    pub drogue_rate: f64,
    pub main_rate: f64,
}

impl Default for DescentScale {
    fn default() -> Self {
        Self {
            drogue_rate: 1.0,
            main_rate: 1.0,
        }
    }
}

/// End of a descent: landing ENU (m), the landing time (from ignition) and the
/// time the main opened, if it did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DescentEnd {
    pub e: f64,
    pub n: f64,
    pub t: f64,
    pub main_s: Option<f64>,
}

/// Terminal-velocity descent under the drogue then the main, drifting with the
/// wind. The drogue delay coasts at the start height with the wind there.
pub fn descend(
    cfg: &Config,
    env: &Environment,
    start: DescentStart,
    scale: DescentScale,
    dt: f64,
    mut trace: Option<&mut Trace>,
) -> DescentEnd {
    let r = &cfg.recovery;
    let (site, dtk, psl) = (env.site_msl_m, env.temp_offset_k, env.p_sl_pa);
    let rho_ref = atmosphere(site + r.drogue_rate_ref_alt_agl_m, dtk, psl).2;
    let rho_g = atmosphere(site, dtk, psl).2;
    let (mut e, mut n, mut h, mut t) = (start.e, start.n, start.h, start.t);
    let mut main_open = start.main_open;
    let mut main_s = None;
    if let Some(delay) = start.drogue_in_s.filter(|d| *d > 0.0) {
        let (we, wn) = env.wind.at(h);
        if let Some(tr) = trace.as_deref_mut() {
            let k = ((delay / tr.descent_every_s.max(1e-3)).ceil() as usize).max(1);
            let off = tr.t_offset;
            for i in 0..k {
                let x = delay * i as f64 / k as f64;
                tr.points.push(TracePoint {
                    t: off + t + x,
                    pos: [e + we * x, n + wn * x, h],
                    vel: [we, wn, 0.0],
                    q: None,
                    phase: "coast",
                });
            }
        }
        e += we * delay;
        n += wn * delay;
        t += delay;
    }
    if start.drogue_in_s.is_some()
        && let Some(tr) = trace.as_deref_mut()
    {
        tr.events.push(("drogue", tr.t_offset + t, [e, n, h]));
    }
    let every = trace
        .as_ref()
        .map_or(0, |tr| ((tr.descent_every_s / dt).round() as u64).max(1));
    let mut step = 0u64;
    let mut gust = env.gusts.map(|g| {
        GustState::new(Gusts {
            seed: g.seed ^ 0xD15C_E57,
            ..g
        })
    });
    while h > 0.0 && t < 3600.0 {
        let rho = atmosphere(site + h, dtk, psl).2;
        let opened = main_open || h <= r.main_deploy_alt_agl_m;
        if opened && !main_open {
            main_open = true;
            main_s = Some(t);
            if let Some(tr) = trace.as_deref_mut() {
                tr.events.push(("main", tr.t_offset + t, [e, n, h]));
            }
        }
        let rate = if !opened {
            r.drogue_descent_mps * scale.drogue_rate * (rho_ref / rho).sqrt()
        } else {
            r.main_descent_mps * scale.main_rate * (rho_g / rho).sqrt()
        };
        let (mut we, mut wn) = env.wind.at(h);
        if let Some(g) = gust.as_mut() {
            g.step(dt);
            let gv = g.at(h);
            we += gv[0];
            wn += gv[1];
        }
        if let Some(tr) = trace.as_deref_mut()
            && step % every == 0
        {
            tr.points.push(TracePoint {
                t: tr.t_offset + t,
                pos: [e, n, h],
                vel: [we, wn, -rate],
                q: None,
                phase: if opened { "main" } else { "drogue" },
            });
        }
        e += we * dt;
        n += wn * dt;
        h -= rate * dt;
        t += dt;
        step += 1;
    }
    if let Some(tr) = trace.as_deref_mut() {
        tr.points.push(TracePoint {
            t: tr.t_offset + t,
            pos: [e, n, 0.0],
            vel: [0.0; 3],
            q: None,
            phase: "landed",
        });
        tr.events.push(("landing", tr.t_offset + t, [e, n, 0.0]));
    }
    DescentEnd { e, n, t, main_s }
}

/// The descent from apogee; sets the landing drift.
fn descent(cfg: &Config, env: &Environment, res: &mut FlightResult, mut trace: Option<&mut Trace>) {
    let start = DescentStart {
        e: res.apogee_en_m.0,
        n: res.apogee_en_m.1,
        h: res.apogee_m,
        t: 0.0,
        drogue_in_s: Some(cfg.recovery.drogue_delay_after_apogee_s),
        main_open: false,
    };
    // The trace is on the flight clock; the descent's own clock starts at apogee.
    if let Some(tr) = trace.as_deref_mut() {
        tr.t_offset = res.apogee_s;
    }
    let end = descend(cfg, env, start, DescentScale::default(), 0.25, trace);
    res.descent_s = end.t;
    res.drift_m = (end.e * end.e + end.n * end.n).sqrt();
    res.drift_bearing_deg = end.e.atan2(end.n).to_degrees().rem_euclid(360.0);
}

/// Unpowered point-mass coast (drag along the airflow, the vehicle's Cd build-up)
/// from an ENU state (`pos[2]` AGL) until the vertical speed reaches zero
/// (apogee) or `max_s` passes. Returns the state there and the time taken.
pub fn coast_to_apogee(
    cfg: &Config,
    env: &Environment,
    mass: f64,
    pos: V3,
    vel: V3,
    dt: f64,
    max_s: f64,
) -> (V3, V3, f64) {
    let aero = Aero::new(&cfg.vehicle, &cfg.aero, cfg.motor.nozzle_exit_diameter_m);
    let (mut p, mut v, mut t) = (pos, vel, 0.0);
    while v[2] > 0.0 && t < max_s {
        let h = p[2];
        let (_, _, rho, a_snd, mu) =
            atmosphere(env.site_msl_m + h.max(0.0), env.temp_offset_k, env.p_sl_pa);
        let g = gravity(env.site_lat_deg, env.site_msl_m + h);
        let (we, wn) = env.wind.at(h);
        let vair = [v[0] - we, v[1] - wn, v[2]];
        let vmag = norm(vair);
        let cd = aero.cd(vmag / a_snd, rho * vmag.max(0.1) * aero.l / mu, false);
        let k = 0.5 * rho * vmag * aero.aref * cd / mass;
        for i in 0..3 {
            v[i] += (-k * vair[i] - if i == 2 { g } else { 0.0 }) * dt;
            p[i] += v[i] * dt;
        }
        t += dt;
    }
    (p, v, t)
}

/// The propellant on board at motor time `tb` (s from ignition), by the flight model's rule
/// ([`fly_traced`]): the physics motor's own curve, else the impulse fraction burnt with the
/// residual left at burnout.
pub fn prop_on_board(cfg: &Config, motor: &Motor, tb: f64) -> f64 {
    if motor.prop_curve.is_empty() {
        let resid = motor.prop_kg * cfg.motor.residual_fraction;
        resid + (motor.prop_kg - resid) * (1.0 - motor.burnt_fraction(tb))
    } else {
        motor.prop_left(tb)
    }
}

/// A measured in-flight state for [`ascend`]: position (east, north, up from the site, m),
/// velocity (m/s) and the motor time (s from ignition; past the burn once burnt out).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AscentState {
    pub pos: V3,
    pub vel: V3,
    pub tb: f64,
}

/// The ascent from a measured state (the in-flight predictor, inflight.rs): the rest of the
/// burn on `motor` (thrust times `thrust_factor`, along the air-relative velocity, or the rail
/// direction while slower than 5 m/s), then the coast, until the climb ends or `max_s` passes.
/// The mass is the flight model's (dry plus the propellant on board, [`prop_on_board`]);
/// `cd_scale` multiplies the drag (the band's drag input). With the motor burnt out this is
/// [`coast_to_apogee`] with the burnout mass. Returns the state reached and the time flown.
#[allow(clippy::too_many_arguments)]
pub fn ascend(
    cfg: &Config,
    env: &Environment,
    motor: &Motor,
    thrust_factor: f64,
    cd_scale: f64,
    start: AscentState,
    dt: f64,
    max_s: f64,
) -> (AscentState, f64) {
    let aero = Aero::new(&cfg.vehicle, &cfg.aero, motor.exit_d);
    let lau = &cfg.launch;
    let (tilt, az) = (lau.tilt_deg.to_radians(), lau.azimuth_deg.to_radians());
    let rail_dir = [tilt.sin() * az.sin(), tilt.sin() * az.cos(), tilt.cos()];
    let burn_s = motor.burn_s();
    let (mut p, mut v, mut tb, mut t) = (start.pos, start.vel, start.tb, 0.0);
    while t < max_s {
        let h = p[2];
        let (_, p_air, rho, a_snd, mu) =
            atmosphere(env.site_msl_m + h.max(0.0), env.temp_offset_k, env.p_sl_pa);
        let thrust = if tb < burn_s {
            motor.thrust_at(tb, p_air) * thrust_factor
        } else {
            0.0
        };
        if v[2] <= 0.0 && thrust <= 0.0 {
            break;
        }
        let mass = cfg.vehicle.dry_mass_kg + prop_on_board(cfg, motor, tb.min(burn_s));
        let g = gravity(env.site_lat_deg, env.site_msl_m + h);
        let (we, wn) = env.wind.at(h);
        let vair = [v[0] - we, v[1] - wn, v[2]];
        let vmag = norm(vair);
        let cd = cd_scale
            * aero.cd(
                vmag / a_snd,
                rho * vmag.max(0.1) * aero.l / mu,
                thrust > 0.0,
            );
        let k = 0.5 * rho * vmag * aero.aref * cd / mass;
        let dir = if vmag > 5.0 { unit(vair) } else { rail_dir };
        let f = thrust / mass;
        for i in 0..3 {
            v[i] += (f * dir[i] - k * vair[i] - if i == 2 { g } else { 0.0 }) * dt;
            p[i] += v[i] * dt;
        }
        t += dt;
        tb += dt;
    }
    (AscentState { pos: p, vel: v, tb }, t)
}

/// The motor time (s from ignition) at which the thrust first lifts the vehicle off the rail
/// (thrust above the weight along the rail plus its friction), as [`fly_traced`] decides it;
/// 0 when it never does.
pub fn liftoff_motor_time(cfg: &Config, env: &Environment, motor: &Motor) -> f64 {
    let lau = &cfg.launch;
    let tilt = lau.tilt_deg.to_radians();
    let g = gravity(env.site_lat_deg, env.site_msl_m);
    let need = g * (tilt.cos() + lau.rail_friction * tilt.sin());
    let (_, p_air, ..) = atmosphere(env.site_msl_m, env.temp_offset_k, env.p_sl_pa);
    let mut tb = 0.0;
    while tb < motor.burn_s() {
        let mass = cfg.vehicle.dry_mass_kg + prop_on_board(cfg, motor, tb);
        if motor.thrust_at(tb, p_air) > mass * need {
            return tb;
        }
        tb += 0.001;
    }
    0.0
}
