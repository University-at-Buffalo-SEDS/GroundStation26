//! Saving fill targets while no sequence runs: the account's command
//! permission is enough (no Actions unlock), and a save sends nothing to a
//! board. Synthetic targets only.
use super::*;
use axum::http::Request;
use tower::ServiceExt;

async fn post(
    app: &axum::Router,
    headers: &HeaderMap,
    body: serde_json::Value,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/fill_targets")
        .body(Body::from(body.to_string()))
        .unwrap();
    *req.headers_mut() = headers.clone();
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn idle_targets_save_with_software_buttons_off_and_send_no_command() {
    let (dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    let path = dir.0.join("fill_targets.json");
    crate::fill_targets::TEST_CONFIG_PATH.with(|p| *p.borrow_mut() = Some(path.clone()));
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    let mut policy = state.action_policy_snapshot();
    policy.software_buttons_enabled = false;
    state.set_action_policy(policy);
    assert!(
        !state.gse.lock().unwrap().engine.active(),
        "no sequence runs"
    );
    let app = super::router(state.clone(), String::new());
    let mut targets = serde_json::to_value(state.fill_targets_snapshot()).unwrap();
    targets["nitrous"]["target_mass_kg"] = serde_json::json!(6.5);

    // A viewer without the Actions permission is refused.
    let auth = dir.0.join("auth.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&auth).unwrap()).unwrap();
    config["users"][0]["permissions"] = serde_json::json!({"view_data":true,"send_commands":false});
    std::fs::write(&auth, serde_json::to_vec(&config).unwrap()).unwrap();
    let (status, _) = post(&app, &headers, targets.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_ne!(state.fill_targets_snapshot().nitrous.target_mass_kg, 6.5);

    config["users"][0]["permissions"] = serde_json::json!({"view_data":true,"send_commands":true});
    std::fs::write(&auth, serde_json::to_vec(&config).unwrap()).unwrap();
    let mut updates = state.fill_targets_tx.subscribe();
    let (status, body) = post(&app, &headers, targets).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(state.fill_targets_snapshot().nitrous.target_mass_kg, 6.5);
    assert!(updates.try_recv().is_ok(), "every viewer is told");
    assert!(path.exists(), "saved to the test file only");
    assert!(
        !state.gse.lock().unwrap().engine.active(),
        "a save starts nothing"
    );
    assert!(matches!(
        commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}
