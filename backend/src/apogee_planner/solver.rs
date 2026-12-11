//! Fill mass and supercharge pressure for a target apogee
//! (docs/apogee-planner.md section 4). Policy: fill first, then pressure.
use super::flight::{Config, Environment, FlightResult, fly};
use super::motor::{MotorFit, PhysicsMotor, motor_for_fill, physics_motor_for_fill};
use super::n2o;
use super::weather::Snapshot;
use serde::{Deserialize, Serialize};

/// IREC/SA Cup minimum rail exit speed.
pub const MIN_RAIL_EXIT_MPS: f64 = 30.5;
pub const FILL_STEP_KG: f64 = 0.05;
pub const PRESSURE_STEP_PSI: f64 = 5.0;
/// Warm-case margin above the tank temperature for the ullage rule.
pub const WARM_MARGIN_C: f64 = 5.0;

#[derive(Clone, Debug)]
pub struct Input {
    pub cfg: Config,
    pub weather: Snapshot,
    pub fit: MotorFit,
    /// The physics motor; None flies the impulse-scaling model (the fallback).
    pub physics: Option<PhysicsMotor>,
    pub target_m: f64,
    /// Tank (N2O) temperature, °C: the override or the surface temperature.
    pub tank_c: f64,
    pub tank_volume_l: f64,
    pub min_ullage: f64,
    pub min_fill_kg: f64,
    /// The lowest hardware pressure limit and where each limit came from.
    pub max_supercharge_psi: f64,
    pub limit_sources: Vec<String>,
    pub nominal_supercharge_psi: f64,
    pub launch_ms: i64,
    pub dt: f64,
    /// The station's regulator set pressures (psi) and whether the tank is
    /// supercharged. The tank pressure target is never planned above the
    /// regulator that caps it (`Regulators::tank_cap`, the station's
    /// `supply_warnings::tank_rule`): supercharged, the nitrogen the N2
    /// regulator delivers; not supercharged, the N2O regulator. An N2O
    /// regulator below the vapour pressure also warns (a fill stalls).
    pub regulators: Regulators,
    /// The Launch mass window (absolute kg, GSE `launch_mass_min_kg` ..
    /// `launch_mass_max_kg`): a fill target outside it could never launch.
    pub launch_mass_window_kg: Option<[f64; 2]>,
    /// The fill cutoff lands within this of the target (GSE `fill_tolerance_kg`):
    /// the planned target keeps that margin inside the window, and the band
    /// includes it.
    pub fill_tolerance_kg: f64,
    /// The accepted learned motor correction (docs/model-learning.md): an
    /// impulse multiplier against the burn's conditions. None: the base motor.
    pub motor_correction: Option<crate::model_learning::MotorCorrection>,
    /// The accepted learned burn phase correction: liquid and vapour burn
    /// time multipliers against the burn's conditions. None: the model's.
    pub phase_correction: Option<crate::model_learning::PhaseCorrection>,
    /// The accepted learned landing-dispersion scale (1: as modelled).
    pub dispersion_scale: f64,
    /// What the apogee band's input table needs (docs/flight-predictor.md,
    /// "Apogee band"): the fill tolerance, the drag calibration, the weather's
    /// lead time. A plan's fill is planned, never measured.
    pub band_basis: flight_predictor::band::Basis,
}

impl Input {
    /// The learned impulse multiplier for a fill at a tank temperature and
    /// pressure on this plan's weather (1 without a learned correction).
    pub fn impulse_correction(&self, fill_kg: f64, tank_c: f64, psi: f64) -> f64 {
        self.motor_correction.as_ref().map_or(1.0, |c| {
            c.factor(&crate::model_learning::plan_conditions(
                fill_kg,
                tank_c,
                psi,
                &self.weather,
            ))
        })
    }
}

