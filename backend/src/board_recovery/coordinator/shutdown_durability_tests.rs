use super::*;
#[tokio::test]
async fn sealed_taken_running_owner_never_looks_idle_or_accepts_late_confirmation() {
    let state = crate::state::tests::test_app_state().await;
    let release = Arc::new(tokio::sync::Notify::new());
    let released = release.clone();
    {
        let mut control = state.board_recovery.coordinator.0.lock().unwrap();
        control.expected[index(Board::DaqBoard).unwrap()] = Some(123);
        control.operation = Some(json!({"completed":false,"phase":"applying"}));
        control.task = Some(tokio::spawn(async move {
            released.notified().await;
        }));
    }
    let origin = Token::capture(&state, 0);
    let mut owner = state
        .board_recovery
        .coordinator
        .seal_shutdown_and_take_owner()
        .unwrap();
    assert!(
        !manual_utc_idle(&state),
        "taken handle incorrectly reopened idle"
    );
    assert_eq!(
        state.board_recovery.coordinator.0.lock().unwrap().expected
            [index(Board::DaqBoard).unwrap()],
        Some(123),
        "shutdown destroyed admitted application context"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(1), &mut owner)
            .await
            .is_err()
    );
    // Taking/awaiting this owner holds no coordinator or Stop lock.
    assert!(state.board_recovery.coordinator.0.try_lock().is_ok());
    let before = state.manual_abort_intent.epoch();
    state.manual_abort_intent.request();
    assert!(state.manual_abort_intent.epoch() > before);
    let response = admit_confirmation(
        state.clone(),
        HeaderMap::new(),
        crate::auth::AuthPrincipal {
            roles: vec![],
            username: Some("shutdown-fixture".into()),
            permissions: Default::default(),
            expires_at_ms: None,
            anonymous: false,
            session_type: None,
            command_access: Default::default(),
            calibration_access: Default::default(),
        },
        Confirm {
            ticket: "old-ticket".into(),
            backend_instance: "old-backend".into(),
            principal_context: "old-principal".into(),
            reset_epoch: "0".into(),
            confirmation: "RECOVER".into(),
        },
        origin,
        None,
    );
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    release.notify_one();
    owner.await.unwrap();
    assert!(
        !manual_utc_idle(&state),
        "finished owner silently reopened shutdown"
    );
}
