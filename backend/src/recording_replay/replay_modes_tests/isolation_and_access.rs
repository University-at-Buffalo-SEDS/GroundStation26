//! Replay leaves the live station alone, names its sources, and serves
//! flights to the roles allowed to review them.
use super::*;

/// Replay of every source kind sends no command, writes nothing to the
/// recording queue, broadcasts no live telemetry, starts no capture, raises
/// no notification, leaves the saved files unchanged and the live mode as is.
#[tokio::test]
async fn replay_has_no_command_capture_or_live_side_effects() {
    let _live = thread_mode(Mode::Normal);
    let root = TestDirectory::new();
    sources::clear_cache().await;
    let mut state = export_state(&root.0, true).await;
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::channel(16);
    let (db_tx, mut db_rx) = tokio::sync::mpsc::channel(16);
    {
        let inner = Arc::get_mut(&mut state).unwrap();
        inner.cmd_tx = cmd_tx;
        inner.db_queue_tx = db_tx;
    }
    let mut ws_rx = state.ws_tx.subscribe();
    let mut flight_rx = state.state_tx.subscribe();
    let mut notification_rx = state.notifications_tx.subscribe();
    let notifications_before = state.notifications_snapshot().len();
    let app = crate::recording_export::routes().with_state(state.clone());
    let h = Harness {
        root: root.0.clone(),
        _root: root,
        app,
    };

    // An abort-and-launch flavoured IGT recording: flight states, alerts, SIM rows.
    let igt = mode_row("integrated_ground_test", "hardware", true, false);
    let mut rows = mode_rows(&igt, "integrated_ground_test");
    rows.push((T0 + 3_500, "FC", "FLIGHT_STATE", Some("[16]"), None));
    rows.push((T0 + 3_600, "GS", "ABORT", Some("[1]"), None));
    let segment = write_segment(&h.root, T0, &rows).await;
    let saved = materialize(
        &h.root,
        &capture(
            EventKind::Launch,
            "integrated_ground_test",
            "hardware",
            T0 + 3_000,
            T0 + 3_600,
        ),
        T0 + 20_000,
    )
    .await
    .unwrap();
    attach_board_file(
        &saved.folder,
        "DAQ",
        "DAQ_LAUNCH_0002.CSV",
        &[format!(
            "{},1,kg1000_network,1.0,,,,network,,,1,1000000,0",
            T0 + 3_100
        )],
        None,
    );
    let fingerprint = |dir: &Path| -> Vec<(PathBuf, u64, std::time::SystemTime)> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let m = e.metadata().unwrap();
                if m.is_dir() {
                    stack.push(e.path())
                } else {
                    out.push((e.path(), m.len(), m.modified().unwrap()))
                }
            }
        }
        out.sort();
        out
    };
    let recordings = h.root.join("recordings");
    let before = fingerprint(&recordings);

    let ids = [
        segment.clone(),
        saved.id.clone(),
        format!("merge-sd.{}", saved.id),
        format!("sd-only.{}", saved.id),
        format!("range.{}.{}", T0, T0 + 10_000),
    ];
    for id in &ids {
        for suffix in [
            "replay",
            "replay/context",
            "replay/layout",
            "replay/layout?view=test_fire",
            "replay/overlays",
            "replay/alerts",
            "replay/flight",
            "replay/export",
        ] {
            let (status, value) = h
                .get(&format!("/api/recordings/{}/{suffix}", enc(id)))
                .await;
            assert_eq!(status, StatusCode::OK, "{id} {suffix}: {value}");
        }
        let _ = h
            .rows(
                id,
                &["FLIGHT_STATE", "ABORT", "SIM_SAMPLE", "LOADCELL_WEIGHT_KG"],
            )
            .await;
    }
    assert!(cmd_rx.try_recv().is_err(), "replay sent a command");
    assert!(
        db_rx.try_recv().is_err(),
        "replay wrote to the live recording"
    );
    assert!(ws_rx.try_recv().is_err(), "replay broadcast live telemetry");
    assert!(
        flight_rx.try_recv().is_err(),
        "replay changed the live flight state"
    );
    assert!(
        notification_rx.try_recv().is_err(),
        "replay raised a notification"
    );
    assert_eq!(state.notifications_snapshot().len(), notifications_before);
    assert!(
        state.recording_store.captures().is_empty(),
        "replay started a capture"
    );
    assert_eq!(
        fingerprint(&recordings),
        before,
        "replay modified saved files"
    );
    assert!(
        !saved.folder.join(crate::burn_report::REPORT_FILE).exists(),
        "replay produced a burn report"
    );
    assert!(
        !h.root.join(crate::fire_archive::DIR).exists(),
        "replay produced a fire archive record"
    );
    assert_eq!(crate::runtime_mode::current(), Mode::Normal);
    assert!(std::fs::metadata(saved.folder.join(CAPTURE_FILE)).is_ok());
}

