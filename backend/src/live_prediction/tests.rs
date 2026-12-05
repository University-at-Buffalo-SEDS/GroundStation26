use super::*;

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
        (1_000, 31.0, -102.0, 1000.0, "RF GPS"),
        (3_000, 31.0, -102.0, 1100.0, "RF GPS"),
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
