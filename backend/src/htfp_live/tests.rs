use super::*;
use crate::recording_export::tests::{TestDirectory, export_state};
use axum::body::Body;
use axum::http::Request;
use tokio::sync::mpsc;
use tower::ServiceExt;

/// The ingest state is process-wide: tests that use it run one at a time.
pub(crate) static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) fn sample(utc_ms: i64) -> SampleIn {
    SampleIn {
        utc_ms,
        kg1000: Some(12.5),
        kg50: Some(-3.0),
        load_kg: Some(15.5),
        tank_psi: Some(610.0),
        chamber_psi: None,
        ..SampleIn::default()
    }
}

/// A reading as `validate` accepts it (display bins).
fn reading(utc_ms: i64, cells: [f32; 3], tank_psi: Option<f32>) -> Reading {
    Reading {
        utc_ms,
        cells,
        tank_psi,
        chamber_psi: None,
        volts: [None; 3],
        source: [None; 4],
    }
}

pub(crate) fn batch(stream_id: &str, samples: Vec<SampleIn>) -> Batch {
    Batch {
        schema: SCHEMA.into(),
        source: SOURCE.into(),
        stream_id: stream_id.into(),
        seq: Some(1),
        pressure_role: None,
        tank_pressure_disabled: Some(false),
        kg50_absent: false,
        kg1000_absent: false,
        pressure_absent: false,
        calibration_revision: None,
        simulated: false,
        samples,
    }
}

/// A station whose DB queue holds `queue` writes, with an `htfp` account
/// (upload_board_data only) and a `viewer` (view_data only).
pub(crate) async fn station(
    root: &TestDirectory,
    queue: usize,
) -> (Arc<AppState>, mpsc::Receiver<DbQueueItem>) {
    let mut state = export_state(&root.0, false).await;
    let (tx, rx) = mpsc::channel(queue);
    Arc::get_mut(&mut state).unwrap().db_queue_tx = tx;
    std::fs::write(
        root.0.join("auth.json"),
        serde_json::json!({"version":1,"anonymous":{"view_data":true},"users":[
            {"username":"htfp","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"upload_board_data":true}},
            {"username":"viewer","roles":[],"password":{"salt_b64":"","hash_b64":""},
             "permissions":{"view_data":true}}
        ]})
        .to_string(),
    )
    .unwrap();
    for (token, name, view) in [("htfp-token", "htfp", 0), ("viewer-token", "viewer", 1)] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms) VALUES(?,?,'session',?,0,0,9999999999999)")
            .bind(crate::auth::session_row_key(&token)).bind(name).bind(view).execute(&state.auth_db).await.unwrap();
    }
    (state, rx)
}

