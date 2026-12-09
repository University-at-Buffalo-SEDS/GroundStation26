use crate::drift::{self, Fix, Source, Wind};
use crate::geo::distance_bearing;
use crate::predict::{self, Inputs, Model, Recovery, Stage};
use crate::weather::{Site, Snapshot};

const SITE: Site = Site {
    lat_deg: 31.758,
    lon_deg: -102.046,
    alt_msl_m: 890.0,
};

fn fix(t_ms: i64, alt: f64) -> Fix {
    Fix {
        t_ms,
        lat_deg: SITE.lat_deg + 0.01,
        lon_deg: SITE.lon_deg,
        alt_msl_m: alt,
        source: "RF GPS".into(),
    }
}

fn wind(mps: f64, from_deg: f64) -> Wind {
    Wind { mps, from_deg }
}

#[test]
fn a_fresh_fix_is_the_landing_point_with_no_drift() {
    let f = fix(100_000, SITE.alt_msl_m);
    let e = drift::estimate(
        Some(f.clone()),
        104_000,
        5_000,
        wind(12.0, 270.0),
        SITE.alt_msl_m,
        None,
    )
    .unwrap();
    assert_eq!(e.source, Source::RocketGps { fix_age_s: 4.0 });
    assert_eq!((e.lat_deg, e.lon_deg), (f.lat_deg, f.lon_deg));
    assert_eq!(e.moved_m, 0.0);
    assert_eq!(e.source_label(), "Rocket GPS (fix 4s ago)");
    assert_eq!(e.source_kind(), "rocket_gps");
}

#[test]
fn no_wind_stays_and_only_the_uncertainty_grows() {
    let f = fix(0, SITE.alt_msl_m);
    let e = drift::estimate(
        Some(f.clone()),
        600_000,
        5_000,
        wind(0.0, 0.0),
        SITE.alt_msl_m,
        None,
    )
    .unwrap();
    assert!(matches!(e.source, Source::Drift { .. }));
    assert_eq!(e.moved_m, 0.0);
    assert!((e.lat_deg - f.lat_deg).abs() < 1e-12 && (e.lon_deg - f.lon_deg).abs() < 1e-12);
    assert_eq!(
        e.radius_m,
        drift::FIX_RADIUS_M + drift::RADIUS_GROWTH_MPS * 600.0
    );
    // A light wind (below the onset) does not drag either.
    let light = drift::estimate(
        Some(f),
        600_000,
        5_000,
        wind(3.0, 0.0),
        SITE.alt_msl_m,
        None,
    )
    .unwrap();
    assert_eq!(light.moved_m, 0.0);
}

#[test]
fn wind_moves_it_downwind_at_the_model_rate() {
    let f = fix(0, SITE.alt_msl_m);
    // 12 m/s from the west: drag 0.25 × (12 − 4) = 2 m/s toward the east.
    let e = drift::estimate(
        Some(f.clone()),
        100_000,
        5_000,
        wind(12.0, 270.0),
        SITE.alt_msl_m,
        None,
    )
    .unwrap();
    assert_eq!(e.rate_mps, 2.0);
    assert_eq!(e.moved_m, 200.0);
    let (d, b) = distance_bearing(f.lat_deg, f.lon_deg, e.lat_deg, e.lon_deg);
    assert!((d - 200.0).abs() < 1.0, "{d}");
    assert!((b - 90.0).abs() < 0.5, "downwind is east: {b}");
    assert_eq!(
        e.radius_m,
        drift::FIX_RADIUS_M + 100.0 + drift::RADIUS_GROWTH_MPS * 100.0
    );
    // Capped: a canopy snags or collapses.
    let long = drift::estimate(
        Some(f),
        10_000_000,
        5_000,
        wind(12.0, 270.0),
        SITE.alt_msl_m,
        None,
    )
    .unwrap();
    assert_eq!(long.moved_m, drift::MAX_DRAG_M);
    assert!(
        long.source_label()
            .starts_with("Predicted drift (since 2h 46m ago, from last fix")
    );
}

