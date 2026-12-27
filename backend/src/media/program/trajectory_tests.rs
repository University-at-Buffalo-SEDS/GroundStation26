use super::*;
use crate::antenna::{AltitudeReference, Fix};

fn fix(lat: f64, lon: f64, alt: f64, age_ms: u64) -> Option<Fix> {
    Some(Fix {
        latitude: lat,
        longitude: lon,
        altitude_m: Some(alt),
        altitude_reference: AltitudeReference::MeanSeaLevel,
        accuracy_m: None,
        geoid_separation_m: None,
        age_ms,
        stale: false,
        source: "RF".into(),
        manual: false,
    })
}

fn binding(data_type: &str, sender: &str) -> Binding {
    Binding {
        data_type: data_type.into(),
        sender_id: Some(sender.into()),
        index: 0,
        scale: 1.0,
        offset: 0.0,
    }
}

fn two_stages() -> Presentation {
    let mut presentation = Presentation::default();
    presentation.vehicle.stages = vec![
        Stage {
            id: "booster".into(),
            label: "Booster".into(),
            separation: Some(binding("STAGE_SEPARATION", "FC")),
            position_sender: Some("BOOSTER".into()),
            components: vec![],
        },
        Stage {
            id: "sustainer".into(),
            label: "Sustainer".into(),
            separation: None,
            position_sender: None,
            components: vec![],
        },
    ];
    presentation
}

fn row(app: &AppState, t: i64, data_type: &str, sender: &str, values: &[f32]) {
    app.recent_telemetry_cache
        .lock()
        .unwrap()
        .push_back(crate::types::TelemetryRow {
            timestamp_ms: t,
            data_type: data_type.into(),
            sender_id: sender.into(),
            values: values.iter().map(|v| Some(*v)).collect(),
            over_range: 0,
            over_range_low: 0,
        });
}

/// Test fire has no flight: a Launch on the stand starts no trajectory.
#[tokio::test]
async fn test_fire_records_no_trajectory() {
    crate::mode_suite!(TestFire);
    let app = crate::state::tests::test_app_state().await;
    let presentation = Presentation::default();
    let mut store = Store::default();
    for (at, phase, alt) in [
        (2_000, FlightState::Launch, 200.0),
        (2_250, FlightState::InFlight, 260.0),
    ] {
        observe_with(
            &mut store,
            &app,
            &presentation,
            at,
            phase,
            None,
            fix(43.0, -78.0, alt, 0),
        );
    }
    assert!(reply(&store, config(&app, &presentation), None, 10_000, None).is_null());
}

