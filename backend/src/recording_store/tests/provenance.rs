// Segments, capture provenance and listing.

const T0: i64 = 1_800_000_000_000;
async fn write_segment(dir: &Path, start_ms: i64, rows: &[(i64, &str)]) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{SEGMENT_PREFIX}{}.db", stamp(start_ms)));
    let (db, _) = crate::telemetry_db::open_telemetry_db(&path).await.unwrap();
    sqlx::query("INSERT INTO telemetry(timestamp_ms,data_type,sender_id,payload_json) VALUES(?,'GS_STATION_MODE','GS','{\"mode\":\"normal\",\"igt_active\":false}')")
        .bind(start_ms)
        .execute(&db)
        .await
        .unwrap();
    for (ts, ty) in rows {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,data_type,sender_id,values_json,payload_json) VALUES(?,?,'DAQ','[1.5]','[0]')")
            .bind(ts)
            .bind(ty)
            .execute(&db)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO flight_state(timestamp_ms,f_state) VALUES(?,1)")
        .bind(start_ms)
        .execute(&db)
        .await
        .unwrap();
    crate::telemetry_db::close_and_finalize_sqlite(db, &path.to_string_lossy()).await;
    path
}
fn segment(name_ms: i64, bytes: u64) -> SegmentFile {
    SegmentFile {
        name: format!("{SEGMENT_PREFIX}{}.db", stamp(name_ms)),
        path: PathBuf::from(format!("/ring/{name_ms}.db")),
        start_ms: name_ms,
        bytes,
    }
}
fn capture(kind: EventKind, start: i64, pre_s: i64, end: i64, post_s: i64) -> Capture {
    Capture {
        serial: 1,
        kind,
        key: "k".into(),
        label: "Test capture".into(),
        event_start_ms: start,
        window_start_ms: start - pre_s * 1000,
        event_end_ms: Some(end),
        post_roll_ms: post_s * 1000,
        max_end_ms: end + 3_600_000,
        result: Some("Passed: done".into()),
        operator: Some("operator".into()),
        station_mode: "normal".into(),
        provenance: Some("hardware".into()),
        details: serde_json::Value::Null,
        materializing: false,
    }
}
#[test]
fn captures_record_their_provenance_and_older_ones_read_as_unknown() {
    let store = Store::default();
    store.enable_rolling();
    let request = BeginRequest {
        kind: EventKind::Manual,
        key: "m",
        label: "Manual",
        operator: None,
        details: serde_json::Value::Null,
    };
    let _ = store.begin(request, 1_000, "hitl");
    let captures = store.captures();
    // A capture records where its data came from. The unit-test process is
    // hardware unless it runs as a testing station with the internal flight
    // model (GS_TEST_STATION_MODE=testing, GS_SIM_MODE on by default).
    let expected = if crate::flight_sim::sim_mode_enabled() {
        "internal_flight_sim"
    } else {
        "hardware"
    };
    assert_eq!(crate::firmware_sim_mode::provenance(), expected);
    assert!(
        captures
            .iter()
            .all(|c| c.provenance.as_deref() == Some(expected))
    );
    let mut old = serde_json::to_value(&captures[0]).unwrap();
    old.as_object_mut().unwrap().remove("provenance");
    let old: Capture = serde_json::from_value(old).unwrap();
    assert_eq!(old.provenance, None);
}
async fn wait_for(mut condition: impl FnMut() -> bool, what: &str) {
    for _ in 0..400 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}
