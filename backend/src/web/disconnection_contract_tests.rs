use super::*;
use axum::http::Request;
use tower::ServiceExt;

async fn request(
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
        .uri("/api/alerts/disconnections")
        .body(Body::from(payload))
        .unwrap();
    *req.headers_mut() = headers.clone();
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn station_reports_disconnected_board_occurrences_to_an_operator() {
    let (_dir, state, _queue, headers) = command_dispatch_tests::preauth_fixture().await;
    let app = super::router(state, String::new());
    let mut req = Request::builder()
        .uri("/api/alerts/disconnections")
        .body(Body::empty())
        .unwrap();
    *req.headers_mut() = headers;
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(parsed["boards"].is_array());
    assert_eq!(parsed["can_acknowledge"], false);
}

#[tokio::test]
async fn an_admin_note_belongs_only_to_one_outage_and_preserves_the_condition() {
    use crate::alert_conditions::{BoardKey, ConditionState, Key};
    let (dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    let path = dir.0.join("auth.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config["users"][0]["roles"] = serde_json::json!(["admin"]);
    std::fs::write(path, serde_json::to_vec(&config).unwrap()).unwrap();
    crate::alert_condition_runtime::restore_empty_for_test(&state);
    let key = Key::BoardOffline(BoardKey::Vb);
    let observe = |value, at| {
        crate::alert_condition_runtime::observe(&state, key, value, "Board disconnected".into(), at)
    };
    observe(ConditionState::Active, 10);
    let app = super::router(state.clone(), String::new());
    let (status, initial) = request(&app, &headers, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(initial["can_acknowledge"], true);
    let event = &initial["boards"][0];
    let mut body = serde_json::json!({"authority":event["authority"],"occurrence_id":event["occurrence_id"],"confirm":false});
    assert_eq!(
        request(&app, &headers, Some(body.clone())).await.0,
        StatusCode::BAD_REQUEST
    );
    let mut notices = state.disconnection_notes_tx.subscribe();
    body["confirm"] = true.into();
    let (status, ack) = request(&app, &headers, Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{ack}");
    assert_eq!(ack["acknowledgement"]["acknowledged_by"], "operator");
    assert_eq!(ack["connected"], false);
    assert!(
        notices.try_recv().is_ok(),
        "a fresh acknowledgement notifies other viewers"
    );
    assert_eq!(
        request(&app, &headers, Some(body.clone())).await.1["acknowledgement"],
        ack["acknowledgement"]
    );
    assert!(matches!(
        notices.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    let (_, still_away) = request(&app, &headers, None).await;
    assert_eq!(
        still_away["boards"][0]["acknowledgement"],
        ack["acknowledgement"]
    );
    assert!(
        state
            .alert_conditions
            .snapshot()
            .records
            .iter()
            .any(|r| r.key == key.wire() && r.state == ConditionState::Active)
    );
    observe(ConditionState::Resolved, 20);
    observe(ConditionState::Active, 30);
    let (_, again) = request(&app, &headers, None).await;
    assert_ne!(again["boards"][0]["occurrence_id"], event["occurrence_id"]);
    assert!(again["boards"][0]["acknowledgement"].is_null());
    assert_eq!(
        request(&app, &headers, Some(body)).await.0,
        StatusCode::CONFLICT
    );
    assert!(matches!(
        commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn ordinary_station_operator_cannot_acknowledge_a_disconnection() {
    let (_dir, state, _commands, headers) = command_dispatch_tests::preauth_fixture().await;
    let app = super::router(state, String::new());
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/alerts/disconnections")
        .body(Body::from(
            r#"{"authority":"example","occurrence_id":"episode","confirm":true}"#,
        ))
        .unwrap();
    *req.headers_mut() = headers;
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let raw = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(body["code"], "admin_required");
}

#[tokio::test]
async fn a_linked_admin_note_reviews_only_the_board_outage_and_drops_off_an_independent_error() {
    use crate::alert_condition_runtime::{observe, observe_status_readout};
    use crate::alert_conditions::{BoardKey, ConditionState, Key, Severity};
    let (dir, mut state, mut queued, headers) = command_dispatch_tests::preauth_fixture().await;
    let fixture_auth = dir.0.join("auth.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&fixture_auth).unwrap()).unwrap();
    config["users"][0]["roles"] = serde_json::json!(["admin"]);
    std::fs::write(fixture_auth, serde_json::to_vec(&config).unwrap()).unwrap();
    let mut journal =
        crate::alert_condition_runtime::fixture_journal::FixtureJournal::attach(&mut state, &dir.0)
            .await;
    let board = Key::BoardOffline(BoardKey::Vb);
    let error = Key::TankOverpressureProtectionDegraded;
    observe(
        &state,
        board,
        ConditionState::Active,
        "Bench connection".into(),
        10,
    );
    let report = |source| {
        observe_status_readout(
            &state,
            error,
            ConditionState::Active,
            "Bench notice".into(),
            11,
            source,
        )
    };
    report(Some(crate::alert_conditions::ReadoutSource {
        board: BoardKey::Vb,
        absent: true,
    }));
    journal.flush(&state).await;
    let initial = state.alert_conditions.snapshot();
    let link = initial
        .outage_ack_targets
        .iter()
        .find(|t| t.condition_occurrence_id != t.outage_occurrence_id)
        .unwrap();
    let app = super::router(state.clone(), String::new());
    let selection = |id: &str| serde_json::json!({"authority":initial.authority,"occurrence_id":id,"confirm":true});
    assert_eq!(
        request(
            &app,
            &headers,
            Some(selection(&link.condition_occurrence_id))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&app, &headers, Some(selection(&link.outage_occurrence_id)))
            .await
            .0,
        StatusCode::OK
    );
    let reviewed = state.alert_conditions.snapshot();
    assert!(
        reviewed.complete,
        "paired HTTP fixture needs confirmed journal evidence"
    );
    assert!(reviewed.persistence_error.is_none());
    assert_eq!(
        reviewed.active_display_occurrence_ids,
        initial.active_display_occurrence_ids
    );
    assert!(
        reviewed
            .records
            .iter()
            .any(|r| r.occurrence_id == link.condition_occurrence_id
                && r.state == ConditionState::Active
                && r.severity == Severity::Error)
    );
    let (status, notes) = request(&app, &headers, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        notes["boards"][0]["occurrence_id"],
        link.outage_occurrence_id
    );
    assert_eq!(
        notes["boards"][0]["acknowledgement"]["acknowledged_by"],
        "operator"
    );
    if let Some(path) = std::env::var_os("GS_BENCH_OUTAGE_SNAPSHOT") {
        let pair = serde_json::json!({"conditions":reviewed, "disconnections":notes});
        std::fs::write(
            std::path::Path::new(&path).with_extension("paired.json"),
            serde_json::to_vec_pretty(&pair).unwrap(),
        )
        .unwrap();
        std::fs::write(
            std::path::Path::new(&path).with_extension("admin.json"),
            serde_json::to_vec_pretty(&notes).unwrap(),
        )
        .unwrap();
    }
    report(None);
    journal.flush(&state).await;
    let independent = state.alert_conditions.snapshot();
    assert!(
        independent
            .outage_ack_targets
            .iter()
            .all(|t| t.condition_occurrence_id != link.condition_occurrence_id)
    );
    assert!(
        independent
            .active_display_occurrence_ids
            .contains(&link.condition_occurrence_id)
    );
    assert_eq!(
        request(&app, &headers, None).await.1["boards"][0]["acknowledgement"],
        notes["boards"][0]["acknowledgement"]
    );
    assert!(matches!(
        queued.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}
