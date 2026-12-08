//! The station's calibration of the HTFP's raw volts, and the HTFP's upload
//! of its own calibration.
use super::calibration::Store;
use super::station_cal::{FROM_HTFP, SOURCE_DATA_TYPE, StationCal};
use super::tests::{TEST_LOCK, batch, post, sample, station};
use super::*;
use crate::loadcell::GenericCalibrationChannel;
use crate::recording_export::tests::TestDirectory;
use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

fn linear(m: f32, b: f32) -> GenericCalibrationChannel {
    serde_json::from_value(
        serde_json::json!({"linear": {"m": m, "b": b}, "fit": {"type": "linear"}}),
    )
    .unwrap()
}

fn store(revision: u64, channels: &[(&str, GenericCalibrationChannel)]) -> Store {
    Store {
        revision,
        channels: channels
            .iter()
            .map(|(n, c)| (n.to_string(), c.clone()))
            .collect(),
        ..Store::default()
    }
}

fn reading(utc_ms: i64, cells: [f32; 3], psi: Option<f32>, volts: [Option<f32>; 3]) -> Reading {
    Reading {
        utc_ms,
        cells,
        tank_psi: psi,
        chamber_psi: None,
        volts,
        source: [None; 4],
    }
}

#[test]
fn the_station_calibrates_raw_volts_and_falls_back_to_the_htfp_per_channel() {
    // KG1000 and the PT calibrated on the station, KG50 not.
    let store = store(
        7,
        &[
            ("htfp_kg1000", linear(20_000.0, 0.0)),
            ("htfp_pt", linear(250.0, -125.0)),
            ("htfp_kg50", GenericCalibrationChannel::default()),
        ],
    );
    let mut cal = StationCal::default();
    let mut readings = vec![reading(
        1_000,
        [99.0, -2.0, 101.0],
        Some(600.0),
        [Some(0.01), Some(0.001), Some(3.0)],
    )];
    cal.apply(&mut readings, PressureRole::OxTank, false, &store, None);
    let r = &readings[0];
    // kg1000 = 20000 * 0.01; kg50 the HTFP's; load = kg1000 + max(0, -kg50)
    // outside a fire window (the HTFP's own definition).
    assert_eq!(r.cells, [200.0, -2.0, 202.0]);
    assert_eq!(r.tank_psi, Some(625.0));
    assert_eq!(r.source, [Some(7.0), Some(FROM_HTFP), Some(7.0), Some(7.0)]);
    // In the chamber role the PT's psi is the chamber pressure; off: none.
    let mut chamber = vec![reading(1_001, [f32::NAN; 3], None, [None, None, Some(2.0)])];
    cal.apply(&mut chamber, PressureRole::Chamber, true, &store, None);
    assert_eq!(
        (chamber[0].tank_psi, chamber[0].chamber_psi),
        (None, Some(375.0))
    );
    let mut off = vec![reading(1_002, [f32::NAN; 3], None, [None, None, Some(2.0)])];
    cal.apply(&mut off, PressureRole::Off, true, &store, None);
    assert_eq!((off[0].tank_psi, off[0].chamber_psi), (None, None));
    assert_eq!(off[0].source[3], None);
    // No station calibration: every HTFP value stands, sourced to the HTFP.
    let mut theirs = vec![reading(
        1_003,
        [1.0, 2.0, 1.0],
        Some(5.0),
        [Some(0.01), None, Some(1.0)],
    )];
    cal.apply(
        &mut theirs,
        PressureRole::OxTank,
        false,
        &Store::default(),
        None,
    );
    assert_eq!(theirs[0].cells, [1.0, 2.0, 1.0]);
    assert_eq!(theirs[0].tank_psi, Some(5.0));
    assert_eq!(theirs[0].source, [Some(FROM_HTFP); 4]);
    // A station value out of range is null, not the HTFP's.
    let mut wild = vec![reading(
        1_004,
        [1.0, 2.0, 1.0],
        None,
        [Some(0.09), None, None],
    )];
    cal.apply(&mut wild, PressureRole::Off, false, &store, None);
    assert!(wild[0].cells[0].is_nan());
    assert_eq!(wild[0].source[0], None);
}

#[test]
fn the_load_uses_the_pre_ignition_kg50_reference_inside_a_fire() {
    let store = store(
        2,
        &[
            ("htfp_kg1000", linear(1_000.0, 0.0)),
            ("htfp_kg50", linear(1_000.0, 0.0)),
        ],
    );
    let mut cal = StationCal::default();
    let t0 = 10_000;
    // KG50 reads 8 kg of propellant before T0, then thrust unloads it to -30.
    let mut before: Vec<Reading> = (0..60)
        .map(|i| {
            reading(
                t0 - 3_000 + i * 50,
                [f32::NAN; 3],
                None,
                [Some(0.0), Some(0.008), None],
            )
        })
        .collect();
    cal.apply(&mut before, PressureRole::Off, false, &store, Some(t0));
    let mut fire = vec![reading(
        t0 + 500,
        [f32::NAN; 3],
        None,
        [Some(0.1), Some(-0.03), None],
    )];
    cal.apply(&mut fire, PressureRole::Off, false, &store, Some(t0));
    // load = 100 + (8 - (-30)) = 138 (thrust_load::load_kg).
    let load = fire[0].cells[2];
    assert!((load - 138.0).abs() < 1e-3, "{load}");
    assert_eq!(
        f64::from(load),
        crate::thrust_load::load_kg(100.0, -30.0, 8.0) as f32 as f64
    );
    // Only the 1000 kg cell, KG50 absent and uncalibrated: KG1000 alone.
    let only = store_only_kg1000();
    let mut alone = vec![reading(
        t0 + 600,
        [f32::NAN; 3],
        None,
        [Some(0.1), None, None],
    )];
    StationCal::default().apply(&mut alone, PressureRole::Off, true, &only, Some(t0));
    assert_eq!(alone[0].cells[2], 100.0);
}

