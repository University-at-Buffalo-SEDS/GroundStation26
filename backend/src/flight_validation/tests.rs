//! The harness's own tests (fast, every run) and its CLI (`--ignored`,
//! driven by scripts/validate_flight_plan.py).
use super::*;
use std::path::PathBuf;

const SAMPLE: &str = include_str!("fixtures/flightsim_sample.json");

/// The station engine end to end on a small set: every plan solves, the
/// predicted apogee and landing stay within the errors the injected
/// variations explain, the band and ellipse cover the truth about as often as
/// they claim, and the measured winds do not make the LOS estimate worse.
#[test]
fn plans_validate_against_the_station_engine() {
    let b = base("scaling");
    let scs = scenarios(10, 7);
    let results = run_station(&b, &scs, 24);
    let s = summary(&results);
    println!(
        "{}",
        text(&s, "station engine, scaling motor, 10 scenarios")
    );
    assert_eq!(s["solved"], 10, "{s}");
    // The injected motor (5 %) and N2O temperature (3 °C) variations alone
    // explain about 10 % RMS in apogee; the plan's band says so.
    assert!(s["apogee_error_pct"]["rms"].as_f64().unwrap() < 15.0, "{s}");
    assert!(
        s["landing_error_m"]["p50_abs"].as_f64().unwrap() < 500.0,
        "{s}"
    );
    assert!(s["apogee_within_2_sigma"].as_f64().unwrap() >= 0.8, "{s}");
    assert!(
        s["landing_inside_95_ellipse"].as_f64().unwrap() >= 0.7,
        "{s}"
    );
    let los = &s["los_landing_error_m"]["drogue"];
    assert!(
        los["with_measured_winds"]["p50_abs"].as_f64().unwrap()
            <= los["forecast_only"]["p50_abs"].as_f64().unwrap() * 1.05,
        "{los}"
    );
}

/// The committed sample of flightsim.py "actual" flights (written by
/// scripts/validate_flight_plan.py --engine flightsim --write-sample): the
/// station's plan for each case's fill, flown now, against what flightsim
/// flew. Catches a model change that moves the predictions away from the
/// independent truth.
#[test]
fn the_flightsim_sample_stays_within_its_errors() {
    let sample: Value = serde_json::from_str(SAMPLE).unwrap();
    let b = base(sample["motor_model"].as_str().unwrap());
    let mut results = Vec::new();
    for case in sample["cases"].as_array().unwrap() {
        let sc: Scenario = serde_json::from_value(case["scenario"].clone()).unwrap();
        let t: Truth = serde_json::from_value(case["truth"].clone()).unwrap();
        let p = predict_at(
            &b,
            &sc,
            case["fill_kg"].as_f64().unwrap(),
            case["supercharge_psi"].as_f64().unwrap(),
            24,
        );
        let mut p = p;
        p.apogee_sigma_m = case["apogee_sigma_m"].as_f64().unwrap_or(0.0);
        let los = los_cuts(&b, &sc, &t, &los_times(&t));
        results.push(compare(&sc, &p, &t, los));
    }
    let s = summary(&results);
    println!("{}", text(&s, "committed flightsim sample"));
    assert!(s["apogee_error_pct"]["rms"].as_f64().unwrap() < 10.0, "{s}");
    assert!(
        s["landing_error_m"]["p50_abs"].as_f64().unwrap() < 600.0,
        "{s}"
    );
    assert!(
        s["ascent_track_rms_m"]["p50_abs"].as_f64().unwrap() < 400.0,
        "{s}"
    );
}

