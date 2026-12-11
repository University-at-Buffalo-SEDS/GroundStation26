//! Received flight states, notifications, shutdown and pending umbilical valve states.

use super::*;

/// A freshly started RRLS hears compact senders before any address
/// advertisement: they still name their boards (bench 2026-11-11: the RRLS
/// showed the GS and RF as @addr:3561204631 / @addr:3997908571).
#[tokio::test]
async fn an_unresolved_compact_sender_names_its_board() {
    let state = test_app_state().await;
    assert_eq!(
        state.board_from_network_sender("@addr:3561204631"),
        Some(Board::GroundStation)
    );
    assert_eq!(
        state.board_from_network_sender("@addr:3997908571"),
        Some(Board::RFBoard)
    );
    assert_eq!(state.board_from_network_sender("@addr:1"), None);
    for board in Board::ALL {
        let alias = format!(
            "@addr:{}",
            sedsnet::packet::sender_address_u32(board.sender_id())
        );
        assert_eq!(
            state.board_from_network_sender(&alias),
            Some(*board),
            "{board:?}"
        );
    }
}
#[tokio::test]
async fn rrls_received_states_retain_authoritative_clock_without_daq_origination() {
    const CHILD: &str = "GS_RRLS_CLOCK_OBSERVER_TEST_CHILD";
    const NAME: &str = "state::tests::flight_state_and_valves::rrls_received_states_retain_authoritative_clock_without_daq_origination";
    if std::env::var_os(CHILD).is_none() {
        let root = std::env::temp_dir().join(format!(
            "rrls-clock-observer-{}-{}",
            std::process::id(),
            rand::random::<u128>()
        ));
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_RRLS_ROLE", "rrls")
            .env("GS_SIM_MODE", "0")
            .env_remove("GS_SIM_CLOCK_FILE")
            .env("GS_NETWORK_VARIABLE_CACHE", root.join("variables.json"))
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(root);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        println!("{}", String::from_utf8_lossy(&output.stdout));
        return;
    }
    assert!(crate::rrls::is_rrls());
    let mut state = test_app_state().await;
    let (db_tx, mut db_rx) = mpsc::channel(4);
    Arc::get_mut(&mut state).unwrap().db_queue_tx = db_tx;
    let mut ui = state.state_tx.subscribe();
    let mut clocks = state.launch_clock_tx.subscribe();
    let history_path =
        std::path::PathBuf::from(std::env::var_os("GS_NETWORK_VARIABLE_CACHE").unwrap())
            .with_file_name("clock.json");
    Arc::get_mut(&mut state).unwrap().launch_history = Arc::new(Mutex::new(
        crate::launch_history::Store::open(history_path, true, None, 10000, 0).unwrap(),
    ));
    let mut primary = crate::launch_history::Store::ephemeral();
    let retained = primary
        .update_primary(
            LaunchClockMsg {
                kind: LaunchClockKind::TPlus,
                anchor_timestamp_ms: Some(9000),
                duration_ms: None,
            },
            10000,
            0,
        )
        .unwrap();
    state.apply_primary_launch_clock(retained.clone()).unwrap();
    assert_eq!(clocks.try_recv().unwrap(), retained.clock);
    let preserved = state.add_notification("existing observer notification");
    let router = Arc::new(Router::new(RouterConfig::new([]).with_sender("RRLS")));
    let frames = Arc::new(AtomicUsize::new(0));
    let output = frames.clone();
    let side = router.add_side_packed("rocket_comms", move |_| {
        output.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    router.set_side_egress_enabled(side, false).unwrap();
    crate::network_variables::initialize(&router).unwrap();
    state.topology_router.set(router.clone()).unwrap();
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let weak = Arc::downgrade(&state);
    router
        .on_network_variable_update(ty, move |packet| {
            assert_eq!(packet.sender(), "GS");
            // This is an observer callback for a received authoritative
            // primary value, not a request to originate a new Launch.
            weak.upgrade().unwrap().set_local_flight_state_inner(
                crate::types::u8_to_flight_state(packet.payload()[0]).unwrap(),
                None,
                false,
            );
            Ok(())
        })
        .unwrap();
    let path = std::path::PathBuf::from(std::env::var_os("GS_NETWORK_VARIABLE_CACHE").unwrap());
    // The primary sends only set (a).
    for (index, code) in [1u8, 0, 1, 2, 6, 7, 13, 15, 16].into_iter().enumerate() {
        let packet = Packet::new(
            ty,
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "GS",
            1000 + index as u64,
            Arc::<[u8]>::from([code]),
        )
        .unwrap();
        let receiver = router.clone();
        std::thread::spawn(move || receiver.rx_from_side(&packet, side).unwrap())
            .join()
            .unwrap();
        assert_eq!(state.local_flight_state_snapshot() as u8, code);
        assert_eq!(ui.try_recv().unwrap().state as u8, code);
        let write = tokio::time::timeout(Duration::from_secs(2), db_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(write,DbQueueItem::Write(crate::telemetry_db::DbWrite::FlightState{state_code,..})if state_code==code as i64)
        );
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk["flight_state"], code);
        assert_eq!(
            state.launch_clock_snapshot(),
            retained.clock,
            "FC state observations must not author or clear the primary clock"
        );
    }
    assert!(clocks.try_recv().is_err());
    state.reset_launch_clock();
    assert_eq!(
        state.launch_clock_snapshot(),
        retained.clock,
        "RRLS local reset cannot override the primary"
    );
    let reset = primary.reset_primary(12000, 2000).unwrap();
    state.apply_primary_launch_clock(reset).unwrap();
    assert_eq!(clocks.try_recv().unwrap(), LaunchClockMsg::idle());
    assert_eq!(state.launch_clock_snapshot(), LaunchClockMsg::idle());
    let notes = state.notifications_snapshot();
    assert!(
        notes
            .iter()
            .any(|n| n.id == preserved && n.message == "existing observer notification")
    );
    let false_notices = notes
        .iter()
        .filter(|n| {
            n.message
                .contains("DAQ launch log clock could not be published")
        })
        .collect::<Vec<_>>();
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    println!(
        "RRLS_CLOCK_PROOF {}",
        serde_json::json!({"states_projected":17,"false_notices":false_notices.len(),"local_daq_session":*state.daq_log_session.lock().unwrap(),"cached_daq_log_clock":disk["daq_log_clock"]})
    );
    assert!(
        false_notices.is_empty(),
        "received primary state must not request a read-only DAQ publication: {false_notices:?}"
    );
    assert_eq!(*state.daq_log_session.lock().unwrap(), 0);
    assert_eq!(disk["daq_log_clock"], serde_json::json!([0, 0]));
    assert_eq!(disk["daq_log_last_session"], 0);
    assert_eq!(frames.load(Ordering::SeqCst), 0);
    let stats = router.export_runtime_stats();
    assert_eq!(stats.queues.tx_len, 0);
    assert_eq!(stats.queues.replay_len, 0);
    let denied = Packet::new(
        crate::telemetry_schema::data_type("DAQ_LOG_CLOCK"),
        &[crate::telemetry_schema::endpoint("SD_CARD")],
        "RRLS",
        9999,
        Arc::<[u8]>::from([0u8; 16]),
    )
    .unwrap();
    assert!(matches!(
        router.set_network_variable(denied),
        Err(sedsnet::TelemetryError::PermissionDenied)
    ));
}
#[tokio::test]
async fn rrls_received_primary_state_updates_local_views_without_republishing() {
    const CHILD: &str = "GS_RRLS_STATE_OBSERVER_TEST_CHILD";
    const NAME: &str = "state::tests::flight_state_and_valves::rrls_received_primary_state_updates_local_views_without_republishing";
    if std::env::var_os(CHILD).is_none() {
        let root = std::env::temp_dir().join(format!(
            "rrls-state-observer-{}-{}",
            std::process::id(),
            rand::random::<u128>()
        ));
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("GS_RRLS_ROLE", "rrls")
            .env("GS_NETWORK_VARIABLE_CACHE", root.join("variables.json"))
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(root);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    struct Capture(Mutex<Vec<String>>);
    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            let text = record.args().to_string();
            if text.contains("failed to persist or publish flight-state network variable") {
                self.0.lock().unwrap().push(text);
            }
        }
        fn flush(&self) {}
    }
    static LOG: Capture = Capture(Mutex::new(Vec::new()));
    log::set_logger(&LOG).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    assert!(crate::rrls::is_rrls());
    let mut state = test_app_state().await;
    let (db_tx, mut db_rx) = mpsc::channel(8);
    Arc::get_mut(&mut state).unwrap().db_queue_tx = db_tx;
    let mut ui = state.state_tx.subscribe();
    let router = Arc::new(Router::new(RouterConfig::new([]).with_sender("RRLS")));
    let frames = Arc::new(AtomicUsize::new(0));
    let output = frames.clone();
    let side = router.add_side_packed("rocket_comms", move |_| {
        output.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    router.set_side_egress_enabled(side, false).unwrap();
    crate::network_variables::initialize(&router).unwrap();
    state.topology_router.set(router.clone()).unwrap();
    let observed = Arc::downgrade(&state);
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    router
        .on_network_variable_update(ty, move |packet| {
            observed.upgrade().unwrap().set_local_flight_state(
                crate::types::u8_to_flight_state(packet.payload()[0]).unwrap(),
            );
            Ok(())
        })
        .unwrap();
    let path = std::path::PathBuf::from(std::env::var_os("GS_NETWORK_VARIABLE_CACHE").unwrap());
    for (index, code) in [1u8, 2, 1].into_iter().enumerate() {
        let packet = Packet::new(
            ty,
            &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
            "GS",
            1000 + index as u64,
            Arc::<[u8]>::from([code]),
        )
        .unwrap();
        let expected_id = packet.packet_id();
        let receiver = router.clone();
        std::thread::spawn(move || receiver.rx_from_side(&packet, side).unwrap())
            .join()
            .unwrap();
        assert_eq!(state.local_flight_state_snapshot() as u8, code);
        assert_eq!(ui.try_recv().unwrap().state as u8, code);
        let write = tokio::time::timeout(Duration::from_secs(2), db_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(write, DbQueueItem::Write(crate::telemetry_db::DbWrite::FlightState { state_code, .. }) if state_code == code as i64)
        );
        let disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk["flight_state"], code);
        let cached = router.cached_managed_variable(ty).unwrap();
        assert_eq!(cached.packet_id(), expected_id);
        assert_eq!(cached.sender(), "GS");
    }
    assert_eq!(frames.load(Ordering::SeqCst), 0);
    let stats = router.export_runtime_stats();
    assert_eq!(stats.queues.tx_len, 0);
    assert_eq!(stats.queues.replay_len, 0);
    let denied = Packet::new(
        ty,
        &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
        "RRLS",
        9999,
        Arc::<[u8]>::from([3]),
    )
    .unwrap();
    assert!(matches!(
        router.set_network_variable(denied),
        Err(sedsnet::TelemetryError::PermissionDenied)
    ));
    let warnings = LOG.0.lock().unwrap().clone();
    assert!(
        warnings.is_empty(),
        "observer must not attempt local publication: {warnings:?}"
    );
}
#[tokio::test]
async fn sdk_thread_flight_state_callback_retains_full_database_queue_write() {
    let mut state = test_app_state().await;
    let (db_tx, mut db_rx) = mpsc::channel(1);
    db_tx
        .send(DbQueueItem::Write(
            crate::telemetry_db::DbWrite::FlightState {
                timestamp_ms: 11,
                state_code: FlightState::Startup as i64,
            },
        ))
        .await
        .unwrap();
    Arc::get_mut(&mut state).unwrap().db_queue_tx = db_tx;
    let mut notifications = state.state_tx.subscribe();
    let callback_state = state.clone();
    let router =
        sedsnet::router::Router::new(RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            move |packet: &Packet| {
                let next = match packet.payload() {
                    [1] => FlightState::Idle,
                    [2] => FlightState::PreFill,
                    _ => panic!("unexpected test state"),
                };
                callback_state.set_local_flight_state(next);
                Ok(())
            },
        )]));
    let packet = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_STATE"),
        &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
        "FC",
        1,
        Arc::<[u8]>::from([FlightState::Idle as u8]),
    )
    .unwrap();
    let router = std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err());
        router.rx(&packet).unwrap();
        router
    })
    .join()
    .expect("SDK callback must not require its thread to enter Tokio");
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Idle);
    assert_eq!(notifications.try_recv().unwrap().state, FlightState::Idle);
    tokio::task::yield_now().await;
    assert!(matches!(
        db_rx.try_recv().unwrap(),
        DbQueueItem::Write(crate::telemetry_db::DbWrite::FlightState {
            timestamp_ms: 11,
            ..
        })
    ));
    let write = tokio::time::timeout(Duration::from_secs(2), db_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(write, DbQueueItem::Write(crate::telemetry_db::DbWrite::FlightState { state_code, .. }) if state_code == FlightState::Idle as i64)
    );
    state.set_local_flight_state(FlightState::Idle);
    tokio::task::yield_now().await;
    assert!(
        db_rx.try_recv().is_err(),
        "unchanged states do not duplicate DB history"
    );
    assert!(
        notifications.try_recv().is_err(),
        "unchanged states do not duplicate notifications"
    );
    let next = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_STATE"),
        &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
        "FC",
        2,
        Arc::<[u8]>::from([FlightState::PreFill as u8]),
    )
    .unwrap();
    std::thread::spawn(move || router.rx(&next).unwrap())
        .join()
        .unwrap();
    assert_eq!(state.local_flight_state_snapshot(), FlightState::PreFill);
    assert_eq!(
        notifications.try_recv().unwrap().state,
        FlightState::PreFill
    );
    let followup = tokio::time::timeout(Duration::from_secs(2), db_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(followup, DbQueueItem::Write(crate::telemetry_db::DbWrite::FlightState { state_code, .. }) if state_code == FlightState::PreFill as i64)
    );
}
#[tokio::test]
async fn notifications_retain_bounded_center_history_including_offline_events() {
    let state = test_app_state().await;
    let mut live = state.notifications_tx.subscribe();
    let first = state.add_notification("T clock reset");
    let second = state.add_temporary_notification("toggle enabled");
    let third = state.add_notification("T clock reset");
    assert_ne!(first, third, "a later reset is a new event");
    assert_eq!(live.try_recv().unwrap().len(), 1);
    assert_eq!(live.try_recv().unwrap().len(), 2);
    let snapshot = live.try_recv().unwrap();
    assert_eq!(snapshot.len(), 3);
    assert!(snapshot.iter().all(|n| !n.persistent));
    assert_eq!(
        state
            .notifications_snapshot()
            .iter()
            .map(|n| n.id)
            .collect::<Vec<_>>(),
        vec![first, second, third]
    );
    for index in 0..205 {
        state.add_temporary_notification(format!("offline {index}"));
    }
    let history = state.notifications_snapshot();
    assert_eq!(history.len(), 200);
    assert_eq!(history.first().unwrap().message, "offline 5");
    assert_eq!(history.last().unwrap().message, "offline 204");
}
#[tokio::test]
async fn command_debounce_does_not_extend_on_rejected_clicks_or_block_close_and_abort() {
    let state = test_app_state().await;
    assert!(state.record_software_command_if_fresh(&TelemetryCommand::Nitrogen, 1000, 250));
    for now in 1001..1250 {
        assert!(!state.record_software_command_if_fresh(&TelemetryCommand::Nitrogen, now, 250));
    }
    assert!(state.record_software_command_if_fresh(&TelemetryCommand::NitrogenClose, 1100, 250));
    assert!(state.record_software_command_if_fresh(&TelemetryCommand::Nitrogen, 1250, 250));
    for _ in 0..3 {
        assert!(state.record_software_command_if_fresh(&TelemetryCommand::Abort, 1250, 250));
    }
}
#[tokio::test]
async fn shutdown_is_delivered_to_workers_subscribing_after_the_request() {
    let state = test_app_state().await;
    let mut early = state.shutdown_subscribe();
    assert!(state.request_shutdown());
    early.try_recv().expect("existing worker missed shutdown");
    let mut late = state.shutdown_subscribe();
    assert!(!state.request_shutdown(), "shutdown must remain idempotent");
    tokio::time::timeout(std::time::Duration::from_millis(100), late.recv())
        .await
        .expect("late worker missed the latched shutdown request")
        .expect("shutdown channel closed unexpectedly");
}
#[tokio::test]
async fn pending_umbilical_valve_state_clears_after_mismatch_timeout() {
    let state = test_app_state().await;
    state.set_pending_umbilical_valve_state(42, true);

    assert_eq!(state.get_pending_umbilical_valve_state(42), Some(true));
    assert!(!state.reconcile_pending_umbilical_valve_state(
        42,
        false,
        std::time::Duration::from_secs(2),
    ));
    assert_eq!(state.get_pending_umbilical_valve_state(42), Some(true));

    assert!(state.reconcile_pending_umbilical_valve_state(42, false, std::time::Duration::ZERO,));
    assert_eq!(state.get_pending_umbilical_valve_state(42), None);
}
#[tokio::test]
async fn pending_valve_expiry_uses_model_time() {
    if !cfg!(feature = "firmware_sim") {
        crate::mode_suite!(Hitl);
    }
    const CHILD: &str = "GS_VALVE_EXPIRY_CLOCK_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let path =
            std::env::temp_dir().join(format!("gs-valve-expiry-{}.clock", std::process::id()));
        std::fs::write(&path, "100000").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "state::tests::flight_state_and_valves::pending_valve_expiry_uses_model_time",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env("GS_SIM_CLOCK_FILE", &path)
            .output()
            .unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let state = test_app_state().await;
    state.set_pending_umbilical_valve_state(9, true);
    state
        .pending_umbilical_valve_states
        .lock()
        .unwrap()
        .get_mut(&9)
        .unwrap()
        .set_at -= std::time::Duration::from_secs(10);
    let timeout = std::time::Duration::from_secs(2);
    assert!(
        !state.expire_pending_umbilical_valve_states(timeout),
        "wall time cannot expire a paused simulator command"
    );
    let path = std::env::var_os("GS_SIM_CLOCK_FILE").unwrap();
    std::fs::write(&path, "101999").unwrap();
    assert!(!state.expire_pending_umbilical_valve_states(timeout));
    std::fs::write(path, "102000").unwrap();
    assert!(state.expire_pending_umbilical_valve_states(timeout));
    assert_eq!(state.get_pending_umbilical_valve_state(9), None);
    assert_eq!(state.get_umbilical_valve_state(9), None);
}
#[tokio::test]
async fn valve_command_timeout_does_not_restore_stale_confirmation() {
    let state = test_app_state().await;
    state.set_umbilical_valve_state(9, false);
    assert_eq!(state.get_umbilical_valve_state(9), Some(false));
    state.set_pending_umbilical_valve_state(9, true);
    assert_eq!(state.get_umbilical_valve_state(9), None);
    // A mismatching report arriving while the command is pending cannot
    // become confirmation merely because the command times out.
    state.set_umbilical_valve_state(9, false);
    state.expire_pending_umbilical_valve_states(std::time::Duration::ZERO);
    assert_eq!(state.get_umbilical_valve_state(9), None);
    state.set_umbilical_valve_state(9, true);
    assert_eq!(state.get_umbilical_valve_state(9), Some(true));
    let mut states = state.umbilical_valve_states.lock().unwrap();
    let observed = states.get_mut(&9).unwrap();
    observed.received_at -= std::time::Duration::from_secs(6);
    observed.simulation_ms = None;
    drop(states);
    assert_eq!(state.get_umbilical_valve_state(9), None);
}
#[tokio::test]
async fn pending_umbilical_valve_state_expires_without_board_telemetry() {
    let state = test_app_state().await;
    state.set_pending_umbilical_valve_state(42, true);

    assert!(state.expire_pending_umbilical_valve_states(std::time::Duration::ZERO,));
    assert_eq!(state.get_pending_umbilical_valve_state(42), None);
}
#[tokio::test]
async fn local_topology_label_matches_the_actual_router_identity() {
    for (sender, label) in [
        ("RRLS", "RRLS"),
        (Board::GroundStation.sender_id(), "Ground Station Router"),
    ] {
        let state = test_app_state().await;
        state
            .topology_router
            .set(Arc::new(Router::new(
                RouterConfig::new([]).with_sender(sender),
            )))
            .expect("set local router");
        let topology = state.network_topology_snapshot(1000);
        let local = topology
            .nodes
            .iter()
            .find(|node| node.sender_id.as_deref() == Some(sender))
            .expect("local node");
        assert_eq!(local.label, label);
        assert_eq!(local.kind, NetworkTopologyNodeKind::Router);
    }
}
