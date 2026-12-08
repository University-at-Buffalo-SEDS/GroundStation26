//! Dropouts: a slow database never delays the ingest reply, a full recorder
//! queue is a 503 with Retry-After, late resends are recorded once and in
//! order, and the status shows what the station saw.
use super::tests::{TEST_LOCK, batch, post, sample, station};
use super::*;
use crate::recording_export::tests::TestDirectory;
use axum::body::Body;
use axum::http::Request;
use std::time::Duration;
use tokio::sync::mpsc;
use tower::ServiceExt;

/// The recorded `HTFP_LIVE` times, in queue order.
fn recorded(rx: &mut mpsc::Receiver<DbQueueItem>) -> Vec<i64> {
    let mut out = Vec::new();
    while let Ok(item) = rx.try_recv() {
        if let DbQueueItem::Write(DbWrite::Telemetry {
            timestamp_ms,
            data_type,
            ..
        }) = item
            && data_type == DATA_TYPE
        {
            out.push(timestamp_ms);
        }
    }
    out
}

/// Empties the DB queue (the DB worker catching up) and hands the recorder
/// queue's rows on, until both are empty.
fn catch_up(state: &AppState, rx: &mut mpsc::Receiver<DbQueueItem>) -> Vec<i64> {
    let mut out = recorded(rx);
    while queue::snapshot().queued > 0 {
        queue::drain(state);
        out.extend(recorded(rx));
    }
    out
}

async fn get_status_json(state: &Arc<AppState>, uri: &str) -> serde_json::Value {
    let request = Request::builder()
        .uri(uri)
        .header("Authorization", "Bearer viewer-token")
        .body(Body::empty())
        .unwrap();
    let response = routes()
        .with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn a_stalled_database_never_delays_the_ingest_reply() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    // The DB worker is stalled: nobody empties its 64-slot queue.
    let (state, mut rx) = station(&root, 64).await;
    let start = now_ms() - 1_000;
    let first = batch("stall", (0..10).map(|i| sample(start + i)).collect());
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&first).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    // The session database stalls too: every connection is taken.
    let max = state.auth_db.options().get_max_connections();
    let mut held = Vec::new();
    for _ in 0..max {
        held.push(state.auth_db.acquire().await.unwrap());
    }
    // 400 samples: far more than the DB queue's free half.
    for n in 0..4 {
        let b = batch(
            "stall",
            (0..100).map(|i| sample(start + 10 + n * 100 + i)).collect(),
        );
        let started = std::time::Instant::now();
        let (status, _, reply) = tokio::time::timeout(
            Duration::from_millis(500),
            post(
                &state,
                Some("htfp-token"),
                serde_json::to_string(&b).unwrap(),
            ),
        )
        .await
        .expect("the ingest replied while the databases were stalled");
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["accepted"], 100);
        assert!(started.elapsed() < Duration::from_millis(500));
    }
    assert!(queue::snapshot().queued > 300, "{:?}", queue::snapshot());
    // The station's own half of the DB queue stayed free.
    assert!(state.db_queue_tx.capacity() >= 32);
    drop(held);
    // The database catches up: every sample once, in order.
    let times = catch_up(&state, &mut rx);
    assert_eq!(times, (0..410).map(|i| start + i).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_full_recorder_queue_is_a_503_with_retry_after_and_takes_nothing() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    queue::reset_for_test(100);
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 64).await;
    let start = now_ms() - 1_000;
    let one = batch("full", (0..90).map(|i| sample(start + i)).collect());
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&one).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    // 32 moved on (the DB queue's free half), 58 wait: 90 more do not fit.
    let two = batch("full", (90..180).map(|i| sample(start + i)).collect());
    let body = serde_json::to_string(&two).unwrap();
    let started = std::time::Instant::now();
    let (status, headers, reply) = post(&state, Some("htfp-token"), body.clone()).await;
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply["status"], "error");
    assert_eq!(reply["code"], "busy");
    assert!(
        reply["message"]
            .as_str()
            .unwrap()
            .contains("recorder is busy")
    );
    assert_eq!(reply["retry_after_ms"], RETRY_AFTER_MS);
    assert_eq!(headers[header::RETRY_AFTER], "1");
    assert_eq!(reply["last_accepted_utc_ms"], start + 89);
    // The resend after the database caught up is recorded, once, in order.
    let mut times = catch_up(&state, &mut rx);
    let (status, _, reply) = post(&state, Some("htfp-token"), body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["accepted"], 90);
    times.extend(catch_up(&state, &mut rx));
    assert_eq!(times, (0..180).map(|i| start + i).collect::<Vec<_>>());
}

