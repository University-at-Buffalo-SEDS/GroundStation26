use super::*;
use crate::los_predict::NavExtra;

/// The predictor's state is process-wide: one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn reset() {
    *rt().lock().unwrap() = Inner::default();
}

async fn station() -> (crate::recording_export::tests::TestDirectory, Arc<AppState>) {
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::recording_export::tests::export_state(&root.0, true).await;
    (root, state)
}

#[tokio::test]
async fn ground_runs_predict_and_change_nothing_operational() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    reset();
    let (root, state) = station().await;
    rt().lock().unwrap().dir = Some(root.0.clone());
    // Without the private data files (docs/motor-data.md): the measured motor.
    if planner::hybrid::loaded().is_err() {
        let mut settings = planner::settings_snapshot(&state);
        settings.motor_model = "scaling".into();
        let who = planner::tests::principal(true, true);
        planner::update_settings(&state, &who, settings).unwrap();
    }
    let mode = crate::runtime_mode::current();
    let epoch = crate::runtime_mode::epoch();
    let flight = state.local_flight_state_snapshot();
    let targets_before = serde_json::to_value(&*state.fill_targets.lock().unwrap()).unwrap();
    // Before the fill: the targets.
    ground_tick(&state);
    let v = view(&state);
    let t = &v["targets"];
    assert_eq!(t["stage"], "pre_fill_targets", "{v}");
    assert_eq!(t["predicted"], true);
    assert!(t["output"]["targets"]["fill_mass_kg"].as_f64().unwrap() > 0.0);
    assert!(t["inputs"]["sources"]["weather"]["source"].is_string());
    assert!(t["inputs"]["sources"]["winds_aloft"].is_object());
    assert_eq!(v["layers"]["landing_area"], "landing_area");
    assert_eq!(v["overlays"]["landing_area"]["id"], "landing_area");
    // A loaded fill and a tank pressure: the estimate.
    *state.latest_fill_mass_kg.lock().unwrap() = Some(6.0);
    rt().lock().unwrap().tank_psi = Some((700.0, now_ms()));
    state.set_local_flight_state(FlightState::Armed);
    ground_tick(&state);
    let v = view(&state);
    let e = &v["estimate"];
    assert_eq!(e["stage"], "post_fill_estimate", "{v}");
    assert_eq!(e["output"]["current_fill"]["fill_kg"], 6.0);
    assert_eq!(e["inputs"]["supercharge_psi"], 700.0);
    assert_eq!(
        e["inputs"]["sources"]["supercharge_psi"]["source"],
        "tank pressure telemetry (OX_TANK_PRESSURE)"
    );
    // Stored with stage, model version, inputs and outputs.
    let id = e["id"].as_str().unwrap().to_owned();
    let stored = find(&id).expect("in the history file");
    assert_eq!(stored["model_version"], predict::MODEL_VERSION);
    assert!(stored["inputs"].is_object() && stored["output"].is_object());
    assert!(v["history"].as_array().unwrap().len() >= 2);
    // Nothing operational moved, and nothing is labelled simulated.
    assert_eq!(crate::runtime_mode::current(), mode);
    assert_eq!(crate::runtime_mode::epoch(), epoch);
    assert_eq!(
        serde_json::to_value(&*state.fill_targets.lock().unwrap()).unwrap(),
        targets_before
    );
    let text = view(&state).to_string();
    assert!(!text.contains("\"simulated\":true"), "{text}");
    state.set_local_flight_state(flight);
    reset();
}

#[test]
fn the_rocket_state_comes_from_the_newest_fixes() {
    let fixes = [
        (1_000, 31.0, -102.0, 1000.0, "RF GPS", NavExtra::default()),
        (3_000, 31.0, -102.0, 1100.0, "RF GPS", NavExtra::default()),
    ];
    let s = sample_from(&fixes, inflight::Phase::Ascent).unwrap();
    assert_eq!(s.t_ms, 3_000);
    assert!((s.vu_mps - 50.0).abs() < 1e-9, "{s:?}");
    assert_eq!(sample_from(&[], inflight::Phase::Ascent), None);
    // A single fix: position only.
    let one = sample_from(&fixes[..1], inflight::Phase::Main).unwrap();
    assert_eq!((one.ve_mps, one.vu_mps), (0.0, 0.0));
}