#[test]
fn a_returning_fix_switches_back_to_gps_and_los_starts_from_the_predicted_landing() {
    let stale = fix(0, SITE.alt_msl_m);
    let drifting = drift::estimate(
        Some(stale),
        60_000,
        5_000,
        wind(12.0, 270.0),
        SITE.alt_msl_m,
        None,
    )
    .unwrap();
    assert_eq!(drifting.source_kind(), "predicted_drift");
    let back = fix(59_000, SITE.alt_msl_m);
    let gps = drift::estimate(
        Some(back.clone()),
        60_000,
        5_000,
        wind(12.0, 270.0),
        SITE.alt_msl_m,
        None,
    )
    .unwrap();
    assert_eq!(gps.source_kind(), "rocket_gps");
    assert_eq!(gps.lat_deg, back.lat_deg);
    // Lost under a canopy (fix 300 m up): the drift starts at the LOS landing.
    let airborne = fix(0, SITE.alt_msl_m + 300.0);
    let landing = (SITE.lat_deg + 0.02, SITE.lon_deg + 0.01, 40_000);
    let e = drift::estimate(
        Some(airborne),
        40_000,
        5_000,
        wind(0.0, 0.0),
        SITE.alt_msl_m,
        Some(landing),
    )
    .unwrap();
    assert_eq!((e.lat_deg, e.lon_deg), (landing.0, landing.1));
    assert!(matches!(
        e.source,
        Source::Drift {
            from_predicted_landing: true,
            ..
        }
    ));
    assert!(
        e.source_label()
            .contains("loss-of-signal predicted landing")
    );
    // Nothing known: no estimate.
    assert!(drift::estimate(None, 1, 5_000, wind(5.0, 0.0), 0.0, None).is_none());
}

fn preflight(fill: Option<f64>, target: Option<f64>) -> Inputs {
    let stage = if fill.is_some() {
        Stage::PostFillEstimate
    } else {
        Stage::PreFillTargets
    };
    let mut weather = Snapshot::calm(SITE);
    weather.wind_mps = 4.0;
    weather.wind_from_deg = 300.0;
    Inputs {
        stage,
        now_ms: 1_767_225_600_000,
        site: SITE,
        weather,
        fill_kg: fill,
        target_apogee_m: target,
        samples: 12,
        ..Default::default()
    }
}

#[test]
fn targets_before_the_fill_and_an_estimate_after_it() {
    let model = Model::default();
    let out = predict::run(&model, &preflight(None, Some(3000.0))).unwrap();
    assert!(out.predicted && out.current_fill.is_none());
    assert_eq!(out.model_version, predict::MODEL_VERSION);
    let t = out.targets.unwrap();
    assert!(
        !t.reachable || (t.flight.apogee_m - 3000.0).abs() < 30.0,
        "{t:?}"
    );
    assert_eq!(t.pressure_psi, 750.0);
    // After the fill: the loaded mass flies; more fill flies higher.
    let six = predict::run(&model, &preflight(Some(6.0), None)).unwrap();
    assert!(six.targets.is_none());
    let current = six.current_fill.clone().unwrap();
    assert!(current.apogee_m > 100.0);
    assert!(
        current.landing_zone.is_some(),
        "the Monte Carlo gives a zone"
    );
    let band = current.apogee_band_m.unwrap();
    assert!(band.p05 <= current.apogee_m + 1.0 && band.p95 + 1.0 >= current.apogee_m);
    let eight = predict::run(&model, &preflight(Some(8.0), None)).unwrap();
    assert!(eight.current_fill.unwrap().apogee_m > current.apogee_m);
    assert_eq!(
        predict::run(&model, &preflight(Some(6.0), None)).unwrap(),
        six,
        "deterministic"
    );
    assert!(predict::run(&model, &preflight(Some(0.0), None)).is_err());
}

