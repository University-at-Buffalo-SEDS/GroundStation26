//! Synthetic datasets with a known truth prove the learning converges; bad
//! datasets prove the guards; the IGT mock flights are the recorded flights;
//! the store and review flow run against a station.
use super::flight_fit::{Events, Predicted, PredictedEllipse, Sample};
use super::motor_fit::{Conditions, FEATURES, FireObs};
use super::*;
use crate::flight_plan::Rng;

/// The launch site of the synthetic flights (the IREC/SA Cup pad).
const SITE: weather::Site = weather::Site {
    lat_deg: 31.758,
    lon_deg: -102.046,
    alt_msl_m: 890.016,
};

// ------------------------------------------------------------ motor

/// The true condition dependence of the synthetic fires (ln units per
/// standardised unit: N2O temperature +5 %/10 °C, tank pressure -3 %/150 psi,
/// ambient temperature none, ambient pressure +2 %/5 kPa, fill none) and a
/// 3 % bias of the base model.
const TRUE_B: [f64; 6] = [0.03, 0.05, -0.03, 0.0, 0.02, 0.0];

fn true_ln(c: &Conditions) -> f64 {
    let x = c.x();
    TRUE_B[0] + (0..5).map(|j| TRUE_B[j + 1] * x[j]).sum::<f64>()
}

fn random_conditions(r: &mut Rng) -> Conditions {
    Conditions {
        n2o_temp_c: Some(-5.0 + 40.0 * r.uniform()),
        tank_psi: Some(400.0 + 500.0 * r.uniform()),
        ambient_c: Some(40.0 * r.uniform() - 2.0),
        ambient_kpa: Some(85.0 + 15.0 * r.uniform()),
        fill_kg: Some(4.0 + 5.0 * r.uniform()),
    }
}

/// `n` fires with 3 % measurement noise around the true dependence.
fn synthetic_fires(n: usize, seed: u64) -> Vec<FireObs> {
    let mut r = Rng::new(seed);
    (0..n)
        .map(|i| {
            let cond = random_conditions(&mut r);
            let model = 9_000.0 + 3_000.0 * r.uniform();
            let measured = model * true_ln(&cond).exp() * (1.0 + 0.03 * r.normal());
            FireObs {
                id: format!("fire-{i}"),
                label: format!("synthetic {i}"),
                cond,
                measured_ns: measured,
                sigma_ns: 0.03 * measured,
                model_ns: model,
            }
        })
        .collect()
}

/// The factor's RMS error (%) against the truth over held-out conditions.
fn factor_error_pct(c: &MotorCorrection) -> f64 {
    let mut r = Rng::new(99);
    let errs: Vec<f64> = (0..400)
        .map(|_| {
            let cond = random_conditions(&mut r);
            (c.factor(&cond) / true_ln(&cond).exp() - 1.0) * 100.0
        })
        .collect();
    (errs.iter().map(|e| e * e).sum::<f64>() / errs.len() as f64).sqrt()
}

/// More fires, a better motor: the held-out error of the learned correction
/// falls as the archive grows, and with 48 fires every coefficient is within
/// 0.015 of the truth (a 1.5 % effect per standard unit).
#[test]
fn the_motor_condition_fit_converges_on_synthetic_fires() {
    let mut errs = Vec::new();
    println!(
        "fires  held-out factor error %  coefficients (b0, N2O T, tank p, ambient T, ambient p, fill)"
    );
    for n in [3, 6, 12, 24, 48] {
        // Averaged over five archives to show the trend, not one draw's luck.
        let mut e = 0.0;
        let mut last = None;
        for seed in 0..5 {
            let rep = motor_fit::fit(&synthetic_fires(n, 1_000 + seed));
            e += factor_error_pct(&rep.correction) / 5.0;
            last = Some(rep);
        }
        let rep = last.unwrap();
        println!(
            "{n:>5}  {e:>23.2}  {:?}",
            rep.correction
                .coef
                .iter()
                .map(|c| (c * 1000.0).round() / 1000.0)
                .collect::<Vec<_>>()
        );
        errs.push(e);
    }
    // Base model alone (no correction): the bias plus the condition effects.
    let none = factor_error_pct(&MotorCorrection {
        coef: vec![0.0; 6],
        sigma: vec![0.0; 6],
        fitted: vec![false; 5],
        fires: 0,
    });
    println!("base model alone: {none:.2} %");
    assert!(errs[0] < none, "{errs:?} vs {none}");
    for w in errs.windows(2) {
        assert!(w[1] < w[0] + 0.1, "{errs:?}");
    }
    assert!(errs[4] < 1.0, "{errs:?}");
    let rep = motor_fit::fit(&synthetic_fires(48, 7));
    for (k, (got, want)) in rep.correction.coef.iter().zip(TRUE_B).enumerate() {
        assert!(
            (got - want).abs() < 0.015,
            "coefficient {k}: {got} vs {want}"
        );
    }
    assert!(rep.correction.fitted.iter().all(|f| *f));
    assert!(rep.rms_after_pct < rep.rms_before_pct);
    assert!(rep.chi2_reduced.unwrap() < 2.0);
}

