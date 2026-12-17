use super::{DegradedReadout, publish_degraded, publish_readout};
use crate::alert_conditions::{BoardKey, ConditionState, Key, Severity, Snapshot};
use crate::state::AppState;
use crate::web::command_dispatch_tests::preauth_fixture;

#[tokio::test]
async fn published_old_reading_and_verified_outage_group_once_across_identical_ticks() {
    let (dir, mut state, mut queued, _) = preauth_fixture().await;
    let mut journal =
        crate::alert_condition_runtime::fixture_journal::FixtureJournal::attach(&mut state, &dir.0)
            .await;
    {
        let mut runtime = state.gse.lock().unwrap();
        runtime.test_now_ms = Some(1_000_000);
        let mut monitor = runtime.overpressure.lock();
        monitor.last_sample_at = Some(1);
        monitor.last_valid = Some(crate::gse::Sample {
            at_ms: 1,
            value: 0.0,
        });
    }
    board(&state, BoardKey::Vb, ConditionState::Active, 20);
    publish_degraded(&state);
    journal.flush(&state).await;
    let first = state.alert_conditions.snapshot();
    assert!(
        first.complete,
        "the real journal fixture must confirm published transitions"
    );
    assert!(first.persistence_error.is_none());
    assert!(first.awaiting_evidence.is_empty());
    let error_id = active_id(&first, Key::TankOverpressureProtectionDegraded);
    let outage_id = active_id(&first, Key::BoardOffline(BoardKey::Vb));
    let serialized = serde_json::to_value(&first).unwrap();
    let records = serialized["records"].as_array().unwrap();
    let row = records
        .iter()
        .find(|row| row["occurrence_id"] == error_id)
        .unwrap();
    assert_eq!(row["state"], "active");
    assert_eq!(row["severity"], "error");
    assert_eq!(row["cause_id"], "board_offline:VB");
    assert_eq!(
        target(&first, &error_id).unwrap().outage_occurrence_id,
        outage_id
    );
    assert!(first.active_display_occurrence_ids.contains(&error_id));
    assert!(!first.active_display_occurrence_ids.contains(&outage_id));
    publish_degraded(&state);
    journal.flush(&state).await;
    assert_eq!(
        state.alert_conditions.snapshot(),
        first,
        "unchanged observations must not journal another transition"
    );
    assert!(matches!(
        queued.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    if let Some(path) = std::env::var_os("GS_BENCH_OUTAGE_SNAPSHOT") {
        std::fs::write(
            std::path::Path::new(&path).with_extension("publisher.json"),
            serde_json::to_vec_pretty(&first).unwrap(),
        )
        .unwrap();
    }
}

fn board(state: &AppState, board: BoardKey, status: ConditionState, at: i64) {
    crate::alert_condition_runtime::observe(
        state,
        Key::BoardOffline(board),
        status,
        "Bench connection".into(),
        at,
    );
}

/// The station hears the Valve Board (its link view), so only a board_offline
/// row can link the readout to an outage.
fn hear_vb(state: &AppState) {
    state.network_health.lock().unwrap().observe(
        "VB",
        std::time::Instant::now(),
        crate::telemetry_task::get_current_timestamp_ms(),
    );
}

/// A changed reason replaces the published one only after it held: report,
/// wait out the hold on the GSE clock, report again.
fn settled_report(state: &AppState, message: &str, stale: bool) {
    received_report(state, message, stale);
    {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.test_now_ms.unwrap_or(1_000_000);
        rt.test_now_ms = Some(now + super::REASON_HOLD_MS + 1);
    }
    received_report(state, message, stale);
}

fn received_report(state: &AppState, message: &str, stale: bool) {
    publish_readout(
        state,
        Some(DegradedReadout {
            message: message.into(),
            missing_fresh_reading: stale,
        }),
    );
}

fn active_id(snapshot: &Snapshot, key: Key) -> String {
    snapshot
        .records
        .iter()
        .find(|r| r.key == key.wire() && r.state == ConditionState::Active)
        .unwrap()
        .occurrence_id
        .clone()
}

fn target<'a>(
    snapshot: &'a Snapshot,
    id: &str,
) -> Option<&'a crate::alert_conditions::OutageAckTarget> {
    snapshot
        .outage_ack_targets
        .iter()
        .find(|link| link.condition_occurrence_id == id)
}