async fn admin_state(root: &Path) -> Arc<AppState> {
    let state = export_state(root, true).await;
    std::fs::write(root.join("auth.json"), serde_json::json!({"anonymous":{"view_data":true},"users":[{"username":"rec-admin","roles":["admin"],"password":{"salt_b64":"","hash_b64":""},"permissions":{"view_data":true,"send_commands":true}}]}).to_string()).unwrap();
    sqlx::query("INSERT INTO auth_sessions(token,username,session_type,can_view_data,can_send_commands,created_at_ms,expires_at_ms)VALUES(?,'rec-admin','session',1,1,0,9999999999999)").bind(crate::auth::session_row_key("rec-token")).execute(&state.auth_db).await.unwrap();
    state
}
async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024 * 1024)
        .await
        .unwrap();
    assert!(
        status.is_success(),
        "{status}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}
// ---------------------------------------------------------------------------
// Identifiers and settings
// ---------------------------------------------------------------------------

#[test]
fn ids_cover_legacy_segments_captures_and_attachments_and_reject_paths() {
    assert_eq!(
        RecordingId::parse("groundstation_recording_2026-11-09_06-26-25_821.db"),
        Some(RecordingId::Legacy(
            "groundstation_recording_2026-11-09_06-26-25_821.db".into()
        ))
    );
    let segment = RecordingId::parse("rolling.segment_2026-11-20_12-00-00_000.db").unwrap();
    assert_eq!(
        segment.relative_path(),
        Path::new("recordings/rolling/segment_2026-11-20_12-00-00_000.db")
    );
    let event = RecordingId::parse("event.nitrogen_test.2026-11-20_12-00-00_000_n2.db").unwrap();
    assert_eq!(
        event.relative_path(),
        Path::new("recordings/events/nitrogen_test/2026-11-20_12-00-00_000_n2/recording.db")
    );
    let attachment = RecordingId::parse("event.launch.f1.groundstation_recording_123.db").unwrap();
    assert_eq!(
        attachment.relative_path(),
        Path::new("recordings/events/launch/f1/groundstation_recording_123.db")
    );
    assert_eq!(
        event.sibling("groundstation_recording_9.db").unwrap(),
        "event.nitrogen_test.2026-11-20_12-00-00_000_n2.groundstation_recording_9.db"
    );
    assert_eq!(
        segment.sibling("x.db"),
        None,
        "no SD derivative beside a ring segment"
    );
    for bad in [
        "../auth.db",
        "event.launch..db",
        "event.launch.a/b.db",
        "event.unknown.f.db",
        "event.launch.f.recording.db",
        "rolling.other_1.db",
        "rolling.segment_../x.db",
        "event.launch.f.g.h.db",
        "groundstation_recording_.db",
    ] {
        assert!(RecordingId::parse(bad).is_none(), "{bad}");
    }
    assert_eq!(
        segment_stamp_ms(&format!("{SEGMENT_PREFIX}{}.db", stamp(T0 + 123))),
        Some(T0 + 123)
    );
}
#[test]
fn settings_normalize_into_safe_ranges_and_keep_every_event_type() {
    let mut settings = Settings {
        ring_budget_mb: 1,
        segment_mb: 100_000,
        critical_free_mb: 1,
        warn_free_mb: 0,
        ..Default::default()
    };
    settings.events.clear();
    let settings = settings.normalized();
    assert_eq!(settings.ring_budget_mb, 256);
    assert_eq!(
        settings.segment_mb, 64,
        "a segment is at most a quarter of the ring"
    );
    assert!(settings.warn_free_mb >= settings.critical_free_mb);
    assert_eq!(settings.events.len(), EventKind::CAPTURED.len());
    let defaults = Settings::default();
    assert_eq!(
        defaults.ring_budget_mb,
        50 * 1024,
        "50 GB unless the disk fills first"
    );
    assert!(defaults.reserve_free_mb >= defaults.warn_free_mb);
    assert_eq!(defaults.policy(EventKind::Launch).pre_roll_s, 600);
    assert!(EventKind::ALL.iter().all(|k| defaults.policy(*k).auto));
    let text = serde_json::to_string(&defaults).unwrap();
    assert!(text.contains("\"nitrogen_test\""));
    assert_eq!(serde_json::from_str::<Settings>(&text).unwrap(), defaults);
}
// ---------------------------------------------------------------------------
// Ring budget, rollover and the low-disk policy
// ---------------------------------------------------------------------------

#[test]
fn ring_rollover_deletes_the_oldest_segments_down_to_the_budget() {
    let segments: Vec<_> = (0..5).map(|i| segment(T0 + i * 60_000, 100)).collect();
    let active = segments[4].path.clone();
    // 500 bytes against a 250-byte budget: the three oldest go, oldest first.
    let deleted = plan_deletions(&segments, Some(&active), None, 250, None, 0);
    assert_eq!(
        deleted,
        vec![
            segments[0].path.clone(),
            segments[1].path.clone(),
            segments[2].path.clone()
        ]
    );
    assert!(
        plan_deletions(&segments, Some(&active), None, 500, None, 0).is_empty(),
        "within budget"
    );
    // Never the active segment, even with a zero budget.
    let all = plan_deletions(&segments, Some(&active), None, 0, None, 0);
    assert_eq!(all.len(), 4);
    assert!(!all.contains(&active));
}
#[test]
fn pinned_segments_survive_rollover_until_the_capture_is_copied() {
    let segments: Vec<_> = (0..5).map(|i| segment(T0 + i * 600_000, 100)).collect();
    // A capture still needs data from inside segment 2.
    let pin = segments[2].start_ms + 120_000;
    let deleted = plan_deletions(&segments, Some(&segments[4].path), Some(pin), 0, None, 0);
    assert_eq!(
        deleted,
        vec![segments[0].path.clone(), segments[1].path.clone()],
        "no hole and no pinned data"
    );
}
#[test]
fn low_disk_shrinks_the_ring_even_under_budget_but_never_past_pins_or_active() {
    let segments: Vec<_> = (0..4).map(|i| segment(T0 + i * 600_000, 1000)).collect();
    // Within the budget, but only 500 bytes free against a 2500-byte floor.
    let deleted = plan_deletions(
        &segments,
        Some(&segments[3].path),
        None,
        1_000_000,
        Some(500),
        2_500,
    );
    assert_eq!(deleted.len(), 2);
    let pinned = plan_deletions(
        &segments,
        Some(&segments[3].path),
        Some(segments[0].start_ms),
        1_000_000,
        Some(0),
        1_000_000,
    );
    assert!(
        pinned.is_empty(),
        "a pending capture's pre-roll is never removed"
    );
}
#[tokio::test]
async fn maintenance_applies_the_disk_policy_and_never_touches_captures() {
    let root = TestDirectory::new();
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    let rolling = rolling_dir(&root.0);
    let mut paths = Vec::new();
    for i in 0..3 {
        paths.push(
            write_segment(&rolling, T0 + i * 600_000, &[(T0 + i * 600_000 + 1, "RAW")]).await,
        );
    }
    let saved = materialize(
        &root.0,
        &capture(EventKind::Fill, T0 + 10, 0, T0 + 20, 0),
        T0 + 30,
    )
    .await
    .unwrap();
    let captures_before = dir_bytes(&events_dir(&root.0));
    // Critically low disk: everything but the active segment goes.
    let deleted = maintain_ring(&state, &root.0, Some(&paths[2]), Some(0));
    assert_eq!(deleted, paths[..2].to_vec());
    let status = state.recording_store.ring_status();
    assert_eq!(status.disk, DiskState::Critical);
    assert!(
        status
            .warning
            .unwrap()
            .contains("never deleted automatically")
    );
    assert_eq!(status.segments, 1);
    assert!(saved.folder.join(CAPTURE_FILE).exists() && saved.folder.join(MANIFEST_FILE).exists());
    assert_eq!(
        dir_bytes(&events_dir(&root.0)),
        captures_before,
        "captures are outside the ring"
    );
    // Low but above the critical floor: warn only.
    maintain_ring(&state, &root.0, Some(&paths[2]), Some(1024 * MIB));
    let status = state.recording_store.ring_status();
    assert_eq!(status.disk, DiskState::Low);
    assert_eq!(status.segments, 1);
}
// ---------------------------------------------------------------------------
// Capture copies
// ---------------------------------------------------------------------------

#[tokio::test]
async fn capture_pre_roll_comes_from_older_ring_segments_with_context() {
    let root = TestDirectory::new();
    let rolling = rolling_dir(&root.0);
    // Segment A holds the pre-roll; the event starts in segment B.
    write_segment(
        &rolling,
        T0,
        &[
            (T0 + 1_000, "BEFORE_WINDOW"),
            (T0 + 50_000, "PRE_ROLL"),
            (T0 + 59_000, "PRE_ROLL"),
        ],
    )
    .await;
    write_segment(
        &rolling,
        T0 + 60_000,
        &[
            (T0 + 61_000, "EVENT"),
            (T0 + 90_000, "POST_ROLL"),
            (T0 + 200_000, "AFTER"),
        ],
    )
    .await;
    let mut c = capture(EventKind::Fill, T0 + 60_000, 20, T0 + 80_000, 15);
    c.label = "Fill / top-off #1".into();
    let saved = materialize(&root.0, &c, T0 + 300_000).await.unwrap();
    assert!(saved.folder.starts_with(events_dir(&root.0).join("fill")));
    assert!(
        saved
            .folder
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("_fill-top-off-1")
    );
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        saved.folder.join(CAPTURE_FILE).display()
    ))
    .await
    .unwrap();
    let types: Vec<String> = sqlx::query_scalar("SELECT data_type FROM telemetry ORDER BY id")
        .fetch_all(&db)
        .await
        .unwrap();
    assert_eq!(
        types,
        [
            "GS_STATION_MODE",
            "PRE_ROLL",
            "PRE_ROLL",
            "GS_STATION_MODE",
            "EVENT",
            "POST_ROLL"
        ]
    );
    let first_state: i64 =
        sqlx::query_scalar("SELECT f_state FROM flight_state ORDER BY id LIMIT 1")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(first_state, 1, "flight state in force at the window start");
    db.close().await;
    let manifest = read_manifest(&saved.folder).unwrap();
    assert_eq!(manifest.event_type, EventKind::Fill);
    assert_eq!(manifest.pre_roll_s, 20);
    assert_eq!(manifest.post_roll_s, 15);
    assert_eq!(manifest.result.as_deref(), Some("Passed: done"));
    assert_eq!(manifest.operator.as_deref(), Some("operator"));
    assert_eq!(manifest.source_segments.len(), 2);
    assert!(!manifest.pre_roll_truncated);
    assert_eq!(manifest.rows["telemetry"], 6);
    assert!(manifest.versions["groundstation_backend"].is_string());
    assert!(
        crate::telemetry_db::sqlite_sidecars_present(
            &saved.folder.join(CAPTURE_FILE).to_string_lossy()
        )
        .is_empty()
    );
}
#[tokio::test]
async fn capture_reports_a_pre_roll_the_ring_no_longer_holds() {
    let root = TestDirectory::new();
    write_segment(
        &rolling_dir(&root.0),
        T0 + 100_000,
        &[(T0 + 101_000, "EVENT")],
    )
    .await;
    let saved = materialize(
        &root.0,
        &capture(EventKind::Abort, T0 + 100_500, 600, T0 + 102_000, 0),
        T0 + 200_000,
    )
    .await
    .unwrap();
    let manifest = read_manifest(&saved.folder).unwrap();
    assert!(manifest.pre_roll_truncated);
    assert_eq!(manifest.data_from_ms, Some(T0 + 100_000));
}
#[tokio::test]
async fn capture_copies_safely_while_the_active_segment_keeps_writing() {
    let root = TestDirectory::new();
    let rolling = rolling_dir(&root.0);
    std::fs::create_dir_all(&rolling).unwrap();
    let path = rolling.join(format!("{SEGMENT_PREFIX}{}.db", stamp(T0)));
    let (writer, _) = crate::telemetry_db::open_telemetry_db(&path).await.unwrap();
    for i in 0..50 {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,data_type) VALUES(?,'LIVE')")
            .bind(T0 + i)
            .execute(&writer)
            .await
            .unwrap();
    }
    let keep_writing = {
        let writer = writer.clone();
        tokio::spawn(async move {
            for i in 50..400 {
                sqlx::query("INSERT INTO telemetry(timestamp_ms,data_type) VALUES(?,'LIVE')")
                    .bind(T0 + i)
                    .execute(&writer)
                    .await
                    .unwrap();
            }
        })
    };
    let saved = materialize(
        &root.0,
        &capture(EventKind::Manual, T0, 0, T0 + 49, 0),
        T0 + 10_000,
    )
    .await
    .unwrap();
    keep_writing.await.unwrap();
    assert_eq!(read_manifest(&saved.folder).unwrap().rows["telemetry"], 50);
    let live: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM telemetry")
        .fetch_one(&writer)
        .await
        .unwrap();
    assert_eq!(live, 400, "the writer was never blocked or rolled back");
    writer.close().await;
}
// ---------------------------------------------------------------------------
// Triggers
// ---------------------------------------------------------------------------