#[test]
fn the_path_overlay_starts_at_the_rocket_and_uses_its_layer_id() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    reset();
    let site = flight_predictor::weather::Site {
        lat_deg: 31.0,
        lon_deg: -102.0,
        alt_msl_m: 900.0,
    };
    let weather = flight_predictor::weather::Snapshot::calm(site);
    let mut p = Predictor::new(&predict::Model::default(), site, &weather);
    let sample = inflight::Sample {
        t_ms: 5_000,
        lat_deg: 31.001,
        lon_deg: -102.001,
        alt_msl_m: 1900.0,
        ve_mps: 0.0,
        vn_mps: 0.0,
        vu_mps: 60.0,
        phase: inflight::Phase::Ascent,
    };
    let prediction = p.update(&sample);
    rt().lock().unwrap().path = Some(json!({"prediction": prediction, "predicted": true}));
    let o = overlays(&rt().lock().unwrap());
    let path = &o["predicted_path"];
    assert_eq!(path["id"], "predicted_path");
    let first = &path["tracks"][0]["points"][0];
    assert_eq!(first[0], 31.001);
    assert_eq!(first[2], 1900.0);
    assert!(
        path["markers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["kind"] == "apogee")
    );
    reset();
}

#[test]
fn in_flight_the_fusion_gets_fixes_and_barometer_in_order_and_the_drift_becomes_wind() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    reset();
    let site_msl = 900.0;
    let mut inner = Inner {
        estimator: Some(StateEstimator::new(FusionConfig {
            site_msl_m: site_msl,
            temp_offset_k: 0.0,
            p_sl_pa: 101_325.0,
            burn_s: 5.0,
        })),
        fed_fix_ms: i64::MIN,
        ..Inner::default()
    };
    // Under the main: 6 m/s down, drifting 5 m/s east, from 800 m AGL.
    let origin = flight_predictor::geo::Origin {
        lat_deg: 31.0,
        lon_deg: -102.0,
        alt_msl_m: site_msl,
    };
    let mut fixes = Vec::new();
    for k in 0..60 {
        let t = k as f64;
        let (lat, lon) = origin.lat_lon(5.0 * t, 0.0);
        let h = 800.0 - 6.0 * t;
        fixes.push((
            100_000 + k * 1000,
            lat,
            lon,
            site_msl + h,
            "RF GPS",
            NavExtra::default(),
        ));
        for j in 0..10 {
            let tb = t + j as f64 / 10.0;
            inner.baro.push_back(BaroSample {
                t_ms: 100_000 + (tb * 1000.0) as i64,
                alt_agl_m: Some(800.0 - 6.0 * tb),
                pressure_pa: Some(90_000.0),
            });
        }
    }
    inner.last_phase = Some(inflight::Phase::Main);
    feed(&mut inner, &fixes, inflight::Phase::Main, site_msl, 160_000);
    assert!(inner.baro.is_empty());
    assert_eq!(inner.fed_fix_ms, 159_000);
    let layers = inner.flight_winds.layers();
    assert!(!layers.is_empty());
    for l in &layers {
        assert!((l.e_mps - 5.0).abs() < 0.3 && l.n_mps.abs() < 0.3, "{l:?}");
    }
    let a = inner.estimator.as_ref().unwrap().altitude(159_000);
    assert!(a.gps_msl_m.is_some() && a.baro_msl_m.is_some(), "{a:?}");
    assert!(
        (a.fused_msl_m.unwrap() - (site_msl + 800.0 - 6.0 * 59.0)).abs() < 5.0,
        "{a:?}"
    );
    assert!(!a.disagree);
    // The same fixes again add nothing.
    let rev = inner.flight_winds.revision;
    feed(&mut inner, &fixes, inflight::Phase::Main, site_msl, 161_000);
    assert_eq!(inner.flight_winds.revision, rev);
    reset();
}

#[test]
fn gps_nav_velocity_and_accuracies_reach_the_fusion_in_east_north_up() {
    assert!(ROCKET_GPS_TYPES.contains(&crate::gps_fix::GPS_NAV));
    assert!(ROCKET_GPS_TYPES.contains(&crate::gps_fix::GPS_DATA));
    let nav = NavExtra {
        vel_ned: Some([3.0, -4.0, 12.5]),
        h_acc_m: Some(2.5),
        v_acc_m: Some(4.0),
    };
    let fix = gps_fix(&(5_000, 31.0, -102.0, 1500.0, "RF GPS", nav));
    // north 3, east -4, down 12.5 -> east -4, north 3, up -12.5
    assert_eq!(fix.vel_enu_mps, Some([-4.0, 3.0, -12.5]));
    assert_eq!(fix.h_acc_m, Some(2.5));
    assert_eq!(fix.v_acc_m, Some(4.0));
    // A position-only fix leaves them unknown, so the fusion differences.
    let plain = gps_fix(&(5_000, 31.0, -102.0, 1500.0, "FC GPS", NavExtra::default()));
    assert_eq!(plain.vel_enu_mps, None);
    assert_eq!(plain.h_acc_m, None);
}

