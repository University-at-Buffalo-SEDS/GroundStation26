//! The flight-plan validation harness (docs/flight-validation.md).
//!
//! End to end, per scenario: the **planner** solves the fill for a target
//! apogee on a *forecast*; the **plan** flies that fill (the nominal
//! trajectory, the apogee band and the 95 % landing ellipse of the flight
//! plan's own Monte Carlo); an **"actual" flight** then flies the same fill on
//! the day's *true* weather with the motor, drag and recovery as they really
//! were (injected variations the planner does not know), with gusts; and the
//! two are compared: apogee, trajectory, landing, timing, and whether the truth
//! fell inside the predicted band and ellipse. The loss-of-signal estimate is
//! replayed on the same truth (signal cuts with and without the winds the
//! flight measured).
//!
//! Two engines fly the truth: `station` (the planner's own model with the
//! variations and Gauss-Markov gusts; fast, in every `cargo test`) and
//! `flightsim` (tools/flight_profile/flightsim.py, the model behind the
//! firmware simulator's flight profile and the IGT mock flights, with ejection
//! and opening shocks, canopy swing and the touchdown; run by
//! `scripts/validate_flight_plan.py`, and a committed sample checked in every
//! test run). The replay part flies the station's recorded flights and test
//! fires (`replay.rs`). Test-only: the CLI is `cargo test --release
//! flight_validation::cli -- --ignored --nocapture`, driven by the script.
use crate::apogee_planner::{self as planner, flight, motor, solver, weather};
use crate::flight_plan::{Ellipse, Rng, round};
use crate::los_predict;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) mod replay;
mod tests;

/// The launch site of the scenarios (the IREC/SA Cup pad, Midland TX).
pub(crate) const SITE: weather::Site = weather::Site {
    lat_deg: 31.758,
    lon_deg: -102.046,
    alt_msl_m: 890.016,
};
const CHI2_95: f64 = 5.991;
/// Forecast heights of the scenarios' winds aloft (m AGL).
const LEVELS_M: [f64; 6] = [500.0, 1000.0, 1500.0, 2000.0, 3000.0, 4000.0];

/// One day, plan and truth.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Scenario {
    pub id: String,
    pub seed: u64,
    pub target_m: f64,
    /// The weather the rocket flew, and the forecast the planner used.
    pub truth_weather: weather::Snapshot,
    pub forecast_weather: weather::Snapshot,
    /// The N2O temperature the planner assumed (the forecast surface) and the real one.
    pub planned_tank_c: f64,
    pub truth_tank_c: f64,
    /// The real fill against the planned one (the cutoff lands within the tolerance).
    pub fill_error_kg: f64,
    /// Unmodelled variations: impulse, drag, descent rates, main altitude, drogue delay.
    pub motor_factor: f64,
    pub cd_factor: f64,
    pub drogue_rate_factor: f64,
    pub main_rate_factor: f64,
    pub main_alt_offset_m: f64,
    pub drogue_delay_offset_s: f64,
    pub gust_sigma_mps: f64,
}

fn snapshot(
    temp_c: f64,
    pressure_pa: f64,
    wind: f64,
    from: f64,
    gust: f64,
    levels: Vec<weather::Level>,
    rh: f64,
) -> weather::Snapshot {
    weather::Snapshot {
        provider: "open_meteo".into(),
        fetched_ms: 0,
        valid_time_ms: 0,
        request_url: None,
        surface_temp_c: temp_c,
        surface_pressure_pa: Some(pressure_pa),
        wind_mps: wind,
        wind_from_deg: from.rem_euclid(360.0),
        gust_mps: gust,
        levels,
        site: SITE,
        relative_humidity_pct: Some(rh),
        pressure_source: None,
    }
}

