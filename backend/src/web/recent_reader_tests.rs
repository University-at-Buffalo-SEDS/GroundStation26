//! A history reseed never holds the recording's writer connection. Before
//! the read pool, `/api/recent` as NDJSON kept a cursor open on the DB
//! worker's only connection while a slow client read tens of MB, and every
//! recording write waited behind it (the station's DB queue filled, rows were
//! dropped and the HTFP ingest answered 503 for minutes).
use super::*;
use std::time::Duration;

const ROWS: i64 = 20_000;

#[tokio::test]
async fn a_slow_reseed_client_never_blocks_the_recording_writer() {
    let state = crate::state::tests::test_app_state().await;
    state.recent_telemetry_cache.lock().unwrap().clear();
    let dir = std::env::temp_dir().join(format!("gs-recent-reader-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let (writer, path) = crate::telemetry_db::open_telemetry_db(&dir.join("segment.db"))
        .await
        .unwrap();
    let t0 = 1_800_000_000_000i64;
    let mut tx = writer.begin().await.unwrap();
    for i in 0..ROWS {
        sqlx::query("INSERT INTO telemetry (timestamp_ms, data_type, sender_id, values_json, payload_json) VALUES (?, 'HEARTBEAT', 'GS', '[1.0]', '[]')")
            .bind(t0 + i)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    state.replace_telemetry_db(writer.clone(), path.clone());

    // A client that reads one chunk and then stalls.
    let response = stream_recent_rows_response(state.clone()).await;
    let mut body = response.into_body().into_data_stream();
    let mut lines = body
        .next()
        .await
        .expect("the reseed streams")
        .unwrap()
        .iter()
        .filter(|b| **b == b'\n')
        .count();
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The DB worker writes through its one connection meanwhile.
    let started = std::time::Instant::now();
    let write = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query("INSERT INTO telemetry (timestamp_ms, data_type, sender_id, values_json, payload_json) VALUES (?, 'HEARTBEAT', 'GS', '[2.0]', '[]')")
            .bind(t0 + ROWS + 1_000)
            .execute(&writer),
    )
    .await;
    assert!(
        matches!(write, Ok(Ok(_))),
        "the recording write waited {:?} behind a stalled reseed client: {write:?}",
        started.elapsed()
    );
    assert!(started.elapsed() < Duration::from_millis(500));

    // The client resumes: every row of the window arrives, once, in order.
    while let Some(chunk) = body.next().await {
        lines += chunk.unwrap().iter().filter(|b| **b == b'\n').count();
    }
    assert_eq!(lines as i64, ROWS);
    crate::telemetry_db::close_and_finalize_sqlite(writer, &path).await;
    let _ = std::fs::remove_dir_all(&dir);
}
