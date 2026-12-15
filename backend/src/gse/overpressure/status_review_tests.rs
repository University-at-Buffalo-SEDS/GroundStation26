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
    received_report(&state, "Bench reading unavailable.", false);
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
    received_report(&state, "Independent bench quality report.", false);
    let revised = state.alert_conditions.snapshot();
    assert!(
        revised.records.iter().any(
            |r| r.occurrence_id == error_id && r.message == "Independent bench quality report."
        )
    );
    board(&state, BoardKey::Vb, ConditionState::Resolved, 20);
    received_report(&state, "Bench reading unavailable.", true);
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
