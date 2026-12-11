use super::*;
fn row(ty: &str, timestamp_ms: i64) -> TelemetryRow {
    TelemetryRow {
        timestamp_ms,
        data_type: ty.into(),
        sender_id: "DAQ".into(),
        values: vec![Some(timestamp_ms as f32)],
        over_range: 0,
        over_range_low: 0,
    }
}
#[tokio::test]
async fn slow_display_coalesces_telemetry_but_preserves_ordered_controls() {
    let latest = LatestWsTelemetry::default();
    let (tx, mut rx) = mpsc::channel(8);
    tx.send("warning".into()).await.unwrap();
    tx.send("confirmation".into()).await.unwrap();
    assert!(!latest.publish(vec![row("KG1000", 0)]));
    for sequence in 1..1000 {
        assert!(latest.publish(vec![row("KG1000", sequence)]));
    }
    assert_eq!(
        next_ws_output(&mut rx, &latest).await.as_deref(),
        Some("warning")
    );
    assert_eq!(
        next_ws_output(&mut rx, &latest).await.as_deref(),
        Some("confirmation")
    );
    let frame: serde_json::Value =
        serde_json::from_str(&next_ws_output(&mut rx, &latest).await.unwrap()).unwrap();
    assert_eq!(frame["ty"], "TelemetryBatch");
    // A slow display keeps a bounded tail of each stream, newest last.
    let data = frame["data"].as_array().unwrap();
    assert_eq!(data.len(), WS_LIVE_ROWS_PER_STREAM);
    assert_eq!(
        data[0]["timestamp_ms"],
        1000 - WS_LIVE_ROWS_PER_STREAM as i64
    );
    assert_eq!(data[data.len() - 1]["timestamp_ms"], 999);
    assert!(latest.pending.lock().unwrap().is_none());
}
#[tokio::test]
async fn sparse_pressure_survives_loadcell_bursts_and_stream_count_is_bounded() {
    let latest = LatestWsTelemetry::default();
    latest.publish(vec![row("COMBUSTION_CHAMBER_PRESSURE", 50)]);
    for sequence in 51..1000 {
        latest.publish(vec![row("KG50", sequence), row("KG1000", sequence)]);
    }
    // Older retransmissions cannot roll a stream backward.
    latest.publish(vec![row("KG1000", 10)]);
    let (_, rows) = latest.recv().await;
    assert_eq!(rows.len(), 1 + 2 * WS_LIVE_ROWS_PER_STREAM);
    assert!(
        !rows
            .iter()
            .any(|r| r.data_type == "KG1000" && r.timestamp_ms == 10)
    );
    assert!(
        rows.iter()
            .any(|r| r.data_type == "COMBUSTION_CHAMBER_PRESSURE" && r.timestamp_ms == 50)
    );
    assert!(
        rows.iter()
            .any(|r| r.data_type == "KG1000" && r.timestamp_ms == 999)
    );
    for sequence in 0..2048 {
        latest.publish(vec![row(&format!("stream{sequence}"), sequence)]);
    }
    assert_eq!(latest.recv().await.1.len(), WS_LIVE_STREAM_CAP);
}
/// Radio links deliver several samples of one stream in one burst. Each
/// sample must reach the display, not only the newest one in the flush.
#[tokio::test]
async fn burst_of_one_stream_reaches_the_display_in_order() {
    let latest = LatestWsTelemetry::default();
    let (_tx, mut rx) = mpsc::channel::<String>(1);
    latest.publish((0..5).map(|i| row("ACCEL_DATA", 1_000 + i * 200)).collect());
    let frame: serde_json::Value =
        serde_json::from_str(&next_ws_output(&mut rx, &latest).await.unwrap()).unwrap();
    let stamps = frame["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["timestamp_ms"].as_i64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(stamps, vec![1_000, 1_200, 1_400, 1_600, 1_800]);
}

/// One slow write (between 250 ms and the 2 s write timeout) must not cost
/// a sparse stream its frame: each stream's newest row still goes out.
#[tokio::test]
async fn a_late_frame_still_delivers_each_streams_newest_row() {
    let latest = LatestWsTelemetry::default();
    let (_tx, mut rx) = mpsc::channel::<String>(1);
    latest.publish(vec![
        row("HTFP_LIVE", 1),
        row("HTFP_LIVE", 2),
        row("KG1000", 3),
    ]);
    latest.pending.lock().unwrap().as_mut().unwrap().updated =
        Instant::now() - StdDuration::from_millis(600);
    let frame: serde_json::Value =
        serde_json::from_str(&next_ws_output(&mut rx, &latest).await.unwrap()).unwrap();
    let rows = frame["data"].as_array().unwrap();
    let got: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r["data_type"].as_str().unwrap(),
                r["timestamp_ms"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(got, vec![("HTFP_LIVE", 2), ("KG1000", 3)]);
}

#[tokio::test]
async fn expired_unsent_display_frame_is_not_replayed() {
    let latest = LatestWsTelemetry::default();
    let (tx, mut rx) = mpsc::channel(1);
    latest.publish(vec![row("KG1000", 1)]);
    latest.pending.lock().unwrap().as_mut().unwrap().updated =
        Instant::now() - StdDuration::from_secs(30);
    assert!(
        tokio::time::timeout(
            StdDuration::from_millis(10),
            next_ws_output(&mut rx, &latest)
        )
        .await
        .is_err()
    );
    latest.publish(vec![row("KG1000", 2)]);
    let frame = next_ws_output(&mut rx, &latest).await.unwrap();
    assert!(frame.contains("\"timestamp_ms\":2"));
    drop(tx);
}