fn row(data_type: &str, t_ms: i64, values: &[f64]) -> TelemetryRow {
    TelemetryRow {
        timestamp_ms: t_ms,
        data_type: data_type.into(),
        sender_id: "FC".into(),
        values: values.iter().map(|v| Some(*v as f32)).collect(),
        over_range: 0,
        over_range_low: 0,
    }
}

fn igt_csv(name: &str) -> Vec<Vec<f64>> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../test-data/igt/nominal_10k/IGT")
        .join(name);
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .skip(1)
        .map(|l| l.split(',').map(|v| v.trim().parse().unwrap()).collect())
        .collect()
}

/// The committed nominal flight's first 14 s off the pad, fed as the station
/// receives it (FC GPS, barometer and accelerometer rows), with a path update
/// every 100 ms: the live apogee and its band come out, every update is kept
/// and recorded, and nothing operational moves: no command, no flight state,
/// no mode, no fill target.
// The serial lock is a std Mutex held for the whole test on purpose: these
// tests share one process-wide slot and must not overlap.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn in_flight_the_live_apogee_comes_from_every_source_and_changes_nothing() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    reset();
    let root = crate::recording_export::tests::TestDirectory::new();
    let mut state = crate::recording_export::tests::export_state(&root.0, true).await;
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(16);
    Arc::get_mut(&mut state).unwrap().cmd_tx = cmd_tx;
    rt().lock().unwrap().dir = Some(root.0.clone());
    let flight = state.local_flight_state_snapshot();
    state.set_local_flight_state(FlightState::Ascent);
    let mut flight_rx = state.state_tx.subscribe();
    let mode = crate::runtime_mode::current();
    let epoch = crate::runtime_mode::epoch();
    let targets_before = serde_json::to_value(&*state.fill_targets.lock().unwrap()).unwrap();
    // The data on the station clock, ending now (the flight's 8–22 s).
    let base = now_ms() - 22_000;
    let mut rows: Vec<(i64, TelemetryRow)> = Vec::new();
    for r in igt_csv("GPS0.CSV") {
        rows.push((r[0] as i64, row("GPS_DATA", base + r[0] as i64, &r[1..4])));
    }
    for r in igt_csv("BARO0.CSV") {
        rows.push((
            r[0] as i64,
            row("BAROMETER_DATA", base + r[0] as i64, &r[1..4]),
        ));
    }
    for r in igt_csv("IMU0.CSV") {
        rows.push((r[0] as i64, row("ACCEL_DATA", base + r[0] as i64, &r[1..4])));
    }
    rows.retain(|r| (8_000..22_000).contains(&r.0));
    rows.sort_by_key(|r| r.0);
    let mut next = 8_100;
    let mut seen_boost = false;
    for (t, r) in &rows {
        crate::los_predict::observe_row(r);
        observe_row(r);
        if *t >= next {
            path_tick(&state);
            next = t + 100;
            seen_boost |= rt()
                .lock()
                .unwrap()
                .path
                .as_ref()
                .is_some_and(|p| p["apogee"]["basis"] == "boost");
        }
    }
    path_tick(&state);
    let v = view(&state);
    let f = &v["in_flight"];
    let a = &f["apogee"];
    assert_eq!(a["predicted"], true, "{f}");
    assert_eq!(f["stale"], false);
    assert!(f["age_s"].as_f64().unwrap() < STALE_AFTER_S);
    assert!(seen_boost, "the burn was flown on the motor");
    assert_eq!(a["basis"], "coast", "{a}");
    let (apo, lo, hi) = (
        a["apogee_m_agl"].as_f64().unwrap(),
        a["band"]["low_m"].as_f64().unwrap(),
        a["band"]["high_m"].as_f64().unwrap(),
    );
    // Two seconds after burnout, near the flight's 3048 m within its band.
    assert!(lo < apo && apo < hi, "{a}");
    assert!((apo - 3047.7).abs() < 0.08 * 3047.7, "{apo}");
    assert_eq!(f["inputs"]["boost"]["liftoff_source"], "accelerometer");
    assert!(f["inputs"]["state_sigma"]["alt_m"].as_f64().is_some());
    // About ten updates a second over the 14 s, each kept.
    let trace = v["apogee_trace"].as_array().unwrap();
    assert!(trace.len() > 100, "{}", trace.len());
    assert!(
        trace
            .windows(2)
            .all(|w| w[0]["seq"].as_u64() < w[1]["seq"].as_u64())
    );
    // Every update reaches the history, in batches with the path records.
    let text = std::fs::read_to_string(history_file(&root.0)).unwrap();
    let mut recorded: usize = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|r| r["output"]["apogee_trace"].as_array().map_or(0, Vec::len))
        .sum();
    // Nothing operational moved: no command, no flight state of its own.
    assert!(cmd_rx.try_recv().is_err(), "the predictor sent a command");
    assert!(
        flight_rx.try_recv().is_err(),
        "the predictor changed the flight state"
    );
    // Out of flight the rest is written.
    state.set_local_flight_state(FlightState::Landed);
    flush_apogee(&mut rt().lock().unwrap(), now_ms());
    let text = std::fs::read_to_string(history_file(&root.0)).unwrap();
    recorded = recorded.max(
        text.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .map(|r| r["output"]["apogee_trace"].as_array().map_or(0, Vec::len))
            .sum(),
    );
    assert_eq!(recorded, trace.len());
    assert_eq!(crate::runtime_mode::current(), mode);
    assert_eq!(crate::runtime_mode::epoch(), epoch);
    assert_eq!(
        serde_json::to_value(&*state.fill_targets.lock().unwrap()).unwrap(),
        targets_before
    );
    state.set_local_flight_state(flight);
    reset();
}

