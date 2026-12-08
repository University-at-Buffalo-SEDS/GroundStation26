//! HTFP live ingest (docs/integration/htfp-live-ingest.md): the documented
//! request and the handler's replies.

use super::*;
use crate::htfp_live::tests::{TEST_LOCK, batch, post, sample, station};

/// Times in a reply that follow the wall clock, and texts that name a
/// Valve Board fault another test may have reported moments ago.
const VOLATILE: &[&str] = &[
    "utc_ms",
    "server_utc_ms",
    "clock_skew_ms",
    "last_accepted_utc_ms",
    "last_batch_age_ms",
    "received_utc_ms",
    "duration_ms",
    "started_utc_ms",
    "ended_utc_ms",
    "gap_ms",
    "current_gap_ms",
    "reason",
    "message",
];

pub(super) async fn htfp_live(out: &mut Fixtures) {
    let _guard = TEST_LOCK.lock().await;
    crate::htfp_live::reset_for_test();
    // The request as an HTFP client sends it (fixed times, 1 kHz).
    let mut example = batch(
        "htfp-boot-3f2a",
        (0..5)
            .map(|i| crate::htfp_live::SampleIn {
                utc_ms: T0 + i,
                kg1000: Some(0.42 + i as f64 * 0.01),
                kg50: Some(7.95),
                load_kg: Some(0.42 + i as f64 * 0.01),
                tank_psi: Some(612.4),
                chamber_psi: None,
                ..Default::default()
            })
            .collect(),
    );
    example.seq = Some(4711);
    example.pressure_role = Some(crate::chamber_source::PressureRole::OxTank);
    out.add(
        "integration/htfp-live-request",
        serde_json::to_value(&example).unwrap(),
    );

    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 4_096).await;
    let now = crate::telemetry_task::displayed_network_utc_ms();
    let mut ok = batch(
        "htfp-boot-3f2a",
        (0..5).map(|i| sample(now - 10 + i)).collect(),
    );
    ok.samples[4].tank_psi = None;
    let (status, _, mut reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&ok).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-ok", reply);

    let ahead = batch("htfp-boot-3f2a", vec![sample(now + 60_000)]);
    let (status, _, mut reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&ahead).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-clock-skew", reply);

    let (status, _, reply) = post(&state, Some("htfp-token"), "{}".into()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    out.add("integration/htfp-live-reply-invalid", reply);

    let app = crate::htfp_live::routes().with_state(state.clone());
    let (status, mut reply) = call(app, "GET", crate::htfp_live::ROUTE, Some("viewer"), None).await;
    assert_eq!(status, StatusCode::OK);
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-status", reply);

    // A second HTFP client while the first streams: refused.
    let other = batch("htfp-ui-2", vec![sample(now - 1)]);
    let (status, _, mut reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&other).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-stream-conflict", reply);
    // The first client stopped: the next stream takes over.
    crate::htfp_live::silence_stream_for_test();

    // The HTFP PT as the combustion chamber PT (pressure_role chamber).
    let mut chamber = batch(
        "htfp-boot-3f2b",
        (0..5)
            .map(|i| crate::htfp_live::SampleIn {
                utc_ms: T0 + i,
                kg1000: Some(0.42 + i as f64 * 0.01),
                kg50: Some(7.95),
                load_kg: Some(0.42 + i as f64 * 0.01),
                tank_psi: None,
                chamber_psi: Some(14.2),
                ..Default::default()
            })
            .collect(),
    );
    chamber.seq = Some(12);
    chamber.pressure_role = Some(crate::chamber_source::PressureRole::Chamber);
    // As the HTFP sends it: the tank flag set too, which agrees with the role.
    chamber.tank_pressure_disabled = Some(true);
    out.add(
        "integration/htfp-live-request-chamber",
        serde_json::to_value(&chamber).unwrap(),
    );
    for (i, s) in chamber.samples.iter_mut().enumerate() {
        s.utc_ms = now - 5 + i as i64;
    }
    let (status, _, mut reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&chamber).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-chamber", reply);
    let mut contradiction = chamber.clone();
    contradiction.tank_pressure_disabled = Some(false);
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&contradiction).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    out.add("integration/htfp-live-reply-role-contradiction", reply);

    // The PT off, as the HTFP sends it: no pressure_role, the tank flag set, and
    // no pressure field in the samples.
    let mut off = chamber.clone();
    off.seq = Some(13);
    off.pressure_role = None;
    off.tank_pressure_disabled = Some(true);
    for (i, s) in off.samples.iter_mut().enumerate() {
        s.chamber_psi = None;
        s.tank_psi = None;
        s.utc_ms = T0 + 5 + i as i64;
    }
    out.add(
        "integration/htfp-live-request-off",
        serde_json::to_value(&off).unwrap(),
    );
    for (i, s) in off.samples.iter_mut().enumerate() {
        s.utc_ms = now + i as i64;
    }
    let (status, _, mut reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&off).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-off", reply);

    htfp_calibration(out, &state, now).await;

    crate::htfp_live::reset_for_test();
    // A recorder queue with room for 10 writes: 50 samples do not fit.
    crate::htfp_live::queue::reset_for_test(10);
    let busy_root = TestDirectory::new();
    let (busy, _rx) = station(&busy_root, 64).await;
    let full = batch(
        "htfp-boot-3f2a",
        (0..50).map(|i| sample(now - 60 + i)).collect(),
    );
    let (status, _, mut reply) = post(
        &busy,
        Some("htfp-token"),
        serde_json::to_string(&full).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-busy", reply);
}