fn store_only_kg1000() -> Store {
    store(3, &[("htfp_kg1000", linear(1_000.0, 0.0))])
}

#[tokio::test]
async fn recorded_values_and_their_source_come_from_the_station_calibration() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 1_024).await;
    let channel = linear(20_000.0, 0.0);
    super::calibration_upload::adopt([("htfp_kg1000".to_string(), channel)].into(), Some(0))
        .unwrap();
    let start = now_ms() - 50;
    let mut samples: Vec<SampleIn> = (0..5).map(|i| sample(start + i)).collect();
    for s in &mut samples {
        s.kg1000_v = Some(0.01);
    }
    let (code, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&batch("src", samples)).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    let mut rows = Vec::new();
    while let Ok(DbQueueItem::Write(DbWrite::Telemetry {
        data_type,
        values_json,
        ..
    })) = rx.try_recv()
    {
        rows.push((data_type, values_json.unwrap_or_default()));
    }
    let of = |kind: &str| -> Vec<String> {
        rows.iter()
            .filter(|(k, _)| k == kind)
            .map(|(_, v)| v.clone())
            .collect()
    };
    // 200 kg from the volts, not the HTFP's 12.5; KG50 and psi the HTFP's.
    assert!(
        of(DATA_TYPE).iter().all(|v| v.starts_with("[200.0,-3.0,")),
        "{rows:?}"
    );
    // The source once (it does not change within the batch).
    assert_eq!(of(SOURCE_DATA_TYPE), ["[1.0,-1.0,1.0,-1.0]"]);
    let status = status(&state, now_ms());
    assert_eq!(
        status.value_sources,
        [Some(1.0), Some(-1.0), Some(1.0), Some(-1.0)]
    );
    reset_for_test();
}

async fn call(
    state: &Arc<AppState>,
    method: &str,
    path: &str,
    token: &str,
    body: Option<String>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("Authorization", format!("Bearer {token}"));
    if body.is_some() {
        request = request.header("Content-Type", "application/json");
    }
    let response = routes()
        .with_state(state.clone())
        .oneshot(
            request
                .body(body.map_or_else(Body::empty, Body::from))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&bytes).into())),
    )
}

#[tokio::test]
async fn the_htfp_uploads_its_own_calibration_and_the_station_adopts_it() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 64).await;
    let route = calibration::ROUTE;
    let fit = serde_json::json!({"linear": {"m": null, "b": null}, "zero_raw": 0.0002,
        "points": [{"expected": 0.0, "raw": 0.0002}, {"expected": 20.0, "raw": 0.0102}],
        "fit": {"type": "poly2", "a": 3.0, "b": 2000.0, "c": 0.0, "d": null, "e": null, "x0": null}});
    let body = serde_json::json!({"channels": {"htfp_kg50": fit}, "base_revision": 0});
    let (code, reply) = call(&state, "POST", route, "htfp-token", Some(body.to_string())).await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    assert_eq!(reply, serde_json::json!({"revision": 1}));
    // Every reply names the new revision; GET serves the uploaded fit.
    let (_, view) = call(&state, "GET", route, "htfp-token", None).await;
    assert_eq!(view["revision"], 1);
    assert_eq!(view["channels"]["htfp_kg50"]["fit"]["a"], 3.0);
    assert!(view["channels"]["htfp_kg1000"].is_null());
    // The calibration tab shows where it came from.
    let (_, doc) = call(
        &state,
        "GET",
        calibration::EDITOR_ROUTE,
        "viewer-token",
        None,
    )
    .await;
    let source = &doc["channel_sources"]["htfp_kg50"];
    assert_eq!(source["origin"], "htfp");
    assert_eq!(source["base_revision"], 0);
    assert!(source["at_ms"].as_i64().unwrap() > 0);
    // A second upload from the old base: last writer wins, recorded.
    let (code, reply) = call(&state, "POST", route, "htfp-token", Some(body.to_string())).await;
    assert_eq!(
        (code, reply["revision"].as_u64()),
        (StatusCode::OK, Some(2))
    );
    // Refused with a reason: unknown channel, malformed, not a channel,
    // nothing sent, an unknown field.
    for bad in [
        serde_json::json!({"channels": {"kg1000": fit}}).to_string(),
        "{not json".to_string(),
        serde_json::json!({"channels": {"htfp_pt": {"linear": {"m": "x"}}}}).to_string(),
        serde_json::json!({"channels": {}}).to_string(),
        serde_json::json!({"channels": {"htfp_pt": fit}, "revision": 2}).to_string(),
    ] {
        let (code, reply) = call(&state, "POST", route, "htfp-token", Some(bad.clone())).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}: {reply}");
        assert!(
            reply["message"].as_str().is_some_and(|m| !m.is_empty()),
            "{reply}"
        );
    }
    assert_eq!(calibration::revision(), 2);
    // A viewer session cannot upload.
    let (code, _) = call(
        &state,
        "POST",
        route,
        "viewer-token",
        Some(body.to_string()),
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    reset_for_test();
}