impl Input {
    /// The physics motor's liquid and vapour burn times, s, for a fill, N2O
    /// temperature and tank pressure (None without a physics motor).
    pub fn model_phases(&self, fill_kg: f64, tank_c: f64, psi: f64) -> Option<(f64, f64)> {
        let pm = self.physics.as_ref()?;
        let (_, burn, _) = super::motor::physics_burn_for_fill(
            &self.cfg,
            pm,
            fill_kg,
            tank_c,
            psi,
            self.tank_volume_l,
            1.0,
        );
        crate::model_learning::burn_phases(&burn)
    }
    /// [`Input::model_phases`] with the learned phase correction for those
    /// conditions on this plan's weather.
    pub fn predicted_phases(&self, fill_kg: f64, tank_c: f64, psi: f64) -> Option<(f64, f64)> {
        let (l, v) = self.model_phases(fill_kg, tank_c, psi)?;
        let (kl, kv) = self.phase_factors(fill_kg, tank_c, psi);
        Some((l * kl, v * kv))
    }
    /// The learned liquid and vapour burn time multipliers (1 without them).
    pub fn phase_factors(&self, fill_kg: f64, tank_c: f64, psi: f64) -> (f64, f64) {
        self.phase_correction.as_ref().map_or((1.0, 1.0), |c| {
            c.factors(&crate::model_learning::plan_conditions(
                fill_kg,
                tank_c,
                psi,
                &self.weather,
            ))
        })
    }
}

/// Flies one fill and supercharge on the input's weather (with its learned
/// correction): the flight and the motor's impulse.
pub fn predict_fill(input: &Input, fill_kg: f64, psi: f64) -> (FlightResult, f64) {
    let env = input.weather.environment(
        input.cfg.environment.wind_shear_exponent,
        input.cfg.environment.wind_profile_cap,
    );
    let mut cx = Ctx {
        input,
        env,
        flights: 0,
    };
    let (r, impulse, _) = cx.fly(fill_kg, psi, 1.0, None, None);
    (r, impulse)
}

/// Regulator set pressures and where they came from.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Regulators {
    pub n2_psi: Option<f64>,
    pub n2o_psi: Option<f64>,
    pub source: String,
    /// Whether the tank is supercharged with nitrogen (GSE Turbocharge
    /// configured); `None`: not known (the N2 regulator is assumed).
    #[serde(default)]
    pub supercharge: Option<bool>,
}

impl Regulators {
    /// The regulator that caps the tank pressure target, its set pressure
    /// and name: the station's rule (`supply_warnings::tank_rule`).
    pub fn tank_cap(&self) -> (Option<f64>, &'static str) {
        let rule = crate::station_parameters::supply_warnings::tank_rule(self.supercharge);
        let psi = if rule.regulator == crate::station_parameters::N2O_REGULATOR_SET_PSI {
            self.n2o_psi
        } else {
            self.n2_psi
        };
        (psi, rule.regulator_name)
    }
}

/// One input of the uncertainty band: the apogee with the input at -1σ and
/// +1σ (everything else nominal), from the band's response surface.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Sensitivity {
    /// The band input's key (`impulse`, `fill`, `drag`, `dry_mass`, `wind`,
    /// `tank_temp`, `tank_pressure`, `air_temp`, `air_pressure`).
    pub factor: String,
    /// What was varied, for display ("Wind (whole profile) ±2.5 m/s").
    pub label: String,
    pub minus_apogee_m: f64,
    pub plus_apogee_m: f64,
    /// This input's 1σ contribution to the apogee.
    pub sigma_m: f64,
    /// Its share of the apogee variance (0..1).
    #[serde(default)]
    pub share: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Limits {
    pub max_fill_kg: f64,
    pub min_fill_kg: f64,
    pub max_supercharge_psi: f64,
    pub vapour_pressure_psi: f64,
    pub limit_sources: Vec<String>,
    /// What bounds the fill: the ullage rule, the Launch mass window.
    #[serde(default)]
    pub fill_limit_sources: Vec<String>,
    #[serde(default)]
    pub regulators: Regulators,
    #[serde(default)]
    pub launch_mass_window_kg: Option<[f64; 2]>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Solution {
    /// "ok", "unreachable_high" or "unreachable_low".
    pub status: String,
    pub target_apogee_m: f64,
    pub fill_mass_kg: f64,
    pub supercharge_psi: f64,
    pub apogee_m: f64,
    /// The band's ends at `apogee_band_confidence`.
    pub apogee_band_m: [f64; 2],
    pub apogee_sigma_m: f64,
    /// The band's confidence (0.9: a 90 % interval).
    #[serde(default)]
    pub apogee_band_confidence: f64,
    /// The band in full: method, inputs, their sources and shares.
    #[serde(default)]
    pub apogee_band: Option<flight_predictor::band::ApogeeBand>,
    pub max_achievable_apogee_m: f64,
    pub min_achievable_apogee_m: f64,
    pub rail_exit_mps: f64,
    pub max_mach: f64,
    pub time_to_apogee_s: f64,
    pub burnout_s: f64,
    pub drift_m: f64,
    pub drift_bearing_deg: f64,
    pub impulse_ns: f64,
    pub impulse_sigma_ns: f64,
    pub fill_band_kg: [f64; 2],
    pub limits: Limits,
    pub warnings: Vec<String>,
    pub flights: u32,
    /// The band input by input, largest share first.
    #[serde(default)]
    pub sensitivity: Vec<Sensitivity>,
    /// Apogee change per kg of fill at the plan (m/kg), from the fill factor.
    #[serde(default)]
    pub apogee_per_kg_m: f64,
    /// Landing point east/north of the pad (m), for the map.
    #[serde(default)]
    pub landing_en_m: [f64; 2],
}

struct Ctx<'a> {
    input: &'a Input,
    env: Environment,
    flights: u32,
}