/// Raw volts and the station-owned HTFP calibration (features `raw_volts`
/// and `htfp_calibration`): the calibration GET with one usable channel,
/// a raw-only batch computed with that revision, its reply and the status.
async fn htfp_calibration(out: &mut Fixtures, state: &std::sync::Arc<AppState>, now: i64) {
    use crate::htfp_live::calibration;
    crate::htfp_live::silence_stream_for_test();
    let channel: crate::loadcell::GenericCalibrationChannel = serde_json::from_value(json!({
        "linear": {"m": 24_875.5, "b": -12.25},
        "zero_raw": 0.000_492_5,
        "points": [{"expected": 0.0, "raw": 0.000_492_5}, {"expected": 250.0, "raw": 0.010_542_6}],
        "fit": {"type": "linear"}
    }))
    .unwrap();
    let save = calibration::EditorSave {
        channel: "htfp_kg1000".into(),
        calibration: calibration::EditorDocument {
            extra_channels: [("htfp_kg1000".to_string(), channel)].into(),
        },
        revision: Some(calibration::revision()),
    };
    calibration::save(&save, None).unwrap();
    let app = crate::htfp_live::routes().with_state(state.clone());
    let (status, reply) = call(app, "GET", calibration::ROUTE, Some("htfp"), None).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    out.add("integration/htfp-calibration", reply);

    // An HTFP without calibrated cells streaming raw volts only, its values
    // computed with station revision 1 (the PT volts in every role).
    let raw = |utc_ms: i64, i: i64| crate::htfp_live::SampleIn {
        utc_ms,
        kg1000_v: Some(0.000_512_345_678 + i as f64 * 1e-6),
        kg50_v: Some(-0.000_102_345_678),
        pt_v: Some(0.498_765_432),
        ..Default::default()
    };
    let mut request = batch("htfp-boot-3f2c", (0..5).map(|i| raw(T0 + i, i)).collect());
    request.seq = Some(21);
    request.pressure_role = Some(crate::chamber_source::PressureRole::Off);
    request.tank_pressure_disabled = None;
    request.kg1000_absent = true;
    request.kg50_absent = true;
    request.pressure_absent = true;
    request.calibration_revision = Some(1);
    out.add(
        "integration/htfp-live-request-raw",
        serde_json::to_value(&request).unwrap(),
    );
    for (i, s) in request.samples.iter_mut().enumerate() {
        s.utc_ms = now + 10 + i as i64;
    }
    let (status, _, mut reply) = post(
        state,
        Some("htfp-token"),
        serde_json::to_string(&request).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["accepted"], 5);
    assert_eq!(reply["htfp_calibration_revision"], 1);
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-reply-raw", reply);
    let app = crate::htfp_live::routes().with_state(state.clone());
    let (status, mut reply) = call(app, "GET", crate::htfp_live::ROUTE, Some("viewer"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["calibration_current"], true);
    pin_fields(&mut reply, VOLATILE);
    out.add("integration/htfp-live-status-calibrated", reply);

    // The HTFP ran its own calibration routine and uploads the result
    // (feature htfp_calibration_upload): adopted as the next revision.
    let upload = json!({
        "channels": {"htfp_kg50": {
            "linear": {"m": 2_010.5, "b": 0.0},
            "zero_raw": -0.000_102_3,
            "points": [{"expected": 0.0, "raw": -0.000_102_3}, {"expected": 20.0, "raw": 0.009_845_1}],
            "fit": {"type": "linear", "a": null, "b": null, "c": null, "d": null, "e": null, "x0": null}
        }},
        "base_revision": 1
    });
    out.add(
        "integration/htfp-calibration-upload-request",
        upload.clone(),
    );
    let app = crate::htfp_live::routes().with_state(state.clone());
    let (status, reply) = call(app, "POST", calibration::ROUTE, Some("htfp"), Some(upload)).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    out.add("integration/htfp-calibration-upload-reply", reply);
    let app = crate::htfp_live::routes().with_state(state.clone());
    let (status, reply) = call(
        app,
        "POST",
        calibration::ROUTE,
        Some("htfp"),
        Some(json!({"channels": {"htfp_kg2000": {}}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    out.add("integration/htfp-calibration-upload-reply-invalid", reply);
}