pub(crate) async fn post(
    state: &Arc<AppState>,
    token: Option<&str>,
    body: String,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(ROUTE)
        .header("Content-Type", "application/json");
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let app = routes().with_state(state.clone());
    let response = app
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

/// Rows published to the live display (the reconnect cache holds every one;
/// the small test broadcast may lag).
fn cached(state: &AppState) -> Vec<TelemetryRow> {
    state
        .recent_telemetry_cache
        .lock()
        .unwrap()
        .iter()
        .cloned()
        .collect()
}

fn drain(rx: &mut mpsc::Receiver<DbQueueItem>) -> Vec<(i64, String, String, String)> {
    let mut out = Vec::new();
    while let Ok(DbQueueItem::Write(DbWrite::Telemetry {
        timestamp_ms,
        data_type,
        sender_id,
        values_json,
        ..
    })) = rx.try_recv()
    {
        // The value-source rows are checked in raw_tests.rs.
        if data_type == station_cal::SOURCE_DATA_TYPE {
            continue;
        }
        out.push((
            timestamp_ms,
            data_type,
            sender_id,
            values_json.unwrap_or_default(),
        ));
    }
    out
}

#[test]
fn validation_nulls_out_of_range_fields_and_keeps_the_sample() {
    let mut b = batch("s", (0..5).map(|i| sample(1_000 + i)).collect());
    b.samples[1].utc_ms = 1_000; // repeated inside the batch
    b.samples[2].kg1000 = Some(9_999.0); // out of range: only kg1000 (and load) nulled
    b.samples[3].tank_psi = None; // pressure missing while enabled
    let accepted = validate(&b, Some(999));
    assert_eq!(
        accepted.counts,
        Counts {
            accepted: 4,
            duplicates: 1,
            out_of_range: 1,
            kg1000_out_of_range: 1,
            tank_psi_missing: 1,
            ..Counts::default()
        }
    );
    // The sample with the bad kg1000 keeps its kg50 and pressure.
    let kept = accepted.samples[1];
    assert!(kept.cells[0].is_nan() && kept.cells[2].is_nan(), "{kept:?}");
    assert_eq!(kept.cells[1], -3.0);
    assert_eq!(kept.tank_psi, Some(610.0));
    assert_eq!(accepted.samples[2].tank_psi, None);
    // Everything at or before the stream's last accepted time is a duplicate.
    assert_eq!(validate(&b, Some(1_004)).counts.duplicates, 5);
    // Pressure disabled at the source: absence is no fault.
    let mut b = batch("s", vec![sample(1), sample(2)]);
    b.tank_pressure_disabled = Some(true);
    for s in &mut b.samples {
        s.tank_psi = None;
    }
    let accepted = validate(&b, None);
    assert_eq!(accepted.counts.accepted, 2);
    assert_eq!(accepted.counts.tank_psi_missing, 0);
    assert!(accepted.samples.iter().all(|s| s.tank_psi.is_none()));
}

#[test]
fn an_absent_50_kg_cell_is_no_fault_but_a_missing_value_is() {
    let mut b = batch("s", vec![sample(1), sample(2)]);
    b.samples[0].kg50 = None;
    let accepted = validate(&b, None);
    // Missing KG50 without kg50_absent is counted; the sample is kept with
    // kg50 and load_kg null (its unloading term is undefined).
    assert_eq!(
        (accepted.counts.accepted, accepted.counts.kg50_missing),
        (2, 1)
    );
    assert!(accepted.samples[0].cells[1].is_nan() && accepted.samples[0].cells[2].is_nan());
    assert_eq!(accepted.samples[0].cells[0], 12.5);
    b.kg50_absent = true;
    let accepted = validate(&b, None);
    assert_eq!(
        (accepted.counts.accepted, accepted.counts.kg50_missing),
        (2, 0)
    );
    assert!(accepted.samples.iter().all(|s| s.cells[1].is_nan()));
    let mut stream = Stream::default();
    let rows = stream.display_rows(&[
        reading(0, [1.0, f32::NAN, 1.0], None),
        reading(25, [1.0, f32::NAN, 1.0], None),
    ]);
    assert_eq!(rows[0].values[1], None);
    assert_eq!(rows[0].values[0], Some(1.0));
}

#[test]
fn structural_checks_and_skew_limits() {
    assert!(check_batch(&batch("htfp-1", vec![sample(1)])).is_ok());
    let mut b = batch("htfp-1", vec![]);
    b.schema = "v0".into();
    assert_eq!(check_batch(&b).unwrap_err().1, "schema");
    let mut b = batch("htfp-1", vec![]);
    b.source = "DAQ".into();
    assert_eq!(check_batch(&b).unwrap_err().1, "source");
    assert_eq!(
        check_batch(&batch("bad id", vec![])).unwrap_err().1,
        "stream_id"
    );
    let big = batch(
        "s",
        (0..=MAX_SAMPLES_PER_BATCH as i64).map(sample).collect(),
    );
    let err = check_batch(&big).unwrap_err();
    assert_eq!(
        (err.0, err.1),
        (StatusCode::PAYLOAD_TOO_LARGE, "batch_too_large")
    );

    assert_eq!(skew_verdict(0), Ok(false));
    assert_eq!(skew_verdict(LATE_OK_MS), Ok(false));
    assert_eq!(skew_verdict(-FUTURE_OK_MS), Ok(false));
    assert_eq!(skew_verdict(LATE_OK_MS + 1), Ok(true));
    assert_eq!(skew_verdict(-FUTURE_OK_MS - 1), Ok(true));
    assert!(skew_verdict(LATE_REJECT_MS + 1).is_err());
    assert!(skew_verdict(-FUTURE_REJECT_MS - 1).is_err());
}

#[test]
fn display_rows_are_twenty_ms_means() {
    let mut stream = Stream::default();
    let samples: Vec<_> = (0..100)
        .map(|i| {
            reading(
                i as i64,
                [i as f32, 0.0, 1.0],
                (i % 2 == 0).then_some(600.0),
            )
        })
        .collect();
    let rows = stream.display_rows(&samples);
    // Bins 0-3, and the last bin (80-99) with its batch: never held for the
    // next one.
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4].timestamp_ms, 99);
    assert_eq!(rows[0].values[0], Some(9.5));
    assert_eq!(rows[0].values[3], Some(600.0));
    assert_eq!(rows[0].timestamp_ms, 19);
    assert!(
        rows.iter()
            .all(|r| r.sender_id == SOURCE && r.data_type == DATA_TYPE)
    );
    let rows = stream.display_rows(&[reading(100, [1.0, 1.0, 1.0], None)]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].timestamp_ms, 100);
}

#[test]
fn rate_limit_counts_batches_and_samples_per_second() {
    let mut stream = Stream::default();
    for _ in 0..MAX_BATCHES_PER_S {
        assert!(stream.admit_rate(10_000, 1));
    }
    assert!(!stream.admit_rate(10_500, 1));
    assert!(stream.admit_rate(11_000, MAX_SAMPLES_PER_S as usize));
    assert!(!stream.admit_rate(11_001, 1));
}