/// The live HTFP display rows broadcast so far: (timestamp of each row).
fn shown(rx: &mut tokio::sync::broadcast::Receiver<TelemetryRow>) -> Vec<i64> {
    let mut out = Vec::new();
    while let Ok(row) = rx.try_recv() {
        if row.data_type == DATA_TYPE {
            out.push(row.timestamp_ms);
        }
    }
    out
}

/// A 503 busy batch is not recorded, but the live view never waits for the
/// recorder: its samples are shown at once (newest included), and the resend
/// that records them does not show them twice.
#[tokio::test]
async fn a_busy_batch_is_shown_live_and_its_resend_is_not_shown_twice() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    queue::reset_for_test(100);
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 64).await;
    let mut live = state.ws_tx.subscribe();
    let start = (now_ms() - 1_000).div_euclid(DISPLAY_BIN_MS) * DISPLAY_BIN_MS;
    let one = batch("busy", (0..90).map(|i| sample(start + i)).collect());
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&one).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    // The last bin goes out with its batch.
    assert_eq!(shown(&mut live).last(), Some(&(start + 89)));
    let two = batch("busy", (90..180).map(|i| sample(start + i)).collect());
    let body = serde_json::to_string(&two).unwrap();
    let (status, _, _) = post(&state, Some("htfp-token"), body.clone()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let during = shown(&mut live);
    assert_eq!(during.first(), Some(&(start + 99)), "{during:?}");
    assert_eq!(
        during.last(),
        Some(&(start + 179)),
        "the newest busy sample is shown"
    );
    let mut times = catch_up(&state, &mut rx);
    let (status, _, reply) = post(&state, Some("htfp-token"), body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        shown(&mut live),
        Vec::<i64>::new(),
        "the resend is recorded, not shown again"
    );
    times.extend(catch_up(&state, &mut rx));
    let four = batch("busy", (180..190).map(|i| sample(start + i)).collect());
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&four).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(shown(&mut live), vec![start + 189]);
    times.extend(catch_up(&state, &mut rx));
    assert_eq!(
        times,
        (0..190).map(|i| start + i).collect::<Vec<_>>(),
        "recorded once, in order"
    );
}

#[tokio::test]
async fn a_four_minute_late_resend_is_recorded_flagged_and_deduplicated() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 4_096).await;
    let start = now_ms() - 240_000;
    let one = batch("late", (0..50).map(|i| sample(start + i)).collect());
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&one).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["accepted"], 50);
    assert_eq!(reply["flags"], serde_json::json!(["clock_skew"]));
    assert_eq!(reply["limits"]["max_late_ms"], LATE_REJECT_MS);
    assert_eq!(LATE_REJECT_MS, 300_000);
    // The resend overlaps what was accepted: the overlap is dropped.
    let two = batch("late", (25..100).map(|i| sample(start + i)).collect());
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&two).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        (reply["accepted"].as_u64(), reply["duplicates"].as_u64()),
        (Some(50), Some(25))
    );
    assert_eq!(reply["flags"], serde_json::json!(["clock_skew"]));
    assert_eq!(reply["last_accepted_utc_ms"], start + 99);
    // A resend of only accepted samples is dropped whole.
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&one).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        (reply["accepted"].as_u64(), reply["duplicates"].as_u64()),
        (Some(0), Some(50))
    );
    let times = catch_up(&state, &mut rx);
    assert_eq!(times, (0..100).map(|i| start + i).collect::<Vec<_>>());
}

#[tokio::test]
async fn a_batch_later_than_max_late_ms_is_refused_as_clock_skew() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 1_024).await;
    let old = now_ms() - LATE_REJECT_MS - 5_000;
    let b = batch("too-late", (0..10).map(|i| sample(old + i)).collect());
    let (status, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["code"], "clock_skew");
    assert_eq!(reply["limits"]["max_late_ms"], 300_000);
    assert!(catch_up(&state, &mut rx).is_empty());
}