/// `n` scenarios from `seed`: the true day (surface 0-35 °C, a standard site
/// pressure ± 600 Pa, surface wind 1-9 m/s veering and growing aloft, lapse
/// rates with the odd inversion, humidity), a forecast of it with realistic
/// errors (wind ±1.5 m/s and 15° shared, per level ±1 m/s and 8°, 1.5 °C,
/// 150 Pa), the N2O 3 °C off the forecast surface, the fill cutoff within
/// ±0.07 kg, and the unmodelled variations (impulse 5 %, drag 3 %, descent
/// rates 5 %, main altitude 10 m, drogue delay 0.3 s, gusts).
pub(crate) fn scenarios(n: usize, seed: u64) -> Vec<Scenario> {
    let std_p = flight::atmosphere(SITE.alt_msl_m, 0.0, 101_325.0).1;
    (0..n)
        .map(|k| {
            let s = seed.wrapping_mul(1_000_003).wrapping_add(k as u64);
            let mut r = Rng::new(s);
            let temp = r.uniform() * 35.0;
            let pressure = std_p + r.normal() * 600.0;
            let wind = 1.0 + r.uniform() * 8.0;
            let from = r.uniform() * 360.0;
            let gust = 0.5 + 0.15 * wind;
            let rh = 10.0 + r.uniform() * 70.0;
            let inversion = if r.uniform() < 0.25 {
                4.0 + r.uniform() * 4.0
            } else {
                0.0
            };
            let growth = 1.3 + r.uniform() * 1.2;
            let mut levels = Vec::new();
            let (mut sp, mut dir) = (wind, from);
            for h in LEVELS_M {
                sp = (wind * (1.0 + (growth - 1.0) * (h / 4000.0).sqrt()) + r.normal() * 1.5)
                    .max(0.5);
                dir += 6.0 + r.normal() * 10.0;
                let t = temp - 6.5 * h / 1000.0 + if h <= 500.0 { inversion } else { 0.0 };
                levels.push(weather::Level {
                    h_agl_m: h,
                    speed_mps: sp,
                    from_deg: dir.rem_euclid(360.0),
                    temp_c: Some(t),
                });
            }
            let _ = sp;
            let truth = snapshot(temp, pressure, wind, from, gust, levels.clone(), rh);
            // The forecast: shared and per-level errors.
            let (dw, dd, dt, dp) = (
                r.normal() * 1.5,
                r.normal() * 15.0,
                r.normal() * 1.5,
                r.normal() * 150.0,
            );
            let flevels = levels
                .iter()
                .map(|l| weather::Level {
                    h_agl_m: l.h_agl_m,
                    speed_mps: (l.speed_mps + dw + r.normal()).max(0.0),
                    from_deg: (l.from_deg + dd + r.normal() * 8.0).rem_euclid(360.0),
                    temp_c: l.temp_c.map(|t| t + dt),
                })
                .collect();
            let forecast = snapshot(
                temp + dt,
                pressure + dp,
                (wind + dw).max(0.0),
                from + dd,
                gust,
                flevels,
                rh,
            );
            Scenario {
                id: format!("s{seed}-{k:03}"),
                seed: s,
                target_m: 2000.0 + r.uniform() * 1200.0,
                planned_tank_c: temp + dt,
                truth_tank_c: temp + r.normal() * 3.0,
                fill_error_kg: (r.normal() * 0.035).clamp(-0.07, 0.07),
                motor_factor: (1.0 + r.normal() * 0.05).clamp(0.85, 1.15),
                cd_factor: (1.0 + r.normal() * 0.03).clamp(0.9, 1.1),
                drogue_rate_factor: (1.0 + r.normal() * 0.05).clamp(0.85, 1.15),
                main_rate_factor: (1.0 + r.normal() * 0.05).clamp(0.85, 1.15),
                main_alt_offset_m: (r.normal() * 10.0).clamp(-30.0, 30.0),
                drogue_delay_offset_s: (r.normal() * 0.3).clamp(-0.8, 0.8),
                gust_sigma_mps: gust,
                forecast_weather: forecast,
                truth_weather: truth,
            }
        })
        .collect()
}

/// The planner's base inputs: vehicle.json, the motor (`physics`: the hybrid
/// motor fitted to the station's seeded archive fires; `scaling`: the measured
/// curve scaled by the reference fit), the station's default limits.
#[derive(Clone)]
pub(crate) struct Base {
    pub input: solver::Input,
}