#[tokio::test]
async fn ingest_needs_the_upload_permission() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 64).await;
    let now = now_ms();
    let body = serde_json::to_string(&batch("perm", vec![sample(now)])).unwrap();
    // Anonymous view access and a viewer session are not upload access.
    assert_eq!(
        post(&state, None, body.clone()).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(&state, Some("viewer-token"), body.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post(&state, Some("htfp-token"), body).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn samples_are_recorded_at_full_rate_and_resends_are_dropped() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 1_024).await;
    let start = now_ms() - 200;
    let body = serde_json::to_string(&batch("rec", (0..200).map(|i| sample(start + i)).collect()))
        .unwrap();
    let (status, _, reply) = post(&state, Some("htfp-token"), body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["accepted"], 200);
    assert_eq!(reply["last_accepted_utc_ms"], start + 199);
    assert_eq!(reply["launch_clock"]["kind"], "idle");
    let (written, selected): (Vec<_>, Vec<_>) = drain(&mut rx)
        .into_iter()
        .partition(|(_, kind, sender, _)| kind == DATA_TYPE && sender == SOURCE);
    assert_eq!(written.len(), 200);
    // With no Valve Board PT the HTFP PT is the selected tank source: its
    // 20 ms means are recorded as the selected trace too (sender GS).
    assert!(selected.iter().all(|(_, kind, sender, values)| kind
        == tank_source::SELECTED_DATA_TYPE
        && sender == "GS"
        && values == "[610.0,2.0]"));
    assert_eq!(written[0].0, start);
    assert_eq!(written[0].3, "[12.5,-3.0,15.5,610.0,null]");
    // The display gets 20 ms means only.
    let shown = cached(&state)
        .iter()
        .filter(|r| r.sender_id == SOURCE)
        .count();
    assert!((9..=11).contains(&shown), "{shown} display rows");
    // Resending the same batch (after a 503) records nothing twice.
    let (status, _, reply) = post(&state, Some("htfp-token"), body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        (reply["accepted"].as_u64(), reply["duplicates"].as_u64()),
        (Some(0), Some(200))
    );
    assert!(drain(&mut rx).is_empty());
}

#[tokio::test]
async fn a_busy_recorder_is_a_503_with_retry_after() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    // A recorder queue with room for 10 writes: 40 samples do not fit.
    queue::reset_for_test(10);
    let (state, mut rx) = station(&root, 64).await;
    let now = now_ms();
    let body = serde_json::to_string(&batch(
        "busy",
        (0..40).map(|i| sample(now - 100 + i)).collect(),
    ))
    .unwrap();
    let (status, headers, reply) = post(&state, Some("htfp-token"), body).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply["code"], "busy");
    assert_eq!(reply["retry_after_ms"], RETRY_AFTER_MS);
    assert_eq!(headers[header::RETRY_AFTER], "1");
    assert!(drain(&mut rx).is_empty());
}

#[tokio::test]
async fn skewed_clocks_are_refused_or_flagged() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 1_024).await;
    let now = now_ms();
    let ahead = serde_json::to_string(&batch("skew", vec![sample(now + 10_000)])).unwrap();
    let (status, _, reply) = post(&state, Some("htfp-token"), ahead).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["code"], "clock_skew");
    assert!(reply["server_utc_ms"].as_i64().is_some());
    let late = serde_json::to_string(&batch("skew", vec![sample(now - 10_000)])).unwrap();
    let (status, _, reply) = post(&state, Some("htfp-token"), late).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["flags"], serde_json::json!(["clock_skew"]));
}

#[tokio::test]
async fn malformed_batches_are_400_and_oversized_bodies_413() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 64).await;
    let (status, _, reply) = post(&state, Some("htfp-token"), "{\"schema\":1}".into()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply["code"], "invalid_json");
    let mut extra = serde_json::to_value(batch("x", vec![sample(now_ms())])).unwrap();
    extra["samples"][0]["thrust_n"] = 1.into();
    let (status, _, _) = post(&state, Some("htfp-token"), extra.to_string()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = post(&state, Some("htfp-token"), " ".repeat(MAX_BODY_BYTES + 1)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn htfp_values_never_reach_station_safety_state() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 1_024).await;
    let now = now_ms();
    let mut b = batch("safety", (0..100).map(|i| sample(now - 100 + i)).collect());
    for s in &mut b.samples {
        s.tank_psi = Some(1_400.0); // over any relief threshold
        s.kg50 = Some(9.0);
    }
    let (status, _, _) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(*state.latest_ox_tank_pressure.lock().unwrap(), None);
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), None);
    for row in cached(&state) {
        assert!(
            (row.sender_id == SOURCE && row.data_type == DATA_TYPE)
                || (row.sender_id == "GS" && row.data_type == tank_source::SELECTED_DATA_TYPE),
            "unexpected live row {} {}",
            row.sender_id,
            row.data_type
        );
    }
}

#[tokio::test]
async fn status_reports_the_stream_and_tank_source() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 1_024).await;
    let mut b = batch("status", vec![sample(now_ms())]);
    b.tank_pressure_disabled = Some(true);
    b.samples[0].tank_psi = None;
    let (code, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    let status = status(&state, now_ms());
    assert!(status.connected);
    assert!(status.tank_pressure_disabled);
    assert_eq!(
        status.pressure_role,
        PressureRole::Off,
        "the older flag alone"
    );
    assert_eq!(status.stream_id.as_deref(), Some("status"));
    assert_eq!(status.totals.accepted, 1);
    assert_eq!(
        status.tank_pressure_source.selected.htfp,
        crate::tank_source::Health::DisabledAtSource
    );
    assert_eq!(
        status.chamber_pressure_source.selected.htfp,
        crate::chamber_source::Health::DisabledAtSource
    );
}

