use super::*;
use crate::alert_conditions::{BoardKey, ConditionState, Key};

fn error_event(timestamp_ms: i64) -> AlertDto {
    AlertDto {
        timestamp_ms,
        severity: "error".into(),
        message: format!("fixture error {timestamp_ms}"),
        condition: None,
    }
}

async fn alert_times(state: &Arc<AppState>, headers: &HeaderMap) -> Vec<i64> {
    let response = get_alerts(
        State(state.clone()),
        headers.clone(),
        Query(HistoryParams { minutes: Some(60) }),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice::<Vec<serde_json::Value>>(&body)
        .unwrap()
        .iter()
        .map(|alert| alert["timestamp_ms"].as_i64().unwrap())
        .collect()
}

async fn acknowledge(state: &Arc<AppState>, headers: &HeaderMap, warning: i64, error: i64) {
    let response = post_alert_ack(
        State(state.clone()),
        headers.clone(),
        Json(AlertAckRequest {
            warning_timestamp_ms: warning,
            error_timestamp_ms: error,
        }),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::OK);
}

/// What a station restart does to the shared acknowledgement state.
async fn restart(state: &Arc<AppState>) -> (i64, i64) {
    *state.alert_ack_state.lock().unwrap() = AlertAckStateMsg::default();
    crate::alert_history::restore(state).await;
    let ack = state.alert_ack_state_snapshot();
    (ack.warning_ack_timestamp_ms, ack.error_ack_timestamp_ms)
}

#[tokio::test]
async fn acknowledgements_survive_a_restart_without_hiding_a_new_occurrence() {
    let (_root, state, _commands, headers) = command_dispatch_tests::preauth_fixture().await;
    let now = now_ms_i64();
    acknowledge(&state, &headers, now - 2_000, now - 1_000).await;
    assert_eq!(
        restart(&state).await,
        (now - 2_000, now - 1_000),
        "acknowledgements survive a restart"
    );
    assert_eq!(
        restart(&state).await,
        (now - 2_000, now - 1_000),
        "and a second one"
    );

    // The same alert raised again after the restart is a new occurrence,
    // stamped after the saved acknowledgement, so it shows unacknowledged.
    state.cache_recent_alert(error_event(now_ms_i64()));
    let newest = state
        .recent_alerts_snapshot()
        .iter()
        .map(|a| a.timestamp_ms)
        .max()
        .unwrap();
    assert!(newest > state.alert_ack_state_snapshot().error_ack_timestamp_ms);

    // A saved acknowledgement ahead of the clock the station restarts with
    // (no RTC, or a client clock ahead) never covers alerts raised after
    // the restart: it is cut back to the restart time.
    acknowledge(&state, &headers, now + 3_600_000, now + 3_600_000).await;
    let (warning, error) = restart(&state).await;
    let after = now_ms_i64();
    assert!(
        warning <= after && error <= after,
        "{warning} {error} > {after}"
    );
    assert!(error >= now - 1_000, "earlier acknowledgements are kept");
}

#[tokio::test]
async fn clearing_history_keeps_active_conditions_requires_a_signed_in_confirmation_and_is_audited()
{
    let (_root, state, _commands, headers) = command_dispatch_tests::preauth_fixture().await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let fc_abort = Key::BoardAbort(BoardKey::Fc);
    let ab_abort = Key::BoardAbort(BoardKey::Ab);
    for (state_now, at) in [(ConditionState::Active, 10), (ConditionState::Resolved, 11)] {
        crate::alert_condition_runtime::observe(&state, fc_abort, state_now, "FC Abort".into(), at);
    }
    crate::alert_condition_runtime::observe(
        &state,
        ab_abort,
        ConditionState::Active,
        "AB Abort".into(),
        12,
    );
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    state.cache_recent_alert(error_event(now - 2_000));
    state.cache_recent_alert(error_event(now - 1_000));
    assert_eq!(alert_times(&state, &headers).await.len(), 2);

    let anonymous = post_alert_history_clear(
        State(state.clone()),
        HeaderMap::new(),
        Json(AlertHistoryClearRequest { confirm: true }),
    )
    .await;
    assert!(anonymous.status().is_client_error());
    let unconfirmed = post_alert_history_clear(
        State(state.clone()),
        headers.clone(),
        Json(AlertHistoryClearRequest { confirm: false }),
    )
    .await;
    assert_eq!(unconfirmed.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        alert_times(&state, &headers).await.len(),
        2,
        "nothing cleared without confirmation"
    );

    let mut ack_rx = state.alert_ack_tx.subscribe();
    let cleared = post_alert_history_clear(
        State(state.clone()),
        headers.clone(),
        Json(AlertHistoryClearRequest { confirm: true }),
    )
    .await;
    assert_eq!(cleared.status(), StatusCode::OK);
    let body = axum::body::to_bytes(cleared.into_body(), 4096)
        .await
        .unwrap();
    let entry: crate::alert_history::ClearEntry = serde_json::from_slice(&body).unwrap();
    assert_eq!(entry.cleared_by, "operator");
    assert_eq!(entry.resolved_conditions_cleared, 1);
    assert!(entry.cleared_through_ms >= now - 1_000);
    assert_eq!(
        ack_rx.try_recv().unwrap().history_cleared_through_ms,
        entry.cleared_through_ms,
        "every viewer is told to drop the cleared events"
    );

    assert!(alert_times(&state, &headers).await.is_empty());
    assert!(
        state.recent_alerts_snapshot().is_empty(),
        "alarm cache no longer holds cleared events"
    );
    let records = state.alert_conditions.snapshot().records;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].key, ab_abort.wire());
    assert_eq!(
        records[0].state,
        ConditionState::Active,
        "active errors are never cleared"
    );
    assert_eq!(
        state.alert_conditions.current_state(ab_abort),
        Some(ConditionState::Active)
    );

    state.cache_recent_alert(error_event(entry.cleared_through_ms + 1));
    assert_eq!(
        alert_times(&state, &headers).await,
        vec![entry.cleared_through_ms + 1]
    );

    let audit = get_alert_history_clears(State(state.clone()), headers.clone()).await;
    let body = axum::body::to_bytes(audit.into_body(), 4096).await.unwrap();
    let entries: Vec<crate::alert_history::ClearEntry> = serde_json::from_slice(&body).unwrap();
    assert_eq!(entries, vec![entry.clone()]);

    state.clear_alert_history_through(0);
    *state.alert_ack_state.lock().unwrap() = AlertAckStateMsg::default();
    crate::alert_history::restore(&state).await;
    assert_eq!(
        state.alert_ack_state_snapshot().history_cleared_through_ms,
        entry.cleared_through_ms,
        "a restart keeps cleared events hidden"
    );
}

#[tokio::test]
async fn acknowledging_for_every_viewer_needs_the_actions_permission() {
    let (root, state, _commands, headers) = command_dispatch_tests::preauth_fixture().await;
    let path = root.0.join("auth.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["users"][0]["permissions"] = serde_json::json!({"view_data":true,"send_commands":false});
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let before = state.alert_ack_state_snapshot();
    let response = post_alert_ack(
        State(state.clone()),
        headers.clone(),
        Json(AlertAckRequest {
            warning_timestamp_ms: 5_000,
            error_timestamp_ms: 5_000,
        }),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("Actions permission"));
    let after = state.alert_ack_state_snapshot();
    assert_eq!(
        (after.warning_ack_timestamp_ms, after.error_ack_timestamp_ms),
        (
            before.warning_ack_timestamp_ms,
            before.error_ack_timestamp_ms
        ),
        "a refused acknowledgement changes nothing"
    );
    config["users"][0]["permissions"] = serde_json::json!({"view_data":true,"send_commands":true});
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    acknowledge(&state, &headers, 5_000, 5_000).await;
}
