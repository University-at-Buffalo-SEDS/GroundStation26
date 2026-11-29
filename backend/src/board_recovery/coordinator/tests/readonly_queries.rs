// Background read-only queries around prepare and confirmation.

#[tokio::test]
async fn prepare_waits_for_background_query_then_uses_new_nonce_without_recovery() {
    let fixture = Fixture::new().await;
    let state = fixture.state();
    fixture.ignition_wire_hold.store(1, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(1), async {
        while fixture.ignition_wire_hold.load(Ordering::Acquire) != 2 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    // The outstanding query is the operator's own Query. The router worker
    // keeps running while the peer wire is held, so its SDK core can be
    // busy at this instant; the operator path must still admit it.
    let response = super::super::operator_board_query(&state, Board::ActuatorBoard).await;
    let status = response.status();
    assert_eq!(status, StatusCode::OK, "{}", body(response).await);
    let at = index(Board::ActuatorBoard).unwrap();
    let old = state.board_recovery.inner.lock().unwrap().queries[at]
        .as_ref()
        .unwrap()
        .nonce;
    assert!(
        !state.board_recovery.inner.lock().unwrap().queries[at]
            .as_ref()
            .unwrap()
            .received
    );
    let release = fixture.ignition_wire_hold.clone();
    let released = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        release.store(0, Ordering::Release);
    });
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    released.await.unwrap();
    assert!(ticket["ticket"].is_string());
    let inner = state.board_recovery.inner.lock().unwrap();
    assert_ne!(inner.queries[at].as_ref().unwrap().nonce, old);
    assert!(inner.queries[at].as_ref().unwrap().received);
    drop(inner);
    let model = fixture
        .models
        .iter()
        .find(|(board, _)| *board == Board::ActuatorBoard)
        .unwrap()
        .1
        .lock()
        .unwrap();
    assert_eq!(model.applied, 0);
    assert!(model.requests.iter().all(|packet| packet.payload()[1] == 0));
    assert!(
        model
            .requests
            .iter()
            .filter(|packet| packet.payload()[1] == 0)
            .count()
            >= 2
    );
}
#[tokio::test]
async fn expired_confirmation_resumes_readonly_queries_without_reopening_manual_utc() {
    let fixture = Fixture::new().await;
    let state = fixture.state();
    let _ticket = fixture.prepare("recover_abort", Some("AB")).await;
    assert!(!manual_utc_idle(&state));
    assert!(!readonly_query_idle(&state));
    {
        let mut control = state.board_recovery.coordinator.0.lock().unwrap();
        control.ticket.as_mut().unwrap().created =
            WallInstant::now() - CONFIRM_TTL - Duration::from_millis(1);
    }
    assert!(!manual_utc_idle(&state));
    assert!(readonly_query_idle(&state));
    let now = Stamp::now();
    let at = index(Board::ActuatorBoard).unwrap();
    let old = {
        let mut inner = state.board_recovery.inner.lock().unwrap();
        inner.values[at].as_mut().unwrap().observed_after =
            now - QUERY_TTL - Duration::from_millis(1);
        let query = inner.queries[at].as_mut().unwrap();
        query.sent = now - QUERY_TTL - Duration::from_millis(1);
        query.nonce
    };
    state
        .network_health
        .lock()
        .unwrap()
        .observe("AB", now.wall, 100);
    let mut refresh = super::super::ReadonlyQueryRefresh::default();
    // Each link has its own turn (the AV bay may be asked in the same
    // pass); the fill turn here is AB, the only fill board it can ask.
    // A busy SDK core is retried after its 250 ms cooldown, never counted as sent.
    for _ in 0..10 {
        let _ = refresh.poll(&state);
        if refresh.last[index(Board::ActuatorBoard).unwrap()].is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert!(
        refresh.last[index(Board::ActuatorBoard).unwrap()].is_some(),
        "AB took the umbilical turn"
    );
    assert_ne!(
        state.board_recovery.inner.lock().unwrap().queries[at]
            .as_ref()
            .unwrap()
            .nonce,
        old
    );
    assert!(!manual_utc_idle(&state));
    {
        let mut control = state.board_recovery.coordinator.0.lock().unwrap();
        control.operation = Some(json!({"completed":false}));
    }
    assert!(!readonly_query_idle(&state));
    state.board_recovery.coordinator.0.lock().unwrap().operation = None;
    assert!(
        fixture
            .models
            .iter()
            .all(|(_, model)| model.lock().unwrap().applied == 0)
    );
}
#[tokio::test]
async fn fixture_query_warmup_never_retries_confirmed_owner_409() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "fixture_query_warmup_never_retries_confirmed_owner_409",
    ) {
        return;
    }
    let fixture = Fixture::new().await;
    let state = fixture.state();
    // Explicit coordinator-state scaffolding: exercise the real external
    // HTTP owner gate, not a synthetic successful SDK/Recovery proof.
    state.board_recovery.coordinator.0.lock().unwrap().operation = Some(json!({"completed":false}));
    let attempts = std::cell::Cell::new(0usize);
    let origin = Token::capture(&state, 0);
    let result = admit_prepare_query(
        || {
            origin_current(&state, origin)
                .then_some(())
                .ok_or("origin changed")
        },
        || {
            attempts.set(attempts.get() + 1);
            let state = state.clone();
            async move {
                let response = super::super::tests::http(
                    state,
                    "POST",
                    "/api/board-recovery/query",
                    Some("operator"),
                    json!({"board":"AB"}),
                )
                .await;
                assert_eq!(response.status(), StatusCode::CONFLICT);
                assert!(
                    response
                        .extensions()
                        .get::<super::super::QueryAdmissionCoreBusy>()
                        .is_none()
                );
                response
            }
        },
    )
    .await;
    assert!(result.is_err());
    assert_eq!(
        attempts.get(),
        1,
        "An external owner refusal must not become a repeated query"
    );
    assert_eq!(
        state
            .board_recovery
            .coordinator
            .0
            .lock()
            .unwrap()
            .operation
            .as_ref()
            .unwrap()["completed"],
        false
    );
}