fn snapshot(
    kind: crate::sequence_progress::Kind,
    run: &str,
    outcome: crate::sequence_progress::Outcome,
) -> crate::sequence_progress::Snapshot {
    crate::sequence_progress::Snapshot {
        version: 1,
        key: crate::sequence_progress::RunKey {
            backend_instance: "0".repeat(32),
            reset_epoch: "0".repeat(16),
            run_id: run.into(),
        },
        revision: 1,
        kind,
        outcome,
        origin_client: Some("operator-1".into()),
        title: format!("{kind:?}"),
        message: "fixture".into(),
        current_step: None,
        next_step: None,
        steps: vec![],
        observed_age_ms: 0,
        valid_for_ms: 2000,
        cancel_allowed: false,
        cold_flow_release_allowed: false,
        notification_id: None,
        notification_timestamp_ms: None,
        reporting_error: None,
        watch_history_truncated: false,
        details_complete: true,
    }
}
#[tokio::test]
async fn captures_are_inert_until_the_ring_is_enabled() {
    let state = crate::state::tests::test_app_state().await;
    recording_store_observe_all(&state);
    assert!(state.recording_store.captures().is_empty());
}
fn recording_store_observe_all(state: &AppState) {
    use crate::sequence_progress::{Kind, Outcome};
    observe_flight_state(state, crate::types::FlightState::Launch as i64);
    observe_flight_state(state, crate::types::FlightState::Aborted as i64);
    observe_sequence(state, &snapshot(Kind::Fill, "fill-run", Outcome::Running));
}
