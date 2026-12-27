use super::*;
use sedsnet::packet::Packet;
use sedsnet::router::{Router, RouterConfig};
fn fixture_state_proofs(state: &AppState) {
    // Modeled authoritative readbacks isolate these pre-existing Stop/SDK
    // ownership tests. The board_abort actual-SDK matrix tests the real
    // nonce/issuer transport path separately, without this fixture.
    for board in crate::board_abort::BOARDS {
        let at = Instant::now();
        let revision = state.board_abort.query_revision(board);
        state.board_abort.observe_status(
            board,
            42,
            8,
            1,
            Some(1),
            false,
            true,
            at,
            revision,
            at,
            1,
        );
    }
}
fn clocked_router(config: RouterConfig) -> Router {
    let router = Router::new(config);
    crate::telemetry_task::refresh_host_network_time(
        &router,
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    router
}
fn launch_packet() -> Packet {
    Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
        ],
        "GS",
        100,
        Arc::from(&[1u8][..]),
    )
    .unwrap()
}
fn manual_packet() -> Packet {
    Packet::new(
        crate::telemetry_schema::data_type("ABORT"),
        &[crate::telemetry_schema::endpoint("ABORT")],
        "GS",
        100,
        Arc::from(&b"manual"[..]),
    )
    .unwrap()
}
#[tokio::test]
async fn board_abort_queued_launch_origin_cannot_refresh_after_abort_and_fresh_clear() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "board_abort_queued_launch_origin_cannot_refresh_after_abort_and_fresh_clear",
    ) {
        return;
    }
    let state = crate::state::tests::test_app_state().await;
    let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let capture = received.clone();
    let router = Arc::new(clocked_router(RouterConfig::new([
        crate::ignition_pair::fixture::handler(&state, move |_| {
            capture.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }),
    ])));
    let mut actual_peers = crate::ignition_pair::fixture::Peers::warm(&state, router.clone()).await;
    let revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    let generation = automatic_generation(&state);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    tx.send(TelemetryCommand::QueuedOperator {
        launch_hold: None,
        recovery_origin: None,
        generation,
        command: Box::new(TelemetryCommand::Launch),
        plumbing_origin: None,
        launch_revision: revision,
    })
    .await
    .unwrap();
    state
        .board_abort
        .observe_abort(crate::types::Board::ActuatorBoard, Instant::now(), 10_000);
    actual_peers.refresh(&state).await;
    let TelemetryCommand::QueuedOperator {
        launch_revision, ..
    } = rx.recv().await.unwrap()
    else {
        panic!("real application queue must retain its original envelope")
    };
    let kind = crate::telemetry_schema::data_type("FLIGHT_COMMAND");
    let old_accepted =
        queue_controller_with_launch_revision(&state, &router, kind, &[1], launch_revision)
            .unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    assert_eq!(
        received.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "old queued intent acquired actual SDK owner delivery"
    );
    assert!(!old_accepted);
    let fresh = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    assert_ne!(fresh, launch_revision);
    assert!(queue_controller_with_launch_revision(&state, &router, kind, &[1], fresh).unwrap());
    router.process_all_queues_with_timeout(0).unwrap();
    assert_eq!(received.load(std::sync::atomic::Ordering::SeqCst), 1);
}
#[tokio::test]
async fn board_abort_queued_launch_origin_cannot_refresh_after_stop_without_board_abort() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "board_abort_queued_launch_origin_cannot_refresh_after_stop_without_board_abort",
    ) {
        return;
    }
    let state = crate::state::tests::test_app_state().await;
    let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let capture = received.clone();
    let router = Arc::new(clocked_router(RouterConfig::new([
        crate::ignition_pair::fixture::handler(&state, move |_| {
            capture.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }),
    ])));
    let _actual_peers = crate::ignition_pair::fixture::Peers::warm(&state, router.clone()).await;
    let revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    let generation = automatic_generation(&state);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    tx.send(TelemetryCommand::QueuedOperator {
        launch_hold: None,
        recovery_origin: None,
        generation,
        command: Box::new(TelemetryCommand::Launch),
        plumbing_origin: None,
        launch_revision: revision,
    })
    .await
    .unwrap();
    state.manual_abort_intent.request_untimed();
    // Model SDK ownership retirement, not physical recovery. No board
    // Abort report is introduced: the retained Stop epoch alone fences it.
    state.manual_abort_intent.try_claim().unwrap().accepted();
    assert_eq!(state.board_abort.masks().0, 0);
    crate::board_abort::synchronize_stop_revision(&state);
    let TelemetryCommand::QueuedOperator {
        launch_revision, ..
    } = rx.recv().await.unwrap()
    else {
        panic!("real application queue must retain its original envelope")
    };
    let kind = crate::telemetry_schema::data_type("FLIGHT_COMMAND");
    let old_accepted =
        queue_controller_with_launch_revision(&state, &router, kind, &[1], launch_revision)
            .unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    assert_eq!(
        received.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "old queued intent acquired actual SDK owner delivery"
    );
    assert!(!old_accepted);
    let fresh = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    assert_ne!(fresh, launch_revision);
    assert!(queue_controller_with_launch_revision(&state, &router, kind, &[1], fresh).unwrap());
    router.process_all_queues_with_timeout(0).unwrap();
    assert_eq!(received.load(std::sync::atomic::Ordering::SeqCst), 1);
}
#[tokio::test]
async fn exhausted_stop_epochs_never_certify_unchanged_launch_admission() {
    for deferred in [false, true] {
        let state = crate::state::tests::test_app_state().await;
        fixture_state_proofs(&state);
        if deferred {
            state.deferred_abort.exhaust_manual_epoch_for_test();
        } else {
            state.manual_abort_intent.exhaust_epoch_for_test();
        }
        assert!(
            inhibit_automatic_actions_for_launch(&state)
                .unwrap_err()
                .contains("epoch exhausted")
        );
        if !crate::runtime_mode::is_hitl() {
            assert!(
                commit_fire_intent(&state)
                    .unwrap_err()
                    .contains("epoch exhausted")
            );
        }
        assert!(
            !state
                .launch_history
                .lock()
                .unwrap()
                .automatic_actions_inhibited()
        );
        let router = clocked_router(RouterConfig::new([]));
        assert!(
            queue_admitted_launch_packets(
                &state,
                &router,
                LaunchAdmission::capture(&state),
                vec![launch_packet()]
            )
            .unwrap_err()
            .contains("epoch exhausted")
        );
        assert!(
            !router
                .has_pending_reliable_tx_type(crate::telemetry_schema::data_type("FLIGHT_COMMAND"))
        );
        if !deferred {
            assert_eq!(state.manual_abort_intent.request(), u64::MAX);
            assert!(state.manual_abort_intent.pending_epoch().is_some());
        }
    }
}
/// Without network time the FLIGHT_STATE Launch cannot be stamped: refused
/// before the intent is saved. HITL publishes no FLIGHT_STATE.
#[test]
fn launch_without_network_time_is_refused_up_front() {
    use crate::station_mode::Mode;
    let untimed = Router::new(RouterConfig::new([]));
    for mode in [
        Mode::Normal,
        Mode::TestFire,
        Mode::IntegratedGroundTest,
        Mode::Hitl,
    ] {
        let _mode = crate::runtime_mode::test_support::thread_mode(mode);
        let refused = launch_network_time(&untimed);
        if mode == Mode::Hitl {
            assert_eq!(refused, Ok(()));
        } else {
            assert!(
                refused
                    .unwrap_err()
                    .contains("network UTC is not available")
            );
        }
        assert_eq!(
            launch_network_time(&clocked_router(RouterConfig::new([]))),
            Ok(())
        );
    }
}
/// HITL "no way out" paths: none of these can veto a fresh press when no
/// board on the network reports Abort.
#[tokio::test]
async fn hitl_fresh_press_is_not_held_by_undeliverable_state() {
    crate::mode_suite!(Hitl);
    let stopped = crate::state::tests::test_app_state().await;
    let router = Arc::new(clocked_router(RouterConfig::new([])));
    stopped.topology_router.set(router.clone()).unwrap();
    stopped.set_abort_indicator_latched(true);
    let revision = crate::board_abort::capture_launch_revision_named(&stopped, "Launch");
    assert!(
        inhibit_automatic_actions_for_launch_revision(&stopped, revision).is_ok(),
        "a Stop that never reached an absent board must not hold a fresh press"
    );
    let state = crate::state::tests::test_app_state().await;
    let router = Arc::new(clocked_router(RouterConfig::new([])));
    state.topology_router.set(router.clone()).unwrap();
    for name in [
        "ABORT",
        "VALVE_COMMAND",
        "ACTUATOR_COMMAND",
        "FLIGHT_COMMAND",
    ] {
        let kind = crate::telemetry_schema::data_type(name);
        let payload: &[u8] = if name == "ABORT" { b"manual" } else { b"\x00" };
        router
            .tx_queue(
                Packet::new(
                    kind,
                    &[match name {
                        "VALVE_COMMAND" => crate::telemetry_schema::endpoint("VALVE_BOARD"),
                        "ACTUATOR_COMMAND" => crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
                        _ => crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
                    }],
                    "GS",
                    100,
                    Arc::from(payload),
                )
                .unwrap(),
            )
            .unwrap();
    }
    let revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    assert!(
        inhibit_automatic_actions_for_launch_revision(&state, revision).is_ok(),
        "commands retained for absent boards must not hold a fresh press"
    );
}
/// Only the dedicated reset unlocks Launch; a T-clock reset must not.
#[tokio::test]
async fn t_clock_reset_does_not_unlock_launch() {
    let state = crate::state::tests::test_app_state().await;
    let router = Arc::new(clocked_router(RouterConfig::new([])));
    state.topology_router.set(router.clone()).unwrap();
    crate::gse::qualified_launch_proofs_for_test(&state);
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    state.reset_launch_clock();
    let revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    assert_eq!(
        inhibit_automatic_actions_for_launch_revision(&state, revision).unwrap_err(),
        LAUNCH_LOCKED_MESSAGE
    );
}
/// Turbocharge is pre-fire: it must be finished or cancelled before Launch.
#[tokio::test]
async fn launch_is_refused_while_turbocharge_runs() {
    let state = crate::state::tests::test_app_state().await;
    let router = Arc::new(clocked_router(RouterConfig::new([])));
    state.topology_router.set(router.clone()).unwrap();
    crate::gse::qualified_launch_proofs_for_test(&state);
    state.gse.lock().unwrap().engine.status.phase = Phase::Turbocharge;
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::Launch),
        Some(false)
    );
    let revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    assert_eq!(
        inhibit_automatic_actions_for_launch_revision(&state, revision).unwrap_err(),
        TURBOCHARGE_UNFINISHED_MESSAGE
    );
    state.gse.lock().unwrap().engine.status.phase = Phase::Idle;
    let revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    assert!(inhibit_automatic_actions_for_launch_revision(&state, revision).is_ok());
}
/// A Stop pressed after Launch was pressed still cancels that Launch.
#[tokio::test]
async fn hitl_stop_pressed_after_launch_press_still_cancels_it() {
    crate::mode_suite!(Hitl);
    let state = crate::state::tests::test_app_state().await;
    let router = Arc::new(clocked_router(RouterConfig::new([])));
    state.topology_router.set(router.clone()).unwrap();
    let revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    let ticket = inhibit_automatic_actions_for_launch_revision(&state, revision).unwrap();
    let _ = state.manual_abort_intent.request();
    assert!(queue_admitted_launch_packets(&state, &router, ticket, vec![launch_packet()]).is_err());
}
#[tokio::test]
async fn retained_or_deferred_manual_abort_blocks_launch_before_sdk_admission() {
    crate::mode_suite!(Normal, TestFire, Testing);
    for deferred in [false, true] {
        let state = crate::state::tests::test_app_state().await;
        fixture_state_proofs(&state);
        let router = Arc::new(clocked_router(RouterConfig::new([])));
        state.topology_router.set(router.clone()).unwrap();
        if deferred {
            state
                .deferred_abort
                .observe(&manual_packet(), automatic_generation(&state));
        } else {
            state.manual_abort_intent.request();
        }
        let error = inhibit_automatic_actions_for_launch(&state).unwrap_err();
        eprintln!("STOP_PREPARATION_REFUSAL deferred={deferred} error={error}");
        assert_eq!(
            error,
            "Manual Abort invalidated launch admission; no launch effect was admitted"
        );
        if !crate::runtime_mode::is_hitl() {
            assert_eq!(
                commit_fire_intent(&state).unwrap_err(),
                "Manual Abort invalidated launch admission; no launch effect was admitted"
            );
        }
        for kind in [
            "ABORT",
            "FLIGHT_COMMAND",
            "VALVE_COMMAND",
            "ACTUATOR_COMMAND",
        ] {
            assert!(
                !router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(kind)),
                "Stop refusal must create no SDK owner: {kind}"
            );
        }
        assert!(
            !state
                .launch_history
                .lock()
                .unwrap()
                .automatic_actions_inhibited()
        );
    }
}
#[tokio::test]
async fn abort_between_durable_admission_and_final_sdk_queue_cannot_be_lost() {
    for deferred in [false, true] {
        let state = crate::state::tests::test_app_state().await;
        fixture_state_proofs(&state);
        let router = clocked_router(RouterConfig::new([]));
        let ticket = inhibit_automatic_actions_for_launch(&state).unwrap();
        if deferred {
            state
                .deferred_abort
                .observe(&manual_packet(), automatic_generation(&state));
        } else {
            state.manual_abort_intent.request();
        }
        assert!(
            queue_admitted_launch_packets(&state, &router, ticket, vec![launch_packet()])
                .unwrap_err()
                .contains("Manual Abort")
        );
        assert!(
            !router
                .has_pending_reliable_tx_type(crate::telemetry_schema::data_type("FLIGHT_COMMAND"))
        );
        assert!(
            state
                .launch_history
                .lock()
                .unwrap()
                .automatic_actions_inhibited()
        );
    }
    // A request accepted and fully handed off between the two checks must
    // still invalidate the old epoch even when its pending bit is clear.
    let state = crate::state::tests::test_app_state().await;
    fixture_state_proofs(&state);
    let router = clocked_router(RouterConfig::new([]));
    let ticket = inhibit_automatic_actions_for_launch(&state).unwrap();
    state.manual_abort_intent.request();
    state.manual_abort_intent.try_claim().unwrap().accepted();
    assert!(state.manual_abort_intent.pending_epoch().is_none());
    assert!(queue_admitted_launch_packets(&state, &router, ticket, vec![launch_packet()]).is_err());
}
#[tokio::test]
async fn journal_wait_does_not_block_new_manual_intent_and_final_queue_rechecks_it() {
    let state = crate::state::tests::test_app_state().await;
    fixture_state_proofs(&state);
    let journal = state.launch_history.lock().unwrap();
    let worker_state = state.clone();
    let worker = std::thread::spawn(move || inhibit_automatic_actions_for_launch(&worker_state));
    // Generous bound: a loaded host can take well over a second to reach
    // the wait. Never panic while holding the journal: unwinding would
    // poison it and the worker would then panic on it.
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if state.gse.try_lock().is_err() {
            break;
        }
        if worker.is_finished() || std::time::Instant::now() >= limit {
            drop(journal);
            panic!(
                "launch must reach the actual journal wait: {:?}",
                worker.join().map(|result| result.map(|_| ()))
            );
        }
        std::thread::yield_now();
    }
    // The real launch function holds GSE and waits on the held journal.
    // Stop admission remains an immediate independent RAM operation.
    assert_eq!(state.manual_abort_intent.request(), 1);
    drop(journal);
    let ticket = worker.join().unwrap().unwrap();
    let router = clocked_router(RouterConfig::new([]));
    assert!(queue_admitted_launch_packets(&state, &router, ticket, vec![launch_packet()]).is_err());
    assert!(
        !router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type("FLIGHT_COMMAND"))
    );
    assert!(state.manual_abort_intent.pending_epoch().is_some());
}
#[tokio::test]
async fn final_sdk_queue_never_executes_local_callbacks_or_flushes_under_intent_lock() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "final_sdk_queue_never_executes_local_callbacks_or_flushes_under_intent_lock",
    ) {
        return;
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    let state = crate::state::tests::test_app_state().await;
    let local = Arc::new(AtomicUsize::new(0));
    let seen = local.clone();
    let router = Arc::new(clocked_router(RouterConfig::new([
        crate::ignition_pair::fixture::handler(&state, move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    ])));
    let _actual_peers = crate::ignition_pair::fixture::Peers::warm(&state, router.clone()).await;
    let ticket = inhibit_automatic_actions_for_launch(&state).unwrap();
    assert_eq!(
        queue_admitted_launch_packets(&state, &router, ticket, vec![launch_packet()]).unwrap(),
        if crate::runtime_mode::is_hitl() { 1 } else { 2 }
    );
    assert_eq!(
        local.load(Ordering::SeqCst),
        0,
        "tx_queue must remain queue-only"
    );
    router.process_all_queues_with_timeout(0).unwrap();
    assert_eq!(
        local.load(Ordering::SeqCst),
        1,
        "only the controller packet targets GROUND_STATION; Launch7 targets FLIGHT_STATE"
    );
    assert_eq!(
        state.manual_abort_intent.request(),
        1,
        "fresh Stop after linearization remains accepted"
    );
}
#[tokio::test]
async fn sdk_admission_failure_reports_actual_partial_ownership_without_retry_or_unlatching() {
    const NAME: &str = "gse::final_launch_admission_tests::sdk_admission_failure_reports_actual_partial_ownership_without_retry_or_unlatching";
    if std::env::var_os("GS_FINAL_LAUNCH_BUDGET_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env("GS_FINAL_LAUNCH_BUDGET_CHILD", "1")
            .env("GS_SIM_MODE", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    // Keep the original empty-router SDK capacity boundary separately from
    // the admission integration, which now requires genuine same-router
    // discovery and queried board proof before any original offer.
    let make_router = |budget: usize| {
        let memory =
            sedsnet::config::RuntimeMemoryConfig::new(budget, 1, budget.min(128), 1.25).unwrap();
        clocked_router(RouterConfig::new([]).with_memory_config(memory).unwrap())
    };
    let fits = |budget| make_router(budget).tx_queue(launch_packet()).is_ok();
    let (mut lower, mut upper) = (16usize, 16usize);
    while !fits(upper) {
        lower = upper;
        upper *= 2;
        assert!(upper <= 1_048_576, "bounded fixture must admit one owner");
    }
    while upper - lower > 1 {
        let middle = lower + (upper - lower) / 2;
        if fits(middle) {
            upper = middle
        } else {
            lower = middle
        }
    }
    let valve = || {
        Packet::new(
            crate::telemetry_schema::data_type("VALVE_COMMAND"),
            &[
                crate::telemetry_schema::endpoint("GROUND_STATION"),
                crate::telemetry_schema::endpoint("VALVE_BOARD"),
            ],
            "GS",
            100,
            Arc::from(&[crate::rocket_commands::ValveBoardCommands::Sequence as u8][..]),
        )
        .unwrap()
    };
    let mut bare_partial = false;
    for budget in upper..upper + 256 {
        let router = make_router(budget);
        if router.try_tx_queue(launch_packet()).is_ok() && router.try_tx_queue(valve()).is_err() {
            assert!(
                router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(
                    "FLIGHT_COMMAND"
                ))
            );
            assert!(
                !router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(
                    "VALVE_COMMAND"
                ))
            );
            bare_partial = true;
            break;
        }
    }
    assert!(
        bare_partial,
        "the original bare SDK partial boundary remains exercised independently"
    );
    let bare_zero = make_router(16);
    assert!(bare_zero.try_tx_queue(launch_packet()).is_err());
    assert!(
        !bare_zero
            .has_pending_reliable_tx_type(crate::telemetry_schema::data_type("FLIGHT_COMMAND"))
    );
    let mut partial_seen = false;
    // Budgets just above the measured warm-up floor, which grows with the
    // registered GS schema; never hard-coded.
    let floor = crate::ignition_pair::constrained_fixture::warm_floor().await;
    for budget in crate::ignition_pair::constrained_fixture::budgets_above_floor(floor) {
        let mut scene = crate::ignition_pair::constrained_fixture::Scene::new(budget).await;
        scene.warm().await.unwrap();
        scene.preload_readonly_gps_pressure();
        assert!(
            scene.scope_current(),
            "pair and required scope must remain current at original offer"
        );
        let state = &scene.state;
        let router = &scene.host;
        let ticket = inhibit_automatic_actions_for_launch(state).unwrap();
        if let Err(message) = queue_prepared_launch_packets(
            state,
            router,
            ticket,
            vec![launch_packet(), valve()],
            None,
        ) && message.contains("partly delivered (1/2)")
        {
            // The rest was refused for good: the station aborts so every
            // board agrees (launch-partial-delivery-abort), and reports
            // the ownership truthfully.
            assert!(
                message
                    .contains("Launch only partly delivered (1/2): aborted so every board agrees"),
                "{message}"
            );
            // Rylan msg472: the station's own Stop, tagged so it gets no
            // further copy once PILOT is open.
            assert!(
                state
                    .manual_abort_intent
                    .is_automatic(state.manual_abort_intent.epoch()),
                "the partial-delivery Abort is station-generated"
            );
            assert!(
                router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(
                    "FLIGHT_COMMAND"
                ))
            );
            assert!(
                !router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(
                    "VALVE_COMMAND"
                ))
            );
            assert!(
                state
                    .launch_history
                    .lock()
                    .unwrap()
                    .automatic_actions_inhibited()
            );
            assert_eq!(
                state.manual_abort_intent.epoch(),
                1,
                "a partial delivery requests the Abort"
            );
            partial_seen = true;
        }
        scene.state.request_shutdown();
        scene.state.telemetry_db_pool().close().await;
        scene.state.auth_db.close().await;
        if partial_seen {
            break;
        }
    }
    assert!(
        partial_seen,
        "actual SDK must retain the first admitted owner when second admission fails"
    );
    // Additional readonly Ordered QUERY pressure is an actual retained
    // SDK owner; fresh proof remains valid and no queue is processed.
    // The first budget above the floor that still admits the QUERY owner
    // on top of the GPS pressure.
    let mut queried = None;
    for budget in crate::ignition_pair::constrained_fixture::budgets_above_floor(floor) {
        let mut scene = crate::ignition_pair::constrained_fixture::Scene::new(budget).await;
        scene.warm().await.unwrap();
        scene.preload_readonly_gps_pressure();
        if scene.preload_readonly_query(crate::types::Board::RFBoard) {
            queried = Some(scene);
            break;
        }
        scene.close().await;
    }
    let scene = queried.expect("a readonly QUERY owner must fit above the warm-up floor");
    let state = &scene.state;
    let ticket = inhibit_automatic_actions_for_launch(state).unwrap();
    let refused =
        queue_prepared_launch_packets(state, &scene.host, ticket, vec![launch_packet()], None)
            .unwrap_err();
    assert!(refused.contains("accepted 0/1"));
    assert!(refused.contains("queue saturated"));
    assert!(
        !scene
            .host
            .has_pending_reliable_tx_type(crate::telemetry_schema::data_type("FLIGHT_COMMAND"))
    );
    assert!(
        !scene
            .host
            .has_pending_reliable_tx_type(crate::telemetry_schema::data_type("VALVE_COMMAND"))
    );
    assert!(
        state
            .launch_history
            .lock()
            .unwrap()
            .automatic_actions_inhibited()
    );
    assert_eq!(
        state.manual_abort_intent.epoch(),
        0,
        "queue refusal never automatically Aborts"
    );
    scene.state.request_shutdown();
    scene.state.telemetry_db_pool().close().await;
    scene.state.auth_db.close().await;
}