/// A batch in the chamber role: `chamber_psi` samples.
fn chamber_batch(stream_id: &str, samples: Vec<SampleIn>) -> Batch {
    let mut b = batch(stream_id, samples);
    b.pressure_role = Some(PressureRole::Chamber);
    b.tank_pressure_disabled = None;
    for s in &mut b.samples {
        s.tank_psi = None;
        s.chamber_psi = Some(350.0);
    }
    b
}

#[test]
fn the_pressure_role_decides_which_pressure_field_a_sample_may_carry() {
    let roles = |b: &Batch| (b.role(), check_batch(b).map_err(|e| e.1));
    // Existing senders: no role, the older flag or none.
    let b = batch("r", vec![sample(1)]);
    assert_eq!(roles(&b), (Ok(PressureRole::OxTank), Ok(())));
    let mut b = batch("r", vec![sample(1)]);
    b.tank_pressure_disabled = None;
    assert_eq!(b.role(), Ok(PressureRole::OxTank));
    // Chamber role: chamber_psi only.
    let b = chamber_batch("r", vec![sample(1), sample(2)]);
    assert_eq!(roles(&b), (Ok(PressureRole::Chamber), Ok(())));
    let accepted = validate(&b, None);
    assert_eq!(accepted.counts.accepted, 2);
    assert_eq!(
        (
            accepted.counts.tank_psi_missing,
            accepted.counts.chamber_psi_missing
        ),
        (0, 0)
    );
    assert!(
        accepted
            .samples
            .iter()
            .all(|r| r.chamber_psi == Some(350.0) && r.tank_psi.is_none())
    );
    assert_eq!(
        accepted.samples[0].values(),
        [Some(12.5), Some(-3.0), Some(15.5), None, Some(350.0)]
    );
    // A missing chamber value is counted; one out of range is nulled (and so
    // also counts as missing) while the rest of its sample is kept.
    let mut b = chamber_batch("r", vec![sample(1), sample(2), sample(3)]);
    b.samples[0].chamber_psi = None;
    b.samples[1].chamber_psi = Some(9_999.0);
    let accepted = validate(&b, None);
    assert_eq!(
        (
            accepted.counts.accepted,
            accepted.counts.chamber_psi_missing,
            accepted.counts.out_of_range,
            accepted.counts.psi_out_of_range
        ),
        (3, 2, 1, 1)
    );
    assert_eq!(accepted.samples[1].chamber_psi, None);
    assert_eq!(accepted.samples[1].cells[0], 12.5);
    // A pressure field that does not match the role is a 400.
    let mut b = chamber_batch("r", vec![sample(1)]);
    b.samples[0].tank_psi = Some(600.0);
    let err = check_batch(&b).unwrap_err();
    assert_eq!((err.0, err.1), (StatusCode::BAD_REQUEST, "pressure_role"));
    assert!(
        err.2.contains("tank_psi") && err.2.contains("chamber"),
        "{}",
        err.2
    );
    let mut b = batch("r", vec![sample(1)]);
    b.samples[0].chamber_psi = Some(300.0);
    assert_eq!(check_batch(&b).unwrap_err().1, "pressure_role");
    let mut b = batch("r", vec![sample(1)]);
    b.pressure_role = Some(PressureRole::Off);
    b.tank_pressure_disabled = None;
    assert!(check_batch(&b).unwrap_err().2.contains("tank_psi"));
    b.samples[0].tank_psi = None;
    assert_eq!(roles(&b), (Ok(PressureRole::Off), Ok(())));
    // The older flag must agree with the role when both are sent.
    let mut b = chamber_batch("r", vec![sample(1)]);
    b.tank_pressure_disabled = Some(false);
    let err = check_batch(&b).unwrap_err();
    assert_eq!((err.0, err.1), (StatusCode::BAD_REQUEST, "pressure_role"));
    assert!(err.2.contains("contradicts"), "{}", err.2);
    b.tank_pressure_disabled = Some(true);
    assert!(check_batch(&b).is_ok());
    // JSON: unknown roles are refused, null pressure values are absent.
    let json = r#"{"schema":"gs26.htfp-live.v1","source":"HTFP","stream_id":"r","pressure_role":"tank","samples":[]}"#;
    assert!(serde_json::from_str::<Batch>(json).is_err());
    let json = r#"{"schema":"gs26.htfp-live.v1","source":"HTFP","stream_id":"r","pressure_role":"off","samples":[{"utc_ms":1,"kg1000":1,"kg50":1,"load_kg":1,"tank_psi":null,"chamber_psi":null}]}"#;
    let b: Batch = serde_json::from_str(json).unwrap();
    assert!(check_batch(&b).is_ok());
}