#[test]
fn the_band_states_its_confidence_and_matches_a_monte_carlo_of_full_flights() {
    use crate::band::{self, Case};
    use crate::geo::Rng;
    use crate::motor::MotorModel;
    let model = Model::default();
    let out = predict::run(&model, &preflight(None, Some(3000.0))).unwrap();
    let f = out.targets.unwrap().flight;
    assert_eq!(f.apogee_basis, "solved_for_target");
    let b = f.apogee_band.clone().unwrap();
    assert_eq!(b.confidence, band::CONFIDENCE);
    assert_eq!(b.contributors[0].key, "impulse");
    assert_eq!(b.contributors.len(), 9);
    let traj = f.trajectory.clone().unwrap();
    assert!(traj.events.iter().any(|e| e.kind == "apogee"));
    assert!(traj.events.iter().any(|e| e.kind == "landing"));
    let top = traj.points.iter().map(|p| p[3]).fold(0.0, f64::max);
    assert!((top - f.apogee_m).abs() < 30.0, "{top} {}", f.apogee_m);
    // The response surface against all inputs sampled together, full flights.
    let inputs = preflight(None, Some(3000.0));
    let case = Case {
        cfg: &model.vehicle,
        weather: &inputs.weather,
        motor: &model.motor_fit,
        fill_kg: f.fill_kg,
        tank_c: inputs.tank_temp_c,
        supercharge_psi: inputs.supercharge_psi,
        tank_volume_l: model.tank_volume_l,
        dt: model.dt_s,
        impulse_correction: None,
    };
    let sigma = case.motor_now().sigma_rel;
    let table = band::spreads(&inputs.band, sigma, &model.motor_fit.sigma_source());
    let mut rng = Rng::new(3);
    let mut a = Vec::new();
    for _ in 0..300 {
        let mut cfg = model.vehicle.clone();
        let mut d = std::collections::HashMap::new();
        for s in &table {
            d.insert(s.key.as_str(), s.sigma * rng.normal());
        }
        cfg.aero.cd_scale *= 1.0 + d["drag"];
        cfg.vehicle.dry_mass_kg += d["dry_mass"];
        let m = model.motor_fit.fill_motor(
            &cfg,
            f.fill_kg + d["fill"],
            inputs.tank_temp_c + d["tank_temp"],
            inputs.supercharge_psi + d["tank_pressure"],
            model.tank_volume_l,
            1.0 + d["impulse"],
        );
        let env = inputs.weather.environment(
            cfg.environment.wind_shear_exponent,
            cfg.environment.wind_profile_cap,
        );
        a.push(crate::flight::fly(&cfg, &env, &m.motor, model.dt_s).apogee_m);
    }
    a.sort_by(f64::total_cmp);
    let (lo, hi) = (a[15], a[284]);
    let width = hi - lo;
    assert!((b.low_m - lo).abs() < 0.08 * width, "{} vs {lo}", b.low_m);
    assert!((b.high_m - hi).abs() < 0.08 * width, "{} vs {hi}", b.high_m);
    // The estimate from a measured fill reports it measured.
    let est = predict::run(&model, &preflight(Some(f.fill_kg), None)).unwrap();
    let e = est.current_fill.unwrap();
    assert_eq!(e.apogee_basis, "loaded_fill");
    let fill = |b: &band::ApogeeBand| {
        b.contributors
            .iter()
            .find(|c| c.key == "fill")
            .unwrap()
            .clone()
    };
    let ef = fill(e.apogee_band.as_ref().unwrap());
    assert!(ef.measured && ef.sigma_m < fill(&b).sigma_m);
}

#[test]
fn a_post_landing_run_carries_the_landing_area_only() {
    let mut inputs = preflight(None, Some(3000.0));
    inputs.stage = Stage::PostLanding;
    inputs.recovery = Recovery {
        last_fix: Some(fix(inputs.now_ms - 60_000, SITE.alt_msl_m)),
        stale_after_ms: 5_000,
        predicted_landing: None,
    };
    let out = predict::run(&Model::default(), &inputs).unwrap();
    assert!(out.targets.is_none() && out.current_fill.is_none());
    let area = out.landing_area.clone().unwrap();
    assert_eq!(area.source, "predicted_drift");
    assert_eq!(area.polygon.len(), 49);
    let text = serde_json::to_string(&out).unwrap();
    assert!(
        !text.contains("\"simulated\""),
        "a prediction is never labelled simulated"
    );
}