#[tokio::test]
async fn readout_publisher_links_only_the_matching_observed_board_and_keeps_the_error_visible() {
    let (_dir, state, _unused, _headers) = preauth_fixture().await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let input = Key::TankOverpressureProtectionDegraded;
    hear_vb(&state);
    board(&state, BoardKey::Daq, ConditionState::Active, 20);
    received_report(&state, "Bench input has no recent reading.", true);
    let view = state.alert_conditions.snapshot();
    let error_id = active_id(&view, input);
    assert!(
        target(&view, &error_id).is_none(),
        "different board must stay separate"
    );
    board(&state, BoardKey::Vb, ConditionState::Active, 25);
    let view = state.alert_conditions.snapshot();
    let outage_id = active_id(&view, Key::BoardOffline(BoardKey::Vb));
    let link = target(&view, &error_id).unwrap();
    assert_eq!(
        (&link.outage_occurrence_id, &link.outage_authority),
        (&outage_id, &view.authority)
    );
    assert_eq!(link.source, "VB");
    assert!(view.active_display_occurrence_ids.contains(&error_id));
    assert!(!view.active_display_occurrence_ids.contains(&outage_id));
    assert!(
        view.active_display_occurrence_ids
            .contains(&active_id(&view, Key::BoardOffline(BoardKey::Daq)))
    );
    let error = view
        .records
        .iter()
        .find(|r| r.occurrence_id == error_id)
        .unwrap();
    let warning = view
        .records
        .iter()
        .find(|r| r.occurrence_id == outage_id)
        .unwrap();
    assert_eq!(
        (error.severity, warning.severity),
        (Severity::Error, Severity::Warning)
    );
    assert_eq!(error.cause_id.as_deref(), Some("board_offline:VB"));
    let durable = view.journal_records();
    assert_eq!(
        durable
            .iter()
            .find(|r| r.occurrence_id == error_id)
            .unwrap()
            .cause_id
            .as_deref(),
        Some(input.wire().as_str())
    );
    if let Some(path) = std::env::var_os("GS_BENCH_OUTAGE_SNAPSHOT") {
        std::fs::write(path, serde_json::to_vec_pretty(&view).unwrap()).unwrap();
    }
}

#[tokio::test]
async fn reason_or_connection_changes_drop_the_review_link_without_clearing_the_existing_error() {
    let (_dir, state, _unused, _headers) = preauth_fixture().await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let input = Key::TankOverpressureProtectionDegraded;
    let vb = Key::BoardOffline(BoardKey::Vb);
    board(&state, BoardKey::Vb, ConditionState::Active, 10);
    received_report(&state, "Bench reading unavailable.", true);
    let initial = state.alert_conditions.snapshot();
    let error_id = active_id(&initial, input);
    let original_outage = active_id(&initial, vb);
    assert!(target(&initial, &error_id).is_some());
    // Identical wording with different typed evidence cannot inherit the board note.
    settled_report(&state, "Bench reading unavailable.", false);
    let independent = state.alert_conditions.snapshot();
    assert_eq!(active_id(&independent, input), error_id);
    assert!(target(&independent, &error_id).is_none());
    assert_eq!(
        independent
            .records
            .iter()
            .find(|r| r.occurrence_id == error_id)
            .unwrap()
            .cause_id
            .as_deref(),
        Some(input.wire().as_str())
    );
    assert!(
        independent
            .active_display_occurrence_ids
            .contains(&original_outage)
    );
    assert!(
        independent
            .active_display_occurrence_ids
            .contains(&error_id)
    );
    settled_report(&state, "Independent bench quality report.", false);
    let revised = state.alert_conditions.snapshot();
    assert!(
        revised.records.iter().any(
            |r| r.occurrence_id == error_id && r.message == "Independent bench quality report."
        )
    );
    board(&state, BoardKey::Vb, ConditionState::Resolved, 20);
    hear_vb(&state);
    settled_report(&state, "Bench reading unavailable.", true);
    let online = state.alert_conditions.snapshot();
    assert!(target(&online, &error_id).is_none());
    assert_eq!(
        online
            .records
            .iter()
            .find(|r| r.occurrence_id == error_id)
            .unwrap()
            .cause_id
            .as_deref(),
        Some(input.wire().as_str())
    );
    assert!(online.active_display_occurrence_ids.contains(&error_id));
    board(&state, BoardKey::Vb, ConditionState::Active, 30);
    let later = state.alert_conditions.snapshot();
    let next_outage = active_id(&later, vb);
    assert_ne!(next_outage, original_outage);
    assert_eq!(
        target(&later, &error_id).unwrap().outage_occurrence_id,
        next_outage
    );
    // The real producer has no readings in this invented fixture and clears its display row.
    publish_degraded(&state);
    let cleared = state.alert_conditions.snapshot();
    assert!(
        cleared
            .records
            .iter()
            .any(|r| r.occurrence_id == error_id && r.state == ConditionState::Resolved)
    );
    assert!(target(&cleared, &error_id).is_none());
    assert!(cleared.active_display_occurrence_ids.contains(&next_outage));
}