#[tokio::test]
async fn chamber_role_batches_are_recorded_and_reported_with_the_chamber_source() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 1_024).await;
    let now = now_ms();
    let b = chamber_batch("chamber", (0..50).map(|i| sample(now - 60 + i)).collect());
    let (code, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    // No DAQ chamber PT here: the HTFP's is the chamber source; the HTFP is
    // no tank PT candidate (never a fault).
    assert_eq!(reply["chamber_pressure_source"]["source"], "htfp");
    assert_eq!(reply["chamber_pressure_source"]["daq"], "absent");
    assert_eq!(reply["chamber_pressure_source"]["htfp_present"], true);
    assert_eq!(reply["tank_pressure_source"]["htfp"], "disabled_at_source");
    assert_eq!(reply["flags"], serde_json::json!([]));
    let written = drain(&mut rx);
    let (own, fed): (Vec<_>, Vec<_>) = written
        .iter()
        .partition(|(_, kind, sender, _)| kind == DATA_TYPE && sender == SOURCE);
    assert_eq!(own.len(), 50, "no selected tank trace from a chamber PT");
    assert!(
        own.iter()
            .all(|(_, _, _, values)| values == "[12.5,-3.0,15.5,null,350.0]")
    );
    // Nothing goes into the DAQ chamber channel: the UI's layout stand-in
    // shows the HTFP chamber PT on the DAQ card, labelled HTFP.
    assert!(fed.is_empty(), "{fed:?}");
    let shown: Vec<_> = cached(&state)
        .into_iter()
        .filter(|r| r.sender_id == SOURCE)
        .collect();
    assert!(!shown.is_empty());
    assert!(cached(&state).iter().all(|r| r.sender_id == SOURCE));
    assert!(
        shown
            .iter()
            .all(|r| r.values[3].is_none() && r.values[4] == Some(350.0))
    );
    let status = status(&state, now_ms());
    assert_eq!(status.pressure_role, PressureRole::Chamber);
    assert!(status.tank_pressure_disabled);
    assert_eq!(
        status.chamber_pressure_source.selected.source,
        crate::chamber_source::HTFP
    );
    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json["pressure_role"], "chamber");
    assert_eq!(json["chamber_pressure_source"]["htfp"], "healthy");
}

/// The HTFP chamber value is display and record only: an absurd chamber
/// pressure in a fire window leaves every station chamber signal, the DAQ's
/// dead chamber PT check, Abort and the sequences untouched, and nothing
/// automatic refers to it.
#[tokio::test]
async fn htfp_chamber_pressure_never_reaches_any_automatic_action() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 1_024).await;
    // In the burn: T+1 s on the station's launch clock.
    *state.launch_clock.lock().unwrap() = crate::telemetry_db::LaunchClockMsg {
        kind: crate::telemetry_db::LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(clock_ms() - 1_000),
        duration_ms: None,
    };
    let notes_before: std::collections::HashSet<u64> = state
        .notifications_snapshot()
        .iter()
        .map(|n| n.id)
        .collect();
    let no_signal_before = chamber_source::daq_no_signal();
    let now = now_ms();
    let mut b = chamber_batch(
        "cc-safety",
        (0..200).map(|i| sample(now - 210 + i)).collect(),
    );
    for (i, s) in b.samples.iter_mut().enumerate() {
        // Over any chamber limit, then a dead 0 psig: neither may act.
        s.chamber_psi = Some(if i < 100 { 2_499.0 } else { 0.0 });
    }
    let (code, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    assert!(reply["t0_utc_ms"].is_i64(), "{reply}");
    // Shown and recorded as the fire's chamber source, nothing more.
    assert_eq!(reply["chamber_pressure_source"]["source"], "htfp");
    assert!(reply["chamber_pressure_source"]["fire_t0_utc_ms"].is_i64());
    // Only the HTFP's own rows were recorded and shown, plus (TEMPORARY,
    // htfp_chamber_feed) their fed copies in COMBUSTION_CHAMBER_PRESSURE: no
    // other COMBUSTION_CHAMBER_* row, no DAQ input-health or alert row.
    assert!(
        drain(&mut rx).iter().all(
            |(_, kind, sender, _)| (kind == DATA_TYPE && sender == SOURCE)
                || (kind == crate::htfp_chamber_feed::DATA_TYPE && sender == "DAQ")
        )
    );
    for row in cached(&state) {
        assert!(
            (row.sender_id == SOURCE && row.data_type == DATA_TYPE)
                || crate::htfp_chamber_feed::is_injected(&row),
            "unexpected live row {} {}",
            row.sender_id,
            row.data_type
        );
    }
    // The DAQ's no-signal note (the dead chamber PT check's input to the
    // selector) is only ever written by the DAQ's input-health ingress.
    assert_eq!(chamber_source::daq_no_signal(), no_signal_before);
    // No abort, alert or warning: the only operator messages are the fire's
    // source choices. The station's own safety state is untouched.
    let notes: Vec<_> = state
        .notifications_snapshot()
        .into_iter()
        .filter(|n| !notes_before.contains(&n.id))
        .collect();
    assert!(!notes.is_empty());
    for note in &notes {
        assert!(
            note.message.starts_with("Fire chamber pressure source")
                || note.message.starts_with("Fire tank pressure source")
                || note
                    .message
                    .starts_with("Chamber pressure: showing the HTFP"),
            "{}",
            note.message
        );
    }
    assert_eq!(*state.latest_ox_tank_pressure.lock().unwrap(), None);
    assert_eq!(*state.latest_fill_mass_kg.lock().unwrap(), None);
    // Nothing automatic refers to the HTFP chamber value or its source:
    // the safety, abort, fill, sequencing and telemetry code may only hand
    // the DAQ's own no-signal fault to the chamber selector.
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut checked = 0;
    let mut stack: Vec<std::path::PathBuf> = std::fs::read_dir(&src)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            [
                "gse",
                "safety_task",
                "sequences",
                "sequence_",
                "automatic_",
                "abort",
                "deferred_abort",
                "board_abort",
                "manual_abort",
                "telemetry_task",
                "daq_input_health",
                "network_health",
                "fill_",
                "launch_mode_gate",
                "operator_",
                "rocket_commands",
                "control_ingress",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        })
        .collect();
    while let Some(path) = stack.pop() {
        if path.is_dir() {
            stack.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            continue;
        }
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        checked += 1;
        let text = std::fs::read_to_string(&path).unwrap();
        for (n, line) in text.lines().enumerate() {
            let mentions = [
                "chamber_source::",
                "::chamber_source",
                "ChamberSource",
                "HTFP_LIVE",
                "chamber_psi",
                "htfp_chamber_feed",
            ]
            .iter()
            .any(|name| line.contains(name));
            assert!(
                !mentions || line.contains("htfp_live::chamber_source::note_daq_no_signal()"),
                "{}:{}: automatic code refers to the HTFP: {line}",
                path.display(),
                n + 1
            );
        }
    }
    assert!(checked > 100, "{checked} files checked");
}

