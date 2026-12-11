//! The dedicated radio worker: flight command priority, retries and uplink turns.

use super::*;

#[tokio::test]
async fn dedicated_radio_worker_sends_flight_command_during_uplink_window() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let side_id = router.add_side_packed_with_options(
        "rocket_comms",
        |_bytes| Ok(()),
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let comms: Arc<Mutex<Box<dyn CommsDevice>>> = Arc::new(Mutex::new(Box::new(TestRadioComms {
        sent: sent.clone(),
        scheduler_status: None,
        windows: VecDeque::from([crate::comms::RadioWindowUpdate {
            kind: crate::comms::RadioWindowKind::UplinkOpen,
            seq: 1,
            credit: 5,
            turnaround_ms: 0,
            received_at: std::time::Instant::now(),
        }]),
        inject_tx_on_recv: None,
        fail_sends: 0,
    })));
    let (tx, rx) = mpsc::unbounded_channel();
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        Board::GroundStation.sender_id(),
        123,
        Arc::from([FlightComputerCommands::Postinit as u8]),
    )
    .expect("failed to build flight command packet");
    let wire = serialize::pack_packet(&pkt).to_vec();
    tx.send((0, wire.clone()))
        .expect("failed to queue flight command to radio worker");
    let workers = spawn_dedicated_radio_io_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            tx_budget: None,
            name: "rocket_comms",
            comms,
            tx_comms: None,
            side_id,
            tx_rx: rx,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: true,
        },
    )
    .expect("failed to spawn radio workers");

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            {
                let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
                if sent_guard.iter().any(|payload| payload == &wire) {
                    break;
                }
                drop(sent_guard);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for radio worker send_data");

    state.request_shutdown();
    for worker in workers {
        worker.join().expect("radio worker panicked");
    }

    let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
    let flight_packets = sent_guard
        .iter()
        .filter_map(|payload| serialize::unpack_packet(payload).ok())
        .filter(|pkt| pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_COMMAND"))
        .collect::<Vec<_>>();
    assert!(!flight_packets.is_empty());
    assert_eq!(
        flight_packets[0].payload(),
        &[FlightComputerCommands::Postinit as u8]
    );
    assert!(
        flight_packets[0]
            .endpoints()
            .contains(&crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"))
    );
}
#[tokio::test]
async fn dedicated_radio_worker_drains_command_arriving_during_window_poll_before_yield() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let side_id = router.add_side_packed_with_options(
        "rocket_comms",
        |_bytes| Ok(()),
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let scheduler_status = Arc::new(Mutex::new(Vec::<(u8, bool)>::new()));
    let (tx, rx) = mpsc::unbounded_channel();
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        Board::GroundStation.sender_id(),
        123,
        Arc::from([FlightComputerCommands::Postinit as u8]),
    )
    .expect("failed to build flight command packet");
    let wire = serialize::pack_packet(&pkt).to_vec();
    let comms: Arc<Mutex<Box<dyn CommsDevice>>> = Arc::new(Mutex::new(Box::new(TestRadioComms {
        sent: sent.clone(),
        scheduler_status: Some(scheduler_status.clone()),
        windows: VecDeque::from([crate::comms::RadioWindowUpdate {
            kind: crate::comms::RadioWindowKind::UplinkOpen,
            seq: 9,
            credit: 5,
            turnaround_ms: 0,
            received_at: std::time::Instant::now(),
        }]),
        inject_tx_on_recv: Some((tx.clone(), wire.clone())),
        fail_sends: 0,
    })));
    let workers = spawn_dedicated_radio_io_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            tx_budget: None,
            name: "rocket_comms",
            comms,
            tx_comms: None,
            side_id,
            tx_rx: rx,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: true,
        },
    )
    .expect("failed to spawn radio workers");

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            {
                let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
                let statuses = scheduler_status
                    .lock()
                    .expect("failed to lock scheduler statuses");
                if sent_guard.iter().any(|payload| payload == &wire)
                    && statuses.contains(&(9, false))
                {
                    break;
                }
                drop(statuses);
                drop(sent_guard);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for command injected during radio poll");

    state.request_shutdown();
    for worker in workers {
        worker.join().expect("radio worker panicked");
    }

    let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
    assert_eq!(sent_guard.as_slice(), &[wire]);
    drop(sent_guard);

    let statuses = scheduler_status
        .lock()
        .expect("failed to lock scheduler statuses");
    assert!(statuses.contains(&(9, false)));
}
#[tokio::test]
async fn dedicated_radio_worker_waits_for_uplink_window_before_flight_command() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let side_id = router.add_side_packed_with_options(
        "rocket_comms",
        |_bytes| Ok(()),
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let comms: Arc<Mutex<Box<dyn CommsDevice>>> = Arc::new(Mutex::new(Box::new(TestRadioComms {
        sent: sent.clone(),
        scheduler_status: None,
        windows: VecDeque::new(),
        inject_tx_on_recv: None,
        fail_sends: 0,
    })));
    let (tx, rx) = mpsc::unbounded_channel();
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        Board::GroundStation.sender_id(),
        123,
        Arc::from([FlightComputerCommands::Postinit as u8]),
    )
    .expect("failed to build flight command packet");
    let wire = serialize::pack_packet(&pkt).to_vec();
    let workers = spawn_dedicated_radio_io_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            tx_budget: None,
            name: "rocket_comms",
            comms,
            tx_comms: None,
            side_id,
            tx_rx: rx,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: true,
        },
    )
    .expect("failed to spawn radio workers");

    tx.send((0, wire.clone()))
        .expect("failed to queue flight command to radio worker");

    tokio::time::sleep(Duration::from_millis(100)).await;

    state.request_shutdown();
    for worker in workers {
        worker.join().expect("radio worker panicked");
    }

    let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
    assert!(sent_guard.is_empty());
}
#[tokio::test]
async fn dedicated_radio_worker_does_not_send_flight_command_during_downlink_window() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let side_id = router.add_side_packed_with_options(
        "rocket_comms",
        |_bytes| Ok(()),
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let comms: Arc<Mutex<Box<dyn CommsDevice>>> = Arc::new(Mutex::new(Box::new(TestRadioComms {
        sent: sent.clone(),
        scheduler_status: None,
        windows: VecDeque::from([crate::comms::RadioWindowUpdate {
            kind: crate::comms::RadioWindowKind::DownlinkOpen,
            seq: 1,
            credit: 5,
            turnaround_ms: 0,
            received_at: std::time::Instant::now(),
        }]),
        inject_tx_on_recv: None,
        fail_sends: 0,
    })));
    let (tx, rx) = mpsc::unbounded_channel();
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        Board::GroundStation.sender_id(),
        123,
        Arc::from([FlightComputerCommands::Postinit as u8]),
    )
    .expect("failed to build flight command packet");
    let wire = serialize::pack_packet(&pkt).to_vec();
    let workers = spawn_dedicated_radio_io_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            tx_budget: None,
            name: "rocket_comms",
            comms,
            tx_comms: None,
            side_id,
            tx_rx: rx,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: true,
        },
    )
    .expect("failed to spawn radio workers");

    tx.send((0, wire))
        .expect("failed to queue flight command to radio worker");
    tokio::time::sleep(Duration::from_millis(100)).await;

    state.request_shutdown();
    for worker in workers {
        worker.join().expect("radio worker panicked");
    }

    let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
    assert!(sent_guard.is_empty());
}
#[tokio::test]
async fn dedicated_radio_worker_prioritizes_flight_command_over_telemetry() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let side_id = router.add_side_packed_with_options(
        "rocket_comms",
        |_bytes| Ok(()),
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let comms: Arc<Mutex<Box<dyn CommsDevice>>> = Arc::new(Mutex::new(Box::new(TestRadioComms {
        sent: sent.clone(),
        scheduler_status: None,
        windows: VecDeque::from([crate::comms::RadioWindowUpdate {
            kind: crate::comms::RadioWindowKind::UplinkOpen,
            seq: 1,
            credit: 1,
            turnaround_ms: 0,
            received_at: std::time::Instant::now(),
        }]),
        inject_tx_on_recv: None,
        fail_sends: 0,
    })));
    let (tx, rx) = mpsc::unbounded_channel();
    let telemetry_pkt = Packet::new(
        crate::telemetry_schema::data_type("HEARTBEAT"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        Board::GroundStation.sender_id(),
        123,
        Arc::from([]),
    )
    .expect("failed to build telemetry packet");
    let telemetry_wire = serialize::pack_packet(&telemetry_pkt).to_vec();
    let command_pkt = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        Board::GroundStation.sender_id(),
        124,
        Arc::from([FlightComputerCommands::Postinit as u8]),
    )
    .expect("failed to build flight command packet");
    let command_wire = serialize::pack_packet(&command_pkt).to_vec();
    tx.send((1, telemetry_wire))
        .expect("failed to queue telemetry to radio worker");
    tx.send((0, command_wire.clone()))
        .expect("failed to queue flight command to radio worker");
    let workers = spawn_dedicated_radio_io_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            tx_budget: None,
            name: "rocket_comms",
            comms,
            tx_comms: None,
            side_id,
            tx_rx: rx,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: true,
        },
    )
    .expect("failed to spawn radio workers");

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            {
                let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
                if !sent_guard.is_empty() {
                    break;
                }
                drop(sent_guard);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for radio worker send_data");

    state.request_shutdown();
    for worker in workers {
        worker.join().expect("radio worker panicked");
    }

    let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
    assert_eq!(sent_guard.first(), Some(&command_wire));
}
#[tokio::test]
async fn dedicated_radio_worker_retries_flight_command_after_send_failure() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let side_id = router.add_side_packed_with_options(
        "rocket_comms",
        |_bytes| Ok(()),
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let comms: Arc<Mutex<Box<dyn CommsDevice>>> = Arc::new(Mutex::new(Box::new(TestRadioComms {
        sent: sent.clone(),
        scheduler_status: None,
        windows: VecDeque::from([
            crate::comms::RadioWindowUpdate {
                kind: crate::comms::RadioWindowKind::UplinkOpen,
                seq: 1,
                credit: 1,
                turnaround_ms: 0,
                received_at: std::time::Instant::now(),
            },
            crate::comms::RadioWindowUpdate {
                kind: crate::comms::RadioWindowKind::UplinkOpen,
                seq: 2,
                credit: 1,
                turnaround_ms: 0,
                received_at: std::time::Instant::now(),
            },
        ]),
        inject_tx_on_recv: None,
        fail_sends: 1,
    })));
    let (tx, rx) = mpsc::unbounded_channel();
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        Board::GroundStation.sender_id(),
        123,
        Arc::from([FlightComputerCommands::Postinit as u8]),
    )
    .expect("failed to build flight command packet");
    let wire = serialize::pack_packet(&pkt).to_vec();
    let workers = spawn_dedicated_radio_io_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            tx_budget: None,
            name: "rocket_comms",
            comms,
            tx_comms: None,
            side_id,
            tx_rx: rx,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: true,
        },
    )
    .expect("failed to spawn radio workers");

    tx.send((0, wire.clone()))
        .expect("failed to queue flight command to radio worker");

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            {
                let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
                if sent_guard.iter().any(|payload| payload == &wire) {
                    break;
                }
                drop(sent_guard);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for retried radio worker send_data");

    state.request_shutdown();
    for worker in workers {
        worker.join().expect("radio worker panicked");
    }

    let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
    assert_eq!(sent_guard.as_slice(), &[wire]);
}
#[tokio::test]
async fn dedicated_radio_worker_drops_stale_uplink_window_before_sending_command() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let side_id = router.add_side_packed_with_options(
        "rocket_comms",
        |_bytes| Ok(()),
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let stale_received_at = std::time::Instant::now()
        .checked_sub(Duration::from_secs(2))
        .expect("failed to build stale receive time");
    let comms: Arc<Mutex<Box<dyn CommsDevice>>> = Arc::new(Mutex::new(Box::new(TestRadioComms {
        sent: sent.clone(),
        scheduler_status: None,
        windows: VecDeque::from([crate::comms::RadioWindowUpdate {
            kind: crate::comms::RadioWindowKind::UplinkOpen,
            seq: 11,
            credit: 5,
            turnaround_ms: 0,
            received_at: stale_received_at,
        }]),
        inject_tx_on_recv: None,
        fail_sends: 0,
    })));
    let (tx, rx) = mpsc::unbounded_channel();
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        Board::GroundStation.sender_id(),
        123,
        Arc::from([FlightComputerCommands::Postinit as u8]),
    )
    .expect("failed to build flight command packet");
    let wire = serialize::pack_packet(&pkt).to_vec();
    tx.send((0, wire))
        .expect("failed to queue flight command to radio worker");

    let workers = spawn_dedicated_radio_io_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            tx_budget: None,
            name: "rocket_comms",
            comms,
            tx_comms: None,
            side_id,
            tx_rx: rx,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: true,
        },
    )
    .expect("failed to spawn radio workers");

    tokio::time::sleep(Duration::from_millis(100)).await;

    state.request_shutdown();
    for worker in workers {
        worker.join().expect("radio worker panicked");
    }

    let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
    assert!(sent_guard.is_empty());
}
#[tokio::test]
async fn dedicated_radio_worker_yields_rfboard_uplink_after_credit_is_used() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let side_id = router.add_side_packed_with_options(
        "rocket_comms",
        |_bytes| Ok(()),
        sedsnet::router::RouterSideOptions {
            reliable_enabled: true,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    let sent = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let scheduler_status = Arc::new(Mutex::new(Vec::<(u8, bool)>::new()));
    let comms: Arc<Mutex<Box<dyn CommsDevice>>> = Arc::new(Mutex::new(Box::new(TestRadioComms {
        sent: sent.clone(),
        scheduler_status: Some(scheduler_status.clone()),
        windows: VecDeque::from([crate::comms::RadioWindowUpdate {
            kind: crate::comms::RadioWindowKind::UplinkOpen,
            seq: 7,
            credit: 5,
            turnaround_ms: 0,
            received_at: std::time::Instant::now(),
        }]),
        inject_tx_on_recv: None,
        fail_sends: 0,
    })));
    let (tx, rx) = mpsc::unbounded_channel();
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
        Board::GroundStation.sender_id(),
        123,
        Arc::from([FlightComputerCommands::Postinit as u8]),
    )
    .expect("failed to build flight command packet");
    let wire = serialize::pack_packet(&pkt).to_vec();
    let expected_window_sends = 5usize;
    for _ in 0..(expected_window_sends + 1) {
        tx.send((0, wire.clone()))
            .expect("failed to queue flight command to radio worker");
    }

    let workers = spawn_dedicated_radio_io_threads(
        router,
        state.clone(),
        CommsWorkerHandle {
            transport_activity: None,
            tx_budget: None,
            name: "rocket_comms",
            comms,
            tx_comms: None,
            side_id,
            tx_rx: rx,
            legacy_single_worker: false,
            prioritize_rx: false,
            dedicated_radio_io: true,
        },
    )
    .expect("failed to spawn radio workers");

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            {
                let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
                let statuses = scheduler_status
                    .lock()
                    .expect("failed to lock scheduler statuses");
                if sent_guard.len() >= expected_window_sends && statuses.contains(&(7, true)) {
                    break;
                }
                drop(statuses);
                drop(sent_guard);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for RF-board uplink credit yield");

    state.request_shutdown();
    for worker in workers {
        worker.join().expect("radio worker panicked");
    }

    let sent_guard = sent.lock().expect("failed to lock sent radio payloads");
    assert_eq!(sent_guard.len(), expected_window_sends);
    assert!(sent_guard.iter().all(|payload| payload == &wire));
    drop(sent_guard);

    let statuses = scheduler_status
        .lock()
        .expect("failed to lock scheduler statuses");
    assert!(statuses.contains(&(7, true)));
}