pub(crate) fn base(motor_model: &str) -> Base {
    let mut physics = None;
    let mut fit = motor::MotorFit::fit(&[motor::FitPoint::reference()]);
    if motor_model == "physics" {
        static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        let dir = DIR
            .get_or_init(|| crate::test_tmp::process_dir("gs-validation-fires"))
            .clone();
        let _ = crate::fire_archive::ensure_seeded(&dir);
        let inputs = crate::fire_archive::fit_inputs_in(&dir);
        fit = motor::MotorFit::fit(&planner::fit_points_from(inputs.clone()));
        let model = planner::hybrid::loaded().unwrap_or_else(|why| panic!("{why}"));
        let records = crate::fire_archive::fit_records(&inputs);
        let pf = planner::hybrid_fit::cached_fit(model, &records);
        let residual = planner::hybrid_fit::residual(
            model,
            &pf,
            &planner::hybrid_fit::fire_data(model, &records),
            Default::default(),
        );
        physics = Some(motor::PhysicsMotor {
            model,
            params: pf.params(model),
            sigma_rel: pf.impulse_sigma_rel,
            residual,
            pad_pa: flight::atmosphere(SITE.alt_msl_m, 0.0, 101_325.0).1,
        });
    }
    let w = weather::ManualWeather::default().snapshot(SITE, 0, 0);
    Base {
        input: solver::Input {
            cfg: flight::Config::reference(),
            weather: w,
            fit,
            physics,
            target_m: 2500.0,
            tank_c: 15.0,
            tank_volume_l: planner::DEFAULT_TANK_VOLUME_L,
            min_ullage: 0.15,
            min_fill_kg: 3.0,
            max_supercharge_psi: 750.0,
            limit_sources: vec!["validation".into()],
            nominal_supercharge_psi: 750.0,
            launch_ms: 0,
            dt: 0.002,
            regulators: solver::Regulators::default(),
            launch_mass_window_kg: Some([4.0, 9.0]),
            fill_tolerance_kg: 0.07,
            motor_correction: None,
            phase_correction: None,
            dispersion_scale: 1.0,
            band_basis: Default::default(),
        },
    }
}

/// What the plan predicted.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Prediction {
    pub status: String,
    pub fill_kg: f64,
    pub supercharge_psi: f64,
    pub apogee_m: f64,
    pub apogee_sigma_m: f64,
    pub apogee_s: f64,
    pub impulse_ns: f64,
    pub landing_en_m: [f64; 2],
    pub landing_s: f64,
    /// The Monte Carlo's 95 % landing ellipse: centre east/north, semi-axes, bearing.
    pub ellipse: Option<[f64; 5]>,
    /// The nominal trajectory: (t from ignition, e, n, u) every second.
    pub track: Vec<[f64; 4]>,
}

/// What happened.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Truth {
    pub apogee_m: f64,
    pub apogee_s: f64,
    pub landing_en_m: [f64; 2],
    pub landing_s: f64,
    /// (t from ignition, e, n, u) every second to the landing.
    pub track: Vec<[f64; 4]>,
    pub engine: String,
}

fn input_for(base: &Base, sc: &Scenario) -> solver::Input {
    let mut i = base.input.clone();
    i.weather = sc.forecast_weather.clone();
    i.tank_c = sc.planned_tank_c;
    i.target_m = sc.target_m;
    i
}

fn trace_track(tr: &flight::Trace) -> Vec<[f64; 4]> {
    let mut out: Vec<[f64; 4]> = Vec::new();
    let mut next = 0.0;
    for p in &tr.points {
        if p.t >= next {
            out.push([
                round(p.t, 3),
                round(p.pos[0], 2),
                round(p.pos[1], 2),
                round(p.pos[2], 2),
            ]);
            next = p.t.floor() + 1.0;
        }
    }
    if let Some(p) = tr.points.last() {
        out.push([
            round(p.t, 3),
            round(p.pos[0], 2),
            round(p.pos[1], 2),
            round(p.pos[2], 2),
        ]);
    }
    out
}