/// One bad dataset cannot wreck the model: a fire 45 % low (a partial burn, a
/// load-cell fault) is rejected at the gate, one 25 % high among consistent
/// fires is rejected as an outlier, and the fit of the others stands.
#[test]
fn one_bad_fire_cannot_wreck_the_motor_model() {
    let good = synthetic_fires(16, 3);
    let clean = motor_fit::fit(&good);
    let mut bad = good.clone();
    let mut partial = bad[0].clone();
    partial.id = "partial-burn".into();
    partial.measured_ns *= 0.55;
    let mut spike = bad[1].clone();
    spike.id = "load-cell-spike".into();
    spike.measured_ns *= 1.25;
    bad.push(partial);
    bad.push(spike);
    let rep = motor_fit::fit(&bad);
    let rejected: Vec<&str> = rep.rejected.iter().map(|r| r.0.as_str()).collect();
    assert!(rejected.contains(&"partial-burn"), "{:?}", rep.rejected);
    assert!(rejected.contains(&"load-cell-spike"), "{:?}", rep.rejected);
    assert!(
        rep.rejected[0].1.contains("data problem"),
        "{:?}",
        rep.rejected
    );
    for (a, b) in rep.correction.coef.iter().zip(&clean.correction.coef) {
        assert!(
            (a - b).abs() < 0.01,
            "{:?} vs {:?}",
            rep.correction.coef,
            clean.correction.coef
        );
    }
}

/// Conditions the fires do not span are held at "no effect" (and the guard
/// says why) instead of fitted from noise; a single fire only moves the bias,
/// shrunk by its prior.
#[test]
fn conditions_the_fires_do_not_span_are_held() {
    let mut fires = synthetic_fires(5, 11);
    for f in &mut fires {
        f.cond.n2o_temp_c = Some(15.0);
        f.cond.ambient_kpa = None;
    }
    let rep = motor_fit::fit(&fires);
    assert!(!rep.correction.fitted[0] && !rep.correction.fitted[3]);
    assert_eq!(rep.correction.coef[1], 0.0);
    assert!(
        rep.held
            .iter()
            .any(|h| h.starts_with(FEATURES[0].1) && h.contains("span")),
        "{:?}",
        rep.held
    );
    assert!(
        rep.held
            .iter()
            .any(|h| h.starts_with(FEATURES[3].1) && h.contains("record it")),
        "{:?}",
        rep.held
    );
    let one = motor_fit::fit(&synthetic_fires(1, 5));
    assert!(one.correction.fitted.iter().all(|f| !f));
    let raw = (synthetic_fires(1, 5)[0].measured_ns / synthetic_fires(1, 5)[0].model_ns).ln();
    assert!(
        one.correction.coef[0].abs() < raw.abs() + 1e-9,
        "shrunk toward 0"
    );
}

// ------------------------------------------------------------ flights

/// The truth of the synthetic flights: drag 10 % high at low Mach, 8 % low
/// near Mach 0.8, a drogue 12 % faster and a main 10 % slower than the
/// vehicle's, the drogue 1.6 s after apogee and the main at 400 m.
fn truth_cfg() -> flight::Config {
    let mut c = flight::Config::reference();
    c.aero.cd_mach = vec![[0.2, 1.10], [0.5, 1.05], [0.8, 0.92]];
    c.recovery.drogue_descent_mps *= 1.12;
    c.recovery.main_descent_mps *= 0.90;
    c.recovery.drogue_delay_after_apogee_s = 1.6;
    c.recovery.main_deploy_alt_agl_m = 400.0;
    c
}