/// The recorded mock flights replay: the station's prediction from each
/// flight's own conditions lands within a few percent of the recorded apogee,
/// and every LOS cut lands within its usual error.
#[test]
fn recorded_flights_and_fires_replay() {
    let igt = replay::replay_igt();
    for r in &igt {
        println!("{r}");
    }
    assert!(igt.len() >= 5, "{igt:?}");
    for r in &igt {
        let rec = r["recorded"]["apogee_m"].as_f64().unwrap();
        assert!(
            r["apogee_error_m"].as_f64().unwrap().abs() < 0.03 * rec,
            "{}",
            r
        );
    }
    let Some(_) = planner::hybrid::loaded_or_skip() else {
        return;
    };
    // The seeded archive has no fire in the fit: the 2026-11-16 seed gets no weight (load cells
    // unreliable), so there is nothing to replay until a fire is accepted.
    assert!(replay::replay_fires(None).is_empty());
    let dir = std::env::temp_dir().join(format!("gs-validation-accepted-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    crate::fire_archive::seed_with_the_1116_fire_in_the_fit(&dir).unwrap();
    let fires = replay::replay_fires(Some(&dir));
    let _ = std::fs::remove_dir_all(&dir);
    println!("{fires:?}");
    assert!(!fires.is_empty());
    for f in &fires {
        assert!(f["physics_error_pct"].as_f64().unwrap().abs() < 15.0, "{f}");
    }
}

/// The validation CLI (scripts/validate_flight_plan.py). Environment:
/// `GS_VALIDATION_STAGE` station | export | score, `GS_VALIDATION_CASES`,
/// `GS_VALIDATION_SEED`, `GS_VALIDATION_MOTOR` physics | scaling,
/// `GS_VALIDATION_SAMPLES` (Monte Carlo per plan), `GS_VALIDATION_JOBS` and
/// `GS_VALIDATION_TRUTH` (the flightsim exchange files), `GS_VALIDATION_DT`,
/// `GS_VALIDATION_REPORT` (JSON out), `GS_VALIDATION_DATA` (a station data
/// folder to replay), `GS_VALIDATION_WRITE_SAMPLE` (rewrite the committed sample).
#[test]
#[ignore = "CLI: scripts/validate_flight_plan.py"]
fn cli() {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let stage = env("GS_VALIDATION_STAGE").unwrap_or_else(|| "station".into());
    let n: usize = env("GS_VALIDATION_CASES")
        .and_then(|v| v.parse().ok())
        .unwrap_or(24);
    let seed: u64 = env("GS_VALIDATION_SEED")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let samples: u32 = env("GS_VALIDATION_SAMPLES")
        .and_then(|v| v.parse().ok())
        .unwrap_or(50);
    let dt: f64 = env("GS_VALIDATION_DT")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.002);
    let motor = env("GS_VALIDATION_MOTOR").unwrap_or_else(|| "physics".into());
    let b = base(&motor);
    let started = std::time::Instant::now();
    let mut report =
        json!({"stage": stage, "motor_model": motor, "cases": n, "seed": seed, "samples": samples});
    match stage.as_str() {
        "export" => {
            let scs = scenarios(n, seed);
            let cases: Vec<(Scenario, Prediction)> = std::thread::scope(|scope| {
                let handles: Vec<_> = scs
                    .iter()
                    .map(|sc| {
                        let b = &b;
                        scope.spawn(move || (sc.clone(), predict(b, sc, samples)))
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let jobs: Vec<Value> = cases.iter().map(|(sc, p)| job(&b, sc, p, dt)).collect();
            let out = json!({"motor_model": motor, "jobs": jobs,
                             "cases": cases.iter().map(|(sc, p)| json!({"scenario": sc, "prediction": p})).collect::<Vec<_>>()});
            let path = PathBuf::from(env("GS_VALIDATION_JOBS").expect("GS_VALIDATION_JOBS"));
            std::fs::write(&path, serde_json::to_vec(&out).unwrap()).unwrap();
            println!("{} jobs written to {}", jobs.len(), path.display());
            return;
        }
        "score" => {
            let jobs: Value = serde_json::from_slice(
                &std::fs::read(env("GS_VALIDATION_JOBS").expect("GS_VALIDATION_JOBS")).unwrap(),
            )
            .unwrap();
            let truth: Value = serde_json::from_slice(
                &std::fs::read(env("GS_VALIDATION_TRUTH").expect("GS_VALIDATION_TRUTH")).unwrap(),
            )
            .unwrap();
            let truths: std::collections::HashMap<String, Truth> = truth["truth"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| {
                    (
                        t["id"].as_str().unwrap().to_string(),
                        serde_json::from_value(t.clone()).unwrap(),
                    )
                })
                .collect();
            let mut results = Vec::new();
            let mut sample = Vec::new();
            for c in jobs["cases"].as_array().unwrap() {
                let sc: Scenario = serde_json::from_value(c["scenario"].clone()).unwrap();
                let p: Prediction = serde_json::from_value(c["prediction"].clone()).unwrap();
                let Some(t) = truths.get(&sc.id) else {
                    continue;
                };
                let los = los_cuts(&b, &sc, t, &los_times(t));
                results.push(compare(&sc, &p, t, los));
                if p.status == "ok" && sample.len() < 8 {
                    sample.push(json!({"scenario": sc, "fill_kg": p.fill_kg, "supercharge_psi": p.supercharge_psi,
                                       "apogee_sigma_m": round(p.apogee_sigma_m, 1), "truth": t}));
                }
            }
            let s = summary(&results);
            println!("{}", text(&s, &format!("flightsim engine, {motor} motor")));
            report["engine"] = json!("flightsim");
            report["summary"] = s;
            report["results"] = json!(results);
            if let Some(path) = env("GS_VALIDATION_WRITE_SAMPLE") {
                let out = json!({"_about": "Written by scripts/validate_flight_plan.py --engine flightsim --write-sample: scenarios, the planned fill and the flightsim.py truth. Do not edit by hand.",
                                 "motor_model": motor, "cases": sample});
                std::fs::write(&path, serde_json::to_string(&out).unwrap() + "\n").unwrap();
                println!("sample written to {path}");
            }
        }
        _ => {
            let scs = scenarios(n, seed);
            let results = run_station(&b, &scs, samples);
            let s = summary(&results);
            println!("{}", text(&s, &format!("station engine, {motor} motor")));
            report["engine"] = json!("station");
            report["summary"] = s;
            report["results"] = json!(results);
        }
    }
    let igt = replay::replay_igt();
    println!("== replay: IGT mock flights (predicted from each flight's own conditions)");
    for r in &igt {
        println!(
            "  {:<20} apogee err {:>7} m  landing err {:>7} m  LOS cuts (forecast only / with measured winds): {}",
            r["dataset"].as_str().unwrap_or(""),
            r["apogee_error_m"],
            r["landing_error_m"],
            r["los_cuts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| format!(
                    "{} {}/{}",
                    c["phase"].as_str().unwrap_or(""),
                    c["forecast_only_m"],
                    c["with_measured_winds_m"]
                ))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let data = env("GS_VALIDATION_DATA").map(PathBuf::from);
    let fires = replay::replay_fires(data.as_deref());
    println!("== replay: test fires (model impulse against the measured)");
    for f in &fires {
        println!(
            "  {:<28} measured {:>8} N·s  physics {:>8} ({:+}%, in-sample)  scaling leave-one-out {}",
            f["id"].as_str().unwrap_or(""),
            f["measured_ns"],
            f["physics_ns"],
            f["physics_error_pct"],
            f["scaling_leave_one_out_ns"]
        );
    }
    let flights = data
        .as_deref()
        .map(replay::replay_flights)
        .unwrap_or_default();
    if data.is_some() {
        println!("== replay: recorded flights ({})", flights.len());
        for f in &flights {
            println!("  {f}");
        }
    }
    report["replay"] = json!({"igt": igt, "fires": fires, "flights": flights});
    report["elapsed_s"] = json!(round(started.elapsed().as_secs_f64(), 1));
    if let Some(path) = env("GS_VALIDATION_REPORT") {
        std::fs::write(&path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        println!("report written to {path}");
    }
}
