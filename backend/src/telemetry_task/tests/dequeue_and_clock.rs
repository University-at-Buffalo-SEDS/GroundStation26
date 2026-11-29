//! Self-echo and dequeue qualification, board clock offsets and reflected flight state.

use super::*;

#[tokio::test]
async fn primary_and_rrls_self_echo_cannot_reauthorize_phase_or_clock() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "primary_and_rrls_self_echo_cannot_reauthorize_phase_or_clock",
    ) {
        return;
    }
    for (hostname, primary) in [("GS", true), ("RRLS", false)] {
        let (db_tx, _db_rx) = mpsc::channel(32);
        let state = test_app_state(db_tx.clone()).await;
        let overflow = test_db_overflow();
        let router = Arc::new(Router::new(
            sedsnet::router::RouterConfig::new([]).with_sender(hostname),
        ));
        state.topology_router.set(router.clone()).unwrap();
        for board in Board::ALL {
            if *board != Board::GroundStation {
                // Explicit native handler fixture, not MCU qualification.
                state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
            }
        }
        assert!(state.all_required_boards_seen());
        *state.state.lock().unwrap() = FlightState::Aborted;
        let clock = state.launch_clock_snapshot();
        for sender in [
            hostname.to_string(),
            format!("@addr:{}", router.current_address()),
        ] {
            assert!(router.sender_matches_hostname(&sender, hostname));
            let packet = Packet::new(
                crate::telemetry_schema::data_type("FLIGHT_STATE"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                &sender,
                1234,
                Arc::from([1u8]),
            )
            .unwrap();
            let rows = handle_packet_inner(
                &state,
                &db_tx,
                &overflow,
                packet,
                primary,
                None,
                crate::gse::automatic_generation(&state),
            )
            .await;
            assert_eq!(rows.len(), 1);
            assert_eq!(state.local_flight_state_snapshot(), FlightState::Aborted);
            assert_eq!(state.launch_clock_snapshot(), clock);
        }
    }
}
#[tokio::test]
async fn reflected_and_unknown_dequeues_cannot_qualify_cached_startup() {
    crate::mode_suite!(TestFire);
    if crate::operator_queue::isolated_case(
        module_path!(),
        "reflected_and_unknown_dequeues_cannot_qualify_cached_startup",
    ) {
        return;
    }
    let _ = crate::network_variables::flight_state();
    let baseline = crate::network_variables::automatic_idle_test_snapshot();
    let (db_tx, mut db_rx) = mpsc::channel(32);
    let state = test_app_state(db_tx.clone()).await;
    let router = Arc::new(Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    router
        .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            1_793_000_000_000,
        ))
        .unwrap();
    router
        .enable_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .unwrap();
    state.topology_router.set(router.clone()).unwrap();
    crate::gse::initialize(&state);
    *state.state.lock().unwrap() = FlightState::Startup;
    for board in Board::ALL {
        if *board != Board::GroundStation {
            state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
        }
    }
    assert!(state.all_required_boards_seen());
    let clock = state.launch_clock_snapshot();
    let cached = router
        .get_cached_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .unwrap();
    for sender in [
        "GS".to_string(),
        "RRLS".to_string(),
        format!("@addr:{}", router.current_address()),
        "unknown-native-peer".to_string(),
    ] {
        let packet = Packet::new(
            crate::telemetry_schema::data_type("HEARTBEAT"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            &sender,
            1234,
            Arc::<[u8]>::from([]),
        )
        .unwrap();
        handle_packet(&state, &db_tx, &test_db_overflow(), packet).await;
        // Also exercise the actual reflected FSTATE path, not only heartbeat.
        if sender == "GS" || sender.starts_with("@addr:") {
            let packet = Packet::new(
                crate::telemetry_schema::data_type("FLIGHT_STATE"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                &sender,
                1235,
                Arc::from([1u8]),
            )
            .unwrap();
            handle_packet(&state, &db_tx, &test_db_overflow(), packet).await;
        }
        assert_eq!(state.local_flight_state_snapshot(), FlightState::Startup);
        assert_eq!(state.launch_clock_snapshot(), clock);
        assert_eq!(
            crate::network_variables::automatic_idle_test_snapshot(),
            baseline
        );
        let after = router
            .get_cached_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
            .unwrap();
        assert_eq!(
            after.as_ref().map(|p| (p.packet_id(), p.timestamp())),
            cached.as_ref().map(|p| (p.packet_id(), p.timestamp()))
        );
        assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
    }
    while let Ok(item) = db_rx.try_recv() {
        assert!(
            !matches!(item, DbQueueItem::Write(DbWrite::FlightState { .. })),
            "no phase recording from passive reflections"
        );
    }
}
pub(super) async fn recognized_dequeue_qualifies_once(compact: bool) {
    let _ = crate::network_variables::flight_state();
    let baseline = crate::network_variables::automatic_idle_test_snapshot();
    let (db_tx, _db_rx) = mpsc::channel(32);
    let state = test_app_state(db_tx.clone()).await;
    let router = Arc::new(Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("GS"),
    ));
    router
        .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            1_793_000_000_000,
        ))
        .unwrap();
    router
        .enable_managed_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .unwrap();
    state.topology_router.set(router.clone()).unwrap();
    crate::gse::initialize(&state);
    *state.state.lock().unwrap() = FlightState::Startup;
    for board in Board::ALL {
        if *board != Board::GroundStation {
            state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
        }
    }
    assert!(state.all_required_boards_seen());
    // Public discovery through a real decoded-packet side, never a fabricated
    // topology record. This fixture tests attribution, not physical transport.
    let peer = Router::new(
        sedsnet::router::RouterConfig::new([])
            .with_sender("DAQ")
            .with_static_address(123),
    );
    // Discovery must arrive through a registered remote side: local rx()
    // consumes built-ins without learning a peer route. The return sink
    // models packet transport acceptance only, never a generated ACK or
    // evidence that a remote application applied this host's publication.
    let host_side = router.add_side_packet("native-peer-return", |_| Ok(()));
    let incoming = router.clone();
    peer.add_side_packet("native-discovery", move |packet| {
        incoming.rx_from_side(packet, host_side)
    });
    peer.announce_discovery().unwrap();
    peer.process_all_queues().unwrap();
    // Assigned discovery address and compact packet source are distinct.
    // Derive the latter from the actual public encoder/header parser;
    // never assume that the peer's requested static address is on wire.
    let source_packet = Packet::new(
        crate::telemetry_schema::data_type("HEARTBEAT"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "DAQ",
        1234,
        Arc::<[u8]>::from([]),
    )
    .unwrap();
    let wire = sedsnet::wire_format::pack_packet(&source_packet);
    let envelope = sedsnet::wire_format::peek_envelope(&wire).unwrap();
    assert_eq!(envelope.timestamp_ms, source_packet.timestamp());
    assert_eq!(envelope.ty, source_packet.data_type());
    let sender = if compact {
        format!("@addr:{}", envelope.source_address)
    } else {
        "DAQ".to_string()
    };
    eprintln!(
        "NATIVE_COMPACT_IDENTITY requested_static=123 actual_packet_source={} sender={sender}",
        envelope.source_address
    );
    assert_eq!(
        state.board_from_network_sender(&sender),
        Some(Board::DaqBoard)
    );
    let packet = Packet::new(
        crate::telemetry_schema::data_type("HEARTBEAT"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        &sender,
        1234,
        Arc::<[u8]>::from([]),
    )
    .unwrap();
    handle_packet(&state, &db_tx, &test_db_overflow(), packet).await;
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Idle);
    assert_eq!(crate::network_variables::flight_state(), 0);
    assert!(crate::network_variables::automatic_idle_test_snapshot().durable_unchanged(&baseline));
    let cached = router
        .get_cached_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .unwrap()
        .unwrap();
    assert_eq!(cached.payload(), &[1]);
    assert!(cached.timestamp() > 0);
    let original = (cached.packet_id(), cached.timestamp());
    let next = Packet::new(
        crate::telemetry_schema::data_type("HEARTBEAT"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        &sender,
        1235,
        Arc::<[u8]>::from([]),
    )
    .unwrap();
    handle_packet(&state, &db_tx, &test_db_overflow(), next).await;
    let cached = router
        .get_cached_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .unwrap()
        .unwrap();
    assert_eq!((cached.packet_id(), cached.timestamp()), original);
}
#[tokio::test]
async fn recognized_mcu_dequeue_keeps_original_automatic_admission() {
    crate::mode_suite!(TestFire);
    if crate::operator_queue::isolated_case(
        module_path!(),
        "recognized_mcu_dequeue_keeps_original_automatic_admission",
    ) {
        return;
    }
    recognized_dequeue_qualifies_once(false).await;
}
#[tokio::test]
async fn recognized_compact_mcu_dequeue_keeps_original_automatic_admission() {
    crate::mode_suite!(TestFire);
    if crate::operator_queue::isolated_case(
        module_path!(),
        "recognized_compact_mcu_dequeue_keeps_original_automatic_admission",
    ) {
        return;
    }
    recognized_dequeue_qualifies_once(true).await;
}
#[tokio::test]
async fn board_clock_offset_is_measured_against_the_model_clock_in_a_simulation() {
    const NAME: &str = "board_clock_offset_is_measured_against_the_model_clock_in_a_simulation";
    if crate::operator_queue::isolated_case(module_path!(), NAME) {
        return;
    }
    // A simulator station runs on a model clock: board packets carry the
    // model's network time, so the offset must be taken against it, not
    // skipped (network health showed no clock offset in every simulation).
    if std::env::var_os("GS_CLOCK_OFFSET_MODEL_CHILD").is_none() {
        let root = std::path::PathBuf::from(std::env::var_os("GS_RECOVERY_ISOLATED_ROOT").unwrap());
        let clock = root.join("clock-offset-model-clock");
        std::fs::write(&clock, "100000").unwrap();
        let case = format!("{}::{NAME}", module_path!().split_once("::").unwrap().1);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &case, "--nocapture", "--test-threads=1"])
            .env("GS_CLOCK_OFFSET_MODEL_CHILD", "1")
            .env("GS_SIM_CLOCK_FILE", clock)
            .env("GS_SIM_NETWORK_EPOCH_MS", "1767225600000")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed; 0 ignored;"),
            "{stdout}\n{stderr}"
        );
        return;
    }
    let model = procedure_clock::now();
    if model.model_monotonic_ms().is_none() {
        // Only a firmware_sim or HITL station reads the model clock file.
        return;
    }
    let station_ms = model.timestamp_ms() as u64;
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    let station_now = procedure_clock::timestamp_ms() as u64;
    observe_board_clock_at(&state, "DAQ", station_ms - 40, station_now);
    observe_board_clock_at(&state, "VB", station_ms + 1_500, station_now);
    let rows = state
        .network_health
        .lock()
        .unwrap()
        .snapshot(std::time::Instant::now(), false);
    let offset = |id: &str| {
        rows.iter()
            .find(|r| r.sender_id == id)
            .and_then(|r| r.clock_offset_ms)
    };
    let daq = offset("DAQ").expect("a simulated board's clock offset is reported");
    let vb = offset("VB").expect("a simulated board's clock offset is reported");
    assert!((-40 - 5..=-40).contains(&daq), "DAQ offset {daq}");
    assert!((1_500 - 5..=1_500).contains(&vb), "VB offset {vb}");
}
#[tokio::test]
async fn reflected_state_preserves_raw_model_recording_without_phase_authority() {
    const NAME: &str = "reflected_state_preserves_raw_model_recording_without_phase_authority";
    if crate::operator_queue::isolated_case(module_path!(), NAME) {
        return;
    }
    // The parent owns isolated config paths. A second fresh process binds
    // the existing explicit-file clock before its first clock observation.
    if std::env::var_os("GS_RAW_ECHO_MODEL_CHILD").is_none() {
        let root = std::path::PathBuf::from(std::env::var_os("GS_RECOVERY_ISOLATED_ROOT").unwrap());
        let clock = root.join("raw-echo-model-clock");
        std::fs::write(&clock, "100000").unwrap();
        let case = format!("{}::{NAME}", module_path!().split_once("::").unwrap().1);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &case, "--nocapture", "--test-threads=1"])
            .env("GS_RAW_ECHO_MODEL_CHILD", "1")
            .env("GS_SIM_CLOCK_FILE", clock)
            .env("GS_SIM_NETWORK_EPOCH_MS", "1767225600000")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed; 0 ignored;"),
            "{stdout}\n{stderr}"
        );
        assert!(!stdout.contains("panicked at") && !stderr.contains("panicked at"));
        return;
    }
    let explicit_model = crate::runtime_mode::is_hitl() || cfg!(feature = "firmware_sim");
    assert_eq!(
        procedure_clock::now().model_monotonic_ms(),
        explicit_model.then_some(100000)
    );
    let _ = crate::network_variables::flight_state();
    let original_store = crate::network_variables::automatic_idle_test_snapshot();
    for (hostname, primary) in [("GS", true), ("RRLS", false)] {
        let (db_tx, mut db_rx) = mpsc::channel(32);
        let state = test_app_state(db_tx.clone()).await;
        let router = Arc::new(Router::new(
            sedsnet::router::RouterConfig::new([]).with_sender(hostname),
        ));
        state.topology_router.set(router.clone()).unwrap();
        // Match the preexisting native self-echo control's contact-only
        // prerequisite. This supplies neither board floor/readiness proof
        // nor SDK ACKs; it lets the real FSTATE parser reach observation.
        for board in Board::ALL {
            if *board != Board::GroundStation {
                state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
            }
        }
        assert!(state.all_required_boards_seen());
        *state.state.lock().unwrap() = FlightState::Aborted;
        let clock = state.launch_clock_snapshot();
        let db = state.telemetry_db_pool();
        crate::telemetry_db::ensure_telemetry_schema(&db)
            .await
            .unwrap();
        for (index, sender) in [
            hostname.to_string(),
            format!("@addr:{}", router.current_address()),
        ]
        .into_iter()
        .enumerate()
        {
            let source_utc = 1_767_225_699_123 + index as u64;
            let canonical_sender = state.canonical_network_sender_id(&sender);
            let packet = Packet::new(
                crate::telemetry_schema::data_type("FLIGHT_STATE"),
                &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                &sender,
                source_utc,
                Arc::from([FlightState::Idle as u8]),
            )
            .unwrap();
            let expected_payload = payload_json_from_pkt(&packet);
            let before = get_current_timestamp_ms() as i64;
            let rows = handle_packet_inner(
                &state,
                &db_tx,
                &test_db_overflow(),
                packet,
                primary,
                None,
                crate::gse::automatic_generation(&state),
            )
            .await;
            let after = get_current_timestamp_ms() as i64;
            assert_eq!(rows.len(), 1);
            let mut writes = Vec::new();
            while let Ok(item) = db_rx.try_recv() {
                match item {
                    DbQueueItem::Write(write) => writes.push(write),
                    other => panic!("unexpected recording control: {other:?}"),
                }
            }
            assert_eq!(
                writes.len(),
                usize::from(explicit_model),
                "raw rows only under the real explicit-model condition, never a phase event"
            );
            if explicit_model {
                assert!(
                    matches!(&writes[0], DbWrite::Telemetry { data_type, .. } if data_type == "FLIGHT_STATE")
                );
            }
            insert_db_batch_once(&db, &writes).await.unwrap();
            if explicit_model {
                let recorded: (i64, i64, String, String) = sqlx::query_as(
                    "SELECT timestamp_ms,source_timestamp_ms,values_json,payload_json FROM telemetry WHERE data_type='FLIGHT_STATE' AND sender_id=? AND source_timestamp_ms=?")
                    .bind(&canonical_sender).bind(source_utc as i64).fetch_one(&db).await.unwrap();
                assert!((before..=after).contains(&recorded.0));
                assert_eq!(recorded.1, source_utc as i64);
                assert_eq!(
                    serde_json::from_str::<Vec<f32>>(&recorded.2).unwrap(),
                    vec![FlightState::Idle as u8 as f32]
                );
                assert_eq!(recorded.3, expected_payload);
                let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM telemetry WHERE data_type='FLIGHT_STATE' AND sender_id=? AND source_timestamp_ms=?")
                    .bind(&canonical_sender).bind(source_utc as i64).fetch_one(&db).await.unwrap();
                assert_eq!(count, 1);
            } else {
                let count: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM telemetry WHERE data_type='FLIGHT_STATE'",
                )
                .fetch_one(&db)
                .await
                .unwrap();
                assert_eq!(
                    count, 0,
                    "ordinary TF has no file-model clock and must not invent raw model rows"
                );
            }
            assert_eq!(state.local_flight_state_snapshot(), FlightState::Aborted);
            assert_eq!(state.launch_clock_snapshot(), clock);
            assert_eq!(
                crate::network_variables::automatic_idle_test_snapshot(),
                original_store
            );
        }
    }
}
#[tokio::test]
async fn rrls_still_projects_real_primary_gs_phase() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "rrls_still_projects_real_primary_gs_phase",
    ) {
        return;
    }
    let (db_tx, _db_rx) = mpsc::channel(32);
    let state = test_app_state(db_tx.clone()).await;
    let overflow = test_db_overflow();
    let router = Arc::new(Router::new(
        sedsnet::router::RouterConfig::new([]).with_sender("RRLS"),
    ));
    state.topology_router.set(router).unwrap();
    for board in Board::ALL {
        if *board != Board::GroundStation {
            state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
        }
    }
    *state.state.lock().unwrap() = FlightState::Aborted;
    let packet = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_STATE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GS",
        1234,
        Arc::from([1u8]),
    )
    .unwrap();
    handle_packet_inner(
        &state,
        &db_tx,
        &overflow,
        packet,
        false,
        None,
        crate::gse::automatic_generation(&state),
    )
    .await;
    assert_eq!(state.local_flight_state_snapshot(), FlightState::Idle);
}
#[tokio::test]
async fn unknown_flight_state_code_emits_backend_message() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx.clone()).await;
    let db_overflow = test_db_overflow();
    for board in Board::ALL {
        if *board != Board::GroundStation {
            state.mark_board_seen(board.sender_id(), get_current_timestamp_ms());
        }
    }
    let pkt = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_STATE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::FlightComputer.sender_id(),
        789_012,
        Arc::from([255_u8]),
    )
    .expect("failed to build invalid flight-state packet");

    let rows = handle_packet(&state, &db_tx, &db_overflow, pkt).await;

    assert!(rows.is_empty());
    let messages = state.messages_snapshot();
    assert_eq!(messages.len(), 1);
    assert!(
        messages[0]
            .message
            .contains("FLIGHT_STATE parse errors: 1 packet(s)"),
        "unexpected backend message: {}",
        messages[0].message
    );
}