/// A flight flown by the station's model with the truth, recorded as an FC
/// would: barometer at 50 Hz (0.3 m noise) and GPS at 10 Hz (2 m noise).
fn synthetic_flight(seed: u64, impulse: f64, wind: f64) -> FlightRecord {
    let cfg = truth_cfg();
    let mut env = flight::Environment::from_config(&flight::Config::reference());
    env.wind = flight::WindProfile::power_law(wind, 290.0, 0.14, 1.4);
    let mut m = cfg.motor.clone();
    m.total_impulse_ns = Some(impulse);
    let motor = flight::Motor::from_config(&m, flight::THRUST_CSV);
    let mut tr = flight::Trace::new(0.02, 0.05);
    let res = flight::fly_traced(&cfg, &env, &motor, 0.002, Some(&mut tr));
    let mut r = Rng::new(seed);
    let mut samples = Vec::new();
    let mut next_gps = 0.0;
    for p in &tr.points {
        samples.push(Sample {
            t_s: p.t,
            alt_agl_m: Some(p.pos[2] + 0.3 * r.normal()),
            ..Default::default()
        });
        if p.t >= next_gps {
            samples.push(Sample {
                t_s: p.t,
                e_m: Some(p.pos[0] + 2.0 * r.normal()),
                n_m: Some(p.pos[1] + 2.0 * r.normal()),
                gps_alt_m: Some(p.pos[2] + 3.0 * r.normal()),
                ..Default::default()
            });
            next_gps = p.t + 0.1;
        }
    }
    let ev = |k: &str| tr.events.iter().find(|e| e.0 == k).map(|e| (e.1, e.2));
    let landing = ev("landing").map(|e| [e.1[0], e.1[1]]);
    let site = SITE;
    FlightRecord {
        id: format!("synthetic-{seed}"),
        label: "synthetic".into(),
        source: "import".into(),
        site: Some(site),
        weather: Some(
            weather::ManualWeather {
                surface_temp_c: flight::atmosphere(site.alt_msl_m, 0.0, 101_325.0).0 - 273.15,
                wind_mps: wind,
                wind_from_deg: 290.0,
                ..Default::default()
            }
            .snapshot(site, 0, 0),
        ),
        descent_mass_kg: Some(
            cfg.vehicle.dry_mass_kg + motor.prop_kg * cfg.motor.residual_fraction,
        ),
        samples,
        events: Events {
            ignition_s: Some(0.0),
            burnout_s: Some(res.burnout_s),
            apogee_s: Some(res.apogee_s),
            apogee_agl_m: Some(res.apogee_m),
            drogue_s: ev("drogue").map(|e| e.0),
            main_s: ev("main").map(|e| e.0),
            main_alt_agl_m: ev("main").map(|e| e.1[2]),
            landing_s: ev("landing").map(|e| e.0),
        },
        landing_en_m: landing,
        review: crate::fire_archive::Review {
            status: "accepted".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Synthetic flights with a known truth: the learned drogue and main rates,
/// the drogue delay, the main altitude and the drag against Mach converge to
/// the truth as flights accumulate (the first flight already moves them most
/// of the way; the prior is the vehicle's values).
#[test]
fn flight_learning_converges_on_synthetic_flights() {
    let base = flight::Config::reference();
    let truth = truth_cfg();
    let flights: Vec<FlightRecord> = (0..8)
        .map(|i| synthetic_flight(i, 11_000.0 + 900.0 * i as f64, 2.0 + i as f64))
        .collect();
    println!("flights  drogue m/s  main m/s  delay s  main m  drag (Mach: learned/truth)");
    let mut last = None;
    for n in [1, 2, 4, 8] {
        let (p, quality, rejected, _) = learn(&[], &flights[..n], &base);
        assert!(rejected.is_empty(), "{rejected:?}");
        let r = &p.recovery;
        println!(
            "{n:>7}  {:>10.2}  {:>8.2}  {:>7.2}  {:>6.1}  {}",
            r.drogue_descent_mps.unwrap(),
            r.main_descent_mps.unwrap(),
            r.drogue_delay_after_apogee_s.unwrap(),
            r.main_deploy_alt_agl_m.unwrap(),
            p.cd_mach
                .iter()
                .map(|c| format!(
                    "{:.2}: {:.3}/{:.3}",
                    c[0],
                    c[1],
                    flight::mach_factor(&truth.aero.cd_mach, c[0])
                ))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert!(quality["drag"].is_array());
        last = Some(p);
    }
    let p = last.unwrap();
    let r = &p.recovery;
    let rel = |a: f64, b: f64| (a / b - 1.0).abs();
    assert!(
        rel(
            r.drogue_descent_mps.unwrap(),
            truth.recovery.drogue_descent_mps
        ) < 0.03,
        "{r:?}"
    );
    assert!(
        rel(r.main_descent_mps.unwrap(), truth.recovery.main_descent_mps) < 0.03,
        "{r:?}"
    );
    assert!(
        (r.drogue_delay_after_apogee_s.unwrap() - 1.6).abs() < 0.2,
        "{r:?}"
    );
    assert!(
        (r.main_deploy_alt_agl_m.unwrap() - 400.0).abs() < 12.0,
        "{r:?}"
    );
    assert!(p.cd_mach.len() >= 2, "{:?}", p.cd_mach);
    for c in &p.cd_mach {
        let want = flight::mach_factor(&truth.aero.cd_mach, c[0]);
        assert!(
            (c[1] - want).abs() < 0.05,
            "Mach {}: {} vs {want}",
            c[0],
            c[1]
        );
    }
    // Flown with the learned model, a flight's apogee moves to the truth's.
    let mut learned = base.clone();
    p.apply_cfg(&mut learned);
    let env = flight::Environment::from_config(&base);
    let mut m = base.motor.clone();
    m.total_impulse_ns = Some(12_000.0);
    let motor = flight::Motor::from_config(&m, flight::THRUST_CSV);
    let (a0, a1, at) = (
        flight::fly(&base, &env, &motor, 0.002).apogee_m,
        flight::fly(&learned, &env, &motor, 0.002).apogee_m,
        flight::fly(&truth, &env, &motor, 0.002).apogee_m,
    );
    println!("apogee: base {a0:.0} m, learned {a1:.0} m, truth {at:.0} m");
    assert!((a1 - at).abs() < 0.3 * (a0 - at).abs(), "{a0} {a1} {at}");
}

/// A failed drogue (a ballistic fall 3x the rate) is rejected as implausible,
/// a drogue rate 1.5x the other flights' as an outlier, and the estimate of
/// the good flights stands.
#[test]
fn a_bad_flight_is_rejected() {
    let base = flight::Config::reference();
    let mut flights: Vec<FlightRecord> = (0..5)
        .map(|i| synthetic_flight(20 + i, 12_000.0, 4.0))
        .collect();
    let (clean, ..) = learn(&[], &flights, &base);
    let squash = |f: &mut FlightRecord, k: f64, id: &str| {
        f.id = id.into();
        let (d, m) = (f.events.drogue_s.unwrap(), f.events.main_s.unwrap());
        let a = f
            .samples
            .iter()
            .find(|s| s.t_s >= d && s.alt_agl_m.is_some())
            .and_then(|s| s.alt_agl_m)
            .unwrap();
        for s in &mut f.samples {
            if s.t_s > d
                && s.t_s < m
                && let Some(h) = s.alt_agl_m.as_mut()
            {
                *h = a - (a - *h) * k;
            }
        }
        f.events.main_s = None;
        f.events.main_alt_agl_m = None;
    };
    let mut ballistic = flights[0].clone();
    squash(&mut ballistic, 3.0, "no-drogue");
    let mut fast = flights[1].clone();
    squash(&mut fast, 1.5, "torn-drogue");
    flights.push(ballistic);
    flights.push(fast);
    let (p, _, rejected, _) = learn(&[], &flights, &base);
    let ids: Vec<&str> = rejected
        .iter()
        .filter(|r| r.component == "drogue descent rate")
        .map(|r| r.id.as_str())
        .collect();
    assert!(
        ids.contains(&"no-drogue") && ids.contains(&"torn-drogue"),
        "{rejected:?}"
    );
    let (a, b) = (
        p.recovery.drogue_descent_mps.unwrap(),
        clean.recovery.drogue_descent_mps.unwrap(),
    );
    assert!((a / b - 1.0).abs() < 0.01, "{a} vs {b}");
}

/// Landing residuals teach the dispersion: landings scattered 1.6x wider than
/// the predicted ellipse said give a scale near 1.6 once enough flights are
/// in (it starts at 1 and the prior is worth three flights); a landing far
/// outside (a recovery failure) is rejected, not averaged in.
#[test]
fn landing_residuals_scale_the_dispersion() {
    let base = flight::Config::reference();
    let mut r = Rng::new(4);
    let ellipse = PredictedEllipse {
        semi_major_m: 600.0,
        semi_minor_m: 300.0,
        major_bearing_deg: 60.0,
    };
    let k = 5.991_f64.sqrt();
    let flight = |r: &mut Rng, i: usize, scale: f64| {
        let (a, b) = (
            r.normal() * scale * 600.0 / k,
            r.normal() * scale * 300.0 / k,
        );
        let br = 60.0_f64.to_radians();
        let d = [a * br.sin() + b * br.cos(), a * br.cos() - b * br.sin()];
        FlightRecord {
            id: format!("land-{i}"),
            landing_en_m: Some([500.0 + d[0], 200.0 + d[1]]),
            predicted: Some(Predicted {
                landing_en_m: Some([500.0, 200.0]),
                ellipse: Some(ellipse),
                ..Default::default()
            }),
            review: crate::fire_archive::Review {
                status: "accepted".into(),
                ..Default::default()
            },
            ..Default::default()
        }
    };
    let flights: Vec<FlightRecord> = (0..40).map(|i| flight(&mut r, i, 1.6)).collect();
    for n in [0usize, 3, 10, 40] {
        let ff = flight_fit::aggregate(&flights[..n], &base);
        println!("{n:>3} flights: dispersion scale {:?}", ff.dispersion_scale);
    }
    let ff = flight_fit::aggregate(&flights, &base);
    let s = ff.dispersion_scale.unwrap();
    assert!((s - 1.6).abs() < 0.25, "{s}");
    let mut with_failure = flights.clone();
    let mut lost = flight(&mut r, 99, 1.0);
    lost.landing_en_m = Some([5_000.0, -4_000.0]);
    with_failure.push(lost);
    let ff = flight_fit::aggregate(&with_failure, &base);
    assert!(
        ff.rejected
            .iter()
            .any(|r| r.0 == "land-99" && r.2.contains("recovery failure"))
    );
    assert!((ff.dispersion_scale.unwrap() - s).abs() < 1e-9);
}

/// The recorded mock flights (test-data/igt, FC barometer and GPS from
/// flightsim.py): the learned descent rates come out at the rates the mock
/// flights flew (summary.json), and the off-nominal flight's late main (300 m
/// instead of 457 m) is rejected as an outlier among the others.
#[test]
fn the_recorded_mock_flights_teach_the_recovery() {
    let base = flight::Config::reference();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-data/igt");
    let mut dirs: Vec<std::path::PathBuf> = std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("summary.json").exists())
        .collect();
    dirs.sort();
    let recs: Vec<FlightRecord> = dirs.iter().map(|d| record_from_igt(d).unwrap()).collect();
    assert!(recs.len() >= 5);
    let (p, quality, rejected, _) = learn(&[], &recs, &base);
    println!(
        "{}",
        serde_json::to_string_pretty(&quality["recovery"]).unwrap()
    );
    println!("drag: {:?}", p.cd_mach);
    println!("rejected: {rejected:?}");
    // The mocks' own (density-normalised) rates are the vehicle's: 24.6 and 6.8 m/s.
    let r = &p.recovery;
    assert!(
        (r.drogue_descent_mps.unwrap() / base.recovery.drogue_descent_mps - 1.0).abs() < 0.05,
        "{r:?}"
    );
    assert!(
        (r.main_descent_mps.unwrap() / base.recovery.main_descent_mps - 1.0).abs() < 0.08,
        "{r:?}"
    );
    assert!(
        rejected
            .iter()
            .any(|x| x.id == "igt_off_nominal" && x.component == "main deployment altitude"),
        "{rejected:?}"
    );
    assert!(
        (r.main_deploy_alt_agl_m.unwrap() - 450.0).abs() < 15.0,
        "{r:?}"
    );
}

// ------------------------------------------------------------ store and review

/// The review flow on a station: a candidate is computed from the accepted
/// data and changes nothing until accepted; a large change needs the
/// confirmation; plans then fly it and say so; rejecting, setting it aside and
/// rolling back to an earlier version all work; pending flights never enter.
#[tokio::test]
async fn candidates_are_reviewed_versioned_and_reversible() {
    use crate::apogee_planner::tests::{principal, rig};
    let r = rig(crate::station_mode::Mode::Normal).await;
    let state = &r.state;
    let data = data_dir(state);
    // The 11-16 seed gets no weight by default (load cells unreliable); accepted here to drive the learning.
    crate::fire_archive::seed_with_the_1116_fire_in_the_fit(&data).unwrap();
    assert!(matches!(
        build_candidate(state, Some("op".into())),
        Ok(_) | Err((StatusCode::CONFLICT, _))
    ));
    // Three accepted flights and one pending one.
    for i in 0..3 {
        save_flight(&data, &synthetic_flight(40 + i, 12_000.0, 3.0)).unwrap();
    }
    let mut pending = synthetic_flight(50, 12_000.0, 3.0);
    pending.review.status = "pending".into();
    save_flight(&data, &pending).unwrap();
    let before = crate::apogee_planner::compute(state, Some(&principal(false, true))).unwrap();
    assert!(before.learned_model.is_none());
    let cand = build_candidate(state, Some("op".into())).unwrap();
    assert_eq!(cand.status, "candidate");
    assert_eq!(cand.provenance.flights.len(), 3, "{:?}", cand.provenance);
    assert!(
        !cand
            .provenance
            .flights
            .contains(&"synthetic-50".to_string())
    );
    assert_eq!(
        cand.provenance.fires,
        vec!["2026-11-16_static_fire".to_string()]
    );
    assert!(cand.quality["recovery"]["drogue_descent_mps"]["flights"].as_u64() == Some(3));
    assert_eq!(cand.changes["cases"].as_array().unwrap().len(), 3);
    // Not used until accepted.
    let same = crate::apogee_planner::compute(state, Some(&principal(false, true))).unwrap();
    assert!(same.learned_model.is_none());
    assert_eq!(same.solution.fill_mass_kg, before.solution.fill_mass_kg);
    // Accept (with the confirmation if it moves a reference case by more than 10 %).
    let now = 1_000;
    let accepted = match accept(&data, cand.version, Some("op".into()), "first", false, now) {
        Err((StatusCode::CONFLICT, why)) => {
            assert!(cand.large_change && why.contains("confirm_large_change"));
            accept(&data, cand.version, Some("op".into()), "first", true, now).unwrap()
        }
        other => other.unwrap(),
    };
    assert_eq!(accepted.status, "active");
    let after = crate::apogee_planner::compute(state, Some(&principal(false, true))).unwrap();
    assert_eq!(
        after.learned_model.as_ref().unwrap()["version"],
        cand.version
    );
    assert_ne!(
        after.inputs_hash, before.inputs_hash,
        "a new version makes plans stale"
    );
    // The loss-of-signal model flies the learned recovery.
    let cfg = crate::apogee_planner::flight_config(state);
    assert_eq!(
        Some(cfg.recovery.drogue_descent_mps),
        accepted.params.recovery.drogue_descent_mps
    );
    // A second candidate, rejected: the first stays active.
    let second = build_candidate(state, None).unwrap();
    assert!(second.version > cand.version);
    assert_eq!(second.changes["against"], "active version");
    reject(&data, second.version, Some("op".into()), "no", now).unwrap();
    assert_eq!(load_store(&data).active().unwrap().version, cand.version);
    assert!(
        reject(&data, cand.version, None, "", now).is_err(),
        "only a candidate"
    );
    // Set aside, then rolled back to.
    deactivate(&data).unwrap();
    assert!(active_in(&data).is_none());
    let plan = crate::apogee_planner::compute(state, Some(&principal(false, true))).unwrap();
    assert!(plan.learned_model.is_none());
    accept(
        &data,
        cand.version,
        Some("op".into()),
        "rollback",
        true,
        now,
    )
    .unwrap();
    assert_eq!(active_in(&data).unwrap().0, cand.version);
    let v = routes::view(state);
    assert_eq!(v["active"]["version"], cand.version);
    assert_eq!(v["data"]["flights_accepted"], 3);
    assert_eq!(v["data"]["flights_pending"], 1);
}

/// The station's own flight record: a flight's fixes and barometer altitudes
/// between the first in-flight state and Landed become a pending record with
/// its events. Global state: runs in its own process.
#[tokio::test]
async fn the_station_records_its_flights_for_review() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "the_station_records_its_flights_for_review",
    ) {
        return;
    }
    use crate::types::{FlightState, TelemetryRow};
    // Recorded in HITL with no simulator on: a real flight (the mode alone
    // never marks a flight simulated).
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::recording_export::tests::export_state(&root.0, true).await;
    let f = synthetic_flight(60, 12_000.0, 4.0);
    let t0 = 1_000_000_000_000_i64;
    let ms = |t: f64| t0 + (t * 1000.0) as i64;
    let site = SITE;
    let o = crate::flight_plan::Origin {
        lat_deg: site.lat_deg,
        lon_deg: site.lon_deg,
        alt_msl_m: site.alt_msl_m,
    };
    let ev = f.events.clone();
    let phase_at = |t: f64| {
        if t < ev.burnout_s.unwrap() {
            FlightState::Ascent
        } else if t < ev.drogue_s.unwrap() {
            FlightState::Coast
        } else if t < ev.main_s.unwrap() {
            FlightState::Descent
        } else if t < ev.landing_s.unwrap() {
            FlightState::Reefing
        } else {
            FlightState::Landed
        }
    };
    recorder::tick(&state, true, FlightState::Ascent, ms(0.0));
    let mut next_tick = 1.0;
    for s in &f.samples {
        if s.t_s >= next_tick {
            let ph = phase_at(s.t_s);
            recorder::tick(&state, ph != FlightState::Landed, ph, ms(s.t_s));
            next_tick += 1.0;
        }
        let row = match (s.alt_agl_m, s.e_m, s.n_m) {
            (Some(a), _, _) => TelemetryRow::marked(
                ms(s.t_s),
                "BAROMETER_DATA".into(),
                "FC".into(),
                vec![Some(a as f32), Some(90_000.0), Some(20.0)],
            ),
            (None, Some(e), Some(n)) => {
                let (lat, lon) = o.lat_lon(e, n);
                TelemetryRow::marked(
                    ms(s.t_s),
                    "GPS_DATA".into(),
                    "FC".into(),
                    vec![
                        Some(lat as f32),
                        Some(lon as f32),
                        Some((site.alt_msl_m + s.gps_alt_m.unwrap()) as f32),
                    ],
                )
            }
            _ => continue,
        };
        recorder::observe_row(&row);
    }
    recorder::tick(
        &state,
        false,
        FlightState::Landed,
        ms(f.events.landing_s.unwrap() + 2.0),
    );
    let flights = load_flights(&data_dir(&state));
    assert_eq!(flights.len(), 1, "{flights:?}");
    let rec = &flights[0];
    assert_eq!(rec.review.status, "pending");
    assert_eq!(rec.source, "live");
    assert!(
        !rec.simulated && !rec.label.contains("simulated"),
        "{}",
        rec.label
    );
    let e = &rec.events;
    assert!(
        (e.apogee_agl_m.unwrap() - f.events.apogee_agl_m.unwrap()).abs() < 5.0,
        "{e:?}"
    );
    assert!(
        (e.main_s.unwrap() - f.events.main_s.unwrap()).abs() < 1.5,
        "{e:?}"
    );
    assert!(
        (e.main_alt_agl_m.unwrap() - f.events.main_alt_agl_m.unwrap()).abs() < 40.0,
        "{e:?}"
    );
    let land = rec.landing_en_m.unwrap();
    let want = f.landing_en_m.unwrap();
    // GPS positions travel as f32 degrees: about a metre.
    assert!(
        (land[0] - want[0]).abs() < 15.0 && (land[1] - want[1]).abs() < 15.0,
        "{land:?} vs {want:?}"
    );
    // What it measured is what the learning reads.
    let obs = flight_fit::observe(rec, &flight::Config::reference());
    let truth = truth_cfg();
    assert!(
        (obs.drogue_rate.unwrap().0 / truth.recovery.drogue_descent_mps - 1.0).abs() < 0.04,
        "{obs:?}"
    );
}

// ------------------------------------------------------------ burn phases

/// The true dependence of the synthetic fires' phase durations on the
/// conditions, against the model (ln units per standardised unit): the
/// liquid burn 15 % shorter than modelled, a further 6 % shorter per 10 °C of
/// N2O and 4 % longer per 2 kg of fill; the vapour tail 40 % longer, 8 %
/// longer per 10 °C.
const TRUE_LIQUID: [f64; 6] = [-0.16, -0.06, 0.0, 0.0, 0.0, 0.04];
const TRUE_VAPOR: [f64; 6] = [0.34, 0.08, 0.0, 0.0, 0.0, 0.0];

fn ln_of(b: &[f64; 6], c: &Conditions) -> f64 {
    let x = c.x();
    b[0] + (0..5).map(|j| b[j + 1] * x[j]).sum::<f64>()
}

/// `n` fires whose detected durations scatter by the transition's 0.1 s.
fn synthetic_phase_fires(n: usize, seed: u64) -> Vec<phase_fit::PhaseObs> {
    let mut r = Rng::new(seed);
    (0..n)
        .map(|i| {
            let cond = random_conditions(&mut r);
            let fill = cond.fill_kg.unwrap();
            let model_liquid = 0.55 * fill + 0.4 * r.uniform();
            let model_vapor = 1.6 + 0.6 * r.uniform();
            let tr_err = 0.1 * r.normal();
            phase_fit::PhaseObs {
                id: format!("fire-{i}"),
                label: format!("synthetic {i}"),
                liquid_s: Some(model_liquid * ln_of(&TRUE_LIQUID, &cond).exp() + tr_err),
                vapor_s: Some(
                    model_vapor * ln_of(&TRUE_VAPOR, &cond).exp() - tr_err + 0.03 * r.normal(),
                ),
                sigma_s: 0.1,
                model_liquid_s: model_liquid,
                model_vapor_s: model_vapor,
                cond,
            }
        })
        .collect()
}

/// Held-out RMS error (%) of the learned liquid and vapour factors.
fn phase_error_pct(c: Option<&PhaseCorrection>) -> (f64, f64) {
    let mut r = Rng::new(98);
    let (mut el, mut ev) = (0.0, 0.0);
    let n = 400;
    for _ in 0..n {
        let cond = random_conditions(&mut r);
        let (kl, kv) = c.map_or((1.0, 1.0), |c| c.factors(&cond));
        el += ((kl / ln_of(&TRUE_LIQUID, &cond).exp() - 1.0) * 100.0).powi(2);
        ev += ((kv / ln_of(&TRUE_VAPOR, &cond).exp() - 1.0) * 100.0).powi(2);
    }
    ((el / n as f64).sqrt(), (ev / n as f64).sqrt())
}

/// More fires, better burn time and phase split predictions: the held-out
/// error of the learned liquid and vapour factors falls as the archive
/// grows, and with 48 fires the coefficients are near the truth.
#[test]
fn phase_durations_converge_with_more_fires() {
    let base = phase_error_pct(None);
    println!("| fires | liquid factor error % | vapour factor error % |");
    println!("|---|---|---|");
    println!("| 0 (model) | {:.2} | {:.2} |", base.0, base.1);
    let mut errs = Vec::new();
    for n in [1, 3, 6, 12, 24, 48] {
        let (mut el, mut ev) = (0.0, 0.0);
        for seed in 0..5 {
            let (c, quality, rejected, _) = learn_phases(&synthetic_phase_fires(n, 2_000 + seed));
            assert!(rejected.is_empty(), "{rejected:?}");
            assert_eq!(quality["liquid"]["fires"], n);
            let (l, v) = phase_error_pct(c.as_ref());
            el += l / 5.0;
            ev += v / 5.0;
        }
        println!("| {n} | {el:.2} | {ev:.2} |");
        errs.push((el, ev));
    }
    assert!(
        errs[0].0 < base.0 && errs[0].1 < base.1,
        "{errs:?} vs {base:?}"
    );
    for w in errs.windows(2) {
        assert!(w[1].0 < w[0].0 + 0.3 && w[1].1 < w[0].1 + 0.3, "{errs:?}");
    }
    assert!(errs[5].0 < 2.0 && errs[5].1 < 2.0, "{errs:?}");
    let (c, ..) = learn_phases(&synthetic_phase_fires(48, 11));
    let c = c.unwrap();
    for (got, want) in c.liquid.as_ref().unwrap().coef.iter().zip(TRUE_LIQUID) {
        assert!((got - want).abs() < 0.03, "liquid {got} vs {want}");
    }
    for (got, want) in c.vapor.as_ref().unwrap().coef.iter().zip(TRUE_VAPOR) {
        assert!((got - want).abs() < 0.03, "vapour {got} vs {want}");
    }
}

/// A missed knee (a liquid burn half the model's) is rejected at the gate;
/// with one fire only the bias moves (every condition held).
#[test]
fn a_missed_knee_cannot_wreck_the_phase_model() {
    let mut fires = synthetic_phase_fires(12, 5);
    let (clean, ..) = learn_phases(&fires);
    let mut bad = fires[0].clone();
    bad.id = "missed-knee".into();
    bad.liquid_s = Some(bad.model_liquid_s * 0.3);
    fires.push(bad);
    let (c, _, rejected, _) = learn_phases(&fires);
    assert!(
        rejected
            .iter()
            .any(|r| r.id == "missed-knee" && r.component == "phases.liquid"),
        "{rejected:?}"
    );
    let (a, b) = (clean.unwrap(), c.unwrap());
    for (x, y) in a.liquid.unwrap().coef.iter().zip(b.liquid.unwrap().coef) {
        assert!((x - y).abs() < 0.01, "{x} vs {y}");
    }
    let (one, _, _, guards) = learn_phases(&synthetic_phase_fires(1, 6));
    let one = one.unwrap();
    assert!(one.liquid.as_ref().unwrap().fitted.iter().all(|f| !f));
    assert!(
        guards
            .iter()
            .any(|g| g.starts_with("liquid burn: fill mass")),
        "{guards:?}"
    );
}

/// The seeded 2026-11-16 fire enters the phase learning through the real
/// planner base (physics motor) and the candidate carries the correction,
/// its quality and the reference predictions' phase durations; a flight
/// plan flown with the accepted version reports the learned durations.
#[tokio::test]
async fn accepted_fires_teach_the_burn_phases_through_the_review_flow() {
    let Some(_) = crate::apogee_planner::hybrid::loaded_or_skip() else {
        return;
    };
    use crate::apogee_planner::tests::rig;
    let r = rig(crate::station_mode::Mode::Normal).await;
    let state = &r.state;
    let data = data_dir(state);
    // The 11-16 seed gets no weight by default (load cells unreliable); accepted here to drive the learning.
    crate::fire_archive::seed_with_the_1116_fire_in_the_fit(&data).unwrap();
    crate::fire_archive::refresh_derived(&data).unwrap();
    let prepared = planner::prepare_base(state).unwrap();
    let inputs = crate::fire_archive::fit_inputs(state);
    let (obs, rejected) = phase_observations(&inputs, &prepared.input);
    assert!(rejected.is_empty(), "{rejected:?}");
    assert_eq!(obs.len(), 1);
    let o = &obs[0];
    println!(
        "11-16: liquid {:?} s (model {:.2}), vapour {:?} s (model {:.2})",
        o.liquid_s, o.model_liquid_s, o.vapor_s, o.model_vapor_s
    );
    assert!(o.liquid_s.is_some_and(|l| (2.4..2.9).contains(&l)));
    assert!(o.model_liquid_s > 1.0 && o.model_vapor_s > 0.3);
    let cand = build_candidate(state, Some("op".into())).unwrap();
    let phases = cand.params.phases.as_ref().expect("a phase correction");
    assert_eq!(phases.fires(), 1);
    assert_eq!(cand.quality["phases"]["liquid"]["fires"], 1);
    assert!(
        cand.params
            .components()
            .iter()
            .any(|c| c.contains("burn phase durations"))
    );
    let case = &cand.changes["cases"][0];
    assert!(case["after"]["liquid_burn_s"].as_f64().is_some(), "{case}");
    // The learned liquid duration moves toward the measurement (prior-shrunk).
    let (kl, _) = phases.factors(&o.cond);
    let measured_ratio = o.liquid_s.unwrap() / o.model_liquid_s;
    assert!(
        (kl - 1.0).signum() == (measured_ratio - 1.0).signum()
            && (kl - 1.0).abs() < (measured_ratio - 1.0).abs() + 1e-9,
        "factor {kl} vs measured ratio {measured_ratio}"
    );
    let now = 1;
    accept(&data, cand.version, Some("op".into()), "", true, now).unwrap();
    let prepared = planner::prepare_with(state, None).unwrap();
    assert!(prepared.input.phase_correction.is_some());
    let (l0, _) = prepared.input.model_phases(6.0, 10.0, 650.0).unwrap();
    let (l1, _) = prepared.input.predicted_phases(6.0, 10.0, 650.0).unwrap();
    assert!(
        (l1 / l0 - 1.0).signum() == (kl - 1.0).signum(),
        "{l0} → {l1}"
    );
}