#[test]
fn documented_example_request_is_a_valid_batch() {
    let text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/contract-fixtures/integration/htfp-live-request.json"),
    )
    .unwrap();
    let batch: Batch = serde_json::from_str(&text).unwrap();
    check_batch(&batch).unwrap();
    let accepted = validate(&batch, None);
    assert_eq!(accepted.counts.accepted, batch.samples.len());
}

/// Database writes with their payload.
fn drain_with_payload(rx: &mut mpsc::Receiver<DbQueueItem>) -> Vec<(i64, String, String, String)> {
    let mut out = Vec::new();
    while let Ok(DbQueueItem::Write(DbWrite::Telemetry {
        timestamp_ms,
        data_type,
        sender_id,
        payload_json,
        ..
    })) = rx.try_recv()
    {
        // The value-source rows are checked in raw_tests.rs.
        if data_type == station_cal::SOURCE_DATA_TYPE {
            continue;
        }
        out.push((timestamp_ms, data_type, sender_id, payload_json));
    }
    out
}

fn fed_rows(state: &AppState) -> Vec<TelemetryRow> {
    cached(state)
        .into_iter()
        .filter(|r| r.data_type == "COMBUSTION_CHAMBER_PRESSURE")
        .collect()
}

/// The HTFP chamber PT is never written into the DAQ chamber channel (the
/// layout's `stand_ins` show it on the DAQ card instead); the status still
/// says the HTFP stands in for the DAQ chamber PT.
#[tokio::test]
async fn the_htfp_chamber_pt_is_never_written_into_the_daq_chamber_channel() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 4_096).await;
    let now = now_ms();
    let mut b = chamber_batch("feed", (0..100).map(|i| sample(now - 110 + i)).collect());
    for (i, s) in b.samples.iter_mut().enumerate() {
        s.chamber_psi = Some(300.0 + i as f64);
    }
    let (code, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    assert_eq!(reply["chamber_pressure_source"]["source"], "htfp");
    assert!(fed_rows(&state).is_empty());
    assert!(
        drain_with_payload(&mut rx)
            .iter()
            .all(|(_, kind, _, _)| kind != "COMBUSTION_CHAMBER_PRESSURE")
    );
    assert!(status(&state, now_ms()).chamber_stand_in);

    // A healthy DAQ chamber PT: nothing fed.
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 4_096).await;
    {
        let mut ingest = ingest();
        ingest.chamber.observe_daq_installed(true);
        let clock = clock_ms();
        for t in (clock - 1_000..=clock).step_by(20) {
            ingest.chamber.observe_daq_pressure(t, Some(15.0));
            ingest.chamber.observe_daq_range_status(t, Some(0.0));
        }
        crate::htfp_chamber_feed::observe_daq_row(clock);
    }
    let now = now_ms();
    let b = chamber_batch(
        "feed-daq",
        (0..100).map(|i| sample(now - 110 + i)).collect(),
    );
    let (code, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    assert_eq!(reply["chamber_pressure_source"]["source"], "daq");
    assert!(fed_rows(&state).is_empty());
    assert!(!status(&state, now_ms()).chamber_stand_in);
    assert!(
        drain_with_payload(&mut rx)
            .iter()
            .all(|(_, kind, _, _)| kind == DATA_TYPE)
    );

    // The tank role and off: nothing fed.
    for role in [PressureRole::OxTank, PressureRole::Off] {
        reset_for_test();
        let root = TestDirectory::new();
        let (state, mut rx) = station(&root, 4_096).await;
        let now = now_ms();
        let mut b = batch(
            "feed-role",
            (0..100).map(|i| sample(now - 110 + i)).collect(),
        );
        b.pressure_role = Some(role);
        b.tank_pressure_disabled = None;
        if role == PressureRole::Off {
            for s in &mut b.samples {
                s.tank_psi = None;
            }
        }
        let (code, _, reply) = post(
            &state,
            Some("htfp-token"),
            serde_json::to_string(&b).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{role:?} {reply}");
        assert!(fed_rows(&state).is_empty(), "{role:?}");
        assert!(
            drain_with_payload(&mut rx)
                .iter()
                .all(|(_, kind, _, _)| kind != "COMBUSTION_CHAMBER_PRESSURE"),
            "{role:?}"
        );
    }
}

/// With the HTFP chamber PT streaming and no DAQ, nothing reaches the live
/// broadcast as a DAQ chamber row, and the DAQ chamber PT stays absent.
#[tokio::test]
async fn the_htfp_chamber_pt_never_appears_as_a_daq_row() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (mut state, _rx) = station(&root, 4_096).await;
    Arc::get_mut(&mut state).unwrap().ws_tx = tokio::sync::broadcast::channel(4_096).0;
    let mut seen = state.ws_tx.subscribe();
    let (stop_tx, stop_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(service(state.clone(), stop_rx));
    // Let the service subscribe first.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    for round in 0..3i64 {
        let now = now_ms();
        let b = chamber_batch(
            "feed-loop",
            (0..100).map(|i| sample(now - 110 + i + round)).collect(),
        );
        let (code, _, reply) = post(
            &state,
            Some("htfp-token"),
            serde_json::to_string(&b).unwrap(),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{reply}");
        assert_eq!(reply["chamber_pressure_source"]["source"], "htfp");
        assert_eq!(reply["chamber_pressure_source"]["daq_present"], false);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let mut broadcast_fed = 0;
    while let Ok(row) = seen.try_recv() {
        if row.data_type == "COMBUSTION_CHAMBER_PRESSURE" && row.sender_id == "DAQ" {
            broadcast_fed += 1;
        }
    }
    assert_eq!(broadcast_fed, 0, "no DAQ chamber rows from the HTFP");
    let status = status(&state, now_ms());
    assert!(!status.chamber_pressure_source.daq_present);
    assert_eq!(
        status.chamber_pressure_source.selected.daq,
        crate::chamber_source::Health::Absent
    );
    assert_eq!(status.chamber_pressure_source.selected.source, "htfp");
    assert!(fed_rows(&state).is_empty());
    let _ = stop_tx.send(());
    task.await.unwrap();
}

/// A second HTFP client (another stream_id) while the first one streams is
/// refused with 409 `stream_conflict` and changes nothing; once the first has
/// been silent for 2 s the new stream takes over (as after an HTFP restart).
#[tokio::test]
async fn a_second_stream_is_refused_while_the_first_one_streams() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 1_024).await;
    let start = now_ms() - 100;
    let first = batch("ui-a", (0..10).map(|i| sample(start + i)).collect());
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&first).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    drain(&mut rx);
    let second = batch("ui-b", (10..20).map(|i| sample(start + i)).collect());
    let (status, headers, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&second).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["code"], "stream_conflict");
    assert_eq!(reply["retry_after_ms"], 2_000);
    assert_eq!(headers[header::RETRY_AFTER], "2");
    assert!(reply["last_accepted_utc_ms"].is_null());
    assert!(reply["message"].as_str().unwrap().contains("ui-a"));
    assert!(drain(&mut rx).is_empty(), "nothing recorded");
    let s = status_now(&state);
    assert_eq!(s.stream_id.as_deref(), Some("ui-a"));
    assert_eq!((s.totals.accepted, s.refused), (10, 1));
    // The first stream goes on undisturbed: no duplicates reset.
    let more = batch("ui-a", (10..20).map(|i| sample(start + i)).collect());
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&more).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["accepted"], 10);
    // After 2 s of silence the other stream takes over.
    silence_stream_for_test();
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&second).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(status_now(&state).stream_id.as_deref(), Some("ui-b"));
}

