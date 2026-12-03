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
        kg1000: 12.5,
        kg50: Some(-3.0),
        load_kg: 15.5,
        tank_psi: Some(610.0),
    }
}

pub(crate) fn batch(stream_id: &str, samples: Vec<SampleIn>) -> Batch {
    Batch {
        schema: SCHEMA.into(),
        source: SOURCE.into(),
        stream_id: stream_id.into(),
        seq: Some(1),
        tank_pressure_disabled: false,
        kg50_absent: false,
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
            .bind(token).bind(name).bind(view).execute(&state.auth_db).await.unwrap();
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
fn validation_drops_duplicates_and_out_of_range_samples() {
    let mut b = batch("s", (0..5).map(|i| sample(1_000 + i)).collect());
    b.samples[1].utc_ms = 1_000; // repeated inside the batch
    b.samples[2].kg1000 = 9_999.0; // out of range
    b.samples[3].tank_psi = None; // pressure missing while enabled
    let accepted = validate(&b, Some(999));
    assert_eq!(
        accepted.counts,
        Counts {
            accepted: 3,
            duplicates: 1,
            out_of_range: 1,
            tank_psi_missing: 1,
            tank_psi_ignored: 0,
            kg50_missing: 0,
        }
    );
    assert_eq!(accepted.samples[1].2, None);
    // Everything at or before the stream's last accepted time is a duplicate.
    assert_eq!(validate(&b, Some(1_004)).counts.duplicates, 5);
    // Pressure disabled at the source: absence is no fault, a value is ignored.
    let mut b = batch("s", vec![sample(1), sample(2)]);
    b.tank_pressure_disabled = true;
    b.samples[0].tank_psi = None;
    b.samples[1].tank_psi = Some(9_999.0);
    let accepted = validate(&b, None);
    assert_eq!(accepted.counts.accepted, 2);
    assert_eq!(accepted.counts.tank_psi_missing, 0);
    assert_eq!(accepted.counts.tank_psi_ignored, 1);
    assert!(accepted.samples.iter().all(|s| s.2.is_none()));
}

#[test]
fn an_absent_50_kg_cell_is_no_fault_but_a_missing_value_is() {
    let mut b = batch("s", vec![sample(1), sample(2)]);
    b.samples[0].kg50 = None;
    let accepted = validate(&b, None);
    assert_eq!(
        (accepted.counts.accepted, accepted.counts.kg50_missing),
        (1, 1)
    );
    b.kg50_absent = true;
    let accepted = validate(&b, None);
    assert_eq!(
        (accepted.counts.accepted, accepted.counts.kg50_missing),
        (2, 0)
    );
    assert!(accepted.samples.iter().all(|s| s.1[1].is_nan()));
    let mut stream = Stream::default();
    let rows = stream.display_rows(&[
        (0, [1.0, f32::NAN, 1.0], None),
        (25, [1.0, f32::NAN, 1.0], None),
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
            (
                i as i64,
                [i as f32, 0.0, 1.0],
                (i % 2 == 0).then_some(600.0),
            )
        })
        .collect();
    let rows = stream.display_rows(&samples);
    // Bins 0-3 are complete; bin 4 waits for the next batch.
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].values[0], Some(9.5));
    assert_eq!(rows[0].values[3], Some(600.0));
    assert_eq!(rows[0].timestamp_ms, 19);
    assert!(
        rows.iter()
            .all(|r| r.sender_id == SOURCE && r.data_type == DATA_TYPE)
    );
    let rows = stream.display_rows(&[(100, [1.0, 1.0, 1.0], None)]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].timestamp_ms, 99);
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
    assert_eq!(written[0].3, "[12.5,-3.0,15.5,610.0]");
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
    // 64 slots, half reserved for the station: 40 samples do not fit.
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
    b.tank_pressure_disabled = true;
    let _ = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    let status = status(&state, now_ms());
    assert!(status.connected);
    assert!(status.tank_pressure_disabled);
    assert_eq!(status.stream_id.as_deref(), Some("status"));
    assert_eq!(status.totals.accepted, 1);
    assert_eq!(
        status.tank_pressure_source.selected.htfp,
        crate::tank_source::Health::DisabledAtSource
    );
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