/// The motor for a fill, tank temperature and pressure with an impulse factor.
fn motor_for(i: &solver::Input, fill: f64, tank_c: f64, psi: f64, k: f64) -> motor::FillMotor {
    let k = k * i.impulse_correction(fill, tank_c, psi);
    match &i.physics {
        Some(pm) => {
            motor::physics_motor_for_fill(&i.cfg, pm, fill, tank_c, psi, i.tank_volume_l, k)
        }
        None => motor::motor_for_fill(&i.cfg, &i.fit, fill, tank_c, psi, i.tank_volume_l, k),
    }
}

/// The plan for a scenario at a given fill and pressure (no solve).
pub(crate) fn predict_at(
    base: &Base,
    sc: &Scenario,
    fill: f64,
    psi: f64,
    samples: u32,
) -> Prediction {
    let i = input_for(base, sc);
    let env = i.weather.environment(
        i.cfg.environment.wind_shear_exponent,
        i.cfg.environment.wind_profile_cap,
    );
    let fm = motor_for(&i, fill, i.tank_c, psi, 1.0);
    let mut tr = flight::Trace::new(0.05, 0.5);
    let r = flight::fly_traced(&i.cfg, &env, &fm.motor, i.dt, Some(&mut tr));
    let landing = tr.points.last().map_or([0.0; 2], |p| [p.pos[0], p.pos[1]]);
    let landing_s = tr.points.last().map_or(0.0, |p| p.t);
    let sig = crate::flight_plan::sigmas(&i, fill, fm.sigma_rel);
    let (mut sd, mut ellipse) = (0.0, None);
    if samples > 0 {
        let runs = crate::flight_plan::monte_carlo(&i.cfg, &env, &fm.motor, &sig, samples, sc.seed);
        let ap: Vec<f64> = runs.iter().map(|x| x.0).collect();
        let mean = ap.iter().sum::<f64>() / ap.len() as f64;
        sd = (ap.iter().map(|a| (a - mean).powi(2)).sum::<f64>() / (ap.len().max(2) - 1) as f64)
            .sqrt();
        let pts: Vec<(f64, f64)> = runs.iter().map(|x| (x.1, x.2)).collect();
        ellipse = Ellipse::of(&pts, CHI2_95).map(|e| {
            [
                e.e,
                e.n,
                e.semi_major_m,
                e.semi_minor_m,
                e.major_bearing_deg,
            ]
        });
    }
    Prediction {
        status: "ok".into(),
        fill_kg: fill,
        supercharge_psi: psi,
        apogee_m: r.apogee_m,
        apogee_sigma_m: sd,
        apogee_s: r.apogee_s,
        impulse_ns: fm.impulse_ns,
        landing_en_m: landing,
        landing_s,
        ellipse,
        track: trace_track(&tr),
    }
}

/// Planner → plan: solves the fill on the forecast, then flies the plan. The
/// plan's apogee σ is the solver's band (impulse, wind, temperature, fill).
pub(crate) fn predict(base: &Base, sc: &Scenario, samples: u32) -> Prediction {
    let s = solver::solve(&input_for(base, sc));
    let mut p = predict_at(base, sc, s.fill_mass_kg, s.supercharge_psi, samples);
    p.status = s.status;
    p.apogee_sigma_m = s.apogee_sigma_m;
    p
}

/// The truth's vehicle (drag, recovery as they really were).
pub(crate) fn truth_config(base: &Base, sc: &Scenario) -> flight::Config {
    let mut c = base.input.cfg.clone();
    c.aero.cd_scale *= sc.cd_factor;
    let r = &mut c.recovery;
    r.drogue_descent_mps *= sc.drogue_rate_factor;
    r.main_descent_mps *= sc.main_rate_factor;
    r.main_deploy_alt_agl_m += sc.main_alt_offset_m;
    r.drogue_delay_after_apogee_s =
        (r.drogue_delay_after_apogee_s + sc.drogue_delay_offset_s).max(0.0);
    c
}