/// The live Pi case (msg302/308, msg358/359): a restored "no fresh tank
/// pressure reading" error stays Unknown in the registry while the Valve Board
/// is never heard, and no board_offline row exists (Startup raises none). The
/// registry links it to the VB outage, but the served view does not list it:
/// the VB is only not connected. Heard again, it is the normal error.
/// msg358/359 and review msg360 item 3: a row active before the restart only
/// because the VB was absent while nothing needed it (`while_needed` false, as
/// every journal row written before this change) is only "not connected".
#[tokio::test]
async fn a_restored_stale_reading_error_with_the_vb_absent_is_only_not_connected() {
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt;
    let (dir, state, mut queued, headers) = preauth_fixture().await;
    let fixture_auth = dir.0.join("auth.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&fixture_auth).unwrap()).unwrap();
    config["users"][0]["roles"] = serde_json::json!(["admin"]);
    std::fs::write(fixture_auth, serde_json::to_vec(&config).unwrap()).unwrap();
    let key = Key::TankOverpressureProtectionDegraded;
    crate::alert_condition_runtime::restore_for_test(
        &state,
        vec![crate::alert_conditions::Record {
            key: key.wire(),
            cause_id: None,
            occurrence_id: "earlier:8".into(),
            authority: "earlier".into(),
            severity: Severity::Error,
            source: "VB".into(),
            message: "Tank overpressure protection degraded: no fresh tank pressure reading."
                .into(),
            state: ConditionState::Active,
            raised_at_ms: 10,
            updated_at_ms: 10,
            resolved_at_ms: None,
            change: 0,
            while_needed: false,
        }],
    );
    let before = state.alert_conditions.snapshot();
    assert!(before.outage_ack_targets.is_empty());
    // No reading this session and the VB never heard: linked to the VB outage.
    publish_degraded(&state);
    let view = state.alert_conditions.snapshot();
    let row = view
        .records
        .iter()
        .find(|r| r.occurrence_id == "earlier:8")
        .unwrap();
    assert_eq!(
        row.state,
        ConditionState::Unknown,
        "never resolved without evidence"
    );
    assert_eq!(row.cause_id.as_deref(), Some("board_offline:VB"));
    let link = target(&view, "earlier:8").unwrap();
    assert_eq!(link.outage_occurrence_id, "earlier:8");
    assert_eq!(link.source, "VB");
    assert_eq!(
        view.journal_records()
            .iter()
            .find(|r| r.occurrence_id == "earlier:8")
            .unwrap()
            .cause_id
            .as_deref(),
        Some(key.wire().as_str()),
        "the borrowed cause is not checkpointed"
    );
    let app = crate::web::router(state.clone(), String::new());
    let call = |body: Option<serde_json::Value>| {
        let app = app.clone();
        let headers = headers.clone();
        async move {
            let mut req = Request::builder()
                .method(if body.is_some() { "POST" } else { "GET" })
                .uri("/api/alerts/disconnections")
                .body(axum::body::Body::from(
                    body.map(|b| b.to_string()).unwrap_or_default(),
                ))
                .unwrap();
            *req.headers_mut() = headers;
            req.headers_mut()
                .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
            let response = app.oneshot(req).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            )
        }
    };
    // Served view (msg358/359): the VB is only not connected and nothing
    // needs it, so the restored row is neither listed nor an outage to review.
    let served = state.alert_conditions.display_snapshot();
    assert!(
        served
            .records
            .iter()
            .all(|r| r.occurrence_id != "earlier:8")
    );
    assert!(!served.awaiting_evidence.contains(&key.wire()));
    let (status, list) = call(None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["boards"], serde_json::json!([]), "{list}");
    let (status, _) = call(Some(
        serde_json::json!({"authority":"earlier","occurrence_id":"earlier:8","confirm":true}),
    ))
    .await;
    assert_ne!(status, StatusCode::OK);
    // The registry keeps it unchanged and nothing was sent.
    let after = state.alert_conditions.snapshot();
    assert!(after.records.iter().any(|r| r.occurrence_id == "earlier:8"
        && r.state == ConditionState::Unknown
        && r.severity == Severity::Error));
    assert_eq!(
        state.alert_conditions.current_state(key),
        Some(ConditionState::Unknown)
    );
    assert!(matches!(
        queued.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    // The VB is heard again: no outage link, its own cause.
    state.network_health.lock().unwrap().observe(
        "VB",
        std::time::Instant::now(),
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    publish_degraded(&state);
    let heard = state.alert_conditions.snapshot();
    assert!(target(&heard, "earlier:8").is_none());
    assert_eq!(
        heard
            .records
            .iter()
            .find(|r| r.occurrence_id == "earlier:8")
            .unwrap()
            .cause_id
            .as_deref(),
        None,
        "back to the restored row's own (absent) cause"
    );
    // Trust earned this session clears the restored error.
    state.gse.lock().unwrap().overpressure.lock().trusted = true;
    publish_degraded(&state);
    let cleared = state.alert_conditions.snapshot();
    assert!(
        cleared
            .records
            .iter()
            .any(|r| r.occurrence_id == "earlier:8" && r.state == ConditionState::Resolved)
    );
}

/// F4: a reason flipping with a flaky link neither rewrites the active error's
/// message nor republishes the snapshot; a reason that holds does, once.
#[tokio::test]
async fn a_flapping_degraded_reason_is_debounced_while_the_error_is_active() {
    let (_dir, state, _unused, _headers) = preauth_fixture().await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    state.gse.lock().unwrap().test_now_ms = Some(1_000_000);
    hear_vb(&state);
    let key = Key::TankOverpressureProtectionDegraded;
    received_report(&state, "First reason.", true);
    let first = state.alert_conditions.snapshot();
    let id = active_id(&first, key);
    let message = |s: &Snapshot| {
        s.records
            .iter()
            .find(|r| r.occurrence_id == id)
            .unwrap()
            .message
            .clone()
    };
    for step in 0..20u64 {
        state.gse.lock().unwrap().test_now_ms = Some(1_000_000 + step * 100);
        let (msg, stale) = if step % 2 == 0 {
            ("Second reason.", false)
        } else {
            ("First reason.", true)
        };
        received_report(&state, msg, stale);
    }
    let flapped = state.alert_conditions.snapshot();
    assert_eq!(message(&flapped), "First reason.");
    assert_eq!(flapped.revision, first.revision, "no republish per flip");
    settled_report(&state, "Second reason.", false);
    let held = state.alert_conditions.snapshot();
    assert_eq!(message(&held), "Second reason.");
    assert_eq!(active_id(&held, key), id, "same occurrence");
}

/// msg358/359: the station tick decides from its own state when the Valve Board
/// is needed. A restored error about the absent VB is not served while the
/// station is idle; a fill state, a running GSE sequence or a pressurised tank
/// makes it the error again. The protection's own state never changes.
#[tokio::test]
async fn the_tick_serves_the_absent_vb_error_only_while_the_vb_is_needed() {
    let (_dir, state, mut queued, _headers) = preauth_fixture().await;
    let key = Key::TankOverpressureProtectionDegraded;
    crate::alert_condition_runtime::restore_for_test(
        &state,
        vec![crate::alert_conditions::Record {
            key: key.wire(),
            cause_id: None,
            occurrence_id: "earlier:9".into(),
            authority: "earlier".into(),
            severity: Severity::Error,
            source: "VB".into(),
            message: "Tank overpressure protection degraded: no fresh tank pressure reading."
                .into(),
            state: ConditionState::Active,
            raised_at_ms: 10,
            updated_at_ms: 10,
            resolved_at_ms: None,
            change: 0,
            while_needed: false,
        }],
    );
    let served = |state: &AppState| {
        state
            .alert_conditions
            .display_snapshot()
            .records
            .iter()
            .any(|r| r.occurrence_id == "earlier:9")
    };
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    publish_degraded(&state);
    assert!(!served(&state), "idle, VB absent: not connected");
    assert!(
        !state
            .alert_conditions
            .display_snapshot()
            .awaiting_evidence
            .contains(&key.wire()),
        "not awaited in the served view"
    );

    *state.state.lock().unwrap() = crate::types::FlightState::NitrousFill;
    publish_degraded(&state);
    assert!(served(&state), "a fill needs the VB");

    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    publish_degraded(&state);
    assert!(!served(&state));
    state.gse.lock().unwrap().overpressure.lock().last_valid = Some(crate::gse::Sample {
        at_ms: 1,
        value: 400.0,
    });
    publish_degraded(&state);
    assert!(served(&state), "last reading this run: pressurised");
    assert_eq!(
        state.alert_conditions.current_state(key),
        Some(ConditionState::Unknown),
        "the registry state stays what refusals and producers read"
    );
    assert!(matches!(
        queued.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

/// Review msg360 item 3: a restart with a pressurised tank (the row was active
/// while the VB was needed), flight state Idle and the VB absent: the restored
/// error stays listed until the VB has been heard this run.
#[tokio::test]
async fn a_restored_error_that_mattered_stays_listed_until_the_vb_is_heard() {
    let (_dir, state, mut queued, _headers) = preauth_fixture().await;
    let key = Key::TankOverpressureProtectionDegraded;
    crate::alert_condition_runtime::restore_for_test(
        &state,
        vec![crate::alert_conditions::Record {
            key: key.wire(),
            cause_id: None,
            occurrence_id: "earlier:10".into(),
            authority: "earlier".into(),
            severity: Severity::Error,
            source: "VB".into(),
            message: "Tank overpressure protection degraded: no fresh tank pressure reading."
                .into(),
            state: ConditionState::Active,
            raised_at_ms: 10,
            updated_at_ms: 10,
            resolved_at_ms: None,
            change: 0,
            while_needed: true,
        }],
    );
    let served = |state: &AppState| state.alert_conditions.display_snapshot();
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    publish_degraded(&state);
    let view = served(&state);
    assert!(view.records.iter().any(|r| r.occurrence_id == "earlier:10"
        && r.state == ConditionState::Unknown
        && r.severity == Severity::Error));
    assert!(view.awaiting_evidence.contains(&key.wire()));
    // Heard once (long ago, not connected now) and nothing needs it: hidden.
    let long_ago = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(600))
        .unwrap();
    state.network_health.lock().unwrap().observe(
        "VB",
        long_ago,
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    publish_degraded(&state);
    assert!(
        served(&state)
            .records
            .iter()
            .all(|r| r.occurrence_id != "earlier:10")
    );
    assert_eq!(
        state.alert_conditions.current_state(key),
        Some(ConditionState::Unknown),
        "the registry state stays what refusals and producers read"
    );
    assert!(matches!(
        queued.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}
