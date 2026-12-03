//! Network topology snapshots and board expiry.

use super::*;

#[tokio::test]
async fn network_topology_snapshot_uses_sedsnet_discovery_and_runtime_stats() {
    let state = test_app_state().await;
    let ground_router = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
    ));
    let valve_router = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::ValveBoard.sender_id()),
    ));
    let ground_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));
    let valve_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));

    let ground_side = {
        let ground_peer = ground_peer.clone();
        ground_router.add_side_packed("fill_link", move |bytes| {
            let (peer, ingress) = ground_peer
                .lock()
                .expect("failed to lock ground peer")
                .clone()
                .expect("ground peer not initialized");
            peer.rx_packed_from_side(bytes, ingress)
        })
    };
    let valve_side = {
        let valve_peer = valve_peer.clone();
        valve_router.add_side_packed("ground_link", move |bytes| {
            let (peer, ingress) = valve_peer
                .lock()
                .expect("failed to lock valve peer")
                .clone()
                .expect("valve peer not initialized");
            peer.rx_packed_from_side(bytes, ingress)
        })
    };
    *ground_peer.lock().expect("failed to lock ground peer") =
        Some((valve_router.clone(), valve_side));
    *valve_peer.lock().expect("failed to lock valve peer") =
        Some((ground_router.clone(), ground_side));
    state
        .topology_router
        .set(ground_router.clone())
        .expect("failed to set topology router");

    valve_router
        .announce_discovery()
        .expect("failed to announce valve router");
    valve_router
        .process_all_queues_with_timeout(0)
        .expect("failed to deliver valve discovery");

    let snapshot = state.network_topology_snapshot(1_000);
    let ground = snapshot
        .nodes
        .iter()
        .find(|node| node.sender_id.as_deref() == Some(Board::GroundStation.sender_id()))
        .expect("ground router missing from discovered topology");
    let valve = snapshot
        .nodes
        .iter()
        .find(|node| node.sender_id.as_deref() == Some(Board::ValveBoard.sender_id()))
        .expect("valve router missing from discovered topology");

    let traffic = snapshot
        .traffic
        .as_ref()
        .expect("router traffic is exported");
    let side = traffic
        .sides
        .iter()
        .find(|side| side.side_id == ground_side)
        .unwrap();
    assert_eq!(side.name, "fill_link");
    assert_eq!(Some(side.totals), ground.stats);
    assert!(side.totals.packets_received > 0);
    assert!(side.totals.bytes_received > 0);
    assert!(side.delta.is_none(), "first sample has no rate yet");
    let encoded = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(encoded["traffic"]["sides"][0]["name"], "fill_link");

    assert_eq!(ground.kind, NetworkTopologyNodeKind::Router);
    assert_eq!(valve.kind, NetworkTopologyNodeKind::Board);
    assert_eq!(
        valve.stats.map(|stats| stats.packets_received),
        Some(0),
        "discovery-side traffic must not be misreported as Valve payloads"
    );
    assert!(snapshot.links.iter().any(|link| {
        (link.source == ground.id && link.target == valve.id)
            || (link.source == valve.id && link.target == ground.id)
    }));

    state.mark_discovered_relays_seen();
    state.mark_board_seen(Board::ValveBoard.sender_id(), 1_000);
    let traffic_snapshot = state.network_topology_snapshot(1_000);
    let valve_traffic = traffic_snapshot
        .nodes
        .iter()
        .find(|node| node.sender_id.as_deref() == Some(Board::ValveBoard.sender_id()))
        .expect("valve router missing after payload observation");
    assert_eq!(
        valve_traffic.stats.map(|stats| stats.packets_received),
        Some(1)
    );
    let statuses = state.board_status_snapshot(1_000);
    let valve_status = statuses
        .boards
        .iter()
        .find(|entry| entry.board == Board::ValveBoard)
        .expect("Valve board status missing");
    assert!(valve_status.seen);

    {
        let mut statuses = state.board_status.lock().unwrap();
        statuses
            .get_mut(&Board::ValveBoard)
            .expect("Valve status missing")
            .last_seen_instant = Some(
            std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(BOARD_SEEN_TIMEOUT_MS + 1))
                .unwrap(),
        );
    }
    let stale_snapshot = state.network_topology_snapshot(20_000);
    let stale_valve = stale_snapshot
        .nodes
        .iter()
        .find(|node| node.sender_id.as_deref() == Some(Board::ValveBoard.sender_id()))
        .expect("stale Valve node disappeared from topology history");
    assert_eq!(stale_valve.status, NetworkTopologyStatus::Offline);
    assert!(stale_snapshot.links.iter().any(|link| {
        (link.source == stale_valve.id || link.target == stale_valve.id)
            && link.status == NetworkTopologyStatus::Offline
    }));
}
#[tokio::test]
async fn connection_only_gateway_topology_keeps_actuator_and_daq_visible() {
    let state = test_app_state().await;
    let ground = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
    ));
    let ingress = ground.add_side_packet("umbilical_comms", |_pkt| Ok(()));
    state
        .topology_router
        .set(ground.clone())
        .expect("failed to set topology router");

    let topology = build_discovery_topology(
        Board::GatewayBoard.sender_id(),
        1,
        &[TopologyBoardNode {
            sender_id: Board::GatewayBoard.sender_id().to_string(),
            reachable_endpoints: Vec::new(),
            reachable_timesync_sources: Vec::new(),
            connections: vec![
                Board::ActuatorBoard.sender_id().to_string(),
                Board::DaqBoard.sender_id().to_string(),
                Board::ValveBoard.sender_id().to_string(),
            ],
        }],
    )
    .unwrap();
    ground.rx_from_side(&topology, ingress).unwrap();
    ground.process_all_queues().unwrap();

    state.mark_discovered_relays_seen();
    let snapshot = state.network_topology_snapshot(2_000);
    for board in [Board::ActuatorBoard, Board::DaqBoard, Board::ValveBoard] {
        assert!(
            snapshot
                .nodes
                .iter()
                .any(|node| { node.sender_id.as_deref() == Some(board.sender_id()) })
        );
        assert!(
            state
                .board_status_snapshot(2_000)
                .boards
                .iter()
                .any(|status| { status.board == board && !status.seen })
        );
        // Cached connections identify the node, but only its own traffic
        // establishes liveness. This applies in every operating mode.
        state.mark_board_seen(board.sender_id(), 2_001);
        assert!(
            state
                .board_status_snapshot(2_001)
                .boards
                .iter()
                .any(|status| status.board == board && status.seen)
        );
    }

    // Reproduce a powered-off Valve while Gateway retains its topology.
    let stale = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_millis(
            BOARD_SEEN_TIMEOUT_MS + 1_000,
        ))
        .unwrap();
    state
        .board_status
        .lock()
        .unwrap()
        .get_mut(&Board::ValveBoard)
        .unwrap()
        .last_seen_instant = Some(stale);
    let last_rx = state.last_packet_received_ms();
    for _ in 0..10 {
        state.mark_discovered_relays_seen();
    }
    assert_eq!(
        state.last_packet_received_ms(),
        last_rx,
        "polling retained topology is not a newly received packet"
    );
    let statuses = state.board_status_snapshot(20_000);
    let valve = statuses
        .boards
        .iter()
        .find(|entry| entry.board == Board::ValveBoard)
        .unwrap();
    assert!(!valve.seen);
    assert_eq!(valve.last_seen_ms, Some(2_001));
    assert_eq!(valve.packet_count, 1);
    assert_eq!(
        state
            .board_status
            .lock()
            .unwrap()
            .get(&Board::ValveBoard)
            .unwrap()
            .last_seen_instant,
        Some(stale)
    );
    let graph = state.network_topology_snapshot(20_000);
    let valve_node = graph
        .nodes
        .iter()
        .find(|node| node.sender_id.as_deref() == Some(Board::ValveBoard.sender_id()))
        .unwrap();
    assert_eq!(valve_node.status, NetworkTopologyStatus::Offline);
    assert!(graph.links.iter().any(|link| (link.source == valve_node.id
        || link.target == valve_node.id)
        && link.status == NetworkTopologyStatus::Offline));
    // An actual packet restores health without deleting learned topology.
    state.mark_board_seen(Board::ValveBoard.sender_id(), 20_001);
    assert!(
        state
            .board_status_snapshot(20_001)
            .boards
            .iter()
            .any(|entry| entry.board == Board::ValveBoard && entry.seen)
    );
}
#[tokio::test]
async fn every_board_expires_independently_of_cached_topology_and_exports_its_age() {
    for board in Board::ALL
        .iter()
        .copied()
        .filter(|board| *board != Board::GroundStation)
    {
        let state = test_app_state().await;
        let ground = Arc::new(Router::new(
            RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
        ));
        let ingress = ground.add_side_packet("test_link", |_pkt| Ok(()));
        state.topology_router.set(ground.clone()).unwrap();
        let bridge = if board == Board::GatewayBoard {
            Board::RFBoard
        } else {
            Board::GatewayBoard
        };
        let topology = build_discovery_topology(
            bridge.sender_id(),
            1,
            &[TopologyBoardNode {
                sender_id: bridge.sender_id().to_string(),
                reachable_endpoints: Vec::new(),
                reachable_timesync_sources: Vec::new(),
                connections: vec![board.sender_id().to_string()],
            }],
        )
        .unwrap();
        ground.rx_from_side(&topology, ingress).unwrap();
        ground.process_all_queues().unwrap();
        state.mark_board_seen(board.sender_id(), 1234);
        state
            .board_status
            .lock()
            .unwrap()
            .get_mut(&board)
            .unwrap()
            .last_seen_instant =
            std::time::Instant::now().checked_sub(std::time::Duration::from_millis(20_000));
        for _ in 0..5 {
            state.mark_discovered_relays_seen();
        }
        let graph = state.network_topology_snapshot(25_000);
        let node = graph
            .nodes
            .iter()
            .find(|node| node.sender_id.as_deref() == Some(board.sender_id()))
            .unwrap();
        assert_eq!(node.status, NetworkTopologyStatus::Offline, "{board:?}");
        assert_eq!(node.last_seen_ms, Some(1234), "{board:?}");
        assert!(node.age_ms.unwrap() >= 20_000, "{board:?}");
        state.mark_board_seen(board.sender_id(), 25_001);
        let graph = state.network_topology_snapshot(25_001);
        let node = graph
            .nodes
            .iter()
            .find(|node| node.sender_id.as_deref() == Some(board.sender_id()))
            .unwrap();
        let expected_status = if crate::flight_sim::sim_mode_enabled() {
            NetworkTopologyStatus::Simulated
        } else {
            NetworkTopologyStatus::Online
        };
        assert_eq!(node.status, expected_status, "{board:?}");
        assert_eq!(node.last_seen_ms, Some(25_001));
        assert!(node.age_ms.unwrap() < BOARD_SEEN_TIMEOUT_MS);
    }
}
#[tokio::test]
async fn network_topology_includes_flight_computer_discovered_behind_rf() {
    let state = test_app_state().await;
    let ground = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
    ));
    let rf = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::RFBoard.sender_id()),
    ));
    let flight = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::FlightComputer.sender_id()),
    ));

    let gs_to_rf = Arc::new(Mutex::new(None::<RouterSideId>));
    let rf_radio_side_slot = gs_to_rf.clone();
    let rf_for_ground = rf.clone();
    let ground_side = ground.add_side_packed("rocket_comms", move |bytes| {
        rf_for_ground.rx_packed_from_side(bytes, rf_radio_side_slot.lock().unwrap().unwrap())
    });
    let ground_for_rf = ground.clone();
    let rf_radio_side = rf.add_side_packed("radio", move |bytes| {
        ground_for_rf.rx_packed_from_side(bytes, ground_side)
    });
    *gs_to_rf.lock().unwrap() = Some(rf_radio_side);

    let rf_to_flight = Arc::new(Mutex::new(None::<RouterSideId>));
    let flight_side_slot = rf_to_flight.clone();
    let flight_for_rf = flight.clone();
    let rf_can_side = rf.add_side_packed("can", move |bytes| {
        flight_for_rf.rx_packed_from_side(bytes, flight_side_slot.lock().unwrap().unwrap())
    });
    let rf_for_flight = rf.clone();
    let flight_side = flight.add_side_packed("can", move |bytes| {
        rf_for_flight.rx_packed_from_side(bytes, rf_can_side)
    });
    *rf_to_flight.lock().unwrap() = Some(flight_side);

    state
        .topology_router
        .set(ground.clone())
        .expect("failed to set topology router");

    ground.announce_discovery().unwrap();
    rf.announce_discovery().unwrap();
    flight.announce_discovery().unwrap();
    for _ in 0..12 {
        ground.process_all_queues_with_timeout(0).unwrap();
        rf.process_all_queues_with_timeout(0).unwrap();
        flight.process_all_queues_with_timeout(0).unwrap();
    }

    let snapshot = state.network_topology_snapshot(2_000);
    assert!(
        snapshot
            .nodes
            .iter()
            .any(|node| { node.sender_id.as_deref() == Some(Board::RFBoard.sender_id()) })
    );
    assert!(
        snapshot
            .nodes
            .iter()
            .any(|node| { node.sender_id.as_deref() == Some(Board::FlightComputer.sender_id()) })
    );
    let rf_id = "board_rf";
    let flight_id = "board_fc";
    assert!(snapshot.links.iter().any(|link| {
        (link.source == rf_id && link.target == flight_id)
            || (link.source == flight_id && link.target == rf_id)
    }));
}
#[tokio::test]
async fn compact_wire_sender_marks_discovered_board_seen() {
    let state = test_app_state().await;
    let ground_router = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::GroundStation.sender_id()),
    ));
    let flight_router = Arc::new(Router::new(
        RouterConfig::new([]).with_sender(Board::FlightComputer.sender_id()),
    ));
    let ground_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));
    let flight_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));

    let ground_side = {
        let ground_peer = ground_peer.clone();
        ground_router.add_side_packed("flight_link", move |bytes| {
            let (peer, ingress) = ground_peer
                .lock()
                .expect("failed to lock ground peer")
                .clone()
                .expect("ground peer not initialized");
            peer.rx_packed_from_side(bytes, ingress)
        })
    };
    let flight_side = {
        let flight_peer = flight_peer.clone();
        flight_router.add_side_packed("ground_link", move |bytes| {
            let (peer, ingress) = flight_peer
                .lock()
                .expect("failed to lock flight peer")
                .clone()
                .expect("flight peer not initialized");
            peer.rx_packed_from_side(bytes, ingress)
        })
    };
    *ground_peer.lock().expect("failed to lock ground peer") =
        Some((flight_router.clone(), flight_side));
    *flight_peer.lock().expect("failed to lock flight peer") =
        Some((ground_router.clone(), ground_side));
    state
        .topology_router
        .set(ground_router.clone())
        .expect("failed to set topology router");

    flight_router
        .announce_discovery()
        .expect("failed to announce Flight Computer");
    flight_router
        .process_all_queues_with_timeout(0)
        .expect("failed to deliver Flight Computer discovery");
    let address = ground_router
        .resolve_hostname(Board::FlightComputer.sender_id())
        .expect("Flight Computer address was not learned")
        .address;

    state.mark_board_seen(&format!("@addr:{address}"), 1_234);

    let tracked = state.board_status.lock().unwrap();
    let flight = tracked.get(&Board::FlightComputer).unwrap();
    assert_eq!(flight.packet_count, 1);
    assert_eq!(flight.last_seen_ms, Some(1_234));
    drop(tracked);
    let status = state.board_status_snapshot(1_234);
    if crate::runtime_mode::is_test_fire() {
        assert!(
            !status
                .boards
                .iter()
                .any(|entry| entry.board == Board::FlightComputer)
        );
        return;
    }
    let flight = status
        .boards
        .iter()
        .find(|entry| entry.board == Board::FlightComputer)
        .expect("Flight Computer status missing");
    assert!(flight.seen);
    assert_eq!(flight.packet_count, 1);
}
#[tokio::test]
async fn stale_board_is_reported_disconnected_without_losing_history() {
    let state = test_app_state().await;
    // Gateway is displayed in every mode; Test Fire intentionally hides RF.
    state.mark_board_seen(Board::GatewayBoard.sender_id(), 1_000);

    {
        let mut statuses = state.board_status.lock().unwrap();
        statuses
            .get_mut(&Board::GatewayBoard)
            .expect("Gateway status missing")
            .last_seen_instant = Some(
            std::time::Instant::now()
                .checked_sub(std::time::Duration::from_millis(BOARD_SEEN_TIMEOUT_MS + 1))
                .unwrap(),
        );
    }

    let status = state.board_status_snapshot(20_000);
    let gateway = status
        .boards
        .iter()
        .find(|entry| entry.board == Board::GatewayBoard)
        .expect("Gateway status missing");
    assert!(!gateway.seen);
    assert_eq!(gateway.packet_count, 1);
    assert_eq!(gateway.last_seen_ms, Some(1_000));
}
#[tokio::test]
async fn old_routes_do_not_age_active_gateway_or_revive_expired_gateway() {
    let state = test_app_state().await;
    state.mark_board_seen(Board::GatewayBoard.sender_id(), 1_000);
    {
        let mut statuses = state.board_status.lock().unwrap();
        let gateway = statuses.get_mut(&Board::GatewayBoard).unwrap();
        let received = gateway.last_seen_instant;
        gateway.observe_route_age(std::time::Instant::now(), BOARD_SEEN_TIMEOUT_MS + 10_000);
        assert_eq!(gateway.last_seen_instant, received);
    }
    let gateway = |snapshot: BoardStatusMsg| {
        snapshot
            .boards
            .into_iter()
            .find(|entry| entry.board == Board::GatewayBoard)
            .unwrap()
    };
    assert!(gateway(state.board_status_snapshot(1_000)).seen);
    {
        let mut statuses = state.board_status.lock().unwrap();
        let status = statuses.get_mut(&Board::GatewayBoard).unwrap();
        status.last_seen_instant = std::time::Instant::now().checked_sub(
            std::time::Duration::from_millis(BOARD_SEEN_TIMEOUT_MS + 1_000),
        );
        status.observe_route_age(std::time::Instant::now(), BOARD_SEEN_TIMEOUT_MS + 10_000);
    }
    let expired = gateway(state.board_status_snapshot(60_000));
    assert!(!expired.seen);
    assert_eq!(expired.packet_count, 1);
}