/// The motor as it really burned: the planned fill plus the cutoff error, at
/// the real N2O temperature, times the unmodelled impulse variation.
pub(crate) fn truth_motor(base: &Base, sc: &Scenario, p: &Prediction) -> flight::Motor {
    let mut i = input_for(base, sc);
    i.weather = sc.truth_weather.clone();
    motor_for(
        &i,
        p.fill_kg + sc.fill_error_kg,
        sc.truth_tank_c,
        p.supercharge_psi,
        sc.motor_factor,
    )
    .motor
}

/// The station engine's "actual" flight.
pub(crate) fn truth_station(base: &Base, sc: &Scenario, p: &Prediction) -> Truth {
    let cfg = truth_config(base, sc);
    let mut env = sc.truth_weather.environment(
        cfg.environment.wind_shear_exponent,
        cfg.environment.wind_profile_cap,
    );
    env.gusts = Some(flight::Gusts {
        sigma_mps: sc.gust_sigma_mps,
        tau_s: 2.0,
        seed: sc.seed,
    });
    let m = truth_motor(base, sc, p);
    let mut tr = flight::Trace::new(0.05, 0.5);
    let r = flight::fly_traced(&cfg, &env, &m, 0.002, Some(&mut tr));
    let last = tr.points.last().cloned();
    Truth {
        apogee_m: r.apogee_m,
        apogee_s: r.apogee_s,
        landing_en_m: last.as_ref().map_or([0.0; 2], |p| [p.pos[0], p.pos[1]]),
        landing_s: last.map_or(0.0, |p| p.t),
        track: trace_track(&tr),
        engine: "station".into(),
    }
}

/// The flightsim.py job for a scenario (tools/flight_profile/validation_truth.py).
pub(crate) fn job(base: &Base, sc: &Scenario, p: &Prediction, dt: f64) -> Value {
    let cfg = truth_config(base, sc);
    let env = sc.truth_weather.environment(
        cfg.environment.wind_shear_exponent,
        cfg.environment.wind_profile_cap,
    );
    let m = truth_motor(base, sc, p);
    let r = &cfg.recovery;
    json!({
        "id": sc.id, "seed": sc.seed % 1_000_000_007, "dt": dt,
        "config": {
            "environment": {
                "site_lat_deg": SITE.lat_deg, "site_lon_deg": SITE.lon_deg, "site_msl_m": SITE.alt_msl_m,
                "temp_offset_k": env.temp_offset_k, "p_sl_pa": env.p_sl_pa,
                "wind_mps": env.wind.surface_mps, "wind_from_deg": env.wind.from_deg,
                "wind_levels": env.wind.levels.iter().map(|l| [l.0, l.1, l.2]).collect::<Vec<_>>(),
                "gust_sigma_mps": sc.gust_sigma_mps, "gust_tau_s": 2.0,
            },
            "aero": {"cd_scale": cfg.aero.cd_scale},
            "recovery": {
                "drogue_descent_mps": r.drogue_descent_mps, "main_descent_mps": r.main_descent_mps,
                "main_deploy_alt_agl_m": r.main_deploy_alt_agl_m,
                "drogue_delay_after_apogee_s": r.drogue_delay_after_apogee_s,
            },
        },
        "motor": {
            "t": m.t, "f": m.f, "prop_kg": m.prop_kg, "exit_d": m.exit_d,
            "osc_amp": m.osc_amp, "osc_hz": m.osc_hz,
            "prop_curve": m.prop_curve, "exit_area_m2": m.exit_area_m2, "pa_ref": m.pa_ref,
        },
    })
}

// ------------------------------------------------------------ loss of signal

