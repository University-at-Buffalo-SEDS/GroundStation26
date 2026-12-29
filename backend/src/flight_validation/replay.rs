//! Replay of what the station has recorded (docs/flight-validation.md,
//! "Replay"): the committed IGT mock flights (`test-data/igt`, FC SD sensor
//! files: barometer and GPS), the fire archive's test fires and, from a
//! station's data folder (`GS_VALIDATION_DATA`), its accepted fires and the
//! flights it recorded with their pre-flight predictions.
use super::*;
use crate::model_learning::FlightRecord;
use std::path::{Path, PathBuf};

pub(crate) fn igt_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-data/igt")
}

/// The committed mock flights, sorted by name.
pub(crate) fn igt_datasets() -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = std::fs::read_dir(igt_root())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("summary.json").exists())
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
        .collect();
    out.sort();
    out
}

/// The station's prediction of a mock flight from its own conditions
/// (summary.json: motor impulse, wind, gusts as a σ only), flown on the
/// planner's model: (config, environment, motor).
pub(crate) fn igt_model(dir: &Path) -> (flight::Config, flight::Environment, flight::Motor, Value) {
    let summary: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("summary.json")).unwrap()).unwrap();
    let mut cfg = flight::Config::reference();
    cfg.motor.total_impulse_ns = summary["motor"]["total_impulse_ns"].as_f64();
    let m = flight::Motor::from_config(&cfg.motor, flight::THRUST_CSV);
    let mut env = flight::Environment::from_config(&cfg);
    env.wind = flight::WindProfile::power_law(
        summary["wind"]["mps"].as_f64().unwrap_or(0.0),
        summary["wind"]["from_deg"].as_f64().unwrap_or(0.0),
        cfg.environment.wind_shear_exponent,
        cfg.environment.wind_profile_cap,
    );
    (cfg, env, m, summary)
}

/// LOS cuts on a recorded flight: the GPS track (1 Hz) as the truth.
fn record_truth(rec: &FlightRecord) -> Truth {
    let ign = rec.events.ignition_s.unwrap_or(0.0);
    let mut track: Vec<[f64; 4]> = Vec::new();
    let mut next = 0.0;
    for s in &rec.samples {
        if let (Some(e), Some(n), Some(u)) = (s.e_m, s.n_m, s.gps_alt_m)
            && s.t_s - ign >= next
        {
            track.push([s.t_s - ign, e, n, u]);
            next = (s.t_s - ign).floor() + 1.0;
        }
    }
    Truth {
        apogee_m: rec.events.apogee_agl_m.unwrap_or(0.0),
        apogee_s: rec.events.apogee_s.unwrap_or(0.0) - ign,
        landing_en_m: rec.landing_en_m.unwrap_or([0.0; 2]),
        landing_s: rec.events.landing_s.unwrap_or(0.0) - ign,
        track,
        engine: "recorded".into(),
    }
}

/// Every committed mock flight: predicted against recorded apogee, landing
/// and timing, and the loss-of-signal estimate cut along its GPS track.
pub(crate) fn replay_igt() -> Vec<Value> {
    igt_datasets()
        .into_iter()
        .map(|(name, dir)| {
            let rec = crate::model_learning::record_from_igt(&dir).unwrap();
            let (cfg, env, m, summary) = igt_model(&dir);
            let mut tr = flight::Trace::new(0.05, 0.5);
            let r = flight::fly_traced(&cfg, &env, &m, 0.002, Some(&mut tr));
            let ign = summary["ignition_s"].as_f64().unwrap_or(0.0);
            let landing = tr.points.last().map_or([0.0; 2], |p| [p.pos[0], p.pos[1]]);
            let truth = record_truth(&rec);
            let d = [
                truth.landing_en_m[0] - landing[0],
                truth.landing_en_m[1] - landing[1],
            ];
            let wind = &summary["wind"];
            let snap = weather::ManualWeather {
                surface_temp_c: flight::atmosphere(SITE.alt_msl_m, 0.0, 101_325.0).0 - 273.15,
                wind_mps: wind["mps"].as_f64().unwrap_or(0.0),
                wind_from_deg: wind["from_deg"].as_f64().unwrap_or(0.0),
                gust_mps: wind["gust_sigma_mps"].as_f64().unwrap_or(0.0),
                ..Default::default()
            }
            .snapshot(SITE, 0, 0);
            let sc = Scenario {
                id: name.clone(),
                seed: 1,
                target_m: 0.0,
                truth_weather: snap.clone(),
                forecast_weather: snap,
                planned_tank_c: 15.0,
                truth_tank_c: 15.0,
                fill_error_kg: 0.0,
                motor_factor: 1.0,
                cd_factor: 1.0,
                drogue_rate_factor: 1.0,
                main_rate_factor: 1.0,
                main_alt_offset_m: summary["main_alt_m"].as_f64().unwrap_or(457.2)
                    - cfg.recovery.main_deploy_alt_agl_m,
                drogue_delay_offset_s: 0.0,
                gust_sigma_mps: 0.0,
            };
            let b = Base {
                input: solver::Input {
                    cfg: cfg.clone(),
                    ..base("scaling").input
                },
            };
            let cuts = los_cuts(&b, &sc, &truth, &los_times(&truth));
            json!({
                "dataset": name,
                "predicted": {"apogee_m": round(r.apogee_m, 1), "apogee_s": round(r.apogee_s, 2),
                              "landing_en_m": [round(landing[0], 1), round(landing[1], 1)],
                              "landing_s": round(tr.points.last().map_or(0.0, |p| p.t), 1)},
                "recorded": {"apogee_m": summary["apogee_m_agl"], "apogee_s": round(summary["apogee_s"].as_f64().unwrap_or(0.0) - ign, 2),
                             "landing_en_m": truth.landing_en_m.map(|x| round(x, 1)),
                             "landing_s": round(summary["landing_s"].as_f64().unwrap_or(0.0) - ign, 1),
                             "glitches": summary["glitches"].as_array().map_or(0, |g| g.len())},
                "apogee_error_m": round(r.apogee_m - summary["apogee_m_agl"].as_f64().unwrap_or(0.0), 1),
                "landing_error_m": round((d[0] * d[0] + d[1] * d[1]).sqrt(), 1),
                "los_cuts": cuts.iter().map(|(t, ph, a, b)| json!({"cut_s": round(*t, 1), "phase": ph, "forecast_only_m": round(*a, 1), "with_measured_winds_m": round(*b, 1)})).collect::<Vec<_>>(),
            })
        })
        .collect()
}

