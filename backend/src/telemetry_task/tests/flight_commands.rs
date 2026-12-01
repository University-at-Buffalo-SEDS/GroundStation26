//! Flight command routing, Abort packets, valve commands and launch-core scenarios.

use super::*;

#[tokio::test]
async fn test_fire_launch_uses_fill_system_without_av_bay() {
    crate::mode_suite!(TestFire);
    if launch_core_fixture_in_fresh_process(
        "telemetry_task::tests::flight_commands::test_fire_launch_uses_fill_system_without_av_bay",
    ) {
        return;
    }
    test_fire_launch_uses_fill_system_without_av_bay_case().await;
}
pub(super) async fn test_fire_launch_uses_fill_system_without_av_bay_case() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    // No AV-bay command peer is present. AB/VB readiness is genuine SDK
    // QUERY evidence; GB/DAQ operational qualification remains explicitly
    // MODELED by the existing qualification fixture, not hardware proof.
    let router = Arc::new(Router::new(
        sedsnet::router::RouterConfig::new([crate::ignition_pair::fixture::handler(
            &state,
            |_| Ok(()),
        )])
        .with_sender("GS"),
    ));
    let qualification = crate::gse::armed_fixture_with_real_pair_for_test(&state, &router);
    assert!(!state.board_abort.ignition_pair_current());
    let actual_pair =
        crate::ignition_pair::fixture::Peers::warm_pair_only(&state, router.clone()).await;
    assert!(state.board_abort.ignition_pair_current());
    let launch_revision = crate::board_abort::capture_launch_revision_named(&state, "Launch");
    handle_local_ground_station_launch_command(state.clone(), router.clone(), launch_revision)
        .await;
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&qualification).unwrap()).unwrap();
    assert_eq!(saved["qualification"]["fire_started"], true);
    state.reset_launch_clock();
    start_launch_clock_from_valve_sequence_status(&state);
    assert_eq!(
        state.launch_clock_snapshot().kind,
        LaunchClockKind::Idle,
        "old sequence status cannot re-arm a reset launch clock"
    );
    state.confirm_new_launch_cycle();
    start_launch_clock_from_valve_sequence_status(&state);
    assert_eq!(state.launch_clock_snapshot().kind, LaunchClockKind::TMinus);
    std::fs::remove_file(qualification).unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    let sent = actual_pair.pending_transport_wires();
    let packets: Vec<_> = sent
        .iter()
        .filter_map(|wire| serialize::unpack_packet(wire).ok())
        .collect();
    assert!(packets.iter().any(|packet| packet.data_type()
        == crate::telemetry_schema::data_type("VALVE_COMMAND")
        && packet.payload() == [ValveBoardCommands::Sequence as u8]));
    assert!(
        packets.iter().all(
            |packet| packet.data_type() != crate::telemetry_schema::data_type("FLIGHT_COMMAND")
        ),
        "test-fire launch must not send commands to an absent flight computer"
    );
}
#[test]
fn hitl_flight_command_mapping_matches_current_layout() {
    crate::mode_suite!(Hitl);
    let cases = [
        (
            TelemetryCommand::Postinit,
            FlightComputerCommands::Postinit as u8,
        ),
        (
            TelemetryCommand::DeployParachute,
            FlightComputerCommands::DeployParachute as u8,
        ),
        (
            TelemetryCommand::ExpandParachute,
            FlightComputerCommands::ExpandParachute as u8,
        ),
        (
            TelemetryCommand::ReinitSensors,
            FlightComputerCommands::ReinitSensors as u8,
        ),
        (
            TelemetryCommand::ReinitBarometer,
            FlightComputerCommands::ReinitBarometer as u8,
        ),
        (
            TelemetryCommand::ReinitIMU,
            FlightComputerCommands::ReinitIMU as u8,
        ),
        (
            TelemetryCommand::KalmanStop,
            FlightComputerCommands::KalmanStop as u8,
        ),
        (
            TelemetryCommand::KalmanReset,
            FlightComputerCommands::KalmanReset as u8,
        ),
        (
            TelemetryCommand::KalmanStart,
            FlightComputerCommands::KalmanStart as u8,
        ),
        (
            TelemetryCommand::DisableIMU,
            FlightComputerCommands::DisableIMU as u8,
        ),
        (
            TelemetryCommand::AdvanceFlightState,
            FlightComputerCommands::AdvanceFlightState as u8,
        ),
        (
            TelemetryCommand::RewindFlightState,
            FlightComputerCommands::RewindFlightState as u8,
        ),
    ];

    for (telemetry_cmd, expected_id) in cases {
        assert_eq!(hitl_flight_command_id(&telemetry_cmd), Some(expected_id));
    }
}
#[test]
fn queue_abort_packet_transmits_to_router_side() {
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let sent_clone = sent.clone();
    let router = Router::new(sedsnet::router::RouterConfig::new([]));
    router.add_side_packed_with_options(
        "umbilical_comms",
        move |bytes| {
            sent_clone
                .lock()
                .expect("failed to lock sent packets")
                .push(bytes.to_vec());
            Ok(())
        },
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );

    queue_abort_packet(&router, "Manual Abort Command Issued")
        .expect("failed to queue abort packet");
    router
        .process_all_queues_with_timeout(0)
        .expect("failed to process router queues");

    let sent = sent.lock().expect("failed to lock sent packets");
    let abort_packets = sent
        .iter()
        .filter_map(|wire| serialize::unpack_packet(wire).ok())
        .filter(|pkt| pkt.data_type() == crate::telemetry_schema::data_type("ABORT"))
        .collect::<Vec<_>>();
    assert_eq!(abort_packets.len(), 1);
    assert_eq!(abort_packets[0].payload(), b"Manual Abort Command Issued");
}
#[tokio::test]
async fn exposed_flight_commands_transmit_to_the_discovered_rocket_side() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "exposed_flight_commands_transmit_to_the_discovered_rocket_side",
    ) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    // Match FC's existing compatibility protocol for every operator
    // command. These are isolated packet captures, not outputs.
    for command in [
        FlightComputerCommands::Postinit,
        FlightComputerCommands::Launch,
        FlightComputerCommands::DeployParachute,
        FlightComputerCommands::ExpandParachute,
        FlightComputerCommands::ReinitSensors,
        FlightComputerCommands::ReinitBarometer,
        FlightComputerCommands::ReinitIMU,
        FlightComputerCommands::DisableIMU,
        FlightComputerCommands::AdvanceFlightState,
        FlightComputerCommands::RewindFlightState,
        FlightComputerCommands::FcSdRetry,
        FlightComputerCommands::KalmanStop,
        FlightComputerCommands::KalmanReset,
        FlightComputerCommands::KalmanStart,
    ]
    .into_iter()
    .filter(|command| {
        crate::runtime_mode::is_hitl()
            || !matches!(
                command,
                FlightComputerCommands::AdvanceFlightState
                    | FlightComputerCommands::RewindFlightState
                    | FlightComputerCommands::KalmanStart
            )
    }) {
        let (db_tx, _db_rx) = mpsc::channel(8);
        let state = test_app_state(db_tx).await;
        let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let sent_clone = sent.clone();
        let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([
            crate::ignition_pair::fixture::handler(&state, |_| Ok(())),
        ])));
        let rocket_side = router.add_side_packed_with_options(
            "rocket_comms",
            move |bytes| {
                sent_clone
                    .lock()
                    .expect("failed to lock sent packets")
                    .push(bytes.to_vec());
                Ok(())
            },
            sedsnet::router::RouterSideOptions {
                reliable_enabled: true,
                link_local_enabled: true,
                ..Default::default()
            },
        );
        let discovery = sedsnet::discovery::build_discovery_announce(
            Board::RFBoard.sender_id(),
            123,
            &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        )
        .expect("failed to build RF discovery");
        let discovery_wire = serialize::pack_packet(&discovery);
        router
            .rx_packed_from_side(&discovery_wire, rocket_side)
            .expect("failed to queue RF discovery");
        router
            .process_all_queues_with_timeout(0)
            .expect("failed to process RF discovery");

        let _actual_peers = if matches!(command, FlightComputerCommands::Launch) {
            Some(crate::ignition_pair::fixture::Peers::warm(&state, router.clone()).await)
        } else {
            None
        };
        // Launch's fixture adds an RF recovery peer on its own side, a second
        // path to the RF node next to this rocket_comms side. SEDSnet 9
        // schedules a single-destination frame on one path (earliest expected
        // delivery) instead of copying it to every path, so pin locally sent
        // FLIGHT_COMMAND to the radio side under test (a typed route is an
        // allowlist for its type only; the fixture's queries are untouched).
        router
            .set_typed_route(
                None,
                crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
                rocket_side,
                true,
            )
            .expect("failed to pin FLIGHT_COMMAND to the rocket side");

        queue_locally_routed_flight_command(
            &state,
            &router,
            "test flight command",
            &[command as u8],
        )
        .expect("failed to queue flight command");
        router
            .process_all_queues_with_timeout(0)
            .expect("failed to process router queues");

        let sent = sent.lock().expect("failed to lock sent packets");
        let flight_packets = sent
            .iter()
            .filter_map(|wire| serialize::unpack_packet(wire).ok())
            .filter(|pkt| pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_COMMAND"))
            .collect::<Vec<_>>();
        assert!(!flight_packets.is_empty());
        assert_eq!(flight_packets[0].payload(), &[command as u8]);
        assert!(
            flight_packets[0]
                .endpoints()
                .contains(&crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"))
        );
    }
}
#[tokio::test]
async fn pending_close_is_not_confirmation_for_a_new_open() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let router = Router::new(sedsnet::router::RouterConfig::new([]));
    let key = ValveBoardCommands::PilotOpen as u8;
    state.set_pending_umbilical_valve_state(key, false);
    queue_guarded_fill_command(
        &state,
        &router,
        crate::telemetry_schema::data_type("VALVE_COMMAND"),
        key,
        true,
        ValveBoardCommands::PilotOpen as u8,
        "Pilot open test",
    );
    assert_eq!(state.get_pending_umbilical_valve_state(key), Some(false));
    assert_eq!(state.get_umbilical_valve_state(key), None);
}
#[tokio::test]
async fn opposite_valve_command_supersedes_unacknowledged_pending_target() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let router = Router::new(sedsnet::router::RouterConfig::new([]));
    let key = ValveBoardCommands::PilotOpen as u8;

    state.set_pending_umbilical_valve_state(key, true);
    queue_guarded_fill_command(
        &state,
        &router,
        crate::telemetry_schema::data_type("VALVE_COMMAND"),
        key,
        false,
        ValveBoardCommands::PilotClose as u8,
        "Pilot close test",
    );

    assert_eq!(
        state.get_pending_umbilical_valve_state(key),
        Some(false),
        "a pending open must not suppress the operator's close command"
    );
}
#[tokio::test]
async fn launch_command_also_queues_valve_board_sequence() {
    if launch_core_fixture_in_fresh_process(
        "telemetry_task::tests::flight_commands::launch_command_also_queues_valve_board_sequence",
    ) {
        return;
    }
    launch_queue_case(false).await;
}
/// The SDK core stays held past the bounded wait, so none of the
/// Launch's packets is taken and no board receives anything. The press's
/// records (Fire stage, inhibition, launch lock) are undone and the
/// attempt is journaled as refused and undone: Launch is available again,
/// also after a restart. The old code kept the inhibition and the Fire
/// stage ("explicit manual recovery required").
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn launch_actual_sdk_core_busy_undoes_the_unsent_attempt() {
    if launch_core_fixture_in_fresh_process(
        "telemetry_task::tests::flight_commands::launch_actual_sdk_core_busy_undoes_the_unsent_attempt",
    ) {
        return;
    }
    launch_queue_case(true).await;
}
/// An operator Abort while the zero-admission Launch waits out the held
/// core: the Launch is refused at its next attempt, the station ends
/// Aborted with the Abort latched, and nothing is undone (the attempt
/// stays recorded and Launch locked, as before).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_abort_while_a_launch_waits_out_the_core_is_never_undone() {
    if launch_core_fixture_in_fresh_process(
        "telemetry_task::tests::flight_commands::an_abort_while_a_launch_waits_out_the_core_is_never_undone",
    ) {
        return;
    }
    zero_admission_abort_case().await;
}
/// The SDK core is taken right after the FC Launch was admitted, so the
/// valve Sequence (ignition) is refused with a zero-owner CoreBusy. The
/// unadmitted packet alone is offered again: the FC Launch is sent once
/// and the Sequence follows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn launch_core_busy_after_fc_launch_completes_only_the_unadmitted_sequence() {
    crate::mode_suite!(Normal, Hitl, Testing);
    if launch_core_fixture_in_fresh_process(
        "telemetry_task::tests::flight_commands::launch_core_busy_after_fc_launch_completes_only_the_unadmitted_sequence",
    ) {
        return;
    }
    launch_suffix_busy_case(Duration::from_millis(15), true).await;
}
/// As above with the core held 300 ms, past the old 100 ms window for the
/// rest (which left the FC launched, no Sequence, the station inhibited):
/// the rest gets in within the bounded wait and every board proceeds,
/// with no Abort.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partly_admitted_launch_whose_rest_gets_in_later_completes_without_abort() {
    crate::mode_suite!(Normal, Hitl, Testing);
    if launch_core_fixture_in_fresh_process(
        "telemetry_task::tests::flight_commands::a_partly_admitted_launch_whose_rest_gets_in_later_completes_without_abort",
    ) {
        return;
    }
    launch_suffix_busy_case(Duration::from_millis(300), true).await;
}
/// The core stays held past the bounded wait after the FC Launch was
/// admitted: the Sequence never gets in. The station aborts so every
/// board agrees (ABORT on the wire, station Aborted) and the Valve Board
/// never gets its Sequence. The old code left the FC launched and the
/// station inhibited, with no Abort.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_partly_admitted_launch_whose_rest_never_gets_in_is_aborted() {
    crate::mode_suite!(Normal, Hitl, Testing);
    if launch_core_fixture_in_fresh_process(
        "telemetry_task::tests::flight_commands::a_partly_admitted_launch_whose_rest_never_gets_in_is_aborted",
    ) {
        return;
    }
    launch_suffix_busy_case(
        crate::gse::LAUNCH_CORE_BUSY_WAIT + Duration::from_millis(600),
        false,
    )
    .await;
}