#[test]
fn models_are_versioned_and_round_trip() {
    let model = Model::default();
    let text = serde_json::to_string(&model).unwrap();
    let back: Model = serde_json::from_str(&text).unwrap();
    assert_eq!(back, model);
    let mut newer = model.clone();
    newer.version = predict::MODEL_VERSION + 1;
    assert!(predict::run(&newer, &Inputs::default()).is_err());
    let mut other = model;
    other.format = "something else".into();
    assert!(other.check().is_err());
}

fn coasting(t_ms: i64, alt_agl: f64, vu: f64) -> crate::inflight::Sample {
    crate::inflight::Sample {
        t_ms,
        lat_deg: SITE.lat_deg + 0.001,
        lon_deg: SITE.lon_deg + 0.001,
        alt_msl_m: SITE.alt_msl_m + alt_agl,
        ve_mps: 5.0,
        vn_mps: 2.0,
        vu_mps: vu,
        phase: crate::inflight::Phase::Ascent,
    }
}

#[test]
fn the_path_starts_at_the_current_state_and_reaches_the_ground() {
    use crate::inflight::{Phase, Predictor};
    let mut weather = Snapshot::calm(SITE);
    weather.wind_mps = 6.0;
    weather.wind_from_deg = 270.0;
    let mut p = Predictor::new(&Model::default(), SITE, &weather);
    let s = coasting(1_000_000, 1500.0, 120.0);
    let out = p.update(&s);
    let first = out.path[0].clone();
    assert_eq!(first.t_ms, s.t_ms);
    assert!((first.alt_msl_m - s.alt_msl_m).abs() < 0.1);
    assert!((first.lat_deg - s.lat_deg).abs() < 1e-6 && (first.lon_deg - s.lon_deg).abs() < 1e-6);
    assert!(
        out.apogee_m_agl.unwrap() > 1500.0,
        "still climbing: apogee above"
    );
    let kinds: Vec<&str> = out.events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds.first(), Some(&"apogee"));
    assert_eq!(kinds.last(), Some(&"landing"));
    assert!(kinds.contains(&"main"), "{kinds:?}");
    let last = out.path.last().unwrap();
    assert!((last.alt_msl_m - SITE.alt_msl_m).abs() < 0.5);
    assert!(
        out.path.windows(2).all(|w| w[0].t_ms <= w[1].t_ms),
        "time ordered"
    );
    // Under the main: no apogee, starts where the rocket is.
    let mut main = coasting(2_000_000, 300.0, -6.0);
    main.phase = Phase::Main;
    let m = p.update(&main);
    assert_eq!(m.path[0].t_ms, main.t_ms);
    assert!(m.apogee_m_agl.is_none());
    // Landed: the point itself.
    main.phase = Phase::Landed;
    assert_eq!(p.update(&main).path.len(), 1);
}

#[test]
fn a_path_update_is_cheap() {
    let mut p = crate::inflight::Predictor::new(&Model::default(), SITE, &Snapshot::calm(SITE));
    let n = 50;
    let started = std::time::Instant::now();
    for i in 0..n {
        let alt = 2000.0 - 10.0 * f64::from(i);
        std::hint::black_box(p.update(&coasting(
            1_000_000 + i64::from(i) * 100,
            alt,
            80.0 - f64::from(i),
        )));
    }
    let per_ms = started.elapsed().as_secs_f64() * 1000.0 / f64::from(n);
    eprintln!("in-flight path update: {per_ms:.3} ms per sample");
    // Release builds (the station's) run far under 5 ms; debug builds are about 10x slower.
    let budget = if cfg!(debug_assertions) { 60.0 } else { 5.0 };
    assert!(per_ms < budget, "{per_ms} ms per update");
}