#[test]
fn a_prediction_goes_stale_when_no_fresh_data_comes() {
    let path =
        json!({"created_ms": 10_000, "from": {"t_ms": 9_900}, "apogee": {"apogee_m_agl": 3000.0}});
    let fresh = aged(&path, 11_000);
    assert_eq!(fresh["stale"], false);
    assert_eq!(fresh["age_s"], 1.0);
    assert_eq!(fresh["data_age_s"], 1.1);
    assert_eq!(fresh["stale_after_s"], STALE_AFTER_S);
    let old = aged(&path, 10_000 + (STALE_AFTER_S * 1000.0) as i64 + 100);
    assert_eq!(old["stale"], true);
    // The prediction itself is untouched.
    assert_eq!(old["apogee"], path["apogee"]);
}

/// Evidence frames, not a check (`--ignored`, with `GS_LIVE_APOGEE_DUMP` set
/// to a folder outside the repository): the committed nominal IGT flight
/// replayed through the station from the pad to after apogee, the status at
/// moments of the boost and coast, after apogee, and the convergence the
/// flight review computes from the history it wrote.
// The serial lock is a std Mutex held for the whole test on purpose: these
// tests share one process-wide slot and must not overlap.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
#[ignore]
async fn dump_live_apogee_frames() {
    let Ok(out) = std::env::var("GS_LIVE_APOGEE_DUMP") else {
        return;
    };
    let out = std::path::PathBuf::from(out);
    std::fs::create_dir_all(&out).unwrap();
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    reset();
    let (root, state) = station().await;
    rt().lock().unwrap().dir = Some(root.0.clone());
    state.set_local_flight_state(FlightState::Ascent);
    let base = now_ms() - 60_000;
    let mut rows: Vec<(i64, TelemetryRow)> = Vec::new();
    for (file, ty) in [
        ("GPS0.CSV", "GPS_DATA"),
        ("BARO0.CSV", "BAROMETER_DATA"),
        ("IMU0.CSV", "ACCEL_DATA"),
    ] {
        for r in igt_csv(file) {
            rows.push((r[0] as i64, row(ty, base + r[0] as i64, &r[1..4])));
        }
    }
    rows.retain(|r| (8_000..50_000).contains(&r.0));
    rows.sort_by_key(|r| r.0);
    let frames = [
        (11_000, "boost-early"),
        (14_000, "boost-mid"),
        (18_500, "boost-late"),
        (24_000, "coast"),
        (33_000, "near-apogee"),
        (44_000, "measured"),
    ];
    let mut next = 8_100;
    let mut k = 0;
    for (t, r) in &rows {
        if *t >= 37_779 && state.local_flight_state_snapshot() == FlightState::Ascent {
            state.set_local_flight_state(FlightState::Descent);
        }
        crate::los_predict::observe_row(r);
        observe_row(r);
        if *t >= next {
            path_tick(&state);
            next = t + 100;
        }
        if k < frames.len() && *t >= frames[k].0 {
            let v = view(&state);
            std::fs::write(
                out.join(format!("status-{}.json", frames[k].1)),
                v.to_string(),
            )
            .unwrap();
            k += 1;
        }
    }
    state.set_local_flight_state(FlightState::Landed);
    flush_apogee(&mut rt().lock().unwrap(), now_ms());
    let records: Vec<Value> = std::fs::read_to_string(history_file(&root.0))
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let liftoff = rt().lock().unwrap().boost.liftoff_ms();
    let c = crate::flight_review::accuracy::convergence(
        &records,
        Some(3047.7),
        "IGT nominal_10k summary",
        liftoff,
        "liftoff",
    );
    std::fs::write(
        out.join("convergence.json"),
        serde_json::to_string(&c).unwrap(),
    )
    .unwrap();
    reset();
}
