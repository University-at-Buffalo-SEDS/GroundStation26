use super::*;
use futures::FutureExt;
use std::sync::atomic::Ordering;
fn cross_epoch(state: &AppState) {
    state
        .operator_admission_barrier
        .store(77, Ordering::Release);
    state.automatic_generation.fetch_add(1, Ordering::AcqRel);
    state.operator_admission_barrier.store(0, Ordering::Release);
}
#[tokio::test]
async fn real_auth_delayed_clear_cannot_clear_new_run_owner_or_managed_state() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if crate::operator_queue::isolated_case(
        module_path!(),
        "real_auth_delayed_clear_cannot_clear_new_run_owner_or_managed_state",
    ) {
        return;
    }
    let (_root, state, _commands, headers) =
        crate::web::command_dispatch_tests::preauth_fixture().await;
    let (state, router, _seen, path) = automatic_abort::tests::fixture_with_state(state).await;
    drop(claim_automatic_abort(&state).unwrap());
    state.gse.abort.settle();
    let before = std::fs::read(&path).unwrap();
    let held = state.auth_db.acquire().await.unwrap();
    let request = clear_abort(State(state.clone()), headers.clone());
    tokio::pin!(request);
    assert!(request.as_mut().now_or_never().is_none());
    cross_epoch(&state);
    drop(held);
    let stale = request.await.status();
    let latched_after_stale = state
        .gse
        .lock()
        .unwrap()
        .operational
        .saved
        .automatic_abort_claimed;
    let file_after_stale = std::fs::read(&path).unwrap();
    let fresh = clear_abort(State(state.clone()), headers).await.status();
    let fresh_latched = state
        .gse
        .lock()
        .unwrap()
        .operational
        .saved
        .automatic_abort_claimed;
    let cached = router
        .get_cached_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .unwrap();
    let _ = std::fs::remove_file(path);
    assert!(
        latched_after_stale,
        "old handler actually cleared the new run's owner before status check"
    );
    assert_eq!(file_after_stale, before);
    assert_eq!(stale, StatusCode::CONFLICT);
    assert_eq!(fresh, StatusCode::OK);
    assert!(!fresh_latched);
    assert_eq!(cached.unwrap().payload(), &[FlightState::Idle as u8]);
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
}
#[tokio::test]
async fn real_auth_delayed_qualification_reset_cannot_revoke_new_run_confirmation() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if crate::operator_queue::isolated_case(
        module_path!(),
        "real_auth_delayed_qualification_reset_cannot_revoke_new_run_confirmation",
    ) {
        return;
    }
    let (root, state, _commands, headers) =
        crate::web::command_dispatch_tests::preauth_fixture().await;
    state.set_local_flight_state(FlightState::Idle);
    let path = root.0.join("qualification.json");
    {
        let mut runtime = state.gse.lock().unwrap();
        runtime.operational.path = Some(path.clone());
        runtime.engine.config.dry_self_test_confirmed = true;
    }
    let held = state.auth_db.acquire().await.unwrap();
    let request = reset_qualification(State(state.clone()), headers.clone());
    tokio::pin!(request);
    assert!(request.as_mut().now_or_never().is_none());
    cross_epoch(&state);
    drop(held);
    let stale = request.await.status();
    let confirmation_after_stale = state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .dry_self_test_confirmed;
    let file_after_stale = std::fs::read(&path).ok();
    let fresh = reset_qualification(State(state.clone()), headers)
        .await
        .status();
    assert!(
        confirmation_after_stale,
        "old reset actually changed current RAM before status assertion"
    );
    assert!(file_after_stale.is_none());
    assert_eq!(stale, StatusCode::CONFLICT);
    assert_eq!(fresh, StatusCode::OK);
    assert!(
        !state
            .gse
            .lock()
            .unwrap()
            .engine
            .config
            .dry_self_test_confirmed
    );
    assert!(path.is_file());
}
#[tokio::test]
async fn real_auth_delayed_confirmation_cannot_grant_new_run_consent() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if crate::operator_queue::isolated_case(
        module_path!(),
        "real_auth_delayed_confirmation_cannot_grant_new_run_consent",
    ) {
        return;
    }
    let (_root, state, _commands, headers) =
        crate::web::command_dispatch_tests::preauth_fixture().await;
    let held = state.auth_db.acquire().await.unwrap();
    let request = self_test_confirmation(
        State(state.clone()),
        headers.clone(),
        Json(SelfTestConfirmation { confirmed: true }),
    );
    tokio::pin!(request);
    assert!(request.as_mut().now_or_never().is_none());
    cross_epoch(&state);
    drop(held);
    let stale = request.await.status();
    let confirmation_after_stale = state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .dry_self_test_confirmed;
    let fresh = self_test_confirmation(
        State(state.clone()),
        headers,
        Json(SelfTestConfirmation { confirmed: true }),
    )
    .await
    .status();
    assert!(
        !confirmation_after_stale,
        "old consent actually reached current runtime"
    );
    assert_eq!(stale, StatusCode::CONFLICT);
    assert_eq!(fresh, StatusCode::OK);
    assert!(
        state
            .gse
            .lock()
            .unwrap()
            .engine
            .config
            .dry_self_test_confirmed
    );
}
