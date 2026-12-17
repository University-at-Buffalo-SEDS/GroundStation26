//! Shared occurrence reviews: synthetic conditions, no boards, no commands.
use super::*;
use crate::alert_conditions::{BoardKey, ConditionState, Key};
use axum::http::Request;
use tower::ServiceExt;

async fn call(
    app: &axum::Router,
    headers: &HeaderMap,
    data: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let payload = data
        .as_ref()
        .map(serde_json::Value::to_string)
        .unwrap_or_default();
    let mut req = Request::builder()
        .method(if data.is_some() { "POST" } else { "GET" })
        .uri("/api/alerts/reviews")
        .body(Body::from(payload))
        .unwrap();
    *req.headers_mut() = headers.clone();
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

fn make_admin(dir: &std::path::Path) {
    let path = dir.join("auth.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["users"][0]["roles"] = serde_json::json!(["admin"]);
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
}

/// The fixture account keeps viewing data but loses the Actions permission.
fn make_viewer(dir: &std::path::Path) {
    let path = dir.join("auth.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["users"][0]["permissions"] = serde_json::json!({"view_data":true,"send_commands":false});
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
}

fn occurrence(state: &AppState, key: Key) -> (String, String, ConditionState) {
    let records = state.alert_conditions.snapshot().records;
    let row = records
        .iter()
        .find(|r| r.key == key.wire() && r.state != ConditionState::Resolved)
        .or_else(|| records.iter().find(|r| r.key == key.wire()))
        .expect("synthetic condition")
        .clone();
    (row.authority, row.occurrence_id, row.state)
}

/// A review of `id` at the version (`change`) `state` lists now, as a client
/// showing the current snapshot sends it.
fn select(
    state: &AppState,
    id: &(String, String, ConditionState),
    action: &str,
) -> serde_json::Value {
    let change = state
        .alert_conditions
        .snapshot()
        .records
        .iter()
        .find(|r| r.authority == id.0 && r.occurrence_id == id.1)
        .map_or(0, |r| r.change);
    serde_json::json!({"authority":id.0,"occurrence_id":id.1,"action":action,"change":change})
}

#[tokio::test]
async fn an_acknowledgement_is_shared_once_kept_with_its_reviewer_and_changes_no_condition() {
    let (_dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let key = Key::StationHeartbeatEnqueue;
    crate::alert_condition_runtime::observe(
        &state,
        key,
        ConditionState::Active,
        "Synthetic queue".into(),
        10,
    );
    let app = super::router(state.clone(), String::new());
    let (status, empty) = call(&app, &headers, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["can_review"], true);
    assert_eq!(empty["can_review_outages"], false);
    assert_eq!(empty["reviews"], serde_json::json!([]));

    let id = occurrence(&state, key);
    let before = state.alert_conditions.snapshot();
    let mut hints = state.alert_reviews_tx.subscribe();
    let (status, first) = call(&app, &headers, Some(select(&state, &id, "acknowledge"))).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["review"]["reviewed_by"], "operator");
    assert_eq!(first["review"]["action"], "acknowledge");
    assert_eq!(first["review"]["occurrence_id"], id.1);
    assert!(hints.try_recv().is_ok(), "other viewers are told at once");
    let (_, again) = call(&app, &headers, Some(select(&state, &id, "acknowledge"))).await;
    assert_eq!(again["review"], first["review"], "the first reviewer stays");
    assert!(hints.try_recv().is_err(), "a repeat is not news");
    let (_, listed) = call(&app, &headers, None).await;
    assert_eq!(listed["reviews"][0], first["review"]);

    let after = state.alert_conditions.snapshot();
    assert_eq!(
        after.records, before.records,
        "an acknowledgement is audit only"
    );
    assert!(matches!(
        commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    // An active condition cannot be dismissed; once resolved it can, and a
    // recurrence is a new occurrence with no review.
    assert_eq!(
        call(&app, &headers, Some(select(&state, &id, "dismiss")))
            .await
            .1["code"],
        "still_active"
    );
    crate::alert_condition_runtime::observe(&state, key, ConditionState::Resolved, "".into(), 20);
    assert_eq!(
        call(&app, &headers, Some(select(&state, &id, "acknowledge")))
            .await
            .1["code"],
        "already_resolved"
    );
    let (status, dismissed) = call(&app, &headers, Some(select(&state, &id, "dismiss"))).await;
    assert_eq!(status, StatusCode::OK, "{dismissed}");
    assert_eq!(dismissed["review"]["action"], "dismiss");
    crate::alert_condition_runtime::observe(
        &state,
        key,
        ConditionState::Active,
        "Again".into(),
        30,
    );
    let recurrence = occurrence(&state, key);
    assert_ne!(recurrence.1, id.1);
    let (_, listed) = call(&app, &headers, None).await;
    assert!(
        listed["reviews"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["occurrence_id"] != recurrence.1),
        "a recurrence alerts again"
    );
    assert!(matches!(
        commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn board_outages_need_an_administrator_and_unknown_occurrences_are_refused() {
    let (dir, state, _commands, headers) = command_dispatch_tests::preauth_fixture().await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let key = Key::BoardOffline(BoardKey::Vb);
    crate::alert_condition_runtime::observe(
        &state,
        key,
        ConditionState::Active,
        "Synthetic outage".into(),
        10,
    );
    let app = super::router(state.clone(), String::new());
    let id = occurrence(&state, key);
    let (status, refused) = call(&app, &headers, Some(select(&state, &id, "acknowledge"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(refused["code"], "admin_required");
    let unknown = (id.0.clone(), format!("{}:999", id.0), id.2);
    assert_eq!(
        call(
            &app,
            &headers,
            Some(select(&state, &unknown, "acknowledge"))
        )
        .await
        .1["code"],
        "occurrence_changed"
    );
    make_admin(&dir.0);
    assert_eq!(
        call(&app, &headers, None).await.1["can_review_outages"],
        true
    );
    let (status, saved) = call(&app, &headers, Some(select(&state, &id, "acknowledge"))).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert!(
        state
            .alert_conditions
            .snapshot()
            .records
            .iter()
            .any(|r| r.key == key.wire() && r.state == ConditionState::Active),
        "the outage stays active and visible"
    );
}

#[tokio::test]
async fn anonymous_viewers_have_no_name_to_record() {
    let (_dir, state, _commands, _headers) = command_dispatch_tests::preauth_fixture().await;
    let app = super::router(state, String::new());
    let (status, _) = call(
        &app,
        &HeaderMap::new(),
        Some(serde_json::json!({"authority":"a","occurrence_id":"a:1","action":"acknowledge"})),
    )
    .await;
    assert!(
        matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED),
        "{status}"
    );
}

#[tokio::test]
async fn a_review_from_an_earlier_station_run_does_not_silence_the_restored_row() {
    let (_first_dir, first, _c1, headers) = command_dispatch_tests::preauth_fixture().await;
    crate::alert_condition_runtime::restore_empty_for_test(&first);
    let key = Key::StationHeartbeatEnqueue;
    crate::alert_condition_runtime::observe(
        &first,
        key,
        ConditionState::Active,
        "Synthetic queue".into(),
        10,
    );
    let id = occurrence(&first, key);
    let app = super::router(first.clone(), String::new());
    let (status, earlier) = call(&app, &headers, Some(select(&first, &id, "acknowledge"))).await;
    assert_eq!(status, StatusCode::OK, "{earlier}");
    assert_eq!(earlier["review"]["run_authority"], id.0);

    // Restart: a new run (new snapshot authority) over the same audit store
    // restores the row as Unknown under its earlier authority.
    let (_second_dir, mut second, _c2, _) = command_dispatch_tests::preauth_fixture().await;
    std::sync::Arc::get_mut(&mut second).unwrap().auth_db = first.auth_db.clone();
    crate::alert_condition_runtime::restore_for_test(
        &second,
        first.alert_conditions.snapshot().records,
    );
    let run = second.alert_conditions.snapshot().authority;
    assert_ne!(run, id.0);
    let restored = occurrence(&second, key);
    assert_eq!((&restored.0, &restored.1), (&id.0, &id.1));
    assert_eq!(restored.2, ConditionState::Unknown);
    let app = super::router(second.clone(), String::new());
    let (_, listed) = call(&app, &headers, None).await;
    assert_eq!(
        listed["reviews"],
        serde_json::json!([]),
        "the restored row needs a fresh acknowledgement in this run"
    );

    let (status, fresh) = call(
        &app,
        &headers,
        Some(select(&second, &restored, "acknowledge")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    assert_eq!(fresh["review"]["run_authority"], run);
    assert_eq!(fresh["review"]["occurrence_id"], id.1);
    let (_, listed) = call(&app, &headers, None).await;
    assert_eq!(listed["reviews"], serde_json::json!([fresh["review"]]));
    let history: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM alert_occurrence_change_reviews")
        .fetch_one(&second.auth_db)
        .await
        .unwrap();
    assert_eq!(history, 2, "the earlier run's review stays as history");
}

#[tokio::test]
async fn only_an_actions_account_may_acknowledge_or_dismiss_and_a_viewer_still_reads() {
    let (dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let key = Key::StationHeartbeatEnqueue;
    crate::alert_condition_runtime::observe(
        &state,
        key,
        ConditionState::Active,
        "Synthetic queue".into(),
        10,
    );
    let app = super::router(state.clone(), String::new());
    let id = occurrence(&state, key);
    make_viewer(&dir.0);
    let (status, listed) = call(&app, &headers, None).await;
    assert_eq!(status, StatusCode::OK, "reading stays at viewing data");
    assert_eq!(listed["can_review"], false);
    assert_eq!(listed["can_review_outages"], false);
    let (status, refused) = call(&app, &headers, Some(select(&state, &id, "acknowledge"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(refused["code"], "actions_required");
    assert!(
        refused["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("Actions permission")),
        "{refused}"
    );
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM alert_occurrence_change_reviews")
        .fetch_one(&state.auth_db)
        .await
        .unwrap();
    assert_eq!(stored, 0, "a refused review records nothing");
    crate::alert_condition_runtime::observe(&state, key, ConditionState::Resolved, "".into(), 20);
    let (status, refused) = call(&app, &headers, Some(select(&state, &id, "dismiss"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(refused["code"], "actions_required");

    // The same account with the Actions permission back may dismiss it.
    let path = dir.0.join("auth.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["users"][0]["permissions"] = serde_json::json!({"view_data":true,"send_commands":true});
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    assert_eq!(call(&app, &headers, None).await.1["can_review"], true);
    let (status, saved) = call(&app, &headers, Some(select(&state, &id, "dismiss"))).await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["review"]["action"], "dismiss");
    assert!(matches!(
        commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

/// Review msg361: a review names the version it saw. A POST for an older
/// version (the operator's screen was stale when the reason escalated) is
/// refused and stores nothing; the new version can then be acknowledged, and
/// the first reviewer of the earlier version stays in the audit.
#[tokio::test]
async fn a_stale_acknowledgement_is_refused_and_the_new_version_can_be_acknowledged() {
    let (_dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let key = Key::StationHeartbeatEnqueue;
    crate::alert_condition_runtime::observe(
        &state,
        key,
        ConditionState::Active,
        "First".into(),
        10,
    );
    let app = super::router(state.clone(), String::new());
    let id = occurrence(&state, key);
    let shown = select(&state, &id, "acknowledge");
    assert_eq!(shown["change"], 1);
    let (status, first) = call(&app, &headers, Some(shown.clone())).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["review"]["change"], 1);

    // The reason escalates; a screen still showing version 1 posts again.
    crate::alert_condition_runtime::observe(
        &state,
        key,
        ConditionState::Active,
        "Second".into(),
        20,
    );
    assert_eq!(occurrence(&state, key).1, id.1, "the same occurrence");
    let before = state.alert_conditions.snapshot();
    let mut hints = state.alert_reviews_tx.subscribe();
    let (status, stale) = call(&app, &headers, Some(shown.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(stale["code"], "occurrence_changed");
    assert_eq!(
        stale["reason"],
        "This alert changed. Check it again before acknowledging."
    );
    assert!(hints.try_recv().is_err(), "nothing stored");
    let (_, listed) = call(&app, &headers, None).await;
    assert_eq!(
        listed["reviews"],
        serde_json::json!([first["review"]]),
        "version 2 is not covered"
    );
    assert_eq!(state.alert_conditions.snapshot().records, before.records);

    // A client without a version (older app) is refused too.
    let mut bare = shown.clone();
    bare.as_object_mut().unwrap().remove("change");
    let (status, refused) = call(&app, &headers, Some(bare)).await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (StatusCode::CONFLICT, Some("occurrence_changed"))
    );

    // Acknowledged at the new version: both versions' first reviewers kept.
    let (status, second) = call(&app, &headers, Some(select(&state, &id, "acknowledge"))).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["review"]["change"], 2);
    let (_, repeat) = call(&app, &headers, Some(select(&state, &id, "acknowledge"))).await;
    assert_eq!(
        repeat["review"], second["review"],
        "a repeat keeps the first reviewer"
    );
    let (_, listed) = call(&app, &headers, None).await;
    assert_eq!(
        listed["reviews"],
        serde_json::json!([first["review"], second["review"]])
    );
    assert!(matches!(
        commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

/// Review msg361: coverage does not use the clock. An escalation stamped
/// earlier than the review (the station clock stepped back) is still a new
/// version that no review covers.
#[tokio::test]
async fn a_backward_clock_step_cannot_make_an_escalation_look_acknowledged() {
    let (_dir, state, _commands, headers) = command_dispatch_tests::preauth_fixture().await;
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let key = Key::StationHeartbeatEnqueue;
    let far = i64::MAX / 4;
    crate::alert_condition_runtime::observe(
        &state,
        key,
        ConditionState::Active,
        "First".into(),
        far,
    );
    let app = super::router(state.clone(), String::new());
    let id = occurrence(&state, key);
    let (status, first) = call(&app, &headers, Some(select(&state, &id, "acknowledge"))).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    crate::alert_condition_runtime::observe(
        &state,
        key,
        ConditionState::Active,
        "Second".into(),
        5,
    );
    let record = state
        .alert_conditions
        .snapshot()
        .records
        .into_iter()
        .find(|r| r.occurrence_id == id.1)
        .unwrap();
    assert!(record.updated_at_ms < first["review"]["reviewed_at_ms"].as_i64().unwrap());
    assert_eq!(record.change, 2);
    let (_, listed) = call(&app, &headers, None).await;
    assert!(
        listed["reviews"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["change"] != 2),
        "no review of the escalated version"
    );
}