fn status_now(state: &AppState) -> Status {
    status(state, now_ms())
}

#[test]
fn kg1000_absent_streams_the_pt_alone() {
    let mut b = batch("s", (0..3).map(|i| sample(2_000 + i)).collect());
    b.kg1000_absent = true;
    b.kg50_absent = true;
    b.pressure_role = Some(PressureRole::Chamber);
    b.tank_pressure_disabled = None;
    for s in &mut b.samples {
        s.kg1000 = None;
        s.load_kg = None;
        s.kg50 = None;
        s.tank_psi = None;
        s.chamber_psi = Some(14.7);
    }
    let accepted = validate(&b, None);
    assert_eq!(
        accepted.counts,
        Counts {
            accepted: 3,
            ..Counts::default()
        }
    );
    for r in &accepted.samples {
        assert!(r.cells.iter().all(|c| c.is_nan()));
        assert_eq!(r.chamber_psi, Some(14.7));
        assert_eq!(r.values(), [None, None, None, None, Some(14.7)]);
    }
}

#[test]
fn a_saturated_cell_does_not_drop_the_chamber_pt() {
    // The bench case: a railed 1000 kg channel reads 4075 kg.
    let mut b = batch("s", (0..4).map(|i| sample(3_000 + i)).collect());
    b.kg50_absent = true;
    b.pressure_role = Some(PressureRole::Chamber);
    b.tank_pressure_disabled = None;
    for s in &mut b.samples {
        s.kg1000 = Some(4_075.0);
        s.load_kg = Some(4_075.0);
        s.kg50 = None;
        s.tank_psi = None;
        s.chamber_psi = Some(12.0);
    }
    let accepted = validate(&b, None);
    assert_eq!(accepted.counts.accepted, 4);
    assert_eq!(accepted.counts.kg1000_out_of_range, 4);
    assert_eq!(accepted.counts.out_of_range, 4);
    assert!(
        accepted
            .samples
            .iter()
            .all(|r| r.chamber_psi == Some(12.0) && r.cells[0].is_nan())
    );
}