/// The archive's fires: the motor model's impulse for each fire's fill and
/// conditions against the measured impulse. With one fire the physics fit is
/// in-sample (it was fitted to that fire); with more, the scaling fit is also
/// shown leave-one-out.
pub(crate) fn replay_fires(data: Option<&Path>) -> Vec<Value> {
    let dir = match data {
        Some(d) => d.to_path_buf(),
        None => {
            static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
            let d = DIR
                .get_or_init(|| crate::test_tmp::process_dir("gs-validation-replay"))
                .clone();
            let _ = crate::fire_archive::ensure_seeded(&d);
            d
        }
    };
    let inputs = crate::fire_archive::fit_inputs_in(&dir);
    let physics = base("physics");
    inputs
        .iter()
        .map(|f| {
            let tank_c = f
                .tank_temp_c
                .or_else(|| {
                    f.tank_psi_at_ignition
                        .filter(|_| f.supercharge_psi.is_none())
                        .map(|p| planner::n2o::saturation_temperature_c((p + 14.696) * 6894.757))
                })
                .unwrap_or(15.0);
            let psi = f.supercharge_psi.or(f.tank_psi_at_ignition).unwrap_or(0.0);
            let i = &physics.input;
            let pm = i.physics.as_ref().unwrap();
            let ph = motor::physics_motor_for_fill(
                &i.cfg,
                pm,
                f.fill_kg,
                tank_c,
                psi,
                i.tank_volume_l,
                1.0,
            );
            let others: Vec<_> = inputs.iter().filter(|o| o.id != f.id).cloned().collect();
            let loo = (!others.is_empty()).then(|| {
                let fit = motor::MotorFit::fit(&planner::fit_points_from(others));
                motor::motor_for_fill(&i.cfg, &fit, f.fill_kg, tank_c, psi, i.tank_volume_l, 1.0)
                    .impulse_ns
            });
            json!({
                "id": f.id, "fill_kg": f.fill_kg, "tank_c": round(tank_c, 1), "psi": psi,
                "measured_ns": f.impulse_ns, "sigma_ns": f.impulse_sigma_ns,
                "physics_ns": round(ph.impulse_ns, 1),
                "physics_error_pct": round(100.0 * (ph.impulse_ns / f.impulse_ns - 1.0), 2),
                "in_sample": true,
                "scaling_leave_one_out_ns": loo.map(|x| round(x, 1)),
            })
        })
        .collect()
}

/// A station's recorded flights (accepted) against the predictions they kept.
pub(crate) fn replay_flights(data: &Path) -> Vec<Value> {
    crate::model_learning::load_flights(data)
        .into_iter()
        .filter(|f| f.usable())
        .map(|f| {
            let p = f.predicted.clone().unwrap_or_default();
            let miss = f
                .landing_en_m
                .zip(p.landing_en_m)
                .map(|(a, b)| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt());
            json!({
                "id": f.id, "label": f.label, "simulated": f.simulated,
                "predicted_apogee_m": p.apogee_m, "actual_apogee_m": f.events.apogee_agl_m,
                "apogee_error_m": p.apogee_m.zip(f.events.apogee_agl_m).map(|(a, b)| round(a - b, 1)),
                "landing_error_m": miss.map(|m| round(m, 1)),
            })
        })
        .collect()
}
