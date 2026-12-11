use super::*;
#[tokio::test]
async fn offline_export_freezes_saved_rows_and_keeps_nulls_and_source_clocks() {
    let db = db().await;
    insert(&db, 1000, "VALVE_STATE", "[1,null,0]").await;
    insert(&db, 2000, "ROLL", "[4]").await;
    sqlx::query("UPDATE telemetry SET source_timestamp_ms=900 WHERE id=1")
        .execute(&db)
        .await
        .unwrap();
    let exported = export_from(&db).await.unwrap();
    assert_eq!(exported["format"], "seds-replay");
    assert_eq!(exported["samples"].as_array().unwrap().len(), 2);
    assert_eq!(
        exported["samples"][0]["values"],
        serde_json::json!([1.0, null, 0.0])
    );
    assert_eq!(exported["snapshot"]["upper_id"], 2);
    assert_eq!(exported["samples"][0]["source_timestamp_ms"], 900);
    assert!(exported["schema"].is_object());
    insert(&db, 3000, "ROLL", "[99]").await;
    assert_eq!(exported["samples"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn flight_selection_skips_fill_and_repeated_phase_samples_and_stops_after_landing() {
    let db = db().await;
    insert(&db, 1000, "ROLL", "[1]").await;
    insert(&db, 5000, "FLIGHT_STATE", "[7]").await;
    insert(&db, 6000, "FLIGHT_STATE", "[8]").await;
    insert(&db, 7000, "FLIGHT_STATE", "[8]").await;
    insert(&db, 10000, "FLIGHT_STATE", "[13]").await;
    insert(&db, 30000, "ROLL", "[99]").await;
    let bounds = flight_snapshot_from(&db).await.unwrap();
    assert!(bounds.flight_detected);
    assert_eq!(bounds.start_ms, Some(6000));
    assert_eq!(bounds.end_ms, Some(15000));
    insert(&db, 31000, "FLIGHT_STATE", "[7]").await;
    insert(&db, 32000, "FLIGHT_STATE", "[8]").await;
    let next = flight_snapshot_from(&db).await.unwrap();
    assert_eq!(next.start_ms, Some(32000));
    assert_eq!(next.end_ms, Some(32000));
    insert(&db, 1000, "FLIGHT_STATE", "[1]").await;
    insert(&db, 2000, "FLIGHT_STATE", "[8]").await;
    assert!(
        flight_snapshot_from(&db).await.is_err(),
        "overlappingwallclockepochs mustnotmixdifferentflights"
    );
}
/// The FC now reports InFlight (16) for Ascent..Reefing.
#[tokio::test]
async fn flight_selection_starts_at_the_network_in_flight_value() {
    let db = db().await;
    insert(&db, 1000, "ROLL", "[1]").await;
    insert(&db, 5000, "FLIGHT_STATE", "[7]").await;
    insert(&db, 6000, "FLIGHT_STATE", "[16]").await;
    insert(&db, 7000, "FLIGHT_STATE", "[16]").await;
    insert(&db, 10000, "FLIGHT_STATE", "[13]").await;
    let bounds = flight_snapshot_from(&db).await.unwrap();
    assert!(bounds.flight_detected);
    assert_eq!(bounds.start_ms, Some(6000));
}
#[tokio::test]
async fn replay_http_routes_authorize_and_read_only_the_selected_recording() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    let root = recording_export::tests::TestDirectory::new();
    let id = "groundstation_recording_1.db";
    let path = format!("/api/recordings/{id}/replay");
    let denied = recording_export::routes()
        .with_state(recording_export::tests::export_state(&root.0, false).await);
    let response = denied
        .clone()
        .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert!(matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
    let response = denied
        .oneshot(
            Request::builder()
                .uri(format!("{path}/export"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
    assert!(!root.0.join(id).exists());
    let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
        .await
        .unwrap();
    insert(&db, 1000, "ATTITUDE", "[1,2,3]").await;
    let app = recording_export::routes()
        .with_state(recording_export::tests::export_state(&root.0, true).await);
    let response = app
        .clone()
        .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let saved: Snapshot =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    insert(&db, 1000, "ATTITUDE", "[99,99,99]").await;
    let url = format!(
        "{path}/window?upper_id={}&after_id=0&start_ms=0&end_ms=2000&types=%5B%22ATTITUDE%22%5D",
        saved.upper_id
    );
    let response = app
        .clone()
        .oneshot(Request::builder().uri(url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let page: Page =
        serde_json::from_slice(&to_bytes(response.into_body(), 32768).await.unwrap()).unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].values[0], Some(1.));
    let exported = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("{path}/export"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exported.status(), StatusCode::OK);
    assert_eq!(exported.headers()[header::CACHE_CONTROL], "no-store");
    let exported: serde_json::Value =
        serde_json::from_slice(&to_bytes(exported.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(exported["recording"], id);
    assert_eq!(exported["samples"].as_array().unwrap().len(), 2);
    assert!(exported["schema"].is_object());
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/recordings/auth.json/replay")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    db.close().await;
}
async fn db() -> SqlitePool {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::telemetry_db::ensure_telemetry_schema(&db)
        .await
        .unwrap();
    db
}
async fn insert(db: &SqlitePool, time: i64, kind: &str, value: &str) {
    sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,sender_id,data_type,values_json) VALUES (?,?, 'FC',?,?)").bind(time).bind(time-10).bind(kind).bind(value).execute(db).await.unwrap();
}
fn query(upper: i64) -> Window {
    Window {
        upper_id: upper,
        after_id: 0,
        start_ms: 0,
        end_ms: 30000,
        types: "[\"ATTITUDE\"]".into(),
    }
}
#[tokio::test]
async fn active_recording_append_cannot_enter_frozen_snapshot() {
    let db = db().await;
    insert(&db, 1000, "ATTITUDE", "[1,2,3]").await;
    let saved = snapshot_from(&db).await.unwrap();
    insert(&db, 1000, "ATTITUDE", "[9,9,9]").await;
    let page = page_from(&db, &query(saved.upper_id)).await.unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].values[0], Some(1.));
    assert!(!page.has_more);
}
#[tokio::test]
async fn filtered_cursor_pages_preserve_saved_rows_across_clock_reversal() {
    let db = db().await;
    for n in 0..515 {
        insert(&db, 2000 - n, "ATTITUDE", "[1,null,3]").await;
        insert(&db, 2000 - n, "IGNORED", "[99]").await;
    }
    let saved = snapshot_from(&db).await.unwrap();
    let mut q = query(saved.upper_id);
    let first = page_from(&db, &q).await.unwrap();
    assert_eq!(first.rows.len(), 512);
    assert!(first.has_more);
    q.after_id = first.next_id;
    let last = page_from(&db, &q).await.unwrap();
    assert_eq!(last.rows.len(), 3);
    assert!(!last.has_more);
    assert!(last.rows[0].id > first.rows.last().unwrap().id);
    assert!(first.rows[0].timestamp_ms > last.rows[0].timestamp_ms);
    assert_eq!(last.rows[0].values[1], None);
}
/// A recording made before the ox tank PT rename keys its rows by
/// FUEL_TANK_PRESSURE; replay serves them (rows, seeds and the full
/// export) as OX_TANK_PRESSURE, also for a client that asks by either name.
#[tokio::test]
async fn legacy_fuel_tank_pressure_rows_replay_as_ox_tank_pressure() {
    let db = db().await;
    insert(&db, 500, "FUEL_TANK_PRESSURE", "[300.5]").await;
    insert(&db, 1000, "FUEL_TANK_PRESSURE", "[310.5]").await;
    insert(&db, 1500, "OX_TANK_PRESSURE", "[320.5]").await;
    let saved = snapshot_from(&db).await.unwrap();
    for requested in ["OX_TANK_PRESSURE", "FUEL_TANK_PRESSURE"] {
        let window = Window {
            start_ms: 800,
            types: format!("[\"{requested}\"]"),
            ..query(saved.upper_id)
        };
        let page = page_from(&db, &window).await.unwrap();
        assert_eq!(
            page.rows
                .iter()
                .map(|r| (r.data_type.as_str(), r.values[0]))
                .collect::<Vec<_>>(),
            vec![
                ("OX_TANK_PRESSURE", Some(310.5)),
                ("OX_TANK_PRESSURE", Some(320.5))
            ],
            "{requested}"
        );
        assert_eq!(page.seeds.len(), 1, "{requested}");
        assert_eq!(page.seeds[0].data_type, "OX_TANK_PRESSURE");
        assert_eq!(page.seeds[0].values[0], Some(300.5));
    }
    let exported = export_from(&db).await.unwrap();
    let types: Vec<&str> = exported["samples"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["data_type"].as_str().unwrap())
        .collect();
    assert_eq!(types, ["OX_TANK_PRESSURE"; 3]);
}

#[test]
fn invalid_or_unbounded_requests_are_rejected() {
    for q in [
        Window {
            upper_id: -1,
            ..query(1)
        },
        Window {
            after_id: 2,
            ..query(1)
        },
        Window {
            end_ms: 30001,
            ..query(1)
        },
        Window {
            types: "[]".into(),
            ..query(1)
        },
        Window {
            types: "not json".into(),
            ..query(1)
        },
    ] {
        assert!(q.types().is_err());
    }
}
#[tokio::test]
async fn corrupt_values_fail_without_replacing_them_with_live_or_zero_data() {
    let db = db().await;
    insert(&db, 1000, "ATTITUDE", "[1e300]").await;
    assert!(page_from(&db, &query(1)).await.is_err());
}
#[tokio::test]
async fn empty_recording_has_no_invented_time_or_pose() {
    let db = db().await;
    let saved = snapshot_from(&db).await.unwrap();
    assert_eq!(saved.upper_id, 0);
    assert!(saved.start_ms.is_none());
    assert!(page_from(&db, &query(0)).await.unwrap().rows.is_empty());
}
#[tokio::test]
async fn window_seeds_last_saved_state_per_source_without_reading_new_live_rows() {
    let db = db().await;
    insert(&db, 1000, "ATTITUDE", "[1,2,3]").await;
    insert(&db, 2000, "ATTITUDE", "[4,5,6]").await;
    let saved = snapshot_from(&db).await.unwrap();
    insert(&db, 2500, "ATTITUDE", "[99,99,99]").await;
    let q = Window {
        start_ms: 3000,
        end_ms: 4000,
        ..query(saved.upper_id)
    };
    let page = page_from(&db, &q).await.unwrap();
    assert!(page.rows.is_empty());
    assert_eq!(page.seeds.len(), 1);
    assert_eq!(page.seeds[0].values[0], Some(4.));
    assert_eq!(page.seeds[0].timestamp_ms, 2000);
}
#[test]
fn trajectory_compaction_preserves_extrema_ends_and_true_gaps() {
    let mut sampler = TrajectorySampler::default();
    for n in 0..40_000_i64 {
        let time = n * 10 + if n >= 20_000 { 10_000 } else { 0 };
        let altitude = match n {
            12_345 => 99_999,
            23_456 => -20_000,
            _ => 100,
        };
        sampler.push(time, &format!("[43,-78,{altitude}]"));
        assert!(sampler.points.len() <= MAX_TRAJECTORY_POINTS * 2);
    }
    sampler.compact(MAX_TRAJECTORY_POINTS);
    let points: Vec<_> = sampler.points.iter().map(|p| &p.point).collect();
    assert!(points.len() <= MAX_TRAJECTORY_POINTS);
    assert_eq!(points.first().unwrap().timestamp_ms, 0);
    assert_eq!(points.last().unwrap().timestamp_ms, 409_990);
    assert!(points.iter().any(|p| p.altitude_m == 99_999.0));
    assert!(points.iter().any(|p| p.altitude_m == -20_000.0));
    assert!(points.iter().any(|p| p.timestamp_ms == 199_990));
    assert!(
        points
            .iter()
            .any(|p| p.timestamp_ms == 210_000 && p.break_before)
    );
    assert_eq!(points.iter().filter(|p| p.break_before).count(), 2);
    assert!(sampler.sampled);
    assert!(!sampler.truncated);
}
#[test]
fn trajectory_decimation_does_not_invent_time_gaps() {
    let mut sampler = TrajectorySampler::default();
    for n in 0..1000 {
        sampler.push(n * 1000, "[43,-78.8,100]");
    }
    sampler.compact(32);
    assert_eq!(sampler.points.len(), 32);
    assert!(
        sampler
            .points
            .windows(2)
            .any(
                |pair| pair[1].point.timestamp_ms - pair[0].point.timestamp_ms > TRAJECTORY_GAP_MS
            )
    );
    assert!(sampler.points[0].point.break_before);
    assert!(sampler.points[1..].iter().all(|p| !p.point.break_before));
    assert!(!sampler.truncated);
}
#[test]
fn invalid_gps_breaks_saved_path_without_substituting_zero() {
    let mut sampler = TrajectorySampler::default();
    sampler.push(0, "[43,-78,100]");
    sampler.push(1000, "[null,-78,100]");
    sampler.push(2000, "[43,-78,101]");
    assert_eq!(sampler.points.len(), 2);
    assert!(sampler.points[1].point.break_before);
    for raw in [
        "[91,0,0]",
        "[0,181,0]",
        "[0,0,1e300]",
        "[0,0,null]",
        "[0,0]",
        "[\"43\",0,0]",
        "not json",
    ] {
        assert!(saved_gps_point(0, raw).is_none(), "{raw}");
    }
    assert!(saved_gps_point(-1, "[43,-78,0]").is_none());
    assert!(saved_gps_point(0, "[43,-78,0]").is_some());
    // A no-fix row (zeros, NaN as null, infinite) is no track point.
    for raw in ["[0,0,0]", "[0,0,100]", "[null,null,100]", "[43,1e400,100]"] {
        assert!(saved_gps_point(0, raw).is_none(), "{raw}");
    }
    assert!(
        saved_gps_point(0, "[0,0.5,0]").is_some(),
        "the equator is a real place"
    );
}
#[test]
fn pathological_gap_counts_truncate_without_drawing_false_connections() {
    let mut sampler = TrajectorySampler::default();
    for n in 0..1000 {
        sampler.push(n * 10_000, "[43,-78,100]");
    }
    sampler.compact(32);
    assert!(sampler.truncated);
    assert_eq!(sampler.points.len(), 32);
    assert_eq!(sampler.points.first().unwrap().point.timestamp_ms, 0);
    assert_eq!(sampler.points.last().unwrap().point.timestamp_ms, 9_990_000);
    assert!(sampler.points.iter().all(|p| p.point.break_before));
}
#[tokio::test]
async fn saved_trajectory_uses_one_rocket_source_and_frozen_ids_in_time_order() {
    let db = db().await;
    for (sender, time, values) in [
        ("FC", 1000, "[43,-78,10]"),
        ("RRLS", 1000, "[44,-79,9999]"),
        ("GS", 1000, "[45,-80,9999]"),
        ("GB", 1000, "[46,-81,9999]"),
        ("RF", 3000, "[43,-78,300]"),
        ("RF", 2000, "[43,-78,200]"),
    ] {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,sender_id,data_type,values_json) VALUES(?,?,'GPS_DATA',?)")
            .bind(time).bind(sender).bind(values).execute(&db).await.unwrap();
    }
    let upper = snapshot_from(&db).await.unwrap().upper_id;
    sqlx::query("INSERT INTO telemetry(timestamp_ms,sender_id,data_type,values_json) VALUES(2000,'RF','GPS_DATA','[43,-78,999]')").execute(&db).await.unwrap();
    let trajectory = trajectory_from(&db, upper).await.unwrap();
    assert_eq!(trajectory.upper_id, upper);
    assert_eq!(trajectory.source_sender_id.as_deref(), Some("RF"));
    assert_eq!(trajectory.points.len(), 2);
    assert_eq!(trajectory.points[0].timestamp_ms, 2000);
    assert_eq!(trajectory.points[0].altitude_m, 200.0);
    assert_eq!(trajectory.points[1].altitude_m, 300.0);
    assert!(!trajectory.sampled && !trajectory.truncated);
    let fc = trajectory_from(&db, 1).await.unwrap();
    assert_eq!(fc.source_sender_id.as_deref(), Some("FC"));
    assert_eq!(fc.points[0].altitude_m, 10.0);
    let empty = trajectory_from(&db, 0).await.unwrap();
    assert!(empty.points.is_empty());
    assert!(empty.source_sender_id.is_none());
}
#[tokio::test]
async fn trajectory_http_authorizes_and_validates_frozen_recording() {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    let root = recording_export::tests::TestDirectory::new();
    let id = "groundstation_recording_2.db";
    let url = format!("/api/recordings/{id}/replay/trajectory?upper_id=0");
    let denied = recording_export::routes()
        .with_state(recording_export::tests::export_state(&root.0, false).await);
    let response = denied
        .oneshot(Request::builder().uri(&url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert!(matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
    assert!(!root.0.join(id).exists());
    let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(id))
        .await
        .unwrap();
    let app = recording_export::routes()
        .with_state(recording_export::tests::export_state(&root.0, true).await);
    let response = app
        .clone()
        .oneshot(Request::builder().uri(&url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let value: Trajectory =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(value.upper_id, 0);
    assert!(value.points.is_empty() && value.source_sender_id.is_none());
    for url in [
        format!("/api/recordings/{id}/replay/trajectory?upper_id=1"),
        format!("/api/recordings/{id}/replay/trajectory?upper_id=-1"),
        "/api/recordings/auth.json/replay/trajectory?upper_id=0".to_owned(),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    db.close().await;
}