#[tokio::test]
async fn nothing_before_the_first_liftoff_and_a_new_cycle_at_each_launch() {
    // Test fire has no flight: no trajectory (`test_fire_records_no_trajectory`).
    crate::mode_suite!(Normal, Testing, Hitl, IntegratedGroundTest);
    let app = crate::state::tests::test_app_state().await;
    let presentation = Presentation::default();
    let mut store = Store::default();
    observe_with(
        &mut store,
        &app,
        &presentation,
        1_000,
        FlightState::Armed,
        None,
        fix(43.0, -78.0, 200.0, 0),
    );
    assert!(reply(&store, config(&app, &presentation), None, 10_000, None).is_null());
    observe_with(
        &mut store,
        &app,
        &presentation,
        2_000,
        FlightState::Launch,
        None,
        fix(43.0, -78.0, 200.0, 0),
    );
    observe_with(
        &mut store,
        &app,
        &presentation,
        2_250,
        FlightState::InFlight,
        None,
        fix(43.0, -78.0, 260.0, 0),
    );
    let first = reply(&store, config(&app, &presentation), None, 10_000, None);
    assert_eq!(first["schema"], "gs26.program_trajectory");
    assert_eq!(first["cycle"], 1);
    assert_eq!(first["points"].as_array().unwrap().len(), 2);
    assert_eq!(first["points"][0]["track"], "stage-1");
    assert_eq!(first["events"][0]["kind"], "liftoff");
    // Back on the ground (a new day), then another launch: a fresh record.
    observe_with(
        &mut store,
        &app,
        &presentation,
        50_000,
        FlightState::Idle,
        None,
        None,
    );
    observe_with(
        &mut store,
        &app,
        &presentation,
        60_000,
        FlightState::Launch,
        None,
        fix(43.0, -78.0, 200.0, 0),
    );
    let second = reply(
        &store,
        config(&app, &presentation),
        None,
        70_000,
        first["cursor"].as_str(),
    );
    assert_eq!(second["cycle"], 2);
    assert_eq!(second["reset"], true);
    assert_eq!(second["points"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn the_page_gets_only_new_points_up_to_the_programme_delay_and_late_fixes_still_arrive() {
    // Test fire has no flight: no trajectory (`test_fire_records_no_trajectory`).
    crate::mode_suite!(Normal, Testing, Hitl, IntegratedGroundTest);
    let app = crate::state::tests::test_app_state().await;
    let presentation = Presentation::default();
    let mut store = Store::default();
    for (i, now) in [10_000u64, 10_250, 10_500, 10_750].into_iter().enumerate() {
        let alt = 200.0 + i as f64 * 40.0;
        observe_with(
            &mut store,
            &app,
            &presentation,
            now,
            FlightState::InFlight,
            None,
            fix(43.0, -78.0 + i as f64 * 1e-4, alt, 0),
        );
    }
    // The same fix seen twice is one point.
    observe_with(
        &mut store,
        &app,
        &presentation,
        11_000,
        FlightState::InFlight,
        None,
        fix(43.0, -78.0 + 3e-4, 320.0, 250),
    );
    assert_eq!(store.points.len(), 4);
    let cfg = || config(&app, &presentation);
    let delayed = reply(&store, cfg(), None, 10_300, None);
    assert_eq!(delayed["points"].as_array().unwrap().len(), 2, "{delayed}");
    let cursor = delayed["cursor"].as_str().unwrap().to_owned();
    let next = reply(&store, cfg(), None, 20_000, Some(&cursor));
    assert_eq!(next["reset"], false);
    let times: Vec<_> = next["points"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["t_ms"].as_u64().unwrap())
        .collect();
    assert_eq!(times, vec![10_500, 10_750]);
    // A fix that arrives late (older than the last one) is still handed over once.
    let cursor = next["cursor"].as_str().unwrap().to_owned();
    assert!(store.push(10_600, 43.0, -77.99975, Some(290.0), "stage-1"));
    let late = reply(&store, cfg(), None, 20_000, Some(&cursor));
    assert_eq!(late["points"][0]["t_ms"], 10_600);
    let again = reply(&store, cfg(), None, 20_000, late["cursor"].as_str());
    assert!(again["points"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn events_follow_the_station_and_the_vehicle_geometry() {
    // Test fire has no flight: no trajectory (`test_fire_records_no_trajectory`).
    crate::mode_suite!(Normal, Testing, Hitl, IntegratedGroundTest);
    let app = crate::state::tests::test_app_state().await;
    let presentation = Presentation::default();
    let cfg = config(&app, &presentation);
    let kinds: Vec<_> = cfg.events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["drogue", "main"],
        "the built-in design's two devices"
    );
    assert_eq!(cfg.events[0].label, "Reefed Parachute");
    assert_eq!(cfg.events[1].deploy_altitude_m, Some(457.2));
    assert_eq!(cfg.liftoff_altitude_m, LIFTOFF_ALTITUDE_M);
    let mut store = Store::default();
    let mut now = 10_000;
    let mut step = |store: &mut Store, phase, fc, alt: f64| {
        now += 250;
        observe_with(
            store,
            &app,
            &presentation,
            now,
            phase,
            fc,
            fix(43.0, -78.0, alt, 0),
        );
    };
    step(
        &mut store,
        FlightState::InFlight,
        Some(FlightState::Ascent),
        300.0,
    );
    step(
        &mut store,
        FlightState::InFlight,
        Some(FlightState::Coast),
        2_900.0,
    );
    step(
        &mut store,
        FlightState::InFlight,
        Some(FlightState::Coast),
        3_000.0,
    );
    step(
        &mut store,
        FlightState::InFlight,
        Some(FlightState::Apogee),
        2_990.0,
    );
    let apogee = store.events.iter().find(|e| e.kind == "apogee").unwrap();
    assert_eq!(apogee.t_ms, 10_750, "the highest recorded point");
    assert_eq!(apogee.alt_m, Some(3_000.0));
    assert!(!store.events.iter().any(|e| e.kind == "drogue"));
    step(
        &mut store,
        FlightState::InFlight,
        Some(FlightState::Descent),
        2_900.0,
    );
    assert!(store.events.iter().any(|e| e.kind == "drogue"));
    assert!(!store.events.iter().any(|e| e.kind == "main"));
    step(
        &mut store,
        FlightState::InFlight,
        Some(FlightState::Reefing),
        450.0,
    );
    step(&mut store, FlightState::Landed, None, 200.0);
    let kinds: Vec<_> = store.events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["liftoff", "apogee", "drogue", "main", "landing"]
    );
    // Events reach the page with the programme's delay.
    let early = reply(&store, config(&app, &presentation), None, 10_900, None);
    assert_eq!(early["events"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_separated_stage_with_its_own_position_gets_its_own_track() {
    // Test fire has no flight: no trajectory (`test_fire_records_no_trajectory`).
    crate::mode_suite!(Normal, Testing, Hitl, IntegratedGroundTest);
    let app = crate::state::tests::test_app_state().await;
    let presentation = two_stages();
    let cfg = config(&app, &presentation);
    assert_eq!(cfg.stages.len(), 2);
    assert!(cfg.stages[0].separates && cfg.stages[0].tracked);
    assert_eq!(
        cfg.events[0].stage_id, "sustainer",
        "recovery rides the primary stage"
    );
    let mut store = Store::default();
    observe_with(
        &mut store,
        &app,
        &presentation,
        10_000,
        FlightState::InFlight,
        None,
        fix(43.0, -78.0, 900.0, 0),
    );
    row(&app, 10_100, "GPS_DATA", "BOOSTER", &[43.0, -78.0, 900.0]);
    observe_with(
        &mut store,
        &app,
        &presentation,
        10_250,
        FlightState::InFlight,
        None,
        fix(43.0, -78.0, 950.0, 0),
    );
    assert!(
        store.points.iter().all(|p| p.track == "sustainer"),
        "no booster track before separation"
    );
    row(&app, 10_400, "STAGE_SEPARATION", "FC", &[1.0]);
    row(
        &app,
        10_450,
        "GPS_DATA",
        "BOOSTER",
        &[43.0001, -78.0, 960.0],
    );
    observe_with(
        &mut store,
        &app,
        &presentation,
        10_500,
        FlightState::InFlight,
        None,
        fix(43.0, -78.0001, 1_000.0, 0),
    );
    let sep = store
        .events
        .iter()
        .find(|e| e.kind == "separation")
        .unwrap();
    assert_eq!(sep.stage_id, "booster");
    assert_eq!(sep.label, "Booster separation");
    let tracks: Vec<_> = store.points.iter().map(|p| p.track.as_str()).collect();
    assert!(tracks.contains(&"booster") && tracks.contains(&"sustainer"));
    let page = reply(&store, cfg, None, 20_000, None);
    assert_eq!(page["config"]["stages"][1]["id"], "sustainer");
}

#[test]
fn the_predictor_path_is_adapted_and_bad_points_dropped() {
    // The live predictor's in-flight view (live_prediction's `in_flight`).
    let view = serde_json::json!({"created_ms": 5_000, "prediction": {
        "from_t_ms": 5_000, "predicted": true,
        "path": [
            {"t_ms": 5_000, "lat_deg": 43.0, "lon_deg": -78.0, "alt_msl_m": 900.0, "phase": "ascent"},
            {"t_ms": 4_000, "lat_deg": 43.0, "lon_deg": -78.0, "alt_msl_m": 800.0, "phase": "ascent"},
            {"t_ms": 6_000, "lat_deg": 99.0, "lon_deg": -78.0, "alt_msl_m": 950.0, "phase": "ascent"},
            {"t_ms": 7_000, "lat_deg": 43.001, "lon_deg": -78.0, "alt_msl_m": 1_000.0, "phase": "ascent", "stage_id": "sustainer"}
        ],
        "events": [{"kind": "drogue", "t_ms": 30_000, "lat_deg": 43.01, "lon_deg": -78.0, "alt_msl_m": 3_000.0}, {"kind": "", "t_ms": 1, "lat_deg": 0.0, "lon_deg": 0.0, "alt_msl_m": 0.0}, {"kind": "landing", "t_ms": 90_000, "lat_deg": 43.02, "lon_deg": -78.0, "alt_msl_m": 200.0}],
        "landing": {"kind": "landing", "t_ms": 90_000, "lat_deg": 43.02, "lon_deg": -78.0, "alt_msl_m": 200.0}
    }});
    let (at, path) = adapt_prediction(&view).unwrap();
    assert_eq!(at, 5_000);
    assert_eq!(path["points"].as_array().unwrap().len(), 2);
    assert_eq!(path["points"][0]["alt_m"], 900.0, "metres MSL as alt_m");
    assert_eq!(
        path["points"][1]["stage_id"], "sustainer",
        "a stage is kept when named"
    );
    let kinds: Vec<_> = path["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["drogue", "landing"],
        "the landing once, no unnamed event"
    );
    assert!(adapt_prediction(&serde_json::json!({"prediction": null})).is_none());
    let mut store = Store {
        cycle: 1,
        ..Store::default()
    };
    store.predicted(at, path.clone());
    store.predicted(4_000, path);
    assert_eq!(
        store.predictions.len(),
        1,
        "an older prediction never replaces a newer one"
    );
    let app_less = Config {
        liftoff_altitude_m: LIFTOFF_ALTITUDE_M,
        stages: vec![],
        events: vec![],
    };
    assert!(reply(&store, app_less.clone(), None, 4_999, None)["predicted"].is_null());
    assert_eq!(
        reply(&store, app_less, None, 5_000, None)["predicted"]["computed_ms"],
        5_000
    );
}