#[test]
fn missing_values_are_kept_as_null_and_empty_samples_dropped() {
    let mut b = batch("s", (0..3).map(|i| sample(4_000 + i)).collect());
    b.samples[0].kg1000 = None; // missing without kg1000_absent: counted, load nulled
    b.samples[1].kg50 = None; // missing without kg50_absent: counted, load nulled
    // Nothing valid at all: dropped.
    b.samples[2].kg1000 = Some(f64::NAN);
    b.samples[2].kg50 = Some(f64::INFINITY);
    b.samples[2].load_kg = Some(1e9);
    b.samples[2].tank_psi = Some(-1e6);
    let accepted = validate(&b, None);
    let c = &accepted.counts;
    assert_eq!(
        (c.accepted, c.kg1000_missing, c.kg50_missing, c.no_values),
        (2, 1, 1, 1)
    );
    assert!(accepted.samples[0].cells[0].is_nan() && accepted.samples[0].cells[2].is_nan());
    assert_eq!(accepted.samples[0].cells[1], -3.0);
    assert!(accepted.samples[1].cells[1].is_nan() && accepted.samples[1].cells[2].is_nan());
    assert_eq!(accepted.samples[1].cells[0], 12.5);
}

#[test]
fn display_bins_average_each_cell_over_its_own_values() {
    let mut stream = Stream::default();
    let rows = stream.display_rows(&[
        reading(0, [10.0, f32::NAN, f32::NAN], None),
        reading(1, [f32::NAN, 2.0, f32::NAN], None),
        reading(2, [20.0, f32::NAN, f32::NAN], None),
        reading(DISPLAY_BIN_MS, [1.0, 1.0, 1.0], None),
    ]);
    // The second bin goes out with the batch too.
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].values[..3], [Some(15.0), Some(2.0), None]);
    assert_eq!(rows[1].values[..3], [Some(1.0), Some(1.0), Some(1.0)]);
}

#[test]
fn pressure_absent_is_no_missing_pressure_fault() {
    let mut b = batch("s", (0..2).map(|i| sample(5_000 + i)).collect());
    b.pressure_absent = true;
    for s in &mut b.samples {
        s.tank_psi = None;
    }
    let accepted = validate(&b, None);
    assert_eq!(
        accepted.counts,
        Counts {
            accepted: 2,
            ..Counts::default()
        }
    );
    assert!(
        accepted
            .samples
            .iter()
            .all(|r| r.tank_psi.is_none() && r.cells[0] == 12.5)
    );
}

/// A live over-range DAQ chamber row (null value plus the over_range bit on
/// the broadcast) reaches the chamber rule as over range, not as absent: the
/// DAQ stays present and the HTFP is not picked over it.
#[tokio::test]
async fn an_over_range_daq_chamber_row_is_over_range_not_absent() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (mut state, _rx) = station(&root, 4_096).await;
    Arc::get_mut(&mut state).unwrap().ws_tx = tokio::sync::broadcast::channel(4_096).0;
    let (stop_tx, stop_rx) = tokio::sync::broadcast::channel(1);
    let task = tokio::spawn(service(state.clone(), stop_rx));
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    for i in 0..10i64 {
        let _ = state.ws_tx.send(TelemetryRow {
            timestamp_ms: now_ms() + i,
            data_type: "COMBUSTION_CHAMBER_PRESSURE".into(),
            sender_id: "DAQ".into(),
            values: vec![None],
            over_range: 1,
            over_range_low: 0,
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let st = status(&state, now_ms());
    assert!(
        st.chamber_pressure_source.daq_present,
        "{:?}",
        st.chamber_pressure_source
    );
    assert_eq!(
        st.chamber_pressure_source.selected.daq,
        crate::chamber_source::Health::OverRange
    );
    let _ = stop_tx.send(());
    task.await.unwrap();
}
