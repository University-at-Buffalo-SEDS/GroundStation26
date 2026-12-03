//! Umbilical status, recording queue, valve confirmations and prelaunch reports.

use super::*;

#[tokio::test]
async fn umbilical_status_refreshes_action_policy_immediately() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();

    let before = state
        .action_policy_snapshot()
        .controls
        .into_iter()
        .find(|control| control.cmd == "Nitrogen")
        .expect("Nitrogen control should exist");
    assert_ne!(before.actuated, Some(true));

    let pkt = Packet::new(
        crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::ActuatorBoard.sender_id(),
        111_222,
        Arc::from([ActuatorBoardCommands::NitrogenOpen as u8, 1_u8]),
    )
    .expect("failed to build umbilical status packet");

    let rows = handle_packet(&state, &db_tx, &db_overflow, pkt).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].data_type, VALVE_STATE_DATA_TYPE);
    assert_eq!(
        state.get_umbilical_valve_state(ActuatorBoardCommands::NitrogenOpen as u8),
        Some(true)
    );

    let after = state
        .action_policy_snapshot()
        .controls
        .into_iter()
        .find(|control| control.cmd == "Nitrogen")
        .expect("Nitrogen control should exist");
    assert_eq!(after.actuated, Some(true));

    let close_pkt = Packet::new(
        crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::ActuatorBoard.sender_id(),
        111_223,
        Arc::from([ActuatorBoardCommands::NitrogenClose as u8, 1_u8]),
    )
    .expect("failed to build umbilical close status packet");

    let rows = handle_packet(&state, &db_tx, &db_overflow, close_pkt).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        state.get_umbilical_valve_state(ActuatorBoardCommands::NitrogenOpen as u8),
        Some(false)
    );

    let closed = state
        .action_policy_snapshot()
        .controls
        .into_iter()
        .find(|control| control.cmd == "Nitrogen")
        .expect("Nitrogen control should exist");
    assert_eq!(closed.actuated, Some(false));
}
#[tokio::test]
async fn full_recording_queue_does_not_delay_or_roll_back_live_valve_confirmation() {
    let (db_tx, mut db_rx) = mpsc::channel(1);
    let state = test_app_state(db_tx.clone()).await;
    let overflow = test_db_overflow();
    db_tx
        .send(DbQueueItem::Write(DbWrite::FlightState {
            timestamp_ms: 0,
            state_code: 0,
        }))
        .await
        .unwrap();
    let key = ActuatorBoardCommands::NitrousOpen as u8;
    let make = |on| {
        Packet::new(
            crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "AB",
            0,
            Arc::from([key, on]),
        )
        .unwrap()
    };
    let open = make(1);
    let row = apply_umbilical_status_at_ingress(&state, &open).unwrap();
    assert_eq!(state.get_umbilical_valve_state(key), Some(true));
    let mut pending = Box::pin(persist_umbilical_status(
        &state, &db_tx, &overflow, &open, &row,
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut pending)
            .await
            .is_err()
    );
    let close = make(0);
    apply_umbilical_status_at_ingress(&state, &close).unwrap();
    assert_eq!(state.get_umbilical_valve_state(key), Some(false));
    db_rx.recv().await.unwrap();
    pending.await;
    // Finishing the old recording work must never reopen the live valve.
    assert_eq!(state.get_umbilical_valve_state(key), Some(false));
    match db_rx.recv().await.unwrap() {
        DbQueueItem::Write(DbWrite::Telemetry { values_json, .. }) => {
            let values: Vec<Option<f32>> = serde_json::from_str(&values_json.unwrap()).unwrap();
            assert_eq!(values[5], Some(1.0));
        }
        _ => panic!("expected original arrival-time valve snapshot"),
    }
}
#[tokio::test]
async fn daq_launch_log_status_ingress_preserves_exact_storage_state_without_display_rows() {
    let (db_tx, _db_rx) = mpsc::channel(32);
    let state = test_app_state(db_tx.clone()).await;
    let overflow = test_db_overflow();
    for (name, words) in [
        ("BOARD_HEALTH", {
            let mut words = vec![0; 24];
            words[0] = 1;
            words[4] = 1000;
            words
        }),
        (
            "DAQ_LAUNCH_LOG_STATUS",
            vec![
                u32::MAX - 1,
                0x12345678,
                99,
                0xabcd,
                u32::MAX,
                0xfedcba98,
                0,
            ],
        ),
    ] {
        let payload: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        let packet = Packet::new(
            crate::telemetry_schema::data_type(name),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "DAQ",
            100,
            payload.into(),
        )
        .unwrap();
        assert!(
            handle_packet(&state, &db_tx, &overflow, packet)
                .await
                .is_empty()
        );
    }
    let rows = state
        .network_health
        .lock()
        .unwrap()
        .snapshot(std::time::Instant::now(), false);
    let status = rows
        .iter()
        .find(|r| r.sender_id == "DAQ")
        .unwrap()
        .diagnostics
        .as_ref()
        .unwrap()
        .launch_log
        .as_ref()
        .unwrap();
    assert_eq!(status.session, 0x12345678_fffffffe);
    assert_eq!(status.deadline_utc_ms, 0xabcd_00000063);
    assert_eq!(status.revision, 0xfedcba98_ffffffff);
    assert_eq!(
        status.flags, 0,
        "accepted clock must not invent recorder-ready/open flags"
    );
    let network_now = recording_network_utc_ms()
        .and_then(|t| u64::try_from(t).ok())
        .unwrap_or_else(get_current_timestamp_ms);
    let words = [
        u32::MAX - 1,
        0x12345678,
        99,
        0xabcd,
        u32::MAX,
        0xfedcba98,
        0x31,
    ];
    let payload: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("DAQ_LAUNCH_LOG_STATUS"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "DAQ",
        network_now - 30_000,
        payload.into(),
    )
    .unwrap();
    assert!(
        handle_packet(&state, &db_tx, &overflow, packet)
            .await
            .is_empty()
    );
    let rows = state
        .network_health
        .lock()
        .unwrap()
        .snapshot(std::time::Instant::now(), false);
    let delayed = rows
        .iter()
        .find(|r| r.sender_id == "DAQ")
        .unwrap()
        .diagnostics
        .as_ref()
        .unwrap()
        .launch_log
        .as_ref()
        .unwrap();
    assert!(
        delayed.received_age_ms >= 30_000,
        "queued old open-file report must arrive already stale"
    );
    assert_eq!(delayed.flags, 0x31);
}
#[tokio::test]
async fn ordered_valve_confirmations_accept_rebooted_source_clock() {
    for (board, key) in [
        (
            Board::ActuatorBoard,
            ActuatorBoardCommands::NitrogenOpen as u8,
        ),
        (Board::ValveBoard, ValveBoardCommands::PilotOpen as u8),
    ] {
        let (db_tx, _db_rx) = mpsc::channel(32);
        let state = test_app_state(db_tx.clone()).await;
        let overflow = test_db_overflow();
        // Transport ordering belongs to SEDSNet. A board's clock may reset
        // before time sync after reboot; don't suppress a valid confirmation.
        for (stamp, on) in [(100, 1), (200, 0), (0, 1), (1, 0)] {
            let pkt = Packet::new(
                crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                board.sender_id(),
                stamp,
                Arc::from([key, on]),
            )
            .unwrap();
            let rows = handle_packet(&state, &db_tx, &overflow, pkt).await;
            assert!(!rows.is_empty());
            assert_eq!(state.get_umbilical_valve_state(key), Some(on != 0));
        }
    }
}
#[tokio::test]
async fn same_tick_distinct_valve_packets_update_once_and_replays_never_roll_back_ui_or_pending() {
    for stamp in [0, 1234] {
        let (db_tx, _db_rx) = mpsc::channel(32);
        let state = test_app_state(db_tx.clone()).await;
        let overflow = test_db_overflow();
        let key = ActuatorBoardCommands::NitrogenOpen as u8;
        let make = |value, nonce| {
            Packet::new_with_nonce(
                crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                "AB",
                stamp,
                nonce,
                Arc::from([key, value]),
            )
            .unwrap()
        };
        let open = make(1, 11);
        let close = make(0, 12);
        let replay_new_nonce = make(1, 13);
        assert_ne!(open.packet_id(), close.packet_id());
        assert_ne!(open.packet_id(), replay_new_nonce.packet_id());
        handle_packet(&state, &db_tx, &overflow, open.clone()).await;
        assert_eq!(state.get_umbilical_valve_state(key), Some(true));
        handle_packet(&state, &db_tx, &overflow, close).await;
        assert_eq!(state.get_umbilical_valve_state(key), Some(false));
        for replay in [open.clone(), replay_new_nonce.clone()] {
            let rows = handle_packet(&state, &db_tx, &overflow, replay).await;
            assert_eq!(rows[0].values[4], Some(0.0));
            assert_eq!(state.get_umbilical_valve_state(key), Some(false));
        }
        state.set_pending_umbilical_valve_state(key, true);
        for replay in [open, replay_new_nonce] {
            let rows = handle_packet(&state, &db_tx, &overflow, replay).await;
            assert_eq!(rows[0].values[4], None);
            assert_eq!(state.get_umbilical_valve_state(key), None);
            assert_eq!(state.get_pending_umbilical_valve_state(key), Some(true));
        }
    }
}
#[tokio::test]
async fn unresolved_compact_actuator_addresses_cannot_confirm_from_command_bytes() {
    let (db_tx, _db_rx) = mpsc::channel(32);
    let state = test_app_state(db_tx.clone()).await;
    let overflow = test_db_overflow();
    // Compact addresses the router never resolved and that are no board's
    // deterministic wire identity (sender_address_u32 of its name): AB's is
    // 483403151, which names AB before discovery (state.rs fallback) and is
    // covered below. Command bytes cannot supply the missing owner.
    let unowned = [483403152u32, 483403153];
    for address in unowned {
        assert!(
            Board::ALL
                .iter()
                .all(|board| sedsnet::packet::sender_address_u32(board.sender_id()) != address),
            "fixture address {address} must not be a board's wire identity"
        );
    }
    for key in [
        ActuatorBoardCommands::NitrogenOpen as u8,
        ActuatorBoardCommands::NitrousOpen as u8,
    ] {
        for (address, on) in [(unowned[0], 1u8), (unowned[1], 0u8)] {
            let sender = format!("@addr:{address}");
            let sender = sender.as_str();
            state.set_pending_umbilical_valve_state(key, on != 0);
            let packet = Packet::new(
                crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                sender,
                1234,
                Arc::from([key, on]),
            )
            .unwrap();
            let rows = handle_packet(&state, &db_tx, &overflow, packet).await;
            assert!(rows.is_empty());
            assert_eq!(state.get_umbilical_valve_state(key), None);
            assert_eq!(state.get_pending_umbilical_valve_state(key), Some(on != 0));
        }
    }
    // AB's own unresolved wire identity is AB: that sender, not the command
    // byte, owns the report, so it confirms. A VB-range command from the
    // same sender is still refused.
    let ab = format!("@addr:{}", sedsnet::packet::sender_address_u32("AB"));
    let key = ActuatorBoardCommands::NitrogenOpen as u8;
    state.set_pending_umbilical_valve_state(key, true);
    let packet = Packet::new(
        crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        &ab,
        1234,
        Arc::from([key, 1u8]),
    )
    .unwrap();
    assert!(
        !handle_packet(&state, &db_tx, &overflow, packet)
            .await
            .is_empty()
    );
    assert_eq!(state.get_umbilical_valve_state(key), Some(true));
    let vb_key = ValveBoardCommands::PilotOpen as u8;
    state.set_pending_umbilical_valve_state(vb_key, true);
    let packet = Packet::new(
        crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        &ab,
        1234,
        Arc::from([vb_key, 1u8]),
    )
    .unwrap();
    assert!(
        handle_packet(&state, &db_tx, &overflow, packet)
            .await
            .is_empty()
    );
    assert_eq!(state.get_umbilical_valve_state(vb_key), None);
    assert_eq!(state.get_pending_umbilical_valve_state(vb_key), Some(true));
}
#[tokio::test]
async fn battery_voltage_db_bucketing_is_sender_aware() {
    let (db_tx, mut db_rx) = mpsc::channel(32);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();

    let pb_pkt = Packet::new(
        crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "PB",
        700_000,
        f32_payload(&[7.8]),
    )
    .expect("failed to build PB battery packet");
    let gb_pkt = Packet::new(
        crate::telemetry_schema::data_type("BATTERY_VOLTAGE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GB",
        700_000,
        f32_payload(&[14.2]),
    )
    .expect("failed to build GB battery packet");

    let _ = handle_packet(&state, &db_tx, &db_overflow, pb_pkt).await;
    let _ = handle_packet(&state, &db_tx, &db_overflow, gb_pkt).await;

    let mut writes = Vec::new();
    for _ in 0..8 {
        match tokio::time::timeout(Duration::from_millis(10), db_rx.recv()).await {
            Ok(Some(DbQueueItem::Write(DbWrite::Telemetry {
                data_type,
                sender_id,
                values_json,
                ..
            }))) if data_type.as_str()
                == &*crate::telemetry_schema::data_type("BATTERY_VOLTAGE").as_str() =>
            {
                writes.push((sender_id, values_json));
                if writes.len() == 2 {
                    break;
                }
            }
            _ => {}
        }
    }

    writes.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].0, "GB");
    assert_eq!(writes[1].0, "PB");
}
#[tokio::test]
async fn fc_prelaunch_reports_follow_explicit_global_master_selection() {
    crate::mode_suite!(Hitl);
    let (db_tx, _db_rx) = mpsc::channel(64);
    let state = test_app_state(db_tx.clone()).await;
    for board in Board::ALL {
        state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
    }
    let overflow = test_db_overflow();
    *state.state.lock().unwrap() = FlightState::Armed;
    let mut events = state.state_tx.subscribe();
    let packet = || {
        Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "FC",
            1234,
            Arc::from([FlightState::Idle as u8]),
        )
        .unwrap()
    };
    assert!(crate::operator_phase::local_mode(&state));
    assert_eq!(
        handle_packet(&state, &db_tx, &overflow, packet())
            .await
            .len(),
        1
    );
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Armed);
    assert!(
        events.try_recv().is_err(),
        "FC's per-board Idle must not replace the selected GS master"
    );
    crate::gse::handle_command_with_origins(
        &state,
        &TelemetryCommand::ToggleGroundStationControl,
        None,
        None,
    );
    assert!(!crate::operator_phase::local_mode(&state));
    handle_packet(&state, &db_tx, &overflow, packet()).await;
    assert_eq!(
        state.local_flight_state_snapshot(),
        FlightState::Idle,
        "explicit FC mode retains FC phase authority"
    );
    assert_eq!(events.try_recv().unwrap().state, FlightState::Idle);
}
#[tokio::test]
async fn non_authoritative_prelaunch_reports_preserve_global_state_clock_and_ws() {
    let (db_tx, _db_rx) = mpsc::channel(256);
    let state = test_app_state(db_tx.clone()).await;
    let overflow = test_db_overflow();
    for board in Board::ALL {
        state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
    }
    let mut global_events = state.state_tx.subscribe();
    let clock = state.launch_clock_snapshot();
    for master in [
        FlightState::Startup,
        FlightState::Idle,
        FlightState::NitrousFill,
        FlightState::Armed,
    ] {
        *state.state.lock().unwrap() = master;
        for board in [
            Board::ActuatorBoard,
            Board::ValveBoard,
            Board::DaqBoard,
            Board::GatewayBoard,
            Board::RFBoard,
            Board::PowerBoard,
        ] {
            for reported in [
                FlightState::Startup,
                FlightState::Idle,
                FlightState::Armed,
                FlightState::Launch,
            ] {
                let packet = Packet::new(
                    crate::telemetry_schema::data_type("FLIGHT_STATE"),
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    board.sender_id(),
                    1234,
                    Arc::from([reported as u8]),
                )
                .unwrap();
                let rows = handle_packet(&state, &db_tx, &overflow, packet).await;
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].sender_id, board.sender_id());
                assert_eq!(rows[0].values, vec![Some(reported as u8 as f32)]);
                assert_eq!(
                    state.local_flight_state_snapshot(),
                    master,
                    "{board:?} {reported:?} cannot replace global {master:?}"
                );
                assert_eq!(state.launch_clock_snapshot(), clock);
                assert!(
                    global_events.try_recv().is_err(),
                    "per-board telemetry is not a global WS phase event"
                );
            }
        }
    }
}
#[tokio::test]
async fn board_abort_non_authoritative_postlaunch_keeps_global_state_clock_and_stop_epochs() {
    let (db_tx, _db_rx) = mpsc::channel(64);
    let state = test_app_state(db_tx.clone()).await;
    let overflow = test_db_overflow();
    for board in Board::ALL {
        state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
    }
    *state.state.lock().unwrap() = FlightState::Launch;
    let clock = state.launch_clock_snapshot();
    let manual = state.manual_abort_intent.epoch();
    let observed = state.deferred_abort.manual_epoch();
    for board in [
        Board::ActuatorBoard,
        Board::ValveBoard,
        Board::DaqBoard,
        Board::PowerBoard,
        Board::GatewayBoard,
        Board::RFBoard,
        Board::FlightComputer,
    ] {
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            board.sender_id(),
            1234,
            Arc::from([FlightState::Aborted as u8]),
        )
        .unwrap();
        crate::board_abort::observe_raw(&state, &packet);
        let rows = handle_packet(&state, &db_tx, &overflow, packet).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(state.local_flight_state_snapshot(), FlightState::Launch);
        assert_eq!(state.launch_clock_snapshot(), clock);
        assert_eq!(state.manual_abort_intent.epoch(), manual);
        assert_eq!(state.deferred_abort.manual_epoch(), observed);
    }
    // A test fire has no AV bay: RF, FC and PB Aborts show no error there.
    assert_eq!(
        state.board_abort.snapshot(0).active_errors.len(),
        if crate::runtime_mode::is_test_fire() {
            4
        } else {
            7
        }
    );
    for reboot_phase in [FlightState::Startup, FlightState::Idle, FlightState::Armed] {
        let packet = Packet::new(
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            Board::FlightComputer.sender_id(),
            1235,
            Arc::from([reboot_phase as u8]),
        )
        .unwrap();
        handle_packet(&state, &db_tx, &overflow, packet).await;
        assert_eq!(state.local_flight_state_snapshot(), FlightState::Launch);
        assert_eq!(
            state.launch_clock_snapshot(),
            clock,
            "FC reboot phase is not reset authority"
        );
    }
    // Preserve the actual normalized FC authority rather than evaluator enums.
    let packet = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_STATE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::FlightComputer.sender_id(),
        1235,
        Arc::from([FlightState::Ascent as u8]),
    )
    .unwrap();
    handle_packet(&state, &db_tx, &overflow, packet).await;
    // Old FC firmware's retired Ascent (8) is the network InFlight; its
    // detail stays the FC's own phase beside it.
    assert_eq!(state.local_flight_state_snapshot(), FlightState::InFlight);
    assert_eq!(
        state.fc_phase.snapshot().map(|seen| seen.phase),
        Some(FlightState::Ascent)
    );
}
