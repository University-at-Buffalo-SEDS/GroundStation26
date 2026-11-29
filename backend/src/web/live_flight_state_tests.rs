use super::*;

#[tokio::test]
async fn http_flight_state_matches_runtime_with_empty_recording_history() {
    let mut state = crate::state::tests::test_app_state().await;
    crate::ensure_auth_sessions_table(&state.auth_db)
        .await
        .unwrap();
    let auth_path = std::env::temp_dir().join(format!(
        "gs-flight-state-test-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(
        &auth_path,
        r#"{"version":1,"anonymous":{"view_data":true,"send_commands":false},"users":[]}"#,
    )
    .unwrap();
    Arc::get_mut(&mut state).unwrap().auth =
        Arc::new(crate::auth::AuthManager::new(auth_path.clone()));
    for (expected, network, fill) in [
        (FlightState::Descent, "InFlight", None),
        (FlightState::InFlight, "InFlight", None),
        (FlightState::Startup, "Startup", None),
        (FlightState::NitrousFill, "Fill", Some("NitrousFill")),
        (FlightState::Armed, "Armed", None),
    ] {
        *state.state.lock().unwrap() = expected;
        let response = get_flight_state(State(state.clone()), HeaderMap::new())
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[axum::http::header::CACHE_CONTROL],
            "no-store"
        );
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        // Network-level state (set (a)); the fill sub-phase rides beside it.
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["state"], network, "{expected:?}");
        assert_eq!(body["fill_phase"].as_str(), fill, "{expected:?}");
    }
    std::fs::remove_file(auth_path).unwrap();
}