impl Ctx<'_> {
    fn fly(
        &mut self,
        fill: f64,
        psi: f64,
        impulse_factor: f64,
        env: Option<&Environment>,
        tank_c: Option<f64>,
    ) -> (FlightResult, f64, f64) {
        let i = self.input;
        let tc = tank_c.unwrap_or(i.tank_c);
        let impulse_factor = impulse_factor * i.impulse_correction(fill, tc, psi);
        let m = match &i.physics {
            Some(pm) => {
                physics_motor_for_fill(&i.cfg, pm, fill, tc, psi, i.tank_volume_l, impulse_factor)
            }
            None => motor_for_fill(
                &i.cfg,
                &i.fit,
                fill,
                tc,
                psi,
                i.tank_volume_l,
                impulse_factor,
            ),
        };
        self.flights += 1;
        let r = fly(&i.cfg, env.unwrap_or(&self.env), &m.motor, i.dt);
        (r, m.impulse_ns, m.sigma_rel)
    }
    fn apogee(&mut self, fill: f64, psi: f64) -> f64 {
        self.fly(fill, psi, 1.0, None, None).0.apogee_m
    }
    /// x in [lo, hi] with apogee(x) = target, apogee increasing in x.
    fn bisect(
        &mut self,
        lo: f64,
        hi: f64,
        target: f64,
        f: &dyn Fn(&mut Self, f64) -> f64,
        tol: f64,
    ) -> f64 {
        let (mut lo, mut hi) = (lo, hi);
        for _ in 0..40 {
            if hi - lo <= tol {
                break;
            }
            let mid = 0.5 * (lo + hi);
            if f(self, mid) < target {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        0.5 * (lo + hi)
    }
}

fn round_to(x: f64, step: f64) -> f64 {
    (x / step).round() * step
}

pub fn limits(input: &Input) -> Limits {
    let warm = input.tank_c + WARM_MARGIN_C;
    let ullage_max = n2o::max_fill_kg(input.tank_volume_l, input.min_ullage, warm);
    let mut max_fill = ullage_max;
    let mut min_fill = input.min_fill_kg;
    let mut fill_sources = vec![format!(
        "run tank {:.2} L with {:.0} % ullage at {warm:.0} °C: {ullage_max:.2} kg",
        input.tank_volume_l,
        input.min_ullage * 100.0
    )];
    fill_sources.push(format!("planner minimum fill {:.2} kg", input.min_fill_kg));
    let tol = input.fill_tolerance_kg.max(0.0);
    if let Some([lo, hi]) = input.launch_mass_window_kg {
        fill_sources.push(format!(
            "Launch mass window {lo:.2}..{hi:.2} kg less the ±{tol:.2} kg fill tolerance"
        ));
        max_fill = max_fill.min(hi - tol);
        min_fill = min_fill.max(lo + tol);
    }
    let mut max_sc = input.max_supercharge_psi;
    let mut sources = input.limit_sources.clone();
    let (cap, cap_name) = input.regulators.tank_cap();
    if let Some(r) = cap {
        sources.push(format!(
            "{cap_name} set pressure {r:.0} psi ({})",
            input.regulators.source
        ));
        if input.regulators.supercharge != Some(true) {
            let rule =
                crate::station_parameters::supply_warnings::tank_rule(input.regulators.supercharge);
            sources.push(rule.reason.to_string());
        }
        max_sc = max_sc.min(r);
    }
    Limits {
        max_fill_kg: ((max_fill / FILL_STEP_KG) + 1e-9).floor() * FILL_STEP_KG,
        min_fill_kg: ((min_fill / FILL_STEP_KG) - 1e-9).ceil() * FILL_STEP_KG,
        max_supercharge_psi: max_sc,
        vapour_pressure_psi: n2o::vapour_pressure_psig(input.tank_c),
        limit_sources: sources,
        fill_limit_sources: fill_sources,
        regulators: input.regulators.clone(),
        launch_mass_window_kg: input.launch_mass_window_kg,
    }
}

/// Warnings about the regulators against the plan's pressures.
fn regulator_warnings(input: &Input, lim: &Limits, warnings: &mut Vec<String>) {
    let (cap, cap_name) = input.regulators.tank_cap();
    if let Some(r) = cap {
        if input.nominal_supercharge_psi > r + 1e-9 {
            warnings.push(format!(
                "The nominal supercharge {:.0} psi is above the {cap_name} set pressure ({r:.0} psi): the plan stays at or below the regulator. Raise the regulator first to plan a higher supercharge.",
                input.nominal_supercharge_psi
            ));
        }
        // No nitrogen at all: only when the tank is supercharged (or may be).
        if r + 1e-9 < input.max_supercharge_psi && input.regulators.supercharge != Some(false) {
            // Only worth saying when the regulator is what binds.
            if (lim.max_supercharge_psi - r).abs() < 1e-9 && r < lim.vapour_pressure_psi {
                warnings.push(format!(
                    "The N2 regulator ({r:.0} psi) is below the N2O vapour pressure ({:.0} psi): no nitrogen can be added.",
                    lim.vapour_pressure_psi
                ));
            }
        }
    }
    if let Some(r) = input.regulators.n2o_psi {
        if r + 1e-9 < lim.vapour_pressure_psi {
            warnings.push(format!(
                "The N2O regulator set pressure ({r:.0} psi) is below the N2O vapour pressure in the run tank ({:.0} psi at {:.1} °C): the fill stalls before the tank is full, and the planned fill may not be reached.",
                lim.vapour_pressure_psi, input.tank_c
            ));
        }
    }
}

pub fn solve(input: &Input) -> Solution {
    let env = input.weather.environment(
        input.cfg.environment.wind_shear_exponent,
        input.cfg.environment.wind_profile_cap,
    );
    let mut cx = Ctx {
        input,
        env,
        flights: 0,
    };
    let lim = limits(input);
    let mut warnings = Vec::new();
    let pv = lim.vapour_pressure_psi;
    let p_low = round_to(pv.max(0.0), PRESSURE_STEP_PSI);
    let max_sc = lim.max_supercharge_psi;
    regulator_warnings(input, &lim, &mut warnings);
    let mut nominal = input.nominal_supercharge_psi.min(max_sc);
    let regulator_binds = input
        .regulators
        .tank_cap()
        .0
        .is_some_and(|r| (r - max_sc).abs() < 1e-9 && r < input.max_supercharge_psi);
    if input.nominal_supercharge_psi > max_sc && !regulator_binds {
        warnings.push(format!(
            "Nominal supercharge {:.0} psi is above the {:.0} psi limit: using the limit.",
            input.nominal_supercharge_psi, max_sc
        ));
    }
    if nominal < pv {
        warnings.push(format!(
            "Supercharge target {nominal:.0} psi is below the N2O vapour pressure ({pv:.0} psi at {:.1} °C): no nitrogen will be added.",
            input.tank_c
        ));
        nominal = nominal.max(p_low.min(max_sc));
    }
    if max_sc < pv {
        warnings.push(format!("The {max_sc:.0} psi pressure limit is below the vapour pressure ({pv:.0} psi): the tank exceeds it unsupercharged."));
    }
    let warm_pv = n2o::vapour_pressure_psig(input.tank_c + WARM_MARGIN_C);
    if warm_pv > max_sc {
        warnings.push(format!("If the tank warms {WARM_MARGIN_C:.0} °C, vapour pressure alone ({warm_pv:.0} psi) exceeds the {max_sc:.0} psi limit."));
    }
    let (min_fill, max_fill) = (lim.min_fill_kg, lim.max_fill_kg);
    let mut status = "ok";
    let (fill, psi);
    if max_fill < min_fill {
        warnings.push(format!(
            "The max fill ({max_fill:.2} kg: {}) is below the minimum fill ({min_fill:.2} kg).",
            lim.fill_limit_sources.join("; ")
        ));
        status = "unreachable_high";
        fill = max_fill.max(0.0);
        psi = nominal;
    } else {
        let a_max = cx.apogee(max_fill, nominal);
        let a_min = cx.apogee(min_fill, nominal);
        let t = input.target_m;
        if t >= a_min && t <= a_max {
            fill = cx.bisect(min_fill, max_fill, t, &|c, m| c.apogee(m, nominal), 0.005);
            psi = nominal;
        } else if t > a_max {
            let a_top = cx.apogee(max_fill, max_sc);
            if t <= a_top && max_sc > nominal {
                fill = max_fill;
                psi = cx.bisect(nominal, max_sc, t, &|c, p| c.apogee(max_fill, p), 1.0);
                warnings.push(format!("The target needs more than the max fill: supercharge raised above the {nominal:.0} psi nominal."));
            } else {
                status = "unreachable_high";
                fill = max_fill;
                psi = max_sc.max(nominal);
            }
        } else {
            let a_bot = cx.apogee(min_fill, p_low.min(nominal));
            if t >= a_bot && nominal > p_low {
                fill = min_fill;
                psi = cx.bisect(p_low, nominal, t, &|c, p| c.apogee(min_fill, p), 1.0);
                warnings.push(format!("The target is below the minimum-fill apogee: supercharge lowered below the {nominal:.0} psi nominal."));
            } else {
                status = "unreachable_low";
                fill = min_fill;
                psi = p_low.min(nominal);
            }
        }
    }
    let fill = round_to(fill, FILL_STEP_KG).clamp(min_fill.min(max_fill), max_fill.max(0.0));
    let psi = round_to(psi, PRESSURE_STEP_PSI).min(max_sc);
    let (r, impulse, sigma_rel) = cx.fly(fill, psi, 1.0, None, None);
    // Reach: max fill at max pressure, min fill unsupercharged.
    let max_reach = if status == "unreachable_high"
        && (fill - max_fill).abs() < 1e-9
        && (psi - max_sc).abs() < 1e-9
    {
        r.apogee_m
    } else {
        cx.apogee(max_fill, max_sc.max(nominal))
    };
    let min_reach = cx.apogee(min_fill, p_low.min(max_sc));
    // Band: the input-uncertainty table propagated (flight_predictor::band).
    let motor: &dyn flight_predictor::motor::MotorModel = match &input.physics {
        Some(pm) => pm,
        None => &input.fit,
    };
    let correction = |m: f64, t: f64, p: f64| input.impulse_correction(m, t, p);
    let case = flight_predictor::band::Case {
        cfg: &input.cfg,
        weather: &input.weather,
        motor,
        fill_kg: fill,
        tank_c: input.tank_c,
        supercharge_psi: psi,
        tank_volume_l: input.tank_volume_l,
        dt: input.dt,
        impulse_correction: Some(&correction),
    };
    let mut basis = input.band_basis.clone();
    basis.fill_measured = false;
    basis.fill_tolerance_kg = input.fill_tolerance_kg;
    basis.weather_manual = matches!(input.weather.provider.as_str(), "manual" | "assumed");
    basis.weather_lead_h = ((input.launch_ms - input.weather.fetched_ms).max(0) as f64) / 3.6e6;
    basis.gust_mps = input.weather.gust_mps;
    basis.pressure_measured |= input.weather.pressure_source.is_some();
    let (_, band, _) = case.band(&basis, flight_predictor::band::CONFIDENCE);
    cx.flights += band.flights;
    let sensitivity: Vec<Sensitivity> = band
        .contributors
        .iter()
        .map(|c| Sensitivity {
            factor: c.key.clone(),
            label: format!("{} {}", c.label, c.spread),
            minus_apogee_m: c.minus_m,
            plus_apogee_m: c.plus_m,
            sigma_m: c.sigma_m,
            share: c.share,
        })
        .collect();
    let dm = input.fill_tolerance_kg.max(0.05);
    let f_plus = cx.apogee(fill + dm, psi);
    let f_minus = cx.apogee((fill - dm).max(0.1), psi);
    let apogee_per_kg_m = (f_plus - f_minus) / (2.0 * dm);
    let sigma = band.sigma_m;
    if r.rail_exit_mps < MIN_RAIL_EXIT_MPS {
        warnings.push(format!(
            "Rail exit {:.1} m/s is below the {MIN_RAIL_EXIT_MPS} m/s minimum.",
            r.rail_exit_mps
        ));
    }
    if r.liftoff_s <= 0.0 {
        warnings.push("The motor does not lift the vehicle off the rail.".into());
    }
    match status {
        "unreachable_high" => {
            warnings.push(format!(
                "Target {:.0} m is not reachable: the most this vehicle can reach is about {:.0} m (max fill {max_fill:.2} kg at {:.0} psi).",
                input.target_m, max_reach, max_sc.max(nominal)
            ));
            if regulator_binds {
                warnings.push(format!(
                    "The supercharge is held at the N2 regulator set pressure ({max_sc:.0} psi); the planner never proposes a pressure above it."
                ));
            }
            if let Some([_, hi]) = input.launch_mass_window_kg {
                if max_fill + input.fill_tolerance_kg + FILL_STEP_KG > hi - 1e-9 {
                    warnings.push(format!(
                        "The fill is held inside the {hi:.2} kg top of the Launch mass window (less the fill tolerance): a larger fill could not launch."
                    ));
                }
            }
        }
        "unreachable_low" => warnings.push(format!(
            "Target {:.0} m is below the minimum-fill apogee of about {:.0} m ({min_fill:.2} kg: {}).",
            input.target_m,
            min_reach,
            lim.fill_limit_sources.join("; ")
        )),
        _ => {}
    }
    if (r.apogee_m - input.target_m).abs() > sigma.max(30.0) && status == "ok" {
        warnings.push(format!(
            "Rounded plan predicts {:.0} m for a {:.0} m target.",
            r.apogee_m, input.target_m
        ));
    }
    Solution {
        status: status.into(),
        target_apogee_m: input.target_m,
        fill_mass_kg: fill,
        supercharge_psi: psi,
        apogee_m: r.apogee_m,
        apogee_band_m: [band.low_m, band.high_m],
        apogee_sigma_m: sigma,
        apogee_band_confidence: band.confidence,
        apogee_band: Some(band),
        max_achievable_apogee_m: max_reach,
        min_achievable_apogee_m: min_reach,
        rail_exit_mps: r.rail_exit_mps,
        max_mach: r.max_mach,
        time_to_apogee_s: r.apogee_s - r.liftoff_s,
        burnout_s: r.burnout_s,
        drift_m: r.drift_m,
        drift_bearing_deg: r.drift_bearing_deg,
        impulse_ns: impulse,
        impulse_sigma_ns: impulse * sigma_rel,
        fill_band_kg: [
            round_to(fill / (1.0 + sigma_rel), 0.01).max(0.0),
            round_to(fill / (1.0 - sigma_rel).max(0.05), 0.01),
        ],
        limits: lim,
        warnings,
        flights: cx.flights,
        sensitivity,
        apogee_per_kg_m,
        landing_en_m: landing_en(&r),
    }
}

/// The landing point east/north of the pad from the flight's drift.
fn landing_en(r: &FlightResult) -> [f64; 2] {
    let b = r.drift_bearing_deg.to_radians();
    [r.drift_m * b.sin(), r.drift_m * b.cos()]
}
