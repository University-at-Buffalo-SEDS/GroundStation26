//! The fill safety step over HTTP: the 1000 kg cell is not chosen as fill
//! source with a loaded tank, Start fill asks about the zero, and the fill
//! mass limit's ignore switch. Synthetic values only; nothing reaches a board.
use super::*;
use axum::http::Request;
use tower::ServiceExt;

async fn call(
    app: &axum::Router,
    headers: &HeaderMap,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    *req.headers_mut() = headers.clone();
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn no_command(commands: &mut tokio::sync::mpsc::Receiver<TelemetryCommand>) {
    assert!(matches!(
        commands.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn the_1000_kg_cell_is_refused_as_fill_source_while_the_tank_may_hold_nitrous() {
    let (dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    let path = dir.0.join("fill_targets.json");
    crate::fill_targets::TEST_CONFIG_PATH.with(|p| *p.borrow_mut() = Some(path.clone()));
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    // The fill mass limit watched (its own refusal is another test's).
    state
        .gse
        .lock()
        .unwrap()
        .mass_lock
        .assume_watched_for_test();
    let app = super::router(state.clone(), String::new());
    let mut targets = serde_json::to_value(state.fill_targets_snapshot()).unwrap();
    targets["fill_source"] = serde_json::json!("kg1000_absolute");
    // No tank pressure known.
    let (status, body) = call(
        &app,
        &headers,
        "POST",
        "/api/fill_targets",
        Some(targets.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, crate::gse::fill_source::SWITCH_REFUSAL);
    assert_eq!(
        state.fill_targets_snapshot().fill_source,
        crate::fill_targets::FillSource::Kg50
    );
    let (status, body) = call(&app, &headers, "GET", "/api/fill_targets", None).await;
    assert_eq!(status, StatusCode::OK);
    let served: serde_json::Value = serde_json::from_str(&body).unwrap();
    let choices = served["fill_source_choices"].as_array().unwrap();
    assert_eq!(choices[0]["value"], "kg50");
    assert_eq!(choices[0]["disabled"], false);
    assert_eq!(choices[1]["value"], "kg1000_absolute");
    assert_eq!(choices[1]["disabled"], true);
    assert_eq!(
        choices[1]["reason"],
        crate::gse::fill_source::SWITCH_REFUSAL
    );
    assert_eq!(
        served["fill_source"], "kg50",
        "the targets themselves are unchanged"
    );
    // An empty tank: allowed, and Start fill is then refused.
    state.gse.lock().unwrap().observe_pressure(Some(0.0));
    let (status, body) = call(
        &app,
        &headers,
        "POST",
        "/api/fill_targets",
        Some(targets.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &app,
        &headers,
        "POST",
        "/api/command",
        Some(serde_json::json!("StartFill")),
    )
    .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert!(body.contains("1000 kg cell"), "{body}");
    // Back to the 50 kg cell with a loaded tank: always allowed.
    state.gse.lock().unwrap().observe_pressure(Some(600.0));
    targets["fill_source"] = serde_json::json!("kg50");
    let (status, body) = call(&app, &headers, "POST", "/api/fill_targets", Some(targets)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    no_command(&mut commands);
}

#[tokio::test]
async fn start_fill_over_http_needs_the_answer_to_the_zero_warning() {
    let (_dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    *state.auto_zero.lock().unwrap() = crate::auto_zero::Runtime::testing(false);
    state.gse.lock().unwrap().observe_pressure(Some(0.0));
    for i in 0..20 {
        crate::gse::mass_lock::observe(&state, Some(0.6 + i as f32 * 0.001));
    }
    let app = super::router(state.clone(), String::new());
    let (status, body) = call(
        &app,
        &headers,
        "POST",
        "/api/command",
        Some(serde_json::json!("StartFill")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("Zero not confirmed"), "{body}");
    no_command(&mut commands);
    let (_, body) = call(
        &app,
        &headers,
        "POST",
        "/api/command",
        Some(serde_json::json!({"command": "StartFill", "confirm": crate::gse::fill_zero::CONFIRM_ID})),
    )
    .await;
    assert!(
        !body.contains("Zero not confirmed"),
        "the answer passes the question: {body}"
    );
    // Every other command is never asked.
    let (_, body) = call(
        &app,
        &headers,
        "POST",
        "/api/command",
        Some(serde_json::json!("Abort")),
    )
    .await;
    assert!(!body.contains("Zero not confirmed"), "{body}");
}

#[tokio::test]
async fn the_ignore_switch_needs_the_nitrous_permission_and_opens_nothing() {
    let (dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    crate::gse::mass_lock::trip_for_test(&state, 9.1);
    let app = super::router(state.clone(), String::new());
    let path = "/api/gse/fill-mass-limit/ignore";
    // An account without the Nitrous command is refused.
    let auth = dir.0.join("auth.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&auth).unwrap()).unwrap();
    let saved = config.clone();
    config["users"][0]["permissions"] = serde_json::json!({"view_data":true,"send_commands":false});
    std::fs::write(&auth, serde_json::to_vec(&config).unwrap()).unwrap();
    let (status, _) = call(
        &app,
        &headers,
        "POST",
        path,
        Some(serde_json::json!({"ignore": true})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(state.gse.lock().unwrap().mass_lock.ignored().is_none());
    std::fs::write(&auth, serde_json::to_vec(&saved).unwrap()).unwrap();
    let (status, body) = call(
        &app,
        &headers,
        "POST",
        path,
        Some(serde_json::json!({"ignore": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let served: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        served["ignored_notice"],
        crate::gse::mass_lock::IGNORED_NOTICE
    );
    assert_eq!(served["refuses_open"], false);
    assert_eq!(served["switch"]["on"], true);
    let ignore = state
        .gse
        .lock()
        .unwrap()
        .mass_lock
        .ignored()
        .cloned()
        .unwrap();
    assert_eq!(ignore.reading_kg, Some(9.1), "recorded with the reading");
    no_command(&mut commands);
    let (status, body) = call(&app, &headers, "GET", "/api/gse/status", None).await;
    assert_eq!(status, StatusCode::OK);
    let served: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(served["fill_mass_limit"]["locked"], true);
    assert_eq!(served["fill_mass_limit"]["switch"]["on"], true);
    // A change of the fill source ends it.
    state.gse.lock().unwrap().observe_pressure(Some(0.0));
    crate::fill_targets::TEST_CONFIG_PATH
        .with(|p| *p.borrow_mut() = Some(dir.0.join("fill_targets.json")));
    let mut targets = serde_json::to_value(state.fill_targets_snapshot()).unwrap();
    targets["fill_source"] = serde_json::json!("kg1000_absolute");
    let (status, body) = call(&app, &headers, "POST", "/api/fill_targets", Some(targets)).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "the tank is locked, so it may hold nitrous: {body}"
    );
    let (status, _) = call(
        &app,
        &headers,
        "POST",
        path,
        Some(serde_json::json!({"ignore": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(state.gse.lock().unwrap().mass_lock.ignored().is_none());
    // A change of the fill source ends it: back to the 50 kg cell is always
    // allowed.
    let mut on_1000 = state.fill_targets_snapshot();
    on_1000.fill_source = crate::fill_targets::FillSource::Kg1000Absolute;
    state.set_fill_targets(on_1000);
    let (status, _) = call(
        &app,
        &headers,
        "POST",
        path,
        Some(serde_json::json!({"ignore": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mut targets = serde_json::to_value(state.fill_targets_snapshot()).unwrap();
    targets["fill_source"] = serde_json::json!("kg50");
    let (status, body) = call(&app, &headers, "POST", "/api/fill_targets", Some(targets)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        state.gse.lock().unwrap().mass_lock.ignored().is_none(),
        "a fill source change ends the switch"
    );
    no_command(&mut commands);
}

#[tokio::test]
async fn start_fill_over_the_websocket_needs_the_answer_to_the_zero_warning() {
    let (_dir, state, _commands, _headers) = command_dispatch_tests::preauth_fixture().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    *state.auto_zero.lock().unwrap() = crate::auto_zero::Runtime::testing(false);
    state.gse.lock().unwrap().observe_pressure(Some(0.0));
    for i in 0..20 {
        crate::gse::mass_lock::observe(&state, Some(0.6 + i as f32 * 0.001));
    }
    let asked = |state: &Arc<AppState>| {
        state
            .notifications_snapshot()
            .iter()
            .filter(|n| n.message.contains("StartFill not sent: Zero not confirmed"))
            .count()
    };
    for (text, asked_after) in [
        (r#"{"cmd":"StartFill"}"#.to_string(), 1),
        (
            format!(
                r#"{{"cmd":"StartFill","confirm":"{}"}}"#,
                crate::gse::fill_zero::CONFIRM_ID
            ),
            1,
        ),
        (r#"{"cmd":"Abort"}"#.to_string(), 1),
    ] {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        handle_ws_control_text_with_source(
            state.clone(),
            Some("preauth-test".into()),
            tx,
            text.clone(),
            Arc::new(|| true),
        )
        .await;
        assert_eq!(asked(&state), asked_after, "{text}");
    }
}

#[tokio::test]
async fn the_ignore_switch_goes_on_only_while_locked_or_during_a_fill() {
    let (_dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    crate::gse::mass_lock::observe(&state, Some(4.0));
    let app = super::router(state.clone(), String::new());
    let path = "/api/gse/fill-mass-limit/ignore";
    let (status, body) = call(
        &app,
        &headers,
        "POST",
        path,
        Some(serde_json::json!({"ignore": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, crate::gse::mass_lock::IGNORE_UNAVAILABLE);
    assert!(state.gse.lock().unwrap().mass_lock.ignored().is_none());
    let (_, body) = call(&app, &headers, "GET", "/api/gse/status", None).await;
    let served: serde_json::Value = serde_json::from_str(&body).unwrap();
    let switch = &served["fill_mass_limit"]["switch"];
    assert_eq!(switch["available"], false);
    assert_eq!(
        switch["unavailable_reason"],
        crate::gse::mass_lock::IGNORE_UNAVAILABLE
    );
    // Locked: it goes on.
    crate::gse::mass_lock::trip_for_test(&state, 9.0);
    let (_, body) = call(&app, &headers, "GET", "/api/gse/status", None).await;
    let served: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(served["fill_mass_limit"]["switch"]["available"], true);
    let (status, body) = call(
        &app,
        &headers,
        "POST",
        path,
        Some(serde_json::json!({"ignore": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    no_command(&mut commands);
}

#[tokio::test]
async fn allow_nitrous_again_is_refused_until_the_release_and_opens_nothing() {
    let (_dir, state, mut commands, headers) = command_dispatch_tests::preauth_fixture().await;
    *state.state.lock().unwrap() = crate::types::FlightState::Idle;
    crate::gse::mass_lock::trip_for_test(&state, 9.0);
    let app = super::router(state.clone(), String::new());
    let path = "/api/gse/fill-mass-limit/reopen";
    let (status, body) = call(&app, &headers, "POST", path, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, crate::gse::mass_lock::REOPEN_UNAVAILABLE);
    let (_, body) = call(&app, &headers, "GET", "/api/gse/status", None).await;
    let served: serde_json::Value = serde_json::from_str(&body).unwrap();
    let reopen = &served["fill_mass_limit"]["reopen"];
    assert_eq!(reopen["shown"], true);
    assert_eq!(reopen["available"], false);
    assert_eq!(reopen["label"], crate::gse::mass_lock::REOPEN_LABEL);
    crate::gse::mass_lock::release_for_test(&state);
    {
        let rt = state.gse.lock().unwrap();
        assert!(rt.mass_lock.locked() && rt.mass_lock.release_ready());
    }
    // Review M1: the cell goes silent after the release: no reopen.
    let released_at = state.gse.lock().unwrap().now_for_test();
    state
        .gse
        .lock()
        .unwrap()
        .set_now_for_test(Some(released_at + 2_500));
    let (status, body) = call(&app, &headers, "POST", path, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, crate::gse::mass_lock::REOPEN_NOT_WATCHED);
    let (_, body) = call(&app, &headers, "GET", "/api/gse/status", None).await;
    let served: serde_json::Value = serde_json::from_str(&body).unwrap();
    let reopen = &served["fill_mass_limit"]["reopen"];
    assert_eq!(reopen["available"], false);
    assert_eq!(
        reopen["unavailable_reason"],
        crate::gse::mass_lock::REOPEN_NOT_WATCHED
    );
    assert_eq!(served["fill_mass_limit"]["release_ready"], false);
    // Watched again: it may.
    state
        .gse
        .lock()
        .unwrap()
        .set_now_for_test(Some(released_at));
    let (status, body) = call(&app, &headers, "POST", path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let served: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(served["locked"], false);
    assert_eq!(served["reopen"]["shown"], false);
    assert!(!state.gse.lock().unwrap().mass_lock.locked());
    no_command(&mut commands);
}
