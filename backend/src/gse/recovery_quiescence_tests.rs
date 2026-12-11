use super::*;
#[tokio::test]
async fn direct_hitl_tick_cannot_change_active_engine_while_admission_closed() {
    crate::mode_suite!(Hitl);
    let state = crate::state::tests::test_app_state().await;
    state.gse.lock().unwrap().engine.status.phase = Phase::Filling;
    state
        .operator_admission_barrier
        .store(77, std::sync::atomic::Ordering::Release);
    tick(&state, false); // actual engine would fault on lost interlock
    let closed = state.gse.lock().unwrap().engine.status.phase;
    state
        .operator_admission_barrier
        .store(0, std::sync::atomic::Ordering::Release);
    tick(&state, false);
    assert_ne!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::Filling
    );
    assert_eq!(closed, Phase::Filling);
}
#[tokio::test]
async fn actual_report_safety_does_not_publish_old_effects_while_admission_closed() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = crate::state::tests::test_app_state().await;
    {
        let mut runtime = state.gse.lock().unwrap();
        runtime.engine.status.phase = Phase::Filling;
        runtime.observe_valve(ActuatorBoardCommands::NitrogenOpen as u8, true);
    }
    state
        .operator_admission_barrier
        .store(77, std::sync::atomic::Ordering::Release);
    report_safety(&state);
    let closed = state.gse.lock().unwrap().engine.status.phase;
    state
        .operator_admission_barrier
        .store(0, std::sync::atomic::Ordering::Release);
    report_safety(&state);
    assert_ne!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::Filling
    );
    assert_eq!(closed, Phase::Filling);
}
#[tokio::test]
async fn automatic_abort_shared_owner_is_fenced_and_lease_covers_latch_lifetime() {
    let state = crate::state::tests::test_app_state().await;
    state
        .operator_admission_barrier
        .store(77, std::sync::atomic::Ordering::Release);
    let closed_claim = claim_automatic_abort(&state);
    let closed_admitted = closed_claim.is_some();
    drop(closed_claim);
    // Restore only the fixture's automatic owner latch for the independent
    // fresh-positive control, not to make a stale command pass.
    *state.gse.lock().unwrap() = Runtime::default();
    state
        .operator_admission_barrier
        .store(0, std::sync::atomic::Ordering::Release);
    let fresh = claim_automatic_abort(&state).unwrap();
    let during = state
        .operator_dispatch_inflight
        .load(std::sync::atomic::Ordering::Acquire);
    drop(fresh);
    state.gse.abort.settle();
    assert!(!closed_admitted);
    assert_eq!(during, 1);
    assert_eq!(
        state
            .operator_dispatch_inflight
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
    state.manual_abort_intent.request();
    assert!(state.manual_abort_intent.pending_epoch().is_some());
}
#[tokio::test]
async fn actual_worker_old_automatic_abort_cannot_latch_or_persist_new_run() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let mut state = crate::state::tests::test_app_state().await;
    let (commands, receiver) = tokio::sync::mpsc::channel(4);
    Arc::get_mut(&mut state).unwrap().cmd_tx = commands.clone();
    let old = automatic_generation(&state);
    state
        .automatic_generation
        .store(old + 1, std::sync::atomic::Ordering::Release);
    let dir = std::env::temp_dir().join(format!("old-auto-owner-{}", rand::random::<u128>()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("qualification.json");
    state.gse.lock().unwrap().operational.path = Some(path.clone());
    commands
        .try_send(TelemetryCommand::AutomaticAbort { generation: old })
        .unwrap();
    commands
        .try_send(TelemetryCommand::QueuedOperator {
            launch_hold: None,
            recovery_origin: None,
            launch_revision: None,
            generation: old + 1,
            command: Box::new(TelemetryCommand::Postinit),
            plumbing_origin: None,
        })
        .unwrap();
    let (_db_tx, db_rx) = tokio::sync::mpsc::channel(8);
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]),
    ));
    let worker = tokio::spawn(crate::telemetry_task::telemetry_task(
        state.clone(),
        router,
        vec![],
        receiver,
        db_rx,
        state.shutdown_subscribe(),
    ));
    let progress = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !state
            .last_command_ms
            .lock()
            .unwrap()
            .contains_key("Postinit")
        {
            tokio::task::yield_now().await;
        }
    })
    .await;
    state.request_shutdown();
    worker.await.unwrap();
    let persisted = std::fs::read(&path).ok();
    let latched = state
        .gse
        .lock()
        .unwrap()
        .operational
        .saved
        .automatic_abort_claimed;
    let phase = state.gse.lock().unwrap().engine.status.phase;
    let _ = std::fs::remove_dir_all(&dir);
    progress.unwrap();
    assert!(
        !latched,
        "stale queued Abort must not mutate a current owner before its epoch check"
    );
    assert_ne!(phase, Phase::Fault);
    assert!(
        persisted.is_none(),
        "stale queued Abort must not write the new run journal"
    );
}
