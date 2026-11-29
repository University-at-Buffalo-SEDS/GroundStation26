use super::*;

#[tokio::test]
async fn ordinary_epoch_admission_preserves_duplicates_and_reset_reopens_same_command() {
    let state = crate::state::tests::test_app_state().await;
    let generation = automatic_generation(&state);
    let command = TelemetryCommand::Postinit;
    assert_eq!(
        record_operator_command(&state, generation, &command, 10_000, 500),
        OperatorCommandAdmission::Fresh
    );
    assert_eq!(
        record_operator_command(&state, generation, &command, 10_001, 500),
        OperatorCommandAdmission::Duplicate
    );
    // Model only the coordinator's in-memory publication boundary: no
    // physical reset or board proof is authorized by this test helper.
    {
        let _dispatch = dispatch_gate();
        state.last_command_ms.lock().unwrap().clear();
        state
            .automatic_generation
            .store(generation + 1, std::sync::atomic::Ordering::Release);
    }
    assert_eq!(
        record_operator_command(&state, generation, &command, 10_002, 500),
        OperatorCommandAdmission::Stale
    );
    assert!(state.last_command_ms.lock().unwrap().is_empty());
    assert_eq!(
        record_operator_command(&state, generation + 1, &command, 10_003, 500),
        OperatorCommandAdmission::Fresh
    );
}