#[test]
fn replay_ids_name_every_source_kind_and_reject_paths() {
    assert_eq!(
        Source::parse("range.10.20"),
        Some(Source::Range {
            start_ms: 10,
            end_ms: 20
        })
    );
    assert_eq!(Source::parse("range.20.10"), None);
    assert_eq!(Source::parse("range.1.2.3"), None);
    assert_eq!(
        Source::parse("merge-sd.event.launch.2026_fire.db"),
        Some(Source::MergeSd("event.launch.2026_fire.db".into()))
    );
    assert_eq!(
        Source::parse("merge-sd.event.launch.2026_fire.DAQ.db"),
        None,
        "captures only, not attachments"
    );
    assert_eq!(Source::parse("sd-only.groundstation_recording_1.db"), None);
    assert_eq!(
        Source::parse("fire.fire-1"),
        Some(Source::Fire("fire-1".into()))
    );
    assert_eq!(Source::parse("fire.../x"), None);
    assert_eq!(
        Source::parse("rolling.segment_2026-11-09_06-26-25_821.db").map(|s| s.kind()),
        Some("rolling")
    );
    assert_eq!(Source::parse("../etc/passwd"), None);
    assert_eq!(
        sources::sd_row(
            "FC",
            "1800000000000,5,accelerometer_sample,\"1.5 2 3\",,,,network,,,5,1000,0"
        ),
        Some(Ok(sources::SdRow {
            timestamp_ms: 1_800_000_000_000,
            data_type: "FC_SD_ACCELEROMETER_SAMPLE".into(),
            sender_id: "FC_SD".into(),
            values: vec![1.5, 2.0, 3.0]
        }))
    );
    assert_eq!(
        sources::sd_row("FC", "5,5,accelerometer_sample,1,,,,local,,,5,1000,0"),
        Some(Err(()))
    );
    assert_eq!(sources::sd_row("DAQ", "# calibration,ch0,1,0"), None);
}

/// A flight capture replays from the station's recording until the FC's SD
/// launch file arrives; then the flight list offers the capture merged with
/// the card first, labelled, and every replay route names the source.
#[tokio::test]
async fn flights_prefer_the_synced_fc_sd_card_and_label_the_source() {
    let _live = thread_mode(Mode::Normal);
    let h = harness().await;
    let normal = mode_row("normal", "hardware", false, false);
    write_segment(
        &h.root,
        T0 - 30_000,
        &[
            (T0 - 30_000, "GS", "GS_STATION_MODE", None, Some(&normal)),
            (T0 + 1_000, "FC", "FLIGHT_STATE", Some("[3]"), None),
            (T0 + 2_000, "FC", "GPS_DATA", Some("[43,-78,300]"), None),
        ],
    )
    .await;
    let saved = materialize(
        &h.root,
        &capture(EventKind::Launch, "normal", "hardware", T0, T0 + 3_000),
        T0 + 30_000,
    )
    .await
    .unwrap();

    let list = h.ok("/api/recordings/flights").await;
    assert_eq!(
        list["can_broadcast"], false,
        "anonymous sessions never direct the stream"
    );
    let flight = &list["flights"][0];
    assert_eq!(list["flights"].as_array().unwrap().len(), 1);
    assert_eq!(flight["capture_id"], saved.id.as_str());
    assert_eq!(flight["replay_id"], saved.id.as_str());
    assert_eq!(flight["data_source"]["kind"], "ground_station");
    assert_eq!(flight["data_source"]["label"], "Ground station recording");
    assert_eq!(flight["alternatives"], json!([]));
    // A merge with no card yet is honestly the station's recording.
    let merged = format!("merge-sd.{}", saved.id);
    assert_eq!(
        h.context(&merged).await["data_source"]["kind"],
        "ground_station"
    );

    let fc = |t: i64, v: f64| {
        format!(
            "{t},{},accelerometer_sample,{v},,,,network,,,1,1000000,0",
            t - T0
        )
    };
    attach_board_file(
        &saved.folder,
        "FC",
        "irec_LAUNCH-1800000000-0.csv",
        &[fc(T0 + 1_000, 1.5), fc(T0 + 1_010, 2.5)],
        None,
    );
    sources::clear_cache().await;
    let list = h.ok("/api/recordings/flights").await;
    let flight = &list["flights"][0];
    assert_eq!(
        flight["replay_id"],
        merged.as_str(),
        "the card is preferred"
    );
    assert_eq!(
        flight["data_source"],
        json!({"kind": "board_sd_merged", "label": "FC SD card + ground station recording", "boards": ["FC"]})
    );
    assert_eq!(
        flight["alternatives"],
        json!([
            {"replay_id": saved.id, "data_source": {"kind": "ground_station", "label": "Ground station recording", "boards": []}},
            {"replay_id": format!("sd-only.{}", saved.id), "data_source": {"kind": "board_sd", "label": "FC SD card", "boards": ["FC"]}},
        ])
    );
    let bounds = h
        .ok(&format!("/api/recordings/{}/replay/flight", enc(&merged)))
        .await;
    assert_eq!(bounds["data_source"]["kind"], "board_sd_merged");
    assert!(bounds["upper_id"].as_i64().unwrap() > 0);
    let ctx = h.context(&merged).await;
    assert_eq!(
        ctx["data_source"]["label"],
        "FC SD card + ground station recording"
    );
    assert_eq!(
        h.context(&saved.id).await["data_source"]["kind"],
        "ground_station"
    );
    // The card's rows replay beside the station's, under their own sender.
    let rows = h
        .rows(&merged, &["FC_SD_ACCELEROMETER_SAMPLE", "GPS_DATA"])
        .await;
    assert!(rows.iter().any(|r| r["sender_id"] == "FC_SD"));
    assert!(rows.iter().any(|r| r["sender_id"] == "FC"));
}

