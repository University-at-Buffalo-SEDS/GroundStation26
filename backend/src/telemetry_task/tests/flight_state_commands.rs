//! Advance-flight-state commands, queued automatic Abort claims and operator valve retirement.

use super::*;

#[tokio::test]
async fn advance_flight_state_command_reaches_remote_router_end_to_end() {
    crate::mode_suite!(TestFire);
    let (db_tx, db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx.clone()).await;
    let (cmd_tx, cmd_rx) = mpsc::channel(8);
    let remote_states = Arc::new(Mutex::new(Vec::<u8>::new()));
    let remote_states_handler = remote_states.clone();
    let mut policy = state.action_policy_snapshot();
    for control in policy.controls.iter_mut() {
        if matches!(
            control.cmd.as_str(),
            "AdvanceFlightState" | "RewindFlightState"
        ) {
            control.enabled = true;
        }
    }
    state.set_action_policy(policy);

    let gs_router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let timeline = flight_state_timeline::Trace::start(&gs_router);
    let peer_timeline = timeline.clone();
    let remote_router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([
        sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            move |pkt: &Packet| {
                if let Some(state_code) = pkt.payload().first().copied() {
                    peer_timeline.packet(pkt, state_code);
                    remote_states_handler
                        .lock()
                        .expect("failed to lock remote states")
                        .push(state_code);
                }
                Ok(())
            },
        ),
    ])));
    // Production main establishes UTC before admitting state changes.
    refresh_host_network_time(&gs_router, get_current_timestamp_ms());
    assert!(crate::system_clock::required_control_network_utc_ms(&gs_router).is_ok());

    let gs_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));
    let remote_peer = Arc::new(Mutex::new(None::<(Arc<Router>, RouterSideId)>));

    let gs_side = {
        let gs_peer = gs_peer.clone();
        let wire_trace = timeline.clone();
        gs_router.add_side_packed_with_options(
            "umbilical_comms",
            move |bytes| {
                let (peer, ingress) = gs_peer
                    .lock()
                    .expect("failed to lock gs peer")
                    .clone()
                    .expect("gs peer not initialized");
                let token = wire_trace.wire_begin("GS_to_peer", bytes);
                let result = peer.rx_packed_from_side(bytes, ingress);
                wire_trace.wire_end(token, &result);
                result
            },
            sedsnet::router::RouterSideOptions {
                reliable_enabled: true,
                link_local_enabled: true,
                ..Default::default()
            },
        )
    };
    let remote_side = {
        let remote_peer = remote_peer.clone();
        let wire_trace = timeline.clone();
        remote_router.add_side_packed_with_options(
            "gs_link",
            move |bytes| {
                let (peer, ingress) = remote_peer
                    .lock()
                    .expect("failed to lock remote peer")
                    .clone()
                    .expect("remote peer not initialized");
                let token = wire_trace.wire_begin("peer_to_GS", bytes);
                let result = peer.rx_packed_from_side(bytes, ingress);
                wire_trace.wire_end(token, &result);
                result
            },
            sedsnet::router::RouterSideOptions {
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
        .expect("failed to queue remote discovery");
    remote_router
        .process_all_queues_with_timeout(0)
        .expect("failed to process remote discovery");

    state
        .topology_router
        .set(gs_router.clone())
        .expect("failed to set topology router");

    let shutdown_rx = state.shutdown_subscribe();
    let telemetry = tokio::spawn(telemetry_task(
        state.clone(),
        gs_router,
        Vec::new(),
        cmd_rx,
        db_rx,
        shutdown_rx,
    ));

    tokio::time::sleep(Duration::from_millis(25)).await;
    let start_state = state.local_flight_state_snapshot();
    let commands = (0..16)
        .map(|idx| {
            if idx % 8 >= 4 {
                TelemetryCommand::RewindFlightState
            } else {
                TelemetryCommand::AdvanceFlightState
            }
        })
        .collect::<Vec<_>>();
    let mut expected_states = Vec::with_capacity(commands.len());
    let mut current = start_state;
    for cmd in &commands {
        current = match cmd {
            TelemetryCommand::AdvanceFlightState => operator_mode_adjacent_flight_state(current, 1),
            TelemetryCommand::RewindFlightState => operator_mode_adjacent_flight_state(current, -1),
            _ => current,
        };
        expected_states.push(current as u8);
    }

    for (cmd, expected) in commands.into_iter().zip(expected_states.iter()) {
        timeline.event("enqueue_begin", *expected, None, None, None);
        // Match authenticated ingress: relative state commands retain the
        // original guard revision and dispatch generation in the queue.
        let queued = TelemetryCommand::QueuedOperator {
            launch_hold: None,
            recovery_origin: None,
            generation: crate::gse::automatic_generation(&state),
            launch_revision: crate::board_abort::capture_launch_revision_named(
                &state,
                crate::sequences::command_name(&cmd),
            ),
            plumbing_origin: None,
            command: Box::new(cmd),
        };
        cmd_tx
            .send(queued)
            .await
            .expect("failed to send flight state command");
        timeline.event("enqueue_end", *expected, None, None, None);
    }

    timeline.event("wait_1500ms_begin", 255, None, None, None);
    let remote_result = tokio::time::timeout(Duration::from_millis(1500), async {
        loop {
            // The GS has its real router worker above. Service the peer's
            // deferred ingress too, as a running remote board would.
            remote_router
                .process_all_queues_with_timeout(0)
                .expect("failed to service remote flight-state ingress");
            {
                let states = remote_states.lock().expect("failed to lock remote states");
                if states.len() >= expected_states.len() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    timeline.event(
        "wait_1500ms_return",
        255,
        None,
        None,
        Some(remote_result.is_ok()),
    );
    state.request_shutdown();
    telemetry.await.expect("telemetry task join failed");
    timeline.event(
        "post_shutdown_join",
        state.local_flight_state_snapshot() as u8,
        None,
        None,
        None,
    );
    // Captured by the test harness on success, available for ANY unchanged
    // ordering/local-state/deadline assertion failure below.
    let report = timeline.report();
    flight_state_timeline::write_artifact_if_requested(&report)
        .expect("failed to write requested owned flight-state trace artifact");
    eprintln!("TF_STATE_ORIGINAL_DEADLINE_TIMELINE={}", report);

    assert_eq!(
        state.local_flight_state_snapshot() as u8,
        *expected_states.last().expect("expected states missing")
    );
    assert!(
        remote_result.is_ok(),
        "timed out waiting for remote flight state: expected={expected_states:?}, actual={:?}",
        remote_states.lock().expect("failed to lock remote states")
    );
    let states = remote_states.lock().expect("failed to lock remote states");
    // The wire carries the network value (set (a)): fill sub-phases are Fill.
    let expected_wire = expected_states
        .iter()
        .map(|code| crate::types::u8_to_flight_state(*code).unwrap().network() as u8)
        .collect::<Vec<_>>();
    assert_eq!(states.as_slice(), expected_wire.as_slice());
}
#[tokio::test]
async fn advance_flight_state_command_reaches_flight_computer_command_path() {
    crate::mode_suite!(Hitl);
    let (db_tx, db_rx) = mpsc::channel(8);
    let (state, cmd_rx) = test_app_state_with_cmd_rx(db_tx).await;
    crate::gse::qualified_launch_proofs_for_test(&state);
    crate::gse::handle_command_with_origins(
        &state,
        &TelemetryCommand::ToggleGroundStationControl,
        None,
        None,
    );
    let mut state_rx = state.state_tx.subscribe();
    let mut policy = state.action_policy_snapshot();
    for control in policy.controls.iter_mut() {
        if control.cmd == "AdvanceFlightState" {
            control.enabled = true;
        }
    }
    state.set_action_policy(policy);

    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let (radio_tx, mut radio_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    router.add_side_packed("rocket_comms", move |bytes| {
        radio_tx
            .send(bytes.to_vec())
            .map_err(|_| sedsnet::TelemetryError::HandlerError("radio tx closed"))
    });

    let shutdown_rx = state.shutdown_subscribe();
    let telemetry = tokio::spawn(telemetry_task(
        state.clone(),
        router,
        Vec::new(),
        cmd_rx,
        db_rx,
        shutdown_rx,
    ));

    state
        .cmd_tx
        .send(TelemetryCommand::QueuedOperator {
            launch_hold: None,
            recovery_origin: None,
            generation: crate::gse::automatic_generation(&state),
            launch_revision: crate::board_abort::capture_launch_revision_named(
                &state,
                "AdvanceFlightState",
            ),
            plumbing_origin: None,
            command: Box::new(crate::operator_phase::seal(
                &state,
                TelemetryCommand::AdvanceFlightState,
            )),
        })
        .await
        .expect("failed to send advance flight state command");

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let Some(wire) = radio_rx.recv().await else {
                panic!("flight command tx channel closed");
            };
            let pkt = serialize::unpack_packet(&wire)
                .expect("failed to deserialize flight command packet");
            if pkt.data_type() == crate::telemetry_schema::data_type("FLIGHT_COMMAND") {
                assert_eq!(
                    pkt.payload(),
                    &[FlightComputerCommands::AdvanceFlightState as u8]
                );
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for advance flight state flight-command packet");

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if state.local_flight_state_snapshot() == FlightState::Idle {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for local flight state advance");

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let msg = state_rx
                .recv()
                .await
                .expect("flight state broadcast channel closed");
            if msg.state == FlightState::Idle {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for flight state broadcast");

    state.request_shutdown();
    telemetry.await.expect("telemetry task join failed");
}
#[tokio::test]
async fn queued_automatic_abort_claim_reaches_packet_callback_without_gse_lock() {
    // Testing mode normally consumes Abort inside its synthetic FlightSim.
    // Disable only that simulator in a fresh process, before its OnceLock
    // initializes, so this remains an actual Router dispatch proof in HITL
    // and cannot race another test's process-global simulator state.
    if crate::runtime_mode::is_testing() {
        const CHILD: &str = "GS_AUTOMATIC_ABORT_ACTUAL_DISPATCH_CHILD";
        const NAME: &str = "telemetry_task::tests::flight_state_commands::queued_automatic_abort_claim_reaches_packet_callback_without_gse_lock";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env("GS_SIM_MODE", "0")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        assert!(!flight_sim::sim_mode_enabled());
    }
    let (db_tx, db_rx) = mpsc::channel(16);
    let (state, cmd_rx) = test_app_state_with_cmd_rx(db_tx).await;
    let weak = Arc::downgrade(&state);
    let (delivered, mut received) = mpsc::unbounded_channel::<()>();
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([
        sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("ABORT"),
            move |packet| {
                if packet.data_type() == crate::telemetry_schema::data_type("ABORT") {
                    assert!(
                        crate::gse::lock_free_for_callback(&weak.upgrade().unwrap()),
                        "automatic router callback held GSE lock"
                    );
                    delivered.send(()).unwrap();
                }
                Ok(())
            },
        ),
    ])));
    let path = if crate::runtime_mode::is_hitl() {
        state.set_local_flight_state(FlightState::Armed);
        None
    } else {
        Some(crate::gse::armed_fixture_for_test(&state, &router))
    };
    let shutdown = state.shutdown_subscribe();
    let worker = tokio::spawn(telemetry_task(
        state.clone(),
        router,
        Vec::new(),
        cmd_rx,
        db_rx,
        shutdown,
    ));
    state
        .cmd_tx
        .send(TelemetryCommand::AutomaticAbort {
            generation: crate::gse::automatic_generation(&state),
        })
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), received.recv()).await;
    state.request_shutdown();
    worker.await.unwrap();
    assert_eq!(result.unwrap(), Some(()));
    assert!(state.is_command_allowed(&TelemetryCommand::Abort));
    state.gse.abort.settle();
    if let Some(path) = path {
        let record: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(record["automatic_abort_claimed"], true);
        assert_eq!(
            state.gse.lock().unwrap().engine.status.phase,
            gse_sequence::Phase::Fault
        );
        assert!(crate::gse::commit_fire_intent(&state).is_err());
        std::fs::remove_file(path).unwrap();
    }
}
#[tokio::test]
async fn queued_automatic_abort_rechecks_launch_boundary_without_blocking_manual_abort() {
    let (db_tx, _db_rx) = mpsc::channel(8);
    let state = test_app_state(db_tx).await;
    *state.state.lock().unwrap() = FlightState::Idle;
    assert!(matches!(
        command_at_dispatch(
            &state,
            TelemetryCommand::AutomaticAbort {
                generation: crate::gse::automatic_generation(&state)
            }
        ),
        Some(TelemetryCommand::Abort)
    ));
    *state.state.lock().unwrap() = FlightState::Launch;
    assert!(
        command_at_dispatch(
            &state,
            TelemetryCommand::AutomaticAbort {
                generation: crate::gse::automatic_generation(&state)
            }
        )
        .is_none(),
        "all modes must suppress automatic abort after Launch"
    );
    for command in [
        "AutomaticAbort",
        "AutomaticNitrogenClose",
        "AutomaticNitrousClose",
    ] {
        assert!(serde_json::from_value::<TelemetryCommand>(serde_json::json!(command)).is_err());
    }
    assert!(matches!(
        command_at_dispatch(&state, TelemetryCommand::Abort),
        Some(TelemetryCommand::Abort)
    ));
    assert!(serde_json::from_str::<TelemetryCommand>("\"AutomaticAbort\"").is_err());
}
#[tokio::test]
async fn actual_worker_retires_old_operator_valve_and_launch_before_accepting_current_intent() {
    let (db_tx, db_rx) = mpsc::channel(8);
    let (state, cmd_rx) = test_app_state_with_cmd_rx(db_tx).await;
    let old = crate::gse::automatic_generation(&state);
    state.automatic_generation.store(old + 1, Ordering::Release);
    *state.gse.lock().unwrap() = crate::gse::Runtime::default();
    let router = Arc::new(Router::new(sedsnet::router::RouterConfig::new([])));
    let worker = tokio::spawn(telemetry_task(
        state.clone(),
        router,
        Vec::new(),
        cmd_rx,
        db_rx,
        state.shutdown_subscribe(),
    ));
    for command in [TelemetryCommand::Launch, TelemetryCommand::Nitrogen] {
        state
            .cmd_tx
            .send(TelemetryCommand::QueuedOperator {
                launch_hold: None,
                recovery_origin: None,
                launch_revision: None,
                plumbing_origin: None,
                generation: old,
                command: Box::new(command),
            })
            .await
            .unwrap();
    }
    state
        .cmd_tx
        .send(TelemetryCommand::QueuedOperator {
            launch_hold: None,
            recovery_origin: None,
            launch_revision: None,
            plumbing_origin: None,
            generation: old + 1,
            command: Box::new(TelemetryCommand::Postinit),
        })
        .await
        .unwrap();
    let progress = tokio::time::timeout(Duration::from_secs(2), async {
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
    progress.expect("current intent must reach the actual command worker");
    let accepted = state.last_command_ms.lock().unwrap();
    assert!(!accepted.contains_key("Launch"));
    assert!(!accepted.contains_key("Nitrogen"));
    assert!(accepted.contains_key("Postinit"));
    assert_eq!(crate::gse::automatic_generation(&state), old + 1);
    assert_eq!(state.operator_dispatch_inflight.load(Ordering::Acquire), 0);
}