/// The loss-of-signal estimate replayed on a truth track: cut at each time,
/// predict the landing from the last 1 Hz "fix" (velocity from the fix 2 s
/// before), with and without the drift the flight measured up to the cut.
/// Returns (cut s, phase, error without, error with the measured winds) per cut.
pub(crate) fn los_cuts(
    base: &Base,
    sc: &Scenario,
    truth: &Truth,
    cuts: &[f64],
) -> Vec<(f64, &'static str, f64, f64)> {
    let tr = &truth.track;
    if tr.len() < 10 {
        return Vec::new();
    }
    let apo_t = truth.apogee_s;
    let mut out = Vec::new();
    for &cut in cuts {
        let Some(i) = tr.iter().position(|p| p[0] >= cut) else {
            continue;
        };
        let Some(j) = tr.iter().rposition(|p| p[0] <= tr[i][0] - 2.0) else {
            continue;
        };
        if i + 1 >= tr.len() {
            continue;
        }
        let (a, b) = (tr[i], tr[j]);
        let dt = a[0] - b[0];
        let phase = if a[0] < apo_t {
            los_predict::Phase::Coast
        } else if a[3] > base.input.cfg.recovery.main_deploy_alt_agl_m + sc.main_alt_offset_m {
            los_predict::Phase::Drogue
        } else {
            los_predict::Phase::Main
        };
        let o = crate::flight_plan::Origin {
            lat_deg: SITE.lat_deg,
            lon_deg: SITE.lon_deg,
            alt_msl_m: SITE.alt_msl_m,
        };
        let (lat, lon) = o.lat_lon(a[1], a[2]);
        let fix = los_predict::LastFix {
            t_ms: (a[0] * 1000.0) as i64,
            lat_deg: lat,
            lon_deg: lon,
            alt_msl_m: SITE.alt_msl_m + a[3],
            ve_mps: Some((a[1] - b[1]) / dt),
            vn_mps: Some((a[2] - b[2]) / dt),
            vu_mps: Some((a[3] - b[3]) / dt),
            source: Some("truth".into()),
        };
        let model =
            los_predict::Model::with_config(base.input.cfg.clone(), &sc.forecast_weather, SITE);
        let land = truth.landing_en_m;
        let err = |m: &los_predict::Model| {
            let p = los_predict::predict(m, &fix, Some(phase), 0.0, 0, 1);
            ((p.landing_en.0 - land[0]).powi(2) + (p.landing_en.1 - land[1]).powi(2)).sqrt()
        };
        let plain = err(&model);
        let drift: Vec<los_predict::DriftObs> = tr[..=i]
            .windows(3)
            .map(|w| los_predict::DriftObs {
                t_ms: (w[2][0] * 1000.0) as i64,
                h_agl: 0.5 * (w[2][3] + w[0][3]),
                ve: (w[2][1] - w[0][1]) / (w[2][0] - w[0][0]),
                vn: (w[2][2] - w[0][2]) / (w[2][0] - w[0][0]),
                vu: (w[2][3] - w[0][3]) / (w[2][0] - w[0][0]),
            })
            .collect();
        let mut measured = model.clone();
        let _ = measured.with_flight_data(&drift, fix.t_ms, Some(phase));
        let with = err(&measured);
        out.push((
            cut,
            match phase {
                los_predict::Phase::Coast => "coast",
                los_predict::Phase::Drogue => "drogue",
                _ => "main",
            },
            plain,
            with,
        ));
    }
    out
}

// ------------------------------------------------------------ scoring

/// One scenario's comparison.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct CaseResult {
    pub id: String,
    pub status: String,
    pub target_m: f64,
    pub fill_kg: f64,
    pub predicted_apogee_m: f64,
    pub actual_apogee_m: f64,
    pub apogee_error_m: f64,
    pub apogee_sigma_m: f64,
    pub target_miss_m: f64,
    pub apogee_time_error_s: f64,
    pub landing_error_m: f64,
    pub landing_time_error_s: f64,
    /// Squared Mahalanobis distance of the actual landing in the predicted ellipse.
    pub landing_m2: Option<f64>,
    /// RMS distance between the predicted and the actual trajectory to apogee (1 Hz).
    pub ascent_rms_m: f64,
    /// (cut s, phase, landing error without / with the measured winds).
    pub los: Vec<(f64, &'static str, f64, f64)>,
}