/// A stream manager (data view, no hardware commands) lists and opens saved
/// flights and replays them; commands, SD downloads and deletions stay refused.
#[tokio::test]
async fn stream_manager_reviews_and_replays_flights_but_cannot_command() {
    let _live = thread_mode(Mode::Normal);
    let root = TestDirectory::new();
    sources::clear_cache().await;
    let state = export_state(&root.0, false).await;
    std::fs::write(
        root.0.join("auth.json"),
        json!({"anonymous": {"view_data": false}, "users": [
            {"username": "producer", "roles": ["stream_master"], "password": {"salt_b64": "", "hash_b64": ""}, "permissions": {"view_data": true}},
            {"username": "viewer", "roles": [], "password": {"salt_b64": "", "hash_b64": ""}, "permissions": {"view_data": true}}
        ]})
        .to_string(),
    )
    .unwrap();
    for name in ["producer", "viewer"] {
        sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,allowed_commands_json,created_at_ms,expires_at_ms) VALUES(?,?,'session',1,1,'[]',0,9999999999999)")
            .bind(crate::auth::session_row_key(&format!("{name}-token")))
            .bind(name)
            .execute(&state.auth_db)
            .await
            .unwrap();
    }
    let normal = mode_row("normal", "hardware", false, false);
    write_segment(
        &root.0,
        T0 - 30_000,
        &[
            (T0 - 30_000, "GS", "GS_STATION_MODE", None, Some(&normal)),
            (T0 + 2_000, "FC", "GPS_DATA", Some("[43,-78,300]"), None),
        ],
    )
    .await;
    let saved = materialize(
        &root.0,
        &capture(EventKind::Launch, "normal", "hardware", T0, T0 + 3_000),
        T0 + 30_000,
    )
    .await
    .unwrap();
    let app = crate::web::router(state.clone(), String::new());
    let call = |method: &str, uri: String, user: &str, body: Option<Value>| {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {user}-token"));
        if body.is_some() {
            request = request.header("Content-Type", "application/json");
        }
        let request = request
            .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };
    let (status, list) = call("GET", "/api/recordings/flights".into(), "producer", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["can_broadcast"], true);
    assert_eq!(list["flights"][0]["replay_id"], saved.id.as_str());
    let (_, list) = call("GET", "/api/recordings/flights".into(), "viewer", None).await;
    assert_eq!(
        list["can_broadcast"], false,
        "a plain viewer reviews but never directs"
    );
    let id = enc(&saved.id);
    let (_, snapshot) = call(
        "GET",
        format!("/api/recordings/{id}/replay"),
        "producer",
        None,
    )
    .await;
    let upper = snapshot["upper_id"].as_i64().unwrap();
    for uri in [
        "/api/recordings".to_string(),
        format!("/api/recordings/{id}/replay"),
        format!("/api/recordings/{id}/replay/flight"),
        format!("/api/recordings/{id}/replay/context"),
        format!("/api/recordings/{id}/replay/trajectory?upper_id={upper}"),
        format!("/api/recordings/{id}/manifest"),
    ] {
        let (status, body) = call("GET", uri.clone(), "producer", None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
    for (method, uri, body) in [
        ("POST", "/api/command".to_string(), Some(json!("Launch"))),
        ("POST", "/api/command".to_string(), Some(json!("Abort"))),
        ("POST", format!("/api/recordings/{id}/delete"), None),
    ] {
        let (status, body) = call(method, uri.clone(), "producer", body).await;
        assert!(
            matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
            "{method} {uri}: {status} {body}"
        );
    }
    assert!(
        saved.folder.join(CAPTURE_FILE).exists(),
        "the capture is still there"
    );
}