#[tokio::test]
async fn the_status_shows_the_recent_batch_outcomes() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 1_024).await;
    let now = now_ms();
    let mut heartbeat = batch("outcomes", Vec::new());
    heartbeat.seq = Some(7);
    let mut live = batch("outcomes", (0..5).map(|i| sample(now - 10 + i)).collect());
    live.seq = Some(8);
    let mut ahead = batch("outcomes", vec![sample(now + 60_000)]);
    ahead.seq = Some(9);
    for (b, expected) in [
        (&heartbeat, StatusCode::OK),
        (&live, StatusCode::OK),
        (&ahead, StatusCode::CONFLICT),
    ] {
        let (status, _, reply) = post(
            &state,
            Some("htfp-token"),
            serde_json::to_string(b).unwrap(),
        )
        .await;
        assert_eq!(status, expected, "{reply}");
    }
    let (status, _, _) = post(&state, Some("htfp-token"), "{".into()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for uri in [ROUTE, STATUS_ROUTE] {
        let status = get_status_json(&state, uri).await;
        let recent = status["recent_batches"].as_array().unwrap();
        assert_eq!(recent.len(), 4, "{status}");
        let summary: Vec<_> = recent
            .iter()
            .map(|b| {
                (
                    b["seq"].as_u64(),
                    b["samples"].as_u64().unwrap(),
                    b["accepted"].as_u64().unwrap(),
                    b["http_status"].as_u64().unwrap(),
                    b["code"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (Some(7), 0, 0, 200, None),
                (Some(8), 5, 5, 200, None),
                (Some(9), 1, 0, 409, Some("clock_skew")),
                (None, 0, 0, 400, Some("invalid_json")),
            ]
        );
        assert_eq!(recent[1]["stream_id"], "outcomes");
        assert!(recent[1]["duration_ms"].as_f64().unwrap() >= 0.0);
        assert!(recent[3]["stream_id"].is_null());
        assert_eq!(
            status["refused_by_code"],
            serde_json::json!({"clock_skew": 1, "invalid_json": 1})
        );
        assert!(status["current_gap_ms"].is_null());
        assert_eq!(
            status["recorder_queue"]["capacity"],
            queue::MAX_QUEUED_WRITES
        );
    }
}

fn outcome(at: i64) -> ingest_log::BatchOutcome {
    ingest_log::BatchOutcome {
        received_utc_ms: at,
        stream_id: Some("gap".into()),
        seq: None,
        simulated: false,
        samples: 0,
        accepted: 0,
        duplicates: 0,
        http_status: 200,
        status: "ok",
        code: None,
        duration_ms: 0.1,
    }
}

#[test]
fn a_silence_is_reported_with_its_length_and_backfill() {
    let _guard = TEST_LOCK.blocking_lock();
    ingest_log::reset_for_test();
    let t = 1_000_000;
    ingest_log::record(outcome(t), &[t - 100]);
    ingest_log::check_silence(t + 1_500);
    assert_eq!(ingest_log::snapshot(t + 1_500).current_gap_ms, None);
    ingest_log::check_silence(t + 2_500);
    let snap = ingest_log::snapshot(t + 3_000);
    assert_eq!(snap.current_gap_ms, Some(3_000));
    assert_eq!(snap.last_gap, None);
    // The stream resumes after 10 s; 4 of its samples are from inside the silence.
    ingest_log::record(
        outcome(t + 10_000),
        &[t + 2_000, t + 4_000, t + 6_000, t + 9_990],
    );
    let snap = ingest_log::snapshot(t + 10_100);
    assert_eq!(snap.current_gap_ms, None);
    let gap = snap.last_gap.unwrap();
    assert_eq!(
        (
            gap.started_utc_ms,
            gap.ended_utc_ms,
            gap.gap_ms,
            gap.backfilled_samples
        ),
        (t, Some(t + 10_000), 10_000, 4)
    );
    // A later resend into the silence adds to its backfill.
    ingest_log::record(outcome(t + 10_200), &[t + 8_000, t + 10_150]);
    let gap = ingest_log::snapshot(t + 10_300).last_gap.unwrap();
    assert_eq!(gap.backfilled_samples, 5);
    ingest_log::reset_for_test();
}
