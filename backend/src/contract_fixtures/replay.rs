//! RRLS status, recording replay bundles and review window fixtures.

use super::*;

/// `GET /api/rrls/status`. The route reads the process-wide recovery radio
/// (installed by other tests), so the fixtures are its `Status` type for a
/// station without a recovery radio and for an RRLS that is relaying.
pub(super) async fn rrls_status(app: &axum::Router, out: &mut Fixtures) {
    let live = get_ok(app, "/api/rrls/status", None).await;
    let idle = crate::rrls::Status {
        enabled: false,
        role: None,
        forwarding: false,
        relay_requested: false,
        direct_age_ms: None,
        queued_frames: 0,
        dropped_frames: 0,
        forwarded_frames: 0,
        relayed_frames: 0,
        relay_envelope_bytes: 0,
        settings_framing: None,
        recovery_budget: None,
        relay_decision: None,
        pacing_warning: None,
    };
    let idle = serde_json::to_value(idle).unwrap();
    for key in idle.as_object().unwrap().keys() {
        assert!(
            live.get(key).is_some(),
            "the route serves this type: {key} missing from {live}"
        );
    }
    out.add("rrls/status", idle);
    let relaying = crate::rrls::Status {
        enabled: true,
        role: Some(crate::rrls::Role::Rrls),
        forwarding: true,
        relay_requested: true,
        direct_age_ms: Some(1_500),
        queued_frames: 2,
        dropped_frames: 0,
        forwarded_frames: 40,
        relayed_frames: 12,
        relay_envelope_bytes: 960,
        settings_framing: None,
        recovery_budget: None,
        relay_decision: None,
        pacing_warning: None,
    };
    out.add(
        "rrls/status-relaying",
        serde_json::to_value(relaying).unwrap(),
    );
}
/// `GET /api/auth/session` (signed in and anonymous) and
/// `POST /api/auth/challenge`.
pub(super) async fn auth(app: &axum::Router, out: &mut Fixtures) {
    let mut session = get_ok(app, "/api/auth/session", Some("operator")).await;
    pin_fields(
        &mut session,
        &[
            "expires_at_ms",
            "created_at_ms",
            "server_time_ms",
            "station_id",
            "fingerprint",
        ],
    );
    out.add("auth/session-operator", session);
    let mut anonymous = get_ok(app, "/api/auth/session", None).await;
    pin_fields(
        &mut anonymous,
        &[
            "expires_at_ms",
            "created_at_ms",
            "server_time_ms",
            "station_id",
            "fingerprint",
        ],
    );
    out.add("auth/session-anonymous", anonymous);
    let (status, mut challenge) = call(
        app.clone(),
        "POST",
        "/api/auth/challenge",
        None,
        Some(json!({"username":"operator"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{challenge}");
    pin_fields(
        &mut challenge,
        &[
            "challenge_id",
            "server_nonce_b64",
            "expires_at_ms",
            "expires_in_ms",
            "salt_b64",
        ],
    );
    out.add("auth/challenge", challenge);
}
/// `GET /api/board_abort` in HITL with every board aborted: each active error
/// is marked dismissible, and the UI keys a dismissal by board and abort time
/// (`timestamp_ms`), so a dismissed Abort stays hidden until the board aborts
/// again.
pub(super) async fn board_abort_hitl(out: &mut Fixtures) {
    use crate::types::Board;
    let _mode = thread_mode(Mode::Hitl);
    let root = TestDirectory::new();
    let state = station(&root.0).await;
    let app = crate::web::router(state.clone(), String::new());
    let boards = [
        Board::RFBoard,
        Board::FlightComputer,
        Board::PowerBoard,
        Board::ActuatorBoard,
        Board::ValveBoard,
        Board::GatewayBoard,
        Board::DaqBoard,
    ];
    for (i, board) in boards.into_iter().enumerate() {
        state.board_abort.observe_abort(
            board,
            std::time::Instant::now(),
            T0 as u64 + 1_000 * i as u64,
        );
    }
    let value = get_ok(&app, "/api/board_abort", Some("viewer")).await;
    let errors = value["active_errors"].as_array().unwrap();
    assert_eq!(errors.len(), boards.len(), "{value}");
    assert!(errors.iter().all(|e| e["dismissible"] == true), "{value}");
    out.add("board-abort/status-hitl", value);
}
/// The FC's Kalman filter status: the `FcEstimator` frame after the filter
/// started at T+0.3 s, and `/api/fc_estimator` before any FC report.
pub(super) async fn fc_estimator(app: &axum::Router, out: &mut Fixtures) {
    use crate::fc_estimator::{Context, TAG, Tracker};
    let tracker = Tracker::default();
    let launch = std::time::Instant::now();
    let flight = Context {
        launched: true,
        expected: true,
    };
    tracker.tick(launch, flight);
    let mut words = [0u32; 24];
    words[0] = 1;
    words[2] = 11_301;
    words[4] = 1000;
    // Converged, running in the FC's Launch state, started by the station Launch.
    words[13] = (TAG << 24) | (3 << 20) | ((2 | (1 << 2) | (3 << 4)) << 12) | 62;
    words[15] = crate::fc_estimator::word15(11_051, (0xFB4 << 2) | 1); // tracking, -0.76 hPa
    tracker.observe_barometer(&[0.0, 100_320.0, 21.5], launch);
    tracker.observe(
        &words,
        launch + Duration::from_millis(550),
        Some(T0 as u64 + 1_250),
        flight,
    );
    let status = tracker.status(launch + Duration::from_millis(2_550));
    // The FC's card in the network health section (NetworkTopology health
    // rows) carries the Kalman line beside the client's own lines.
    let card = crate::types::NetworkBoardHealthEntry {
        sender_id: crate::types::Board::FlightComputer.sender_id().into(),
        healthy: true,
        health_lines: vec![crate::fc_estimator::health_line(&status)],
        ..Default::default()
    };
    out.add(
        "network-diagnostics/fc-health-card",
        serde_json::to_value(card).unwrap(),
    );
    out.add(
        "websocket/fc-estimator",
        serde_json::to_value(WsOutMsg::FcEstimator(status)).unwrap(),
    );
    let mut value = get_ok(app, "/api/fc_estimator", Some("viewer")).await;
    pin_fields(&mut value, &["report_age_ms", "running_for_ms"]);
    out.add("fc-estimator/get", value);
}
/// The "Igniter fired" information notice (docs/igniter-sense.md): the live
/// `Notification` frame (one popup that auto-dismisses) and its entry in
/// `GET /api/notifications`, produced by the actual pairing of a fire with
/// the current-sense rise.
pub(super) async fn igniter_fired_notification(
    state: &AppState,
    app: &axum::Router,
    out: &mut Fixtures,
) {
    let start = std::time::Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let rise = {
        let mut tracker = state.igniter_sense.lock().unwrap();
        let fire = &mut tracker.fire;
        for i in 0..5 {
            fire.sample(at(i * 200), Some(0.02));
        }
        fire.fire_evidence(at(1_000));
        fire.sample(at(1_200), Some(5.92));
        fire.sample(at(1_400), Some(5.92)).expect("fire confirmed")
    };
    state.add_notification(crate::igniter_fire_confirm::message(rise));
    let notice = state
        .notifications_snapshot()
        .into_iter()
        .rfind(|n| n.message.starts_with("Igniter fired"))
        .unwrap();
    let mut frame = serde_json::to_value(WsOutMsg::Notification(notice)).unwrap();
    pin_fields(&mut frame, &["id", "timestamp_ms"]);
    out.add("websocket/notification-igniter-fired", frame);
    let list = get_ok(app, "/api/notifications", Some("viewer")).await;
    let mut entry = list
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["message"].as_str().unwrap().starts_with("Igniter fired"))
        .unwrap()
        .clone();
    pin_fields(&mut entry, &["id", "timestamp_ms"]);
    out.add("notifications/igniter-fired", json!([entry]));
}
/// `POST /api/gse/self-test-confirmation`: the isolation checkbox's request as
/// the station decodes it (the UI checks that it sends exactly this), and the
/// station's reply.
pub(super) async fn self_test_confirmation(out: &mut Fixtures) {
    let _mode = thread_mode(Mode::Normal);
    let root = TestDirectory::new();
    let state = station(&root.0).await;
    let app = crate::web::router(state.clone(), String::new());
    let (method, path, body) = (
        "POST",
        "/api/gse/self-test-confirmation",
        json!({"confirmed": true}),
    );
    let (status, reply) = call(
        app.clone(),
        method,
        path,
        Some("isolation"),
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(
        state
            .gse
            .lock()
            .unwrap()
            .engine
            .config
            .dry_self_test_confirmed,
        "the station took the confirmation"
    );
    out.add(
        "requests/gse-self-test-confirmation",
        json!({"method": method, "path": path, "body": body, "reply": reply}),
    );
}
/// A portable replay file as the app saves it: the actual
/// `GET /api/recordings/{id}/replay/export` body for a recording of the IGT
/// `nominal_10k` mock flight (thinned to 0.5 Hz), plus the configuration the
/// app attaches from the same station (`layout`, `boards`, `view_config`,
/// `vehicle_geometry`, `valve_mappings`, `mode`). The UI opens this with no station connected
/// (offline replay).
/// Telemetry rows of the IGT `nominal_10k` mock flight, thinned to 0.5 Hz.
pub(super) fn nominal_10k_rows() -> Vec<(i64, &'static str, &'static str, Value)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-data/igt/nominal_10k/IGT");
    let read = |name: &str| -> Vec<Vec<f64>> {
        std::fs::read_to_string(dir.join(name))
            .unwrap()
            .lines()
            .skip(1)
            .map(|l| l.split(',').map(|v| v.parse().unwrap()).collect())
            .collect()
    };
    let (baro, gps) = (read("BARO0.CSV"), read("GPS0.CSV"));
    let at = |rows: &[Vec<f64>], t: f64| {
        rows.iter()
            .find(|r| r[0] >= t)
            .unwrap_or(rows.last().unwrap())
            .clone()
    };
    let mut rows: Vec<(i64, &str, &str, Value)> = Vec::new();
    // FlightState codes: Armed 6, Launch 7, Ascent 8, Coast 9, Descent 11, Landed 13.
    for (t, code) in [
        (0, 6),
        (10_000, 7),
        (10_200, 8),
        (17_300, 9),
        (36_600, 11),
        (204_000, 13),
    ] {
        rows.push((t, "FC", "FLIGHT_STATE", json!([code])));
    }
    for t in (0..=236_000i64).step_by(2_000) {
        let (b, g) = (at(&baro, t as f64), at(&gps, t as f64));
        rows.push((t, "FC", "GPS_DATA", json!([g[1], g[2], g[3]])));
        rows.push((t, "FC", "BAROMETER_DATA", json!([b[1], b[2], b[3]])));
        let burning = (10_000..17_300).contains(&t);
        rows.push((
            t,
            "VB",
            "VALVE_STATE",
            json!([burning as u8, 0, 0, (t == 10_000) as u8, 0, 0, 1]),
        ));
        rows.push((
            t,
            "VB",
            "OX_TANK_PRESSURE",
            json!([if t < 10_000 {
                745.0
            } else if burning {
                745.0 - (t - 10_000) as f64 * 0.08
            } else {
                30.0
            }]),
        ));
        rows.push((t, "PB", "BATTERY_VOLTAGE", json!([7.9 - t as f64 * 1e-6])));
    }
    rows.sort_by_key(|r| r.0);
    rows
}
pub(super) async fn insert_rows(db: &sqlx::SqlitePool, rows: Vec<(i64, &str, &str, Value)>) {
    for (t, sender, data_type, values) in rows {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json,payload_json) VALUES(?,NULL,?,?,?,'[]')")
            .bind(T0 + t).bind(sender).bind(data_type).bind(values.to_string()).execute(db).await.unwrap();
    }
}
/// A self-contained replay bundle (`GET /api/recordings/{id}/bundle`) of a
/// recording of the same flight, the recording's own
/// `GET /api/recordings/{id}/csv`, and the bundle manifest. The UI opens the
/// bundle with no station and checks that its CSV export equals that CSV.
pub(super) async fn replay_bundle(
    root: &Path,
    state: &Arc<AppState>,
    app: &axum::Router,
    out: &mut Fixtures,
) {
    let id = "groundstation_recording_2026-01-01_00-00-00_000.db";
    let (db, _) = crate::telemetry_db::open_telemetry_db(&root.join(id))
        .await
        .unwrap();
    insert_rows(&db, nominal_10k_rows()).await;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("Authorization", "Bearer viewer-token".parse().unwrap());
    // Loading a calibration file without a 50 kg input stamp stamps it with the
    // wall clock; pin it so the bundle's calibration entry is reproducible.
    state
        .loadcell_calibration
        .lock()
        .unwrap()
        .kg50_input_stamp_ms = T0 as u64;
    // Station records (checklists, recovery history) are process-wide state
    // other tests change; recording_bundle_records tests them.
    let options = crate::recording_bundle::Options {
        tiles: true,
        tiles_max_mb: Some(1),
        records: Some(false),
        ..Default::default()
    };
    let bundle = crate::recording_bundle::build(state.clone(), &headers, id, &options, T0)
        .await
        .unwrap();
    let again = crate::recording_bundle::build(state.clone(), &headers, id, &options, T0)
        .await
        .unwrap();
    assert_eq!(
        bundle_manifest(&bundle),
        bundle_manifest(&again),
        "a bundle's entries are reproducible"
    );
    assert_eq!(bundle, again, "a bundle is reproducible");
    let request = Request::builder()
        .uri(format!("/api/recordings/{id}/csv"))
        .header("Authorization", "Bearer viewer-token")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let csv = axum::body::to_bytes(response.into_body(), 1 << 24)
        .await
        .unwrap()
        .to_vec();
    let request = Request::builder()
        .uri(format!("/api/recordings/{id}/bundle"))
        .header("Authorization", "Bearer viewer-token")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the bundle route answers"
    );
    assert_eq!(
        response.headers()["content-type"],
        crate::recording_bundle::MEDIA_TYPE
    );
    db.close().await;
    let manifest = bundle_manifest(&bundle);
    let csv_sha: String = ring::digest::digest(&ring::digest::SHA256, &csv)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let listed = manifest["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "data/telemetry.csv")
        .unwrap();
    assert_eq!(
        listed["sha256"], csv_sha,
        "the bundle's CSV is the recording's own CSV export"
    );
    // The recording's trajectory with its flight-phase segmentation.
    let upper = nominal_10k_rows().len();
    let trajectory = get_ok(
        app,
        &format!("/api/recordings/{id}/replay/trajectory?upper_id={upper}"),
        Some("viewer"),
    )
    .await;
    out.add("replay-trajectory/flight", trajectory);
    out.add("replay-bundle/flight.manifest", manifest);
    binary_fixture("replay-bundle/flight.gsreplay", &bundle);
    binary_fixture("replay-bundle/flight.csv", &csv);
    bundle_exports(root, state, app, id, &bundle, out).await;
    review_windows(root, state, app, out).await;
    prediction_accuracy(root, app, out).await;
    loadcell_oscillation(app, out).await;
    replay_bundle_media(state, app, &headers, id, out).await;
    report_documents(state, app, id, &headers, out).await;
}
/// The whole-recording review's `prediction_accuracy`: a flight capture whose
/// segment the live predictor's history names (`flight-review/prediction-accuracy`,
/// the whole review), and the test-fire capture of `review_windows` (its motor
/// comparison; `flight-review/prediction-accuracy-test-fire`, the review's
/// identity and that block). The capture and history are removed afterwards,
/// so later fixtures do not see them.
pub(super) async fn prediction_accuracy(root: &Path, app: &axum::Router, out: &mut Fixtures) {
    use crate::flight_review::accuracy::tests::{SEG, sample_history};
    crate::flight_review::pin_now(Some(T0));
    let name = "2027-01-15_10-00-00_accuracy";
    let folder = crate::flight_review::tests::sample_flight_capture(root, name, "normal").await;
    let manifest_path = folder.join(crate::recording_store::MANIFEST_FILE);
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["source_segments"] = json!([SEG]);
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let history = crate::live_prediction::history_file(root);
    std::fs::create_dir_all(history.parent().unwrap()).unwrap();
    let lines: Vec<String> = sample_history(SEG).iter().map(Value::to_string).collect();
    std::fs::write(&history, lines.join("\n") + "\n").unwrap();
    let event = |name: &str| {
        crate::recording_store::RecordingId::event_id(
            crate::recording_store::EventKind::Launch,
            name,
        )
    };
    let review = get_ok(
        app,
        &format!("/api/flight_review/recording/{}", event(name)),
        Some("viewer"),
    )
    .await;
    assert_eq!(
        review["prediction_accuracy"]["status"], "compared",
        "{}",
        review["prediction_accuracy"]
    );
    out.add("flight-review/prediction-accuracy", review);
    let fire = get_ok(
        app,
        &format!(
            "/api/flight_review/recording/{}",
            event("2027-01-15_09-00-00_fire")
        ),
        Some("viewer"),
    )
    .await;
    assert_eq!(fire["prediction_accuracy"]["kind"], "motor");
    out.add(
        "flight-review/prediction-accuracy-test-fire",
        json!({"id": fire["id"], "source_kind": fire["source_kind"], "label": fire["label"], "mode": fire["mode"],
            "mode_label": fire["mode_label"], "prediction_accuracy": fire["prediction_accuracy"]}),
    );
    std::fs::remove_file(&history).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    crate::flight_review::pin_now(None);
}

/// Custom-window motor/flight reviews and exports (`raster=false`) as the
/// station answers them, for the bundled flight recording, a flight capture
/// and a test-fire capture (DAQ launch file attached, applied plan), with the
/// two captures' bundles (`replay-bundle/review/`). `review/requests.json`
/// lists each request as the UI makes it (`path`; the station's request adds
/// `raster=false`), the bundle that answers it offline, the status, and the
/// file holding the station's answer (or its error text). The UI answers the
/// same requests from the bundles with no station: the same bytes (summaries:
/// the same JSON).
pub(super) async fn review_windows(
    root: &Path,
    state: &Arc<AppState>,
    app: &axum::Router,
    out: &mut Fixtures,
) {
    use crate::burn_report::tests::T0 as T1;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("Authorization", "Bearer viewer-token".parse().unwrap());
    // created_ms / generated_ms of what the routes answer from here on.
    crate::flight_review::pin_now(Some(T0));
    let flight_capture = "2027-01-15_08-00-00_flight";
    crate::flight_review::tests::sample_flight_capture(root, flight_capture, "normal").await;
    let fire_capture = "2027-01-15_09-00-00_fire";
    let folder =
        crate::burn_report::tests::capture_folder(root, fire_capture, "test_fire", true).await;
    // The plan applied before the burn: the planner's motor is the prediction of a window without a burn.
    let manifest_path = folder.join(crate::recording_store::MANIFEST_FILE);
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["details"]["apogee_plan"] = json!({"plan_id": "fixture-plan", "impulse_ns": 9800.0, "impulse_sigma_ns": 450.0, "fill_mass_kg": 6.0});
    std::fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let event = |name: &str| {
        crate::recording_store::RecordingId::event_id(
            crate::recording_store::EventKind::Launch,
            name,
        )
    };
    let (flight_id, fire_id) = (event(flight_capture), event(fire_capture));
    for (id, file) in [
        (&flight_id, "review/flight_capture.gsreplay"),
        (&fire_id, "review/test_fire.gsreplay"),
    ] {
        // Station records are process-wide state other tests change.
        let options = crate::recording_bundle::Options {
            records: Some(false),
            ..Default::default()
        };
        let bundle = crate::recording_bundle::build(state.clone(), &headers, id, &options, T0)
            .await
            .unwrap();
        let again = crate::recording_bundle::build(state.clone(), &headers, id, &options, T0)
            .await
            .unwrap();
        assert_eq!(
            bundle_manifest(&bundle),
            bundle_manifest(&again),
            "{id}: a bundle's entries are reproducible"
        );
        assert!(bundle == again, "{id}: a bundle is reproducible");
        let inputs = zip_entry(&bundle, crate::flight_review::offline::INPUTS_PATH)
            .expect("the bundle carries the review inputs");
        let inputs: Value = serde_json::from_slice(&inputs).unwrap();
        // No stamp in these captures: the station's setup for the recording's mode.
        let purpose = if file.contains("test_fire") {
            "static_fire"
        } else {
            "flight"
        };
        assert_eq!(inputs["motor_setup"]["purpose"], purpose, "{id}");
        binary_fixture(&format!("replay-bundle/{file}"), &bundle);
        let without = crate::recording_bundle::Options {
            review: Some(false),
            records: Some(false),
            ..Default::default()
        };
        let lean = crate::recording_bundle::build(state.clone(), &headers, id, &without, T0)
            .await
            .unwrap();
        let listed = bundle_manifest(&lean)["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| crate::flight_review::offline::is_entry(e["path"].as_str().unwrap()))
            .count();
        assert_eq!(listed, 0, "{id}: review=false leaves the review inputs out");
    }
    let recording = "groundstation_recording_2026-01-01_00-00-00_000.db";
    // (bundle, recording, route kind, window, fixture name)
    let cases: Vec<(&str, &str, &str, (i64, i64), &str)> = vec![
        (
            "flight",
            recording,
            "flight_export",
            (T0 + 5_000, T0 + 60_000),
            "flight-launch",
        ),
        (
            "flight",
            recording,
            "flight_export",
            (T0 + 30_000, T0 + 240_000),
            "flight-descent",
        ),
        (
            "flight",
            recording,
            "summary",
            (T0 + 5_000, T0 + 60_000),
            "flight-launch",
        ),
        (
            "flight",
            recording,
            "motor_export",
            (T0 + 5_000, T0 + 60_000),
            "flight-motor",
        ),
        (
            "flight_capture",
            &flight_id,
            "flight_export",
            (T1 - 5_000, T1 + 60_000),
            "capture-ascent",
        ),
        (
            "flight_capture",
            &flight_id,
            "flight_export",
            (T1 + 20_000, T1 + 200_000),
            "capture-descent",
        ),
        (
            "flight_capture",
            &flight_id,
            "motor_export",
            (T1 - 5_000, T1 + 60_000),
            "capture-motor",
        ),
        (
            "test_fire",
            &fire_id,
            "motor_export",
            (T1 - 10_000, T1 + 20_000),
            "fire-burn",
        ),
        (
            "test_fire",
            &fire_id,
            "motor_export",
            (T1 + 1_000, T1 + 20_000),
            "fire-late",
        ),
        (
            "test_fire",
            &fire_id,
            "motor_export",
            (T1 - 10_000, T1 - 1_000),
            "fire-before",
        ),
        (
            "test_fire",
            &fire_id,
            "summary",
            (T1 - 10_000, T1 + 20_000),
            "fire-burn",
        ),
        (
            "test_fire",
            &fire_id,
            "flight_export",
            (T1 - 10_000, T1 + 20_000),
            "fire-flight",
        ),
    ];
    let mut requests = Vec::new();
    for (bundle, id, kind, (from, to), name) in cases {
        let base = format!("/api/flight_review/recording/{id}");
        let (path, station) = if kind == "summary" {
            let path = format!("{base}?from_ms={from}&to_ms={to}");
            (path.clone(), path)
        } else {
            let path = format!("{base}/{kind}?from_ms={from}&to_ms={to}");
            (path.clone(), format!("{path}&raster=false"))
        };
        let (status, body) = get_bytes(app, &station).await;
        let mut entry = json!({"bundle": bundle, "path": path, "station_path": station, "status": status.as_u16()});
        if status != StatusCode::OK {
            let body: Value = serde_json::from_slice(&body).unwrap();
            entry["body"] = body["error"].clone();
        } else if kind == "summary" {
            out.add(
                &format!("replay-bundle/review/{name}-summary"),
                serde_json::from_slice(&body).unwrap(),
            );
            entry["file"] = format!("review/{name}-summary.json").into();
        } else {
            let file = format!("review/{name}-{}.zip", kind.trim_end_matches("_export"));
            binary_fixture(&format!("replay-bundle/{file}"), &body);
            entry["file"] = file.into();
        }
        requests.push(entry);
    }
    crate::flight_review::pin_now(None);
    out.add("replay-bundle/review/requests", Value::Array(requests));
    // Saved flights with the best data to replay each from: the flight capture
    // (the station's recording) and the test-fire capture with its DAQ SD
    // launch file merged in.
    let flights = get_ok(app, "/api/recordings/flights", Some("viewer")).await;
    assert!(
        flights["flights"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["data_source"]["kind"] == "board_sd_merged"),
        "{flights}"
    );
    out.add("replay-flights/list", flights);
}
/// The same bundle with recorded camera segments and voice chat
/// (`?video=1&voice=1`, `recording_bundle_media`), from synthetic files: its
/// `media/index.json` and the whole bundle, which the UI opens to play the
/// clips against the replay clock.
pub(super) async fn replay_bundle_media(
    state: &Arc<AppState>,
    app: &axum::Router,
    headers: &axum::http::HeaderMap,
    id: &str,
    out: &mut Fixtures,
) {
    // A viewer cannot take camera archives or voice chat out in a bundle.
    for query in ["video=1", "voice=1"] {
        let request = Request::builder()
            .uri(format!("/api/recordings/{id}/bundle?{query}"))
            .header("Authorization", "Bearer viewer-token")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "{query}"
        );
    }
    let media = crate::recording_bundle_media::tests::fixture(T0);
    let options = crate::recording_bundle::Options {
        video: true,
        voice: true,
        records: Some(false),
        media_dirs: Some(media.dirs.clone()),
        ..Default::default()
    };
    let bundle =
        crate::recording_bundle::build(state.clone(), headers, id, &options, T0 + 86_400_000)
            .await
            .unwrap();
    let files: std::collections::BTreeMap<String, Vec<u8>> =
        crate::flight_review::zip::read(&bundle)
            .into_iter()
            .collect();
    let index: Value = serde_json::from_slice(&files["media/index.json"]).unwrap();
    assert!(index["clips"].as_array().is_some_and(
        |c| c.iter().any(|c| c["kind"] == "video") && c.iter().any(|c| c["kind"] == "voice")
    ));
    for clip in index["clips"].as_array().unwrap() {
        assert_eq!(
            files[clip["path"].as_str().unwrap()].len() as u64,
            clip["bytes"].as_u64().unwrap()
        );
    }
    assert_eq!(
        bundle_manifest(&bundle)["media"],
        json!({"video": index["video"], "voice": index["voice"]})
    );
    out.add("replay-bundle/media.index", index);
    binary_fixture("replay-bundle/media.gsreplay", &bundle);
}
