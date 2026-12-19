// Sequence, launch and Abort capture triggers.

#[tokio::test]
async fn each_station_sequence_run_gets_its_own_capture_with_result() {
    use crate::sequence_progress::{Kind, Outcome};
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    for (kind, run, expected) in [
        (Kind::Fill, "a1", EventKind::Fill),
        (Kind::NitrogenTest, "a2", EventKind::NitrogenTest),
        (Kind::ValveSelfTest, "a3", EventKind::ValveSelfTest),
        (Kind::Turbocharge, "a4", EventKind::Turbocharge),
        (Kind::ColdFlow, "a5", EventKind::ColdFlow),
        (Kind::IgniterSequence, "a6", EventKind::Igniter),
        (Kind::ContinueFillSequence, "a7", EventKind::Fill),
    ] {
        observe_sequence(&state, &snapshot(kind, run, Outcome::Running));
        observe_sequence(&state, &snapshot(kind, run, Outcome::Running));
        assert!(state.recording_store.is_open(expected, run), "{kind:?}");
        observe_sequence(&state, &snapshot(kind, run, Outcome::Passed));
        assert!(!state.recording_store.is_open(expected, run));
        let c = state
            .recording_store
            .captures()
            .into_iter()
            .find(|c| c.key == run)
            .unwrap();
        assert_eq!(c.kind, expected);
        assert_eq!(c.result.as_deref(), Some("Passed: fixture"));
        assert_eq!(c.operator.as_deref(), Some("operator-1"));
        let policy = Settings::default().policy(expected);
        assert_eq!(
            c.event_start_ms - c.window_start_ms,
            i64::from(policy.pre_roll_s) * 1000
        );
        assert_eq!(c.post_roll_ms, i64::from(policy.post_roll_s) * 1000);
    }
    assert_eq!(
        state.recording_store.captures().len(),
        7,
        "one capture per run, never duplicated"
    );
    // A run seen only at its end still gets a capture; a cancelled run says so.
    observe_sequence(
        &state,
        &snapshot(Kind::NitrogenTest, "late", Outcome::Cancelled),
    );
    let late = state
        .recording_store
        .captures()
        .into_iter()
        .find(|c| c.key == "late")
        .unwrap();
    assert_eq!(late.result.as_deref(), Some("Cancelled: fixture"));
    assert_eq!(
        state.recording_status_snapshot().captures.len(),
        8,
        "clients see captures in progress"
    );
}
/// The capture kind a flight opens in the process's station mode.
fn flight_capture_kind() -> EventKind {
    if crate::runtime_mode::is_hitl() {
        EventKind::Hitl
    } else {
        EventKind::Launch
    }
}
#[tokio::test]
async fn launch_and_abort_triggers_follow_the_flight_state() {
    use crate::types::FlightState as F;
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    // The station mode decides the flight capture: HITL runs are kept apart
    // from real launches. The suite runs under every GS_TEST_STATION_MODE.
    let flight = flight_capture_kind();
    observe_flight_state(&state, F::Armed as i64);
    assert!(
        state.recording_store.captures().is_empty(),
        "arming alone is not a launch"
    );
    observe_flight_state(&state, F::Launch as i64);
    observe_flight_state(&state, F::InFlight as i64);
    assert!(state.recording_store.is_open(flight, "flight"));
    assert_eq!(
        state.recording_store.captures().len(),
        1,
        "one flight capture, of the mode's kind only"
    );
    let launch = &state.recording_store.captures()[0];
    assert_eq!(launch.kind, flight);
    let pre_roll_ms = i64::from(Settings::default().policy(flight).pre_roll_s) * 1000;
    assert_eq!(launch.event_start_ms - launch.window_start_ms, pre_roll_ms);
    if flight == EventKind::Launch {
        assert_eq!(pre_roll_ms, 600_000, "ten-minute pre-roll covers arming");
    }
    observe_flight_state(&state, F::Landed as i64);
    assert!(!state.recording_store.is_open(flight, "flight"));
    assert_eq!(
        state.recording_store.captures()[0].result.as_deref(),
        Some("Landed")
    );
    // Abort: always captured, open while aborted.
    observe_flight_state(&state, F::Aborted as i64);
    assert!(state.recording_store.is_open(EventKind::Abort, "abort"));
    observe_flight_state(&state, F::Idle as i64);
    assert!(!state.recording_store.is_open(EventKind::Abort, "abort"));
    // An abort during flight ends the launch capture too.
    observe_flight_state(&state, F::Launch as i64);
    observe_flight_state(&state, F::Aborted as i64);
    let kinds: Vec<_> = state
        .recording_store
        .captures()
        .iter()
        .map(|c| (c.kind, c.result.clone()))
        .collect();
    assert!(
        kinds.contains(&(flight, Some("Aborted".into()))),
        "{kinds:?}"
    );
    assert!(state.recording_store.is_open(EventKind::Abort, "abort"));
}
#[tokio::test]
async fn disabled_auto_capture_and_max_duration_are_honoured() {
    use crate::types::FlightState as F;
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    let mut settings = Settings::default();
    settings.events.get_mut(&EventKind::Abort).unwrap().auto = false;
    state.recording_store.set_settings(settings);
    observe_flight_state(&state, F::Aborted as i64);
    assert!(state.recording_store.captures().is_empty());
    let store = &state.recording_store;
    store.begin(
        BeginRequest {
            kind: EventKind::GroundTest,
            key: "igt",
            label: "IGT",
            operator: None,
            details: serde_json::Value::Null,
        },
        T0,
        "integrated_ground_test",
    );
    assert!(store.due(T0 + 1000).is_empty());
    let due = store.due(T0 + 8 * 3_600_000 + FLUSH_GRACE_MS);
    assert_eq!(due.len(), 1);
    assert_eq!(
        due[0].result.as_deref(),
        Some("Maximum capture duration reached")
    );
    assert!(store.due(T0 + 9 * 3_600_000).is_empty(), "handed out once");
}
#[tokio::test]
async fn manual_snapshot_api_saves_a_labelled_protected_capture() {
    let root = TestDirectory::new();
    let state = admin_state(&root.0).await;
    let app = crate::recording_export::routes().with_state(state.clone());
    let request = || {
        Request::post("/api/recordings/snapshot")
            .header("content-type", "application/json")
            .header("authorization", "Bearer rec-token")
            .body(Body::from(r#"{"label":"Leak check","before_s":30}"#))
            .unwrap()
    };
    assert_eq!(
        app.clone().oneshot(request()).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "no ring, no snapshot"
    );
    state.recording_store.enable_rolling();
    let now = now_ms();
    write_segment(
        &rolling_dir(&root.0),
        now - 60_000,
        &[(now - 20_000, "SNAP"), (now - 50_000, "TOO_OLD")],
    )
    .await;
    let response = body_json(app.clone().oneshot(request()).await.unwrap()).await;
    assert_eq!(response["label"], "Leak check");
    let c = &state.recording_store.captures()[0];
    assert_eq!(
        (c.kind, c.event_start_ms - c.window_start_ms),
        (EventKind::Manual, 30_000)
    );
    assert_eq!(c.operator.as_deref(), Some("rec-admin"));
    tokio::time::sleep(Duration::from_millis(FLUSH_GRACE_MS as u64 + 100)).await;
    let results = run_due(&state, &root.0).await;
    assert_eq!(results.len(), 1);
    let saved = results.into_iter().next().unwrap().unwrap();
    let manifest = read_manifest(&saved.folder).unwrap();
    assert_eq!(manifest.label, "Leak check");
    assert_eq!(
        manifest.rows["telemetry"], 2,
        "context row + the one row in the window"
    );
    assert!(state.recording_store.captures().is_empty());
    assert!(
        state
            .notifications_snapshot()
            .iter()
            .any(|n| n.message.contains("Saved Manual snapshot capture"))
    );
}
// ---------------------------------------------------------------------------
// Export, replay, listing, deletion, legacy migration
// ---------------------------------------------------------------------------

#[tokio::test]
async fn capture_round_trips_through_csv_replay_report_listing_and_admin_delete() {
    let root = TestDirectory::new();
    let state = admin_state(&root.0).await;
    state.recording_store.enable_rolling();
    write_segment(
        &rolling_dir(&root.0),
        T0,
        &[(T0 + 1_000, "ATTITUDE"), (T0 + 2_000, "ATTITUDE")],
    )
    .await;
    let saved = materialize(
        &root.0,
        &capture(EventKind::Launch, T0 + 1_500, 1, T0 + 2_500, 0),
        T0 + 5_000,
    )
    .await
    .unwrap();
    // A legacy recording made before the ring existed.
    let legacy = "groundstation_recording_2026-11-09_06-26-25_821.db";
    let (db, _) = crate::telemetry_db::open_telemetry_db(&root.0.join(legacy))
        .await
        .unwrap();
    sqlx::query("INSERT INTO telemetry(timestamp_ms,data_type) VALUES(5,'LEGACY_ROW')")
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
    let app = crate::recording_export::routes().with_state(state.clone());
    let get = |uri: String| {
        Request::get(uri)
            .header("authorization", "Bearer rec-token")
            .body(Body::empty())
            .unwrap()
    };

    // CSV export of the capture.
    let response = app
        .clone()
        .oneshot(get(format!("/api/recordings/{}/csv", saved.id)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let csv = String::from_utf8(
        to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(csv.matches("ATTITUDE").count(), 2, "{csv}");
    // Replay of the capture.
    let replay = body_json(
        app.clone()
            .oneshot(get(format!("/api/recordings/{}/replay", saved.id)))
            .await
            .unwrap(),
    )
    .await;
    assert!(replay.is_object());
    // Raw file and manifest downloads.
    let response = app
        .clone()
        .oneshot(get(format!("/api/recordings/{}/file", saved.id)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1 << 24).await.unwrap();
    assert!(bytes.starts_with(b"SQLite format 3\0"));
    let manifest = body_json(
        app.clone()
            .oneshot(get(format!("/api/recordings/{}/manifest", saved.id)))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(manifest["event_type"], "launch");

    // The legacy recording is still listed, resolvable and exportable.
    let list = body_json(
        app.clone()
            .oneshot(get("/api/recordings".into()))
            .await
            .unwrap(),
    )
    .await;
    let kinds: Vec<(String, String)> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["id"].as_str().unwrap().to_owned(),
                r["kind"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert!(
        kinds.contains(&(legacy.to_owned(), "legacy".into())),
        "{kinds:?}"
    );
    assert!(kinds.contains(&(saved.id.clone(), "capture".into())));
    assert!(
        kinds
            .iter()
            .any(|(id, kind)| id.starts_with("rolling.segment_") && kind == "rolling")
    );
    let response = app
        .clone()
        .oneshot(get(format!("/api/recordings/{legacy}/csv")))
        .await
        .unwrap();
    let csv = String::from_utf8(
        to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(csv.contains("LEGACY_ROW"));

    // The recordings page listing.
    let store = body_json(
        app.clone()
            .oneshot(get("/api/recordings/store".into()))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(store["always_on"], true);
    assert_eq!(store["is_admin"], true);
    assert_eq!(store["groups"][0]["event_type"], "launch");
    assert_eq!(store["groups"][0]["captures"][0]["id"], saved.id.as_str());
    assert_eq!(
        store["groups"][0]["captures"][0]["manifest"]["label"],
        "Test capture"
    );
    assert_eq!(store["legacy"][0]["id"], legacy);
    assert!(store["settings"]["events"]["fill"]["pre_roll_s"].is_number());

    // Date-range CSV reads the ring and legacy files, never duplicate captures.
    let response = app
        .clone()
        .oneshot(get(format!(
            "/api/recordings/csv?start_ms={}&end_ms={}",
            T0,
            T0 + 10_000
        )))
        .await
        .unwrap();
    let csv = String::from_utf8(
        to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert_eq!(csv.matches("ATTITUDE").count(), 2, "{csv}");

    // Segments are never deleted by hand; captures only by an administrator.
    let segment_id = kinds
        .iter()
        .find(|(_, k)| k == "rolling")
        .unwrap()
        .0
        .clone();
    let del = |uri: String, auth: bool| {
        let mut b = Request::delete(uri);
        if auth {
            b = b.header("authorization", "Bearer rec-token");
        }
        b.body(Body::empty()).unwrap()
    };
    assert_eq!(
        app.clone()
            .oneshot(del(format!("/api/recordings/{segment_id}"), true))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        app.clone()
            .oneshot(del(format!("/api/recordings/{}", saved.id), false))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    // A launch capture is protected: refused until the caller confirms it.
    assert_eq!(
        app.clone()
            .oneshot(del(format!("/api/recordings/{}", saved.id), true))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    assert!(saved.folder.exists());
    assert_eq!(
        app.clone()
            .oneshot(del(format!("/api/recordings/{}?protected=1", saved.id), true))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(!saved.folder.exists());
    assert!(
        state
            .notifications_snapshot()
            .iter()
            .any(|n| n.message.contains("deleted by rec-admin"))
    );
}
#[tokio::test]
async fn settings_api_is_admin_only_and_persists_normalized_values() {
    let root = TestDirectory::new();
    let state = admin_state(&root.0).await;
    let app = crate::recording_export::routes().with_state(state.clone());
    let mut settings = Settings::default();
    settings.ring_budget_mb = 8192;
    settings
        .events
        .get_mut(&EventKind::Fill)
        .unwrap()
        .pre_roll_s = 300;
    let put = |auth: bool| {
        let mut b =
            Request::put("/api/recordings/settings").header("content-type", "application/json");
        if auth {
            b = b.header("authorization", "Bearer rec-token");
        }
        b.body(Body::from(serde_json::to_string(&settings).unwrap()))
            .unwrap()
    };
    assert_eq!(
        app.clone().oneshot(put(false)).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    body_json(app.clone().oneshot(put(true)).await.unwrap()).await;
    assert_eq!(load_settings(&root.0).ring_budget_mb, 8192);
    assert_eq!(
        state
            .recording_store
            .settings()
            .policy(EventKind::Fill)
            .pre_roll_s,
        300
    );
}
// ---------------------------------------------------------------------------
// The DB actor: always on, rotation, triggers, restart recovery
// ---------------------------------------------------------------------------

fn telemetry(ts: i64, ty: &str) -> DbQueueItem {
    DbQueueItem::Write(DbWrite::Telemetry {
        timestamp_ms: ts,
        source_timestamp_ms: None,
        data_type: ty.into(),
        sender_id: "DAQ".into(),
        values_json: Some("[1]".into()),
        payload_json: "[1]".into(),
    })
}
/// The station's countdown, as the accepted Launch starts it.
fn start_countdown(state: &AppState) {
    state.set_launch_clock(crate::state::launch_countdown_clock(now_ms()));
}
fn ignite(state: &AppState) {
    state.set_launch_clock(crate::telemetry_db::LaunchClockMsg {
        kind: crate::telemetry_db::LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(now_ms()),
        duration_ms: None,
    });
}
fn flight_capture(state: &AppState) -> Capture {
    let captures: Vec<Capture> = state
        .recording_store
        .captures()
        .into_iter()
        .filter(|c| c.key == FLIGHT_KEY)
        .collect();
    assert_eq!(captures.len(), 1, "exactly one launch capture");
    captures[0].clone()
}
fn mark_flight_computer_heard(state: &AppState) {
    state
        .board_status
        .lock()
        .unwrap()
        .get_mut(&crate::types::Board::FlightComputer)
        .unwrap()
        .last_seen_instant = Some(std::time::Instant::now());
}
#[tokio::test]
async fn a_launch_with_no_flight_state_source_is_captured_from_the_countdown() {
    use crate::station_mode::Mode;
    use crate::types::FlightState as F;
    for (mode, kind) in [
        (Mode::TestFire, EventKind::Launch),
        (Mode::Hitl, EventKind::Hitl),
    ] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let state = crate::state::tests::test_app_state().await;
        state.recording_store.enable_rolling();
        // No FC on the network and no FLIGHT_STATE Launch: the countdown opens it.
        start_countdown(&state);
        let c = flight_capture(&state);
        assert_eq!(c.kind, kind, "{mode:?}: the mode's kind, as today");
        assert!(c.event_end_ms.is_none());
        assert_eq!(c.details["trigger"], LAUNCH_CLOCK_TRIGGER);
        let clock = state.launch_clock_snapshot();
        assert_eq!(
            c.details["launch_clock_t0_ms"],
            serde_json::json!(crate::telemetry_task::launch_clock_t0_ms(&clock))
        );
        // The same pre-roll as a flight-state capture: the lead-up is in it.
        let policy = Settings::default().policy(kind);
        assert_eq!(
            c.event_start_ms - c.window_start_ms,
            i64::from(policy.pre_roll_s) * 1000
        );
        assert_eq!(c.post_roll_ms, i64::from(policy.post_roll_s) * 1000);
        // An FC reporting Launch afterwards joins it: no second capture.
        observe_flight_state(&state, F::Launch as i64);
        observe_flight_state(&state, F::InFlight as i64);
        ignite(&state);
        assert_eq!(flight_capture(&state).serial, c.serial);
        // It has no flight state to return to idle: a stray Idle row keeps it.
        observe_flight_state(&state, F::Idle as i64);
        assert!(state.recording_store.is_open(kind, FLIGHT_KEY));
        // The T-clock reset (Reset all boards) ends it; it is saved.
        state.reset_launch_clock();
        let c = flight_capture(&state);
        assert!(c.event_end_ms.is_some());
        assert_eq!(c.result.as_deref(), Some("Launch clock reset"));
    }
}
#[tokio::test]
async fn a_cancelled_countdown_ends_and_keeps_its_capture_and_an_abort_ends_it_too() {
    use crate::types::FlightState as F;
    let _mode =
        crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::TestFire);
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    start_countdown(&state);
    state.reset_launch_clock();
    let c = flight_capture(&state);
    assert_eq!(c.result.as_deref(), Some("Countdown cancelled before T0"));
    assert!(c.post_roll_ms > 0, "saved with its post-roll, never discarded");
    // A relaunch in the post-roll reopens the same capture, as a flight state
    // does (an accepted Launch confirms the new launch cycle first).
    state.confirm_new_launch_cycle();
    start_countdown(&state);
    assert_eq!(
        state.launch_clock_snapshot().kind,
        crate::telemetry_db::LaunchClockKind::TMinus
    );
    let again = flight_capture(&state);
    assert_eq!(again.serial, c.serial);
    assert!(again.event_end_ms.is_none());
    // An Abort ends it like any launch capture.
    observe_flight_state(&state, F::Aborted as i64);
    let aborted = flight_capture(&state);
    assert_eq!(aborted.result.as_deref(), Some("Aborted"));
    assert!(state.recording_store.is_open(EventKind::Abort, "abort"));
}
#[tokio::test]
async fn a_flight_state_source_keeps_the_launch_capture_as_it_was() {
    use crate::types::FlightState as F;
    for mode in [
        crate::station_mode::Mode::TestFire,
        crate::station_mode::Mode::Hitl,
        crate::station_mode::Mode::Normal,
    ] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        // The station's own Launch (or the FC's, both move the local state)
        // starts the clock first and its FLIGHT_STATE row opens the capture.
        let state = crate::state::tests::test_app_state().await;
        state.recording_store.enable_rolling();
        state.set_preexisting_flight_state_for_test(F::Launch);
        assert_ne!(
            state.launch_clock_snapshot().kind,
            crate::telemetry_db::LaunchClockKind::Idle,
            "{mode:?}"
        );
        assert!(
            state.recording_store.captures().is_empty(),
            "{mode:?}: the clock leaves it to the flight state"
        );
        observe_flight_state(&state, F::Launch as i64);
        let c = flight_capture(&state);
        assert_eq!(c.details["trigger_flight_state"], F::Launch as i64);
        assert!(c.details.get("trigger").is_none());
        ignite(&state);
        // The clock never ends a flight-state capture; its flight state does.
        state.reset_launch_clock();
        assert!(flight_capture(&state).event_end_ms.is_none());
        observe_flight_state(&state, F::Landed as i64);
        assert_eq!(flight_capture(&state).result.as_deref(), Some("Landed"));
    }
    // An FC on the network reports Launch itself: the countdown waits for it.
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    mark_flight_computer_heard(&state);
    start_countdown(&state);
    assert!(state.recording_store.captures().is_empty());
    observe_flight_state(&state, F::Launch as i64);
    assert_eq!(
        flight_capture(&state).details["trigger_flight_state"],
        F::Launch as i64
    );
    // One that is heard but never reports a flight state by T+ is no source.
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    mark_flight_computer_heard(&state);
    start_countdown(&state);
    assert!(state.recording_store.captures().is_empty());
    ignite(&state);
    let c = flight_capture(&state);
    assert_eq!(c.kind, EventKind::Hitl);
    assert_eq!(c.details["trigger"], LAUNCH_CLOCK_TRIGGER);
}
#[tokio::test]
async fn a_countdown_left_at_t_minus_past_t0_still_ends_its_capture() {
    // HITL with no FC and no Valve Board: the clock goes T- and, with no
    // pilot-open report, never moves to T+; it stays T- until a T-clock reset,
    // also across a station restart.
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let countdown = crate::state::LAUNCH_COUNTDOWN_DURATION_MS;
    // A reset after T0 is the end of a launch, not a cancelled countdown.
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    state.set_launch_clock(crate::state::launch_countdown_clock(
        now_ms() - countdown - 20_000,
    ));
    resume_launch_clock_capture(&state);
    assert!(state.recording_store.is_open(EventKind::Hitl, FLIGHT_KEY));
    state.reset_launch_clock();
    assert_eq!(
        flight_capture(&state).result.as_deref(),
        Some("Launch clock reset")
    );
    // Never reset: the capture task's tick ends it a bounded time after T0.
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    let t0 = now_ms() - LAUNCH_CLOCK_CAPTURE_AFTER_T0_MS + 2_000;
    state.set_launch_clock(crate::state::launch_countdown_clock(t0 - countdown));
    resume_launch_clock_capture(&state);
    assert!(state.recording_store.is_open(EventKind::Hitl, FLIGHT_KEY));
    let state_late = crate::state::tests::test_app_state().await;
    state_late.recording_store.enable_rolling();
    state_late.set_launch_clock(crate::state::launch_countdown_clock(
        now_ms() - countdown - LAUNCH_CLOCK_CAPTURE_AFTER_T0_MS,
    ));
    assert_eq!(
        crate::telemetry_db::LaunchClockKind::TMinus,
        state_late.launch_clock_snapshot().kind
    );
    resume_launch_clock_capture(&state_late);
    let c = flight_capture(&state_late);
    assert_eq!(
        c.result.as_deref(),
        Some("5 minutes after T0 (no flight state to end it)")
    );
    assert!(c.event_end_ms.is_some() && c.post_roll_ms > 0);
    // The clock itself is untouched.
    assert_eq!(
        state_late.launch_clock_snapshot().kind,
        crate::telemetry_db::LaunchClockKind::TMinus
    );
    // A later reset of the clock changes nothing more.
    state_late.reset_launch_clock();
    assert_eq!(flight_capture(&state_late).serial, c.serial);
    assert_eq!(flight_capture(&state_late).result, c.result);
}
/// The accepted Launch press as the send path reports it (after the send).
fn press_launch(state: &AppState) {
    state.set_launch_indicator_latched(true);
    observe_launch_press(state);
}
#[tokio::test]
async fn a_hitl_launch_press_opens_the_run_capture_at_once_and_the_countdown_joins_it() {
    use crate::types::FlightState as F;
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    // With and without an FC on the network: before, an FC heard at T- left
    // the capture to its flight state, and nothing opened at the press.
    for fc_heard in [false, true] {
        let state = crate::state::tests::test_app_state().await;
        state.recording_store.enable_rolling();
        if fc_heard {
            mark_flight_computer_heard(&state);
        }
        press_launch(&state);
        assert_eq!(
            state.launch_clock_snapshot().kind,
            crate::telemetry_db::LaunchClockKind::Idle,
            "recording only: the press itself leaves the clock alone"
        );
        let c = flight_capture(&state);
        assert_eq!(c.kind, EventKind::Hitl);
        assert!(c.event_end_ms.is_none());
        assert_eq!(c.details["trigger"], LAUNCH_PRESS_TRIGGER);
        assert!(c.details.get("launch_clock").is_none());
        // The usual pre-roll, post-roll and maximum: the lead-up is in it.
        let policy = Settings::default().policy(EventKind::Hitl);
        assert_eq!(
            c.event_start_ms - c.window_start_ms,
            i64::from(policy.pre_roll_s) * 1000
        );
        assert_eq!(c.post_roll_ms, i64::from(policy.post_roll_s) * 1000);
        // Board SD files and the burn report follow it like any HITL capture.
        let open = crate::board_upload::open_captures(&state);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].kind, EventKind::Hitl);
        assert_eq!(open[0].window_start_ms, c.window_start_ms);
        // A second press (or a repeated report) opens nothing more.
        press_launch(&state);
        assert_eq!(flight_capture(&state).serial, c.serial);
        // The countdown, T+ and the FC's flight states join it.
        start_countdown(&state);
        let joined = flight_capture(&state);
        assert_eq!(joined.serial, c.serial, "fc_heard={fc_heard}");
        assert_eq!(joined.details["trigger"], LAUNCH_PRESS_TRIGGER);
        let clock = state.launch_clock_snapshot();
        assert_eq!(
            joined.details["launch_clock_t0_ms"],
            serde_json::json!(crate::telemetry_task::launch_clock_t0_ms(&clock)),
            "the countdown's T0 is kept with it"
        );
        observe_flight_state(&state, F::Launch as i64);
        observe_flight_state(&state, F::InFlight as i64);
        ignite(&state);
        assert_eq!(flight_capture(&state).serial, c.serial);
        assert_eq!(state.recording_store.captures().len(), 1);
        // No flight state to return to idle: a stray Idle row keeps it.
        observe_flight_state(&state, F::Idle as i64);
        resume_launch_clock_capture(&state);
        assert!(state.recording_store.is_open(EventKind::Hitl, FLIGHT_KEY));
        // The T-clock reset ends it; it is saved.
        state.reset_launch_clock();
        let c = flight_capture(&state);
        assert_eq!(c.result.as_deref(), Some("Launch clock reset"));
        assert!(c.post_roll_ms > 0);
    }
}
#[tokio::test]
async fn a_hitl_press_capture_waits_for_the_countdown_until_the_launch_is_reset() {
    use crate::types::FlightState as F;
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    press_launch(&state);
    // The Valve Board has not started its sequence yet: the idle clock and
    // Idle rows keep it open.
    observe_flight_state(&state, F::Idle as i64);
    resume_launch_clock_capture(&state);
    assert!(state.recording_store.is_open(EventKind::Hitl, FLIGHT_KEY));
    // Reset all boards clears the launch latch (the clock was never started).
    state.reset_launch_clock();
    resume_launch_clock_capture(&state);
    assert!(state.recording_store.is_open(EventKind::Hitl, FLIGHT_KEY));
    state.set_launch_indicator_latched(false);
    resume_launch_clock_capture(&state);
    let c = flight_capture(&state);
    assert_eq!(
        c.result.as_deref(),
        Some("Launch reset before the countdown started")
    );
    assert!(c.post_roll_ms > 0, "saved, never discarded");
    // An Abort ends a press capture like any launch capture.
    let state = crate::state::tests::test_app_state().await;
    state.recording_store.enable_rolling();
    press_launch(&state);
    observe_flight_state(&state, F::Aborted as i64);
    assert_eq!(flight_capture(&state).result.as_deref(), Some("Aborted"));
}
#[tokio::test]
async fn a_hitl_press_joins_a_capture_already_open_and_other_modes_ignore_the_press() {
    use crate::types::FlightState as F;
    {
        let _mode =
            crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
        let state = crate::state::tests::test_app_state().await;
        state.recording_store.enable_rolling();
        observe_flight_state(&state, F::Launch as i64);
        let c = flight_capture(&state);
        press_launch(&state);
        let after = flight_capture(&state);
        assert_eq!(after.serial, c.serial, "no second capture");
        assert_eq!(after.details, c.details, "the open capture is left as it was");
    }
    for mode in [
        crate::station_mode::Mode::TestFire,
        crate::station_mode::Mode::Normal,
    ] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let state = crate::state::tests::test_app_state().await;
        state.recording_store.enable_rolling();
        press_launch(&state);
        assert!(
            state.recording_store.captures().is_empty(),
            "{mode:?}: the press opens nothing; the flight state or countdown does, as before"
        );
        start_countdown(&state);
        assert_eq!(
            flight_capture(&state).details["trigger"],
            LAUNCH_CLOCK_TRIGGER,
            "{mode:?}"
        );
    }
}