#[tokio::test]
async fn hitl_board_proof_optional_actual_sdk_launch_absent_boards_and_known_abort_always_blocks() {
    crate::mode_suite!(Hitl);
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "hitl_board_proof_optional_actual_sdk_launch_absent_boards_and_known_abort_always_blocks",
    ) {
        return;
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    let state = crate::state::tests::test_app_state().await;
    state.av_bay_comms_connected.store(true, Ordering::Relaxed);
    state.fill_comms_connected.store(true, Ordering::Relaxed);
    let owners = Arc::new(AtomicUsize::new(0));
    let received = owners.clone();
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([
            crate::ignition_pair::fixture::handler(&state, |_| Ok(())),
            sedsnet::router::EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
                move |packet| {
                    assert_eq!(
                        packet.payload(),
                        &[crate::rocket_commands::FlightComputerCommands::Launch as u8]
                    );
                    received.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            ),
        ])
        .with_sender("GS"),
    ));
    state.topology_router.set(router.clone()).unwrap();
    crate::telemetry_task::refresh_host_network_time(
        &router,
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    let kind = crate::telemetry_schema::data_type("FLIGHT_COMMAND");
    let payload = [crate::rocket_commands::FlightComputerCommands::Launch as u8];
    assert!(!state.board_state_proof_enforced());
    assert_eq!(crate::board_abort::required_mask(&state), 0);
    // With the HITL proof interlock disabled, absent board proof is optional.
    // Verify an actual SDK owner and callback, not merely queue acceptance.
    let missing = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    assert!(
        queue_controller_with_launch_revision(&state, &router, kind, &payload, missing).unwrap()
    );
    assert!(router.has_pending_reliable_tx_type(kind));
    router.process_all_queues_with_timeout(0).unwrap();
    assert_eq!(owners.load(Ordering::SeqCst), 1);
    // Genuine queried AB/VB peers on this exact Arc Router; all other five
    // boards stay absent. No synthetic proof mask or board-status seed.
    let _actual_pair =
        crate::ignition_pair::fixture::Peers::warm_pair_only(&state, router.clone()).await;
    let (aborted, proven) = state.board_abort.masks();
    assert_eq!(aborted, 0);
    assert_eq!(proven, crate::ignition_pair::REQUIRED_MASK);
    assert_eq!(crate::board_abort::required_mask(&state), 0);
    let old = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    assert!(queue_controller_with_launch_revision(&state, &router, kind, &payload, old).unwrap());
    router.process_all_queues_with_timeout(0).unwrap();
    assert_eq!(owners.load(Ordering::SeqCst), 2);
    state.toggle_hitl_safety_interlock(3);
    assert!(state.board_state_proof_enforced());
    // With the proof interlock on, a board on the network without a fresh
    // proof blocks Launch; absent boards would not (HITL bench rule).
    state.mark_board_seen("FC", crate::telemetry_task::get_current_timestamp_ms());
    assert!(
        !queue_controller_with_launch_revision(
            &state,
            &router,
            kind,
            &payload,
            crate::board_abort::capture_launch_revision_named(&state, "Launch")
        )
        .unwrap()
    );
    state.toggle_hitl_safety_interlock(3);
    assert!(
        !queue_controller_with_launch_revision(&state, &router, kind, &payload, old).unwrap(),
        "old intent does not gain authority after off/on policy transitions"
    );
    state.board_abort.observe_abort(
        crate::types::Board::FlightComputer,
        Instant::now(),
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    assert!(
        !queue_controller_with_launch_revision(
            &state,
            &router,
            kind,
            &payload,
            crate::board_abort::capture_launch_revision_named(&state, "Launch")
        )
        .unwrap()
    );
    router.process_all_queues_with_timeout(0).unwrap();
    assert_eq!(owners.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn board_abort_launch_dedup_uses_original_revision_and_preserves_unrelated_history() {
    let state = crate::state::tests::test_app_state().await;
    let generation = automatic_generation(&state);
    let prove = || {
        for board in crate::board_abort::BOARDS {
            let at = Instant::now();
            state.board_abort.observe_status(
                board,
                42,
                8,
                1,
                Some(1),
                false,
                true,
                at,
                state.board_abort.query_revision(board),
                at,
                1,
            );
        }
    };
    // Model only fresh correlated readbacks here; the actual SDK matrix
    // independently exercises query nonce/issuer validation.
    prove();
    let original = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    assert_eq!(
        record_operator_command_with_launch_origin(
            &state,
            generation,
            &TelemetryCommand::Launch,
            10_000,
            500,
            original
        )
        .unwrap(),
        OperatorCommandAdmission::Fresh
    );
    state
        .last_command_ms
        .lock()
        .unwrap()
        .insert("dedup:Postinit".into(), 9999);
    state
        .last_command_ms
        .lock()
        .unwrap()
        .insert("Launch".into(), 9998);
    state
        .board_abort
        .observe_abort(crate::types::Board::ActuatorBoard, Instant::now(), 10_001);
    prove();
    let before = state.last_command_ms.lock().unwrap().clone();
    assert!(
        record_operator_command_with_launch_origin(
            &state,
            generation,
            &TelemetryCommand::Launch,
            10_001,
            500,
            original
        )
        .is_err()
    );
    assert_eq!(*state.last_command_ms.lock().unwrap(), before);
    let fresh = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    assert_ne!(fresh, original);
    assert_eq!(
        record_operator_command_with_launch_origin(
            &state,
            generation,
            &TelemetryCommand::Launch,
            10_002,
            500,
            fresh
        )
        .unwrap(),
        OperatorCommandAdmission::Fresh
    );
    let history = state.last_command_ms.lock().unwrap();
    assert_eq!(history.get("dedup:Postinit"), Some(&9999));
    assert_eq!(history.get("Launch"), Some(&9998));
    assert_eq!(history.get("dedup:Launch"), Some(&10_002));
}

#[tokio::test]
async fn stale_epoch_does_not_refresh_existing_duplicate_entry() {
    let state = crate::state::tests::test_app_state().await;
    let generation = automatic_generation(&state);
    assert_eq!(
        record_operator_command(&state, generation, &TelemetryCommand::Postinit, 10_000, 500),
        OperatorCommandAdmission::Fresh
    );
    let before = state.last_command_ms.lock().unwrap().clone();
    assert_eq!(
        record_operator_command(
            &state,
            generation + 1,
            &TelemetryCommand::Postinit,
            11_000,
            500
        ),
        OperatorCommandAdmission::Stale
    );
    assert_eq!(*state.last_command_ms.lock().unwrap(), before);
}