pub(crate) fn compare(
    sc: &Scenario,
    p: &Prediction,
    t: &Truth,
    los: Vec<(f64, &'static str, f64, f64)>,
) -> CaseResult {
    let d = [
        t.landing_en_m[0] - p.landing_en_m[0],
        t.landing_en_m[1] - p.landing_en_m[1],
    ];
    let m2 = p.ellipse.map(|e| {
        let k = CHI2_95.sqrt();
        let (s1, s2) = ((e[2] / k).max(1.0), (e[3] / k).max(1.0));
        let b = e[4].to_radians();
        let (dx, dy) = (t.landing_en_m[0] - e[0], t.landing_en_m[1] - e[1]);
        let along = dx * b.sin() + dy * b.cos();
        let across = dx * b.cos() - dy * b.sin();
        (along / s1).powi(2) + (across / s2).powi(2)
    });
    let mut sq = Vec::new();
    for a in t.track.iter().filter(|a| a[0] <= t.apogee_s) {
        if let Some(b) = p
            .track
            .iter()
            .min_by(|x, y| (x[0] - a[0]).abs().total_cmp(&(y[0] - a[0]).abs()))
            && (b[0] - a[0]).abs() < 0.6
        {
            sq.push((1..4).map(|k| (a[k] - b[k]).powi(2)).sum::<f64>());
        }
    }
    CaseResult {
        id: sc.id.clone(),
        status: p.status.clone(),
        target_m: sc.target_m,
        fill_kg: p.fill_kg,
        predicted_apogee_m: p.apogee_m,
        actual_apogee_m: t.apogee_m,
        apogee_error_m: p.apogee_m - t.apogee_m,
        apogee_sigma_m: p.apogee_sigma_m,
        target_miss_m: t.apogee_m - sc.target_m,
        apogee_time_error_s: p.apogee_s - t.apogee_s,
        landing_error_m: (d[0] * d[0] + d[1] * d[1]).sqrt(),
        landing_time_error_s: p.landing_s - t.landing_s,
        landing_m2: m2,
        ascent_rms_m: if sq.is_empty() {
            0.0
        } else {
            (sq.iter().sum::<f64>() / sq.len() as f64).sqrt()
        },
        los,
    }
}

/// mean, sd, rms, p50, p95, max |x|.
pub(crate) fn stats(v: &[f64]) -> Value {
    if v.is_empty() {
        return Value::Null;
    }
    let n = v.len() as f64;
    let mean = v.iter().sum::<f64>() / n;
    let sd = (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (n - 1.0).max(1.0)).sqrt();
    let rms = (v.iter().map(|x| x * x).sum::<f64>() / n).sqrt();
    let mut a: Vec<f64> = v.iter().map(|x| x.abs()).collect();
    a.sort_by(f64::total_cmp);
    let pct = |q: f64| a[((q * (a.len() - 1) as f64).round() as usize).min(a.len() - 1)];
    json!({"n": v.len(), "mean": round(mean, 2), "sd": round(sd, 2), "rms": round(rms, 2),
           "p50_abs": round(pct(0.5), 2), "p95_abs": round(pct(0.95), 2), "max_abs": round(a[a.len() - 1], 2)})
}

/// The error statistics over the cases.
pub(crate) fn summary(results: &[CaseResult]) -> Value {
    let ok: Vec<&CaseResult> = results.iter().filter(|r| r.status == "ok").collect();
    let col = |f: &dyn Fn(&CaseResult) -> f64| ok.iter().map(|r| f(r)).collect::<Vec<_>>();
    let frac = |f: &dyn Fn(&CaseResult) -> bool| {
        if ok.is_empty() {
            0.0
        } else {
            round(
                ok.iter().filter(|r| f(r)).count() as f64 / ok.len() as f64,
                3,
            )
        }
    };
    let with_m2: Vec<f64> = ok.iter().filter_map(|r| r.landing_m2).collect();
    let mut los: std::collections::BTreeMap<&str, (Vec<f64>, Vec<f64>)> = Default::default();
    for r in &ok {
        for (_, ph, a, b) in &r.los {
            let e = los.entry(ph).or_default();
            e.0.push(*a);
            e.1.push(*b);
        }
    }
    json!({
        "cases": results.len(), "solved": ok.len(),
        "apogee_error_m": stats(&col(&|r| r.apogee_error_m)),
        "apogee_error_pct": stats(&col(&|r| 100.0 * r.apogee_error_m / r.actual_apogee_m.max(1.0))),
        "target_miss_m": stats(&col(&|r| r.target_miss_m)),
        "apogee_time_error_s": stats(&col(&|r| r.apogee_time_error_s)),
        "ascent_track_rms_m": stats(&col(&|r| r.ascent_rms_m)),
        "landing_error_m": stats(&col(&|r| r.landing_error_m)),
        "landing_time_error_s": stats(&col(&|r| r.landing_time_error_s)),
        "apogee_within_1_sigma": frac(&|r| r.apogee_error_m.abs() <= r.apogee_sigma_m),
        "apogee_within_2_sigma": frac(&|r| r.apogee_error_m.abs() <= 2.0 * r.apogee_sigma_m),
        "landing_inside_95_ellipse": if with_m2.is_empty() { Value::Null } else {
            json!(round(with_m2.iter().filter(|m| **m <= CHI2_95).count() as f64 / with_m2.len() as f64, 3))
        },
        "los_landing_error_m": los.iter().map(|(ph, (a, b))| (ph.to_string(), json!({"forecast_only": stats(a), "with_measured_winds": stats(b)}))).collect::<serde_json::Map<_, _>>(),
    })
}

/// A plain-text table of a summary.
pub(crate) fn text(summary: &Value, title: &str) -> String {
    let mut out = format!(
        "== {title}: {} cases, {} solved\n",
        summary["cases"], summary["solved"]
    );
    let row = |name: &str, v: &Value| {
        format!(
            "  {name:<26} mean {:>8} sd {:>8} rms {:>8} p50|x| {:>8} p95|x| {:>8} max|x| {:>8}\n",
            v["mean"], v["sd"], v["rms"], v["p50_abs"], v["p95_abs"], v["max_abs"]
        )
    };
    for k in [
        "apogee_error_m",
        "apogee_error_pct",
        "target_miss_m",
        "apogee_time_error_s",
        "ascent_track_rms_m",
        "landing_error_m",
        "landing_time_error_s",
    ] {
        out.push_str(&row(k, &summary[k]));
    }
    out.push_str(&format!(
        "  coverage: apogee within 1σ {} / 2σ {}; landing inside the 95 % ellipse {}\n",
        summary["apogee_within_1_sigma"],
        summary["apogee_within_2_sigma"],
        summary["landing_inside_95_ellipse"]
    ));
    if let Some(m) = summary["los_landing_error_m"].as_object() {
        for (ph, v) in m {
            out.push_str(&format!(
                "  LOS cut in {ph:<7} landing error: forecast only p50 {} p95 {} | with measured winds p50 {} p95 {}\n",
                v["forecast_only"]["p50_abs"], v["forecast_only"]["p95_abs"],
                v["with_measured_winds"]["p50_abs"], v["with_measured_winds"]["p95_abs"]
            ));
        }
    }
    out
}

/// Runs scenarios on the station engine (in parallel).
pub(crate) fn run_station(base: &Base, scs: &[Scenario], samples: u32) -> Vec<CaseResult> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 16);
    let mut out: Vec<Option<CaseResult>> = vec![None; scs.len()];
    std::thread::scope(|scope| {
        for (k, chunk) in out
            .chunks_mut(scs.len().div_ceil(threads).max(1))
            .enumerate()
        {
            let start = k * scs.len().div_ceil(threads).max(1);
            scope.spawn(move || {
                for (j, slot) in chunk.iter_mut().enumerate() {
                    let sc = &scs[start + j];
                    let p = predict(base, sc, samples);
                    let t = truth_station(base, sc, &p);
                    let los = los_cuts(base, sc, &t, &los_times(&t));
                    *slot = Some(compare(sc, &p, &t, los));
                }
            });
        }
    });
    out.into_iter().flatten().collect()
}

/// Signal cuts along a truth: mid-coast, just after apogee, mid-drogue, under the main.
pub(crate) fn los_times(t: &Truth) -> Vec<f64> {
    let a = t.apogee_s;
    let l = t.landing_s;
    vec![a - 8.0, a + 5.0, a + 0.35 * (l - a), a + 0.8 * (l - a)]
}
