// Recovery tickets, virgin first legs, permission revocation and preparation stops.

#[tokio::test]
async fn per_board_recovery_does_not_clear_global_abort_and_ticket_is_one_use() {
    if isolated("per_board_recovery_does_not_clear_global_abort_and_ticket_is_one_use") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    assert_eq!(fixture.terminal().await["success"], true);
    assert_eq!(
        fixture.confirm(&ticket).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        fixture.http.state.local_flight_state_snapshot(),
        crate::types::FlightState::Aborted
    );
    for (board, model) in &fixture.models {
        assert_eq!(
            model.lock().unwrap().applied,
            usize::from(*board == Board::ActuatorBoard)
        );
    }
}
#[tokio::test]
async fn virgin_first_leg_io_remains_durably_closed_without_automatic_second_intent() {
    if isolated("virgin_first_leg_io_remains_durably_closed_without_automatic_second_intent") {
        return;
    }
    let fixture = Fixture::new().await;
    {
        let mut m = fixture
            .models
            .iter()
            .find(|(b, _)| *b == Board::ActuatorBoard)
            .unwrap()
            .1
            .lock()
            .unwrap();
        m.boot = u64::MAX;
        m.result = 7;
    }
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    assert!(
        ticket["confirmation"]
            .as_str()
            .unwrap()
            .ends_with("COMMISSION")
    );
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let op = fixture.terminal().await;
    assert_eq!(op["success"], false, "{op}");
    assert_ne!(
        fixture
            .http
            .state
            .operator_admission_barrier
            .load(Ordering::Acquire),
        0
    );
    let m = fixture
        .models
        .iter()
        .find(|(b, _)| *b == Board::ActuatorBoard)
        .unwrap()
        .1
        .lock()
        .unwrap();
    assert_eq!(m.boot, 1);
    assert_eq!(m.applied, 0);
    assert_eq!(m.requests.iter().filter(|p| p.payload()[1] == 1).count(), 1);
    drop(m);
    let reopened = crate::launch_history::Store::open(
        fixture.http.directory.join("clock.json"),
        false,
        None,
        10000,
        0,
    )
    .unwrap();
    assert_ne!(reopened.restored_recovery_barrier().0, 0);
    assert!(!reopened.recovery_pending().unwrap().published);
}
#[tokio::test]
async fn real_routes_require_sendcommands_and_new_stop_invalidates_original_ticket() {
    if isolated("real_routes_require_sendcommands_and_new_stop_invalidates_original_ticket") {
        return;
    }
    let fixture = Fixture::new().await;
    for path in ["/api/board-recovery/prepare", "/api/board-recovery/confirm"] {
        assert_eq!(
            super::super::tests::http(fixture.state(), "POST", path, None, json!({}))
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            super::super::tests::http(fixture.state(), "POST", path, Some("viewer"), json!({}))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    fixture.http.state.manual_abort_intent.request();
    assert_eq!(
        fixture.confirm(&ticket).await.status(),
        StatusCode::CONFLICT
    );
    assert!(
        fixture
            .http
            .state
            .board_recovery
            .coordinator
            .operation()
            .is_none()
    );
    for (_, model) in &fixture.models {
        assert_eq!(model.lock().unwrap().applied, 0);
    }
}
fn confirmation(ticket: &Value) -> Value {
    json!({"ticket":ticket["ticket"],"backend_instance":ticket["backend_instance"],"principal_context":ticket["principal_context"],"reset_epoch":ticket["reset_epoch"],"confirmation":ticket["confirmation"]})
}
#[tokio::test]
async fn actual_http_cancellation_cannot_drop_owned_supervisor_or_bypass_pending_writer() {
    if isolated("actual_http_cancellation_cannot_drop_owned_supervisor_or_bypass_pending_writer") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    let response = PauseGuard::install(&RESPONSE, &fixture.state());
    let writer = crate::web::clock_worker_tests::WriterGuard::install(
        fixture.http.directory.join("clock.json"),
    );
    let state = fixture.state();
    let value = confirmation(&ticket);
    let request = tokio::spawn(async move {
        super::super::tests::http(
            state,
            "POST",
            "/api/board-recovery/confirm",
            Some("operator"),
            value,
        )
        .await
    });
    response.entered().await;
    writer.entered().await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_ne!(
        fixture
            .http
            .state
            .operator_admission_barrier
            .load(Ordering::Acquire),
        0
    );
    assert_eq!(
        fixture
            .http
            .state
            .board_recovery
            .coordinator
            .operation()
            .unwrap()["completed"],
        false
    );
    for (_, model) in &fixture.models {
        assert_eq!(model.lock().unwrap().applied, 0);
    }
    writer.release();
    response.release();
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], true, "{operation}");
}
#[tokio::test]
async fn new_stop_at_actual_final_gate_cannot_be_recaptured_or_publish_success() {
    if isolated("new_stop_at_actual_final_gate_cannot_be_recaptured_or_publish_success") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    let final_gate = PauseGuard::install(&FINAL, &fixture.state());
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    final_gate.entered().await;
    assert!(
        fixture
            .http
            .state
            .launch_history
            .lock()
            .unwrap()
            .recovery_pending()
            .unwrap()
            .verified
    );
    fixture.http.state.manual_abort_intent.request();
    final_gate.release();
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], false, "{operation}");
    assert_ne!(
        fixture
            .http
            .state
            .operator_admission_barrier
            .load(Ordering::Acquire),
        0
    );
    assert!(
        !fixture
            .http
            .state
            .launch_history
            .lock()
            .unwrap()
            .recovery_pending()
            .unwrap()
            .published
    );
}
#[tokio::test]
async fn expired_preparation_query_requires_distinct_new_intent_without_auto_refresh() {
    if isolated("expired_preparation_query_requires_distinct_new_intent_without_auto_refresh") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    tokio::time::sleep(READBACK_TTL + Duration::from_millis(20)).await;
    let state = fixture.state();
    assert!(
        !state.board_recovery.inner.lock().unwrap().values[index(Board::ActuatorBoard).unwrap()]
            .as_ref()
            .unwrap()
            .fresh(Stamp::now())
    );
    let original_offers = || {
        fixture
            .models
            .iter()
            .map(|(_, model)| {
                model
                    .lock()
                    .unwrap()
                    .requests
                    .iter()
                    .map(|packet| (packet.packet_id(), packet.timestamp()))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let before = original_offers();
    let response = fixture.confirm(&ticket).await;
    let status = response.status();
    let rejected = body(response).await;
    eprintln!("EXPIRED_PREPARATION_CONFIRM status={status} body={rejected}");
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(rejected["error"], "preparation_query_expired");
    assert_eq!(
        original_offers(),
        before,
        "an expired confirmation cannot silently query, restamp, or offer recovery"
    );
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .recovery_pending()
            .is_none()
    );
    assert!(
        fixture
            .models
            .iter()
            .all(|(_, model)| model.lock().unwrap().applied == 0)
    );
    // Fresh read-only metadata does not replace the ORIGINAL preparation
    // observation retained inside this ticket.
    fixture.rediscover().await;
    fixture.query(Board::ActuatorBoard).await;
    let after_readonly = original_offers();
    let response = fixture.confirm(&ticket).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(body(response).await["error"], "preparation_query_expired");
    assert_eq!(original_offers(), after_readonly);
    assert!(
        fixture
            .models
            .iter()
            .all(|(_, model)| model.lock().unwrap().applied == 0)
    );
    let fresh = fixture.prepare("recover_abort", Some("AB")).await;
    assert_ne!(
        fresh["ticket"], ticket["ticket"],
        "only a distinct explicit intent may bind a new preparation"
    );
    assert_eq!(fixture.confirm(&fresh).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], true, "{operation}");
    assert_eq!(
        fixture
            .models
            .iter()
            .find(|(board, _)| *board == Board::ActuatorBoard)
            .unwrap()
            .1
            .lock()
            .unwrap()
            .applied,
        1
    );
    assert!(
        fixture
            .models
            .iter()
            .filter(|(board, _)| *board != Board::ActuatorBoard)
            .all(|(_, model)| model.lock().unwrap().applied == 0)
    );
}
#[tokio::test]
async fn partial_board_failure_stays_closed_and_explicit_retry_joins_and_transfers_owner() {
    if isolated("partial_board_failure_stays_closed_and_explicit_retry_joins_and_transfers_owner") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture
        .models
        .iter()
        .find(|(b, _)| *b == Board::FlightComputer)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .fail_result = Some(5);
    for board in BOARDS {
        fixture.query(board).await;
    }
    let first = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&first).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], false, "{operation}");
    let old_owner = fixture
        .http
        .state
        .operator_admission_barrier
        .load(Ordering::Acquire);
    assert_ne!(old_owner, 0);
    assert!(
        !fixture
            .http
            .state
            .launch_history
            .lock()
            .unwrap()
            .recovery_pending()
            .unwrap()
            .published
    );
    fixture
        .models
        .iter()
        .find(|(b, _)| *b == Board::FlightComputer)
        .unwrap()
        .1
        .lock()
        .unwrap()
        .fail_result = None;
    for board in BOARDS {
        fixture.query(board).await;
    }
    let second = fixture.prepare("reset_startup", None).await;
    assert_ne!(first["ticket"], second["ticket"]);
    assert_eq!(fixture.confirm(&second).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], true, "{operation}");
    let marker = fixture
        .http
        .state
        .launch_history
        .lock()
        .unwrap()
        .recovery_pending()
        .unwrap();
    assert_ne!(marker.owner, old_owner);
    assert!(marker.published);
    assert_eq!(
        fixture
            .http
            .state
            .operator_admission_barrier
            .load(Ordering::Acquire),
        0
    );
}
#[tokio::test]
async fn current_permission_revocation_and_ticket_expiry_have_no_board_or_journal_effect() {
    if isolated("current_permission_revocation_and_ticket_expiry_have_no_board_or_journal_effect") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    sqlx::query("UPDATE auth_sessions SET can_send_commands=0 WHERE token=?").bind(crate::auth::session_row_key("operator"))
        .execute(&fixture.http.state.auth_db)
        .await
        .unwrap();
    assert_eq!(
        fixture.confirm(&ticket).await.status(),
        StatusCode::FORBIDDEN
    );
    assert!(
        fixture
            .http
            .state
            .launch_history
            .lock()
            .unwrap()
            .recovery_pending()
            .is_none()
    );
    sqlx::query("UPDATE auth_sessions SET can_send_commands=1 WHERE token=?").bind(crate::auth::session_row_key("operator"))
        .execute(&fixture.http.state.auth_db)
        .await
        .unwrap();
    fixture
        .http
        .state
        .board_recovery
        .coordinator
        .0
        .lock()
        .unwrap()
        .ticket
        .as_mut()
        .unwrap()
        .created -= CONFIRM_TTL + Duration::from_millis(1);
    assert_eq!(
        fixture.confirm(&ticket).await.status(),
        StatusCode::CONFLICT
    );
    for (_, model) in &fixture.models {
        assert_eq!(model.lock().unwrap().applied, 0);
    }
}
#[tokio::test]
async fn actual_sqlite_auth_wait_cannot_freshen_confirm_boundary_after_clock_window() {
    if isolated("actual_sqlite_auth_wait_cannot_freshen_confirm_boundary_after_clock_window") {
        return;
    }
    let fixture = Fixture::new().await;
    fixture.query(Board::ActuatorBoard).await;
    let ticket = fixture.prepare("recover_abort", Some("AB")).await;
    let connection = fixture.http.state.auth_db.acquire().await.unwrap();
    let state = fixture.state();
    let received = Arc::new(tokio::sync::Notify::new());
    *AUTH_RECEIVED.lock().unwrap() = Some((Arc::as_ptr(&state) as usize, received.clone()));
    let mut request = Box::pin(super::super::tests::http(
        state.clone(),
        "POST",
        "/api/board-recovery/confirm",
        Some("operator"),
        confirmation(&ticket),
    ));
    assert!(
        futures::poll!(request.as_mut()).is_pending(),
        "actual request must reach held SQLite auth acquire"
    );
    assert!(
        received.notified().now_or_never().is_some(),
        "request reached actual confirm ingress before auth wait"
    );
    // The real SDK disciplines/slews clock corrections; a setter is NOT a
    // substitute for elapsed source/monotonic time in this control.
    tokio::time::sleep(QUERY_TTL + Duration::from_millis(30)).await;
    drop(connection);
    let response = request.await;
    let status = response.status();
    // A legacy restamp control can actually complete; observe the effect
    // before asserting HTTP status so rejection is not just a DTO check.
    if status == StatusCode::OK {
        let _ = fixture.terminal().await;
    }
    for (_, model) in &fixture.models {
        assert_eq!(
            model.lock().unwrap().applied,
            0,
            "auth-delayed original intent must never gain fresh source time"
        );
    }
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        fixture
            .http
            .state
            .launch_history
            .lock()
            .unwrap()
            .recovery_pending()
            .is_none()
    );
}
/// Preparing a recovery stops the operator Abort re-send before the
/// coordinator drains in-flight ABORTs and takes its fresh queries.
#[tokio::test]
async fn preparing_a_recovery_stops_the_operator_abort_resend() {
    if isolated("preparing_a_recovery_stops_the_operator_abort_resend") {
        return;
    }
    let fixture = Fixture::new().await;
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    let state = fixture.state();
    state.abort_resend.arm(
        state.manual_abort_intent.epoch(),
        crate::manual_abort_intent::WirePolicy::Untimed,
        None,
        crate::manual_abort_resend::send_mark_routed_for_test(),
    );
    assert_eq!(state.abort_resend.active_resends(), Some(0));
    for board in BOARDS {
        fixture.query(board).await;
    }
    let _ticket = fixture.prepare("reset_startup", None).await;
    assert_eq!(
        state.abort_resend.active_resends(),
        None,
        "no re-send after Reset all starts"
    );
}
