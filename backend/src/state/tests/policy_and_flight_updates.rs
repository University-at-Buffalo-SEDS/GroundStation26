//! Manual control, supply feedback, alert acknowledgement and repeated flight-state updates.

use super::*;

#[tokio::test]
async fn simulator_mode_allows_manual_controls_but_keeps_launch_qualification() {
    crate::mode_suite!(Testing);
    let state = test_app_state().await;
    let mut policy = crate::sequences::default_action_policy();
    for control in &mut policy.controls {
        control.enabled = false;
    }
    state.set_action_policy(policy);

    assert!(crate::flight_sim::sim_mode_enabled());
    assert!(state.is_command_allowed(&TelemetryCommand::Dump));
    // Simulated manual controls must not bypass the shared launch gate.
    assert!(!state.is_command_allowed(&TelemetryCommand::Launch));
    assert!(state.is_command_allowed(&TelemetryCommand::ResetSim));
}
#[tokio::test]
async fn unknown_supply_feedback_disables_toggles_and_preserves_close_policy() {
    let state = test_app_state().await;
    let mut original = crate::sequences::default_action_policy();
    for control in &mut original.controls {
        if matches!(control.cmd.as_str(), "Nitrogen" | "Nitrous") {
            control.enabled = true;
        }
    }
    state.set_action_policy(original);
    let policy = state.action_policy_snapshot();
    for (toggle, close) in [("Nitrogen", "NitrogenClose"), ("Nitrous", "NitrousClose")] {
        assert_eq!(control_state(&policy, toggle), Some((false, None)));
        assert!(control_state(&policy, close).is_some(), "missing {close}");
        assert_eq!(control_state(&policy, close).unwrap().1, None);
    }
}
#[tokio::test]
async fn recording_is_not_an_action_policy_control() {
    let state = test_app_state().await;
    state.set_recording_status(RecordingStatusMsg::new(
        RecordingModeWire::Recording,
        Some("recording.db".to_string()),
    ));
    state.set_action_policy(crate::sequences::default_action_policy());
    let policy = state.action_policy_snapshot();
    for removed in [
        "StartWritingNow",
        "StartWritingLastTwoMinutes",
        "PauseWritingDb",
        "StopWritingDb",
    ] {
        assert_eq!(
            control_state(&policy, removed),
            None,
            "{removed} must not be offered"
        );
        assert!(serde_json::from_value::<TelemetryCommand>(serde_json::json!(removed)).is_err());
    }
}
#[tokio::test]
async fn acknowledge_alerts_updates_warning_and_error_ack_state() {
    let state = test_app_state().await;
    let mut ack_rx = state.alert_ack_tx.subscribe();

    let ack = state.acknowledge_alerts_through(1_000, 2_000);

    assert_eq!(ack.warning_ack_timestamp_ms, 1_000);
    assert_eq!(ack.error_ack_timestamp_ms, 2_000);
    assert_eq!(state.alert_ack_state_snapshot(), ack);

    let broadcast = ack_rx
        .recv()
        .await
        .expect("alert ack update should broadcast");
    assert_eq!(broadcast, ack);
}
#[tokio::test]
async fn repeated_groundstation_flight_state_changes_emit_multiple_packets() {
    let state = test_app_state().await;
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let sent_clone = sent.clone();
    let router = Arc::new(Router::new(RouterConfig::new([])));
    crate::telemetry_task::refresh_host_network_time(
        &router,
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    router.add_side_packed_with_options(
        "umbilical_comms",
        move |bytes| {
            sent_clone
                .lock()
                .expect("failed to lock sends")
                .push(bytes.to_vec());
            Ok(())
        },
        RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    state
        .topology_router
        .set(router)
        .expect("failed to set topology router");

    let sequence = [
        FlightState::Idle,
        FlightState::PreFill,
        FlightState::FillTest,
        FlightState::NitrogenFill,
        FlightState::FillTest,
        FlightState::PreFill,
        FlightState::Idle,
        FlightState::Startup,
        FlightState::Idle,
        FlightState::PreFill,
        FlightState::FillTest,
        FlightState::NitrogenFill,
        FlightState::FillTest,
        FlightState::PreFill,
        FlightState::Idle,
        FlightState::Startup,
    ];
    for state_code in sequence {
        state.queue_router_flight_state_update(state_code);
    }

    let sent = sent.lock().expect("failed to lock sends");
    let flight_state_packets = sent
        .iter()
        .filter_map(|wire| sedsnet::wire_format::unpack_packet(wire).ok())
        .filter(|pkt| pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .count();
    assert_eq!(flight_state_packets, sequence.len());
}
#[tokio::test]
async fn repeated_groundstation_flight_state_changes_reach_remote_router_with_ack_path() {
    let state = test_app_state().await;
    let remote_states = Arc::new(Mutex::new(Vec::<u8>::new()));
    let remote_states_handler = remote_states.clone();
    let remote_deliveries = Arc::new(AtomicUsize::new(0));
    let remote_deliveries_handler = remote_deliveries.clone();

    let remote_router = Arc::new(sedsnet::router::Router::new(RouterConfig::new([
        EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            move |pkt: &Packet| {
                let payload = pkt.payload();
                if let Some(state_code) = payload.first().copied() {
                    remote_states_handler
                        .lock()
                        .expect("failed to lock remote states")
                        .push(state_code);
                    remote_deliveries_handler.fetch_add(1, Ordering::Relaxed);
                }
                Ok(())
            },
        ),
    ])));
    let gs_router = Arc::new(sedsnet::router::Router::new(RouterConfig::new([])));
    crate::telemetry_task::refresh_host_network_time(
        &gs_router,
        crate::telemetry_task::get_current_timestamp_ms(),
    );

    let gs_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));
    let remote_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));

    let gs_side = {
        let gs_peer = gs_peer.clone();
        gs_router.add_side_packed_with_options(
            "umbilical_comms",
            move |bytes| {
                let (peer, ingress) = gs_peer
                    .lock()
                    .expect("failed to lock gs peer")
                    .clone()
                    .expect("gs peer not initialized");
                peer.rx_packed_from_side(bytes, ingress)
            },
            RouterSideOptions {
                reliable_enabled: true,
                link_local_enabled: true,
                ..Default::default()
            },
        )
    };

    let remote_side = {
        let remote_peer = remote_peer.clone();
        remote_router.add_side_packed_with_options(
            "gs_link",
            move |bytes| {
                let (peer, ingress) = remote_peer
                    .lock()
                    .expect("failed to lock remote peer")
                    .clone()
                    .expect("remote peer not initialized");
                peer.rx_packed_from_side(bytes, ingress)
            },
            RouterSideOptions {
                reliable_enabled: true,
                link_local_enabled: true,
                ..Default::default()
            },
        )
    };

    *gs_peer.lock().expect("failed to lock gs peer") = Some((remote_router.clone(), remote_side));
    *remote_peer.lock().expect("failed to lock remote peer") = Some((gs_router.clone(), gs_side));

    remote_router
        .announce_discovery()
        .expect("failed to queue remote discovery announce");
    remote_router
        .process_all_queues_with_timeout(0)
        .expect("failed to process remote discovery announce");

    state
        .topology_router
        .set(gs_router.clone())
        .expect("failed to set topology router");

    let sequence = [
        FlightState::Idle,
        FlightState::PreFill,
        FlightState::FillTest,
        FlightState::NitrogenFill,
        FlightState::FillTest,
        FlightState::PreFill,
        FlightState::Idle,
        FlightState::Startup,
        FlightState::Idle,
        FlightState::PreFill,
        FlightState::FillTest,
        FlightState::NitrogenFill,
        FlightState::FillTest,
        FlightState::PreFill,
        FlightState::Idle,
        FlightState::Startup,
    ];
    for state_code in sequence {
        state.queue_router_flight_state_update(state_code);
    }

    let states = remote_states.lock().expect("failed to lock remote states");
    // Fill sub-phases stay in the station: the network sees Fill (2).
    let expected = sequence
        .iter()
        .map(|state| state.network() as u8)
        .collect::<Vec<_>>();
    assert_eq!(states.as_slice(), expected.as_slice());
    assert_eq!(remote_deliveries.load(Ordering::Relaxed), sequence.len());
}
#[test]
fn monotonic_update_preserves_tminus_until_tplus() {
    let current = launch_countdown_clock(10_000);

    assert_eq!(
        monotonic_launch_clock_update(&current, LaunchClockMsg::idle()),
        current
    );
    assert_eq!(
        monotonic_launch_clock_update(&current, launch_countdown_clock(15_000)),
        current
    );

    let t_plus = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(20_000),
        duration_ms: None,
    };

    assert_eq!(
        monotonic_launch_clock_update(&current, t_plus.clone()),
        t_plus
    );
}
#[test]
fn monotonic_update_preserves_tplus_forever() {
    let current = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(20_000),
        duration_ms: None,
    };

    for requested in [
        LaunchClockMsg::idle(),
        launch_countdown_clock(30_000),
        LaunchClockMsg {
            kind: LaunchClockKind::TPlus,
            anchor_timestamp_ms: Some(30_000),
            duration_ms: None,
        },
    ] {
        assert_eq!(monotonic_launch_clock_update(&current, requested), current);
    }
}
