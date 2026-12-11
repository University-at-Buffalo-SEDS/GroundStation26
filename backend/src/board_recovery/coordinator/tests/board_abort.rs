// Board Abort ownership, shared gates and reset-all routes.

#[tokio::test]
async fn board_abort_actual_sdk_refusal_at_each_prepared_batch_position_keeps_ownership_truthful() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "board_abort_actual_sdk_refusal_at_each_prepared_batch_position_keeps_ownership_truthful",
    ) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let make_router = |budget| {
        let memory =
            sedsnet::config::RuntimeMemoryConfig::new(budget, 1, budget.min(128), 1.25).unwrap();
        let router = Router::new(
            RouterConfig::new([])
                .with_sender("GS")
                .with_memory_config(memory)
                .unwrap(),
        );
        crate::telemetry_task::refresh_host_network_time(
            &router,
            crate::telemetry_task::get_current_timestamp_ms(),
        );
        router
    };
    let physical = |router: &Router| {
        [
            ("FLIGHT_COMMAND", "FLIGHT_CONTROLLER", 1u8),
            ("VALVE_COMMAND", "VALVE_BOARD", 6u8),
        ]
        .into_iter()
        .map(|(ty, endpoint, command)| {
            Packet::new(
                crate::telemetry_schema::data_type(ty),
                &[
                    crate::telemetry_schema::endpoint("GROUND_STATION"),
                    crate::telemetry_schema::endpoint(endpoint),
                ],
                "GS",
                router.network_time_ms().unwrap(),
                Arc::from([command]),
            )
            .unwrap()
        })
        .collect::<Vec<_>>()
    };
    for admitted in 0..3 {
        // Discover the real SDK's exact budget boundary for the next member.
        // No production queue, budget, rate, or priority is changed.
        let probe = |budget| {
            let router = make_router(budget);
            let prepared = crate::network_variables::prepare_launch_state(&router).unwrap();
            let mut packets = vec![prepared.packet];
            packets.extend(physical(&router));
            let mut count = 0;
            for packet in packets {
                if router.tx_queue(packet).is_err() {
                    break;
                }
                count += 1;
            }
            count
        };
        let mut lower = 16usize;
        let mut upper = 32768usize;
        assert!(probe(upper) > admitted);
        while upper - lower > 1 {
            let middle = lower + (upper - lower) / 2;
            if probe(middle) > admitted {
                upper = middle;
            } else {
                lower = middle;
            }
        }
        assert_eq!(
            probe(lower),
            admitted,
            "actual prefix must exist at every batch position"
        );
        let router = make_router(lower);
        let prepared = crate::network_variables::prepare_launch_state(&router).unwrap();
        let before = router.queue_counters()[2];
        let mut packets = vec![prepared.packet];
        packets.extend(physical(&router));
        let actual = packets
            .into_iter()
            .take_while(|p| router.try_tx_queue(p.clone()).is_ok())
            .count();
        assert_eq!(actual, admitted);
        assert_eq!(
            router.queue_counters()[2] - before,
            admitted as u32,
            "exact real SDK admitted prefix on original bare-router control"
        );
    }
    // Genuine same-Router admission under existing readonly queue pressure.
    // Plain and GPS+QUERY cases have actual observed2/3 and0/3 respectively.
    // Middle positions remain an explicit assertion across bounded readonly
    // profiles below, never
    // inferred from net occupancy: priority16 metadata can be evicted by
    // priority200 commands after its original admission.
    // Budgets just above the measured warm-up floor, which grows with the
    // registered GS schema; never hard-coded, so adding a type keeps the
    // same headroom search instead of starving the warm-up itself.
    let floor = crate::ignition_pair::constrained_fixture::warm_floor().await;
    for admitted in 0..3usize {
        let mut seen = false;
        'search: for budget in crate::ignition_pair::constrained_fixture::budgets_above_floor(floor)
        {
            for pressure in 0..7 {
                let mut scene = crate::ignition_pair::constrained_fixture::Scene::new(budget).await;
                scene.warm().await.unwrap();
                // Fresh queried SAME Router scope; this does not claim the old
                // completed-recovery premise from a different Fixture Router.
                // APP HEARTBEAT and QUERY-alone are bounded readonly alternatives
                // for the middle prefix; no policy or memory parameter changes.
                let pressure_ready = match pressure {
                    0 => true,
                    1 => {
                        scene.preload_readonly_gps_pressure();
                        true
                    }
                    2..=4 => {
                        scene.preload_readonly_gps_pressure();
                        scene.preload_readonly_query(
                            [Board::RFBoard, Board::PowerBoard, Board::FlightComputer]
                                [pressure - 2],
                        )
                    }
                    5 => scene.preload_readonly_heartbeat(),
                    6 => scene.preload_readonly_query(Board::RFBoard),
                    _ => unreachable!(),
                };
                if !pressure_ready {
                    scene.state.request_shutdown();
                    scene.state.telemetry_db_pool().close().await;
                    scene.state.auth_db.close().await;
                    continue;
                }
                assert!(
                    scene.scope_current(),
                    "pair and required board scope must remain current at offer"
                );
                let state = &scene.state;
                let router = &scene.host;
                let ticket = crate::gse::inhibit_automatic_actions_for_launch(state).unwrap();
                let prepared = crate::network_variables::prepare_launch_state(router).unwrap();
                let original_clock = state.launch_clock_snapshot();
                let original_state = state.local_flight_state_snapshot();
                let original_desired = crate::network_variables::flight_state();
                let result = crate::gse::queue_prepared_launch_packets(
                    state,
                    router,
                    ticket,
                    physical(router),
                    Some(prepared),
                );
                // Never process, flush, clear or cancel after any pressure offer.
                // 0/3: refused with nothing sent. A partial prefix: the station
                // aborts so every board agrees (launch-partial-delivery-abort)
                // and never publishes Launch locally.
                let refused = if admitted == 0 {
                    format!("accepted 0/3 packets:")
                } else {
                    format!(
                        "Launch only partly delivered ({admitted}/3): aborted so every board agrees"
                    )
                };
                if let Err(error) = result
                    && error.contains(&refused)
                    && error.contains("queue saturated")
                {
                    assert_eq!(
                        router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(
                            "FLIGHT_COMMAND"
                        )),
                        admitted >= 2
                    );
                    assert!(!router.has_pending_reliable_tx_type(
                        crate::telemetry_schema::data_type("VALVE_COMMAND")
                    ));
                    assert_eq!(state.local_flight_state_snapshot(), original_state);
                    assert_eq!(state.launch_clock_snapshot(), original_clock);
                    assert_eq!(crate::network_variables::flight_state(), original_desired);
                    assert!(
                        state
                            .launch_history
                            .lock()
                            .unwrap()
                            .automatic_actions_inhibited()
                    );
                    assert_eq!(
                        state.manual_abort_intent.epoch(),
                        u64::from(admitted > 0),
                        "only a partial delivery requests the Abort"
                    );
                    seen = true;
                }
                scene.state.request_shutdown();
                scene.state.telemetry_db_pool().close().await;
                scene.state.auth_db.close().await;
                if seen {
                    break 'search;
                }
            }
        }
        assert!(
            seen,
            "genuine qualified same-Router actual SDK prefix {admitted}/3 must be exercised; a precondition refusal is not ownership evidence"
        );
    }
}
#[tokio::test]
async fn board_abort_healthy_session_refreshes_only_queries_without_settings_or_launch_demand() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "board_abort_healthy_session_refreshes_only_queries_without_settings_or_launch_demand",
    ) {
        return;
    }
    let fixture = Fixture::from_saved_with_services_profile_and_c_boards(
        None, None, None, false, false, true, false,
    )
    .await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    let baseline = fixture
        .models
        .iter()
        .map(|(_, m)| m.lock().unwrap().requests.len())
        .collect::<Vec<_>>();
    assert_eq!(state.board_abort.take_queries(), 0);
    let worker = tokio::spawn(crate::board_abort::query_service(
        state.clone(),
        state.shutdown_tx.subscribe(),
    ));
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        for (board, _) in &fixture.models {
            state.network_health.lock().unwrap().observe(
                board.sender_id(),
                std::time::Instant::now(),
                100,
            );
        }
        // Presentation does not itself create requests, grant proof, or
        // publish a mode. The dedicated backend worker owns refresh.
        state.action_policy_snapshot();
        let now = Stamp::now();
        {
            let inner = state.board_recovery.inner.lock().unwrap();
            for row in inner.values.iter().flatten() {
                assert!(
                    row.fresh(now),
                    "healthy state expired despite proactive read-only refresh"
                );
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    worker.abort();
    let mut total = 0;
    // Test-fire has no AV bay: RF, FC and PB are not network peers there
    // and are never refreshed. Every board this mode tracks must be.
    let scope = super::scope::mode_scope(crate::station_mode::local_mode());
    for ((board, model), before) in fixture.models.iter().zip(baseline) {
        let model = model.lock().unwrap();
        let added = &model.requests[before..];
        if scope & (1 << index(*board).unwrap()) == 0 {
            assert!(
                added.is_empty(),
                "{board:?} is outside this mode and must not be queried"
            );
            continue;
        }
        assert!(
            !added.is_empty(),
            "healthy board {board:?} was never refreshed"
        );
        assert!(
            added
                .iter()
                .all(|packet| packet.payload()[..4] == [1, 0, 0, 0]),
            "background must emit QUERY only"
        );
        total += added.len();
    }
    assert!(
        total <= 60,
        "background requests exceeded the bounded fair refresh budget"
    );
    assert!(state.board_abort.snapshot(0).active_errors.is_empty());
    assert!(
        !state
            .topology_router
            .get()
            .unwrap()
            .has_pending_reliable_tx_type(crate::telemetry_schema::data_type("FLIGHT_COMMAND"))
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn board_abort_shared_gate_real_sdk_core_hold_and_reentrant_ingress_do_not_invert() {
    if isolated("board_abort_shared_gate_real_sdk_core_hold_and_reentrant_ingress_do_not_invert") {
        return;
    }
    use std::sync::{Condvar, OnceLock, atomic::AtomicBool};
    let state = crate::state::tests::test_app_state().await;
    let held = Arc::new(AtomicBool::new(false));
    let pause = Arc::new((Mutex::new(false), Condvar::new()));
    struct Release(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for Release {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap() = true;
            self.0.1.notify_all();
        }
    }
    let release = Release(pause.clone());
    let clock_pause = pause.clone();
    let clock_held = held.clone();
    let (core_entered, got_core) = std::sync::mpsc::channel();
    let slot = Arc::new(OnceLock::<Arc<Router>>::new());
    let callback_slot = slot.clone();
    let observed = state.clone();
    let router = Arc::new(Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("GROUND_STATION"),
            move |packet| {
                if packet.sender() == "AB" {
                    // This ACTUAL SDK callback can re-enter tx_queue on the same router.
                    // It would deadlock here if the public RX path retained Router.state.
                    let echo = Packet::new(
                        crate::telemetry_schema::data_type("FLIGHT_STATE"),
                        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                        "GS",
                        1,
                        Arc::from([crate::types::FlightState::Recovery as u8]),
                    )
                    .unwrap();
                    callback_slot.get().unwrap().tx_queue(echo)?;
                    crate::board_abort::observe_raw(&observed, packet);
                }
                Ok(())
            },
        )])
        .with_sender("GS"),
        Box::new(move || {
            if clock_held.load(Ordering::Acquire)
                && std::thread::current().name() == Some("actual-sdk-core-holder")
            {
                let _ = core_entered.send(());
                let mut ready = clock_pause.0.lock().unwrap();
                while !*ready {
                    ready = clock_pause.1.wait(ready).unwrap();
                }
            }
            0
        }),
    ));
    slot.set(router.clone()).ok().unwrap();
    state.topology_router.set(router.clone()).ok().unwrap();
    let seed = Packet::new(
        crate::telemetry_schema::data_type("AV_BAY_UNDERGLOW"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "GS",
        1,
        Arc::from([0u8]),
    )
    .unwrap();
    let launch = crate::telemetry_task::controller_packet(
        &router,
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[1],
    )
    .unwrap();
    let aborted = Packet::new(
        crate::telemetry_schema::data_type("FLIGHT_STATE"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        "AB",
        1,
        Arc::from([15u8]),
    )
    .unwrap();
    held.store(true, Ordering::Release);
    let core = router.clone();
    let holder = std::thread::Builder::new()
        .name("actual-sdk-core-holder".into())
        .spawn(move || core.seed_managed_variable(seed))
        .unwrap();
    got_core
        .recv_timeout(Duration::from_secs(2))
        .expect("seed Clock called while actual Router.state held");
    let launch_state = state.clone();
    let launch_router = router.clone();
    let (reached, got_gate) = std::sync::mpsc::channel();
    let final_admission = std::thread::spawn(move || {
        launch_state
            .board_abort
            .admit_launch(&launch_state, 0, 0, || {
                reached.send(()).unwrap();
                launch_router.tx_queue(launch)
            })
    });
    got_gate.recv_timeout(Duration::from_secs(2)).unwrap();
    let ingress_router = router.clone();
    let (rx_done, got_rx) = std::sync::mpsc::channel();
    let ingress = std::thread::spawn(move || {
        ingress_router.rx_queue(aborted).unwrap();
        ingress_router.process_rx_queue().unwrap();
        rx_done.send(()).unwrap();
    });
    drop(release);
    holder.join().unwrap().unwrap();
    final_admission.join().unwrap().unwrap().unwrap();
    got_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("actual ingress must complete without SDK-to-register inversion");
    ingress.join().unwrap();
    assert_ne!(state.board_abort.masks().0, 0);
    assert_eq!(state.manual_abort_intent.epoch(), 0);
    assert_eq!(state.deferred_abort.manual_epoch(), 0);
    // Launch won the final gate first; later observation gates only future launches.
    assert!(
        state
            .board_abort
            .admit_launch(&state, 0, state.board_abort.abort_revision(), || ())
            .is_err()
    );
}
#[tokio::test]
async fn board_abort_actual_status_must_refuse_sdk_launch_without_changing_manual_owner() {
    if crate::operator_queue::isolated_native_case(
        module_path!(),
        "board_abort_actual_status_must_refuse_sdk_launch_without_changing_manual_owner",
    ) {
        return;
    }
    let fixture = Fixture::from_saved_with_services_profile_and_c_boards(
        None, None, None, false, false, true, false,
    )
    .await;
    completed_manual_cohort(&fixture).await;
    let state = fixture.state();
    // The fixture's pump shares the SDK Core; a preempted pump must not
    // expire the 100 ms CoreBusy retry window of the Launch below.
    let _window = crate::gse::nonwaiting_admission_tests::FrozenWindow::new(&state);
    let router = state.topology_router.get().unwrap();
    let model = &fixture
        .models
        .iter()
        .find(|(b, _)| *b == Board::ActuatorBoard)
        .unwrap()
        .1;
    model.lock().unwrap().state = crate::types::FlightState::Aborted as u8;
    fixture.query(Board::ActuatorBoard).await;
    let manual = state.manual_abort_intent.epoch();
    let observed = state.deferred_abort.manual_epoch();
    let accepted = crate::gse::queue_controller_with_stop_fence(
        &state,
        router,
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &[crate::rocket_commands::FlightComputerCommands::Launch as u8],
    )
    .unwrap();
    assert!(
        !accepted,
        "fresh actual AB Abort must refuse real SDK Launch admission"
    );
    assert_eq!(state.manual_abort_intent.epoch(), manual);
    assert_eq!(state.deferred_abort.manual_epoch(), observed);
    model.lock().unwrap().state = crate::types::FlightState::Recovery as u8;
    fixture.query(Board::ActuatorBoard).await;
    assert!(
        crate::gse::queue_controller_with_stop_fence(
            &state,
            router,
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            &[crate::rocket_commands::FlightComputerCommands::Launch as u8]
        )
        .unwrap(),
        "fresh actual normalized Recovery14 exit proof releases only board guard"
    );
}
#[tokio::test]
async fn real_reset_all_routes_recover_aborted_with_seven_sdk_queries_and_durable_ack() {
    if isolated("real_reset_all_routes_recover_aborted_with_seven_sdk_queries_and_durable_ack") {
        return;
    }
    let _tf_probe = crate::runtime_mode::is_test_fire().then(tf_fresh_receipt_probe);
    let fixture = if crate::runtime_mode::is_test_fire() {
        Fixture::new_with_managed_peers().await
    } else {
        Fixture::new().await
    };
    *fixture.http.state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    let original = fixture.http.state.launch_history.lock().unwrap().snapshot();
    let mut publications = fixture.http.state.state_tx.subscribe();
    for board in BOARDS {
        fixture.query(board).await;
    }
    let ticket = fixture.prepare("reset_startup", None).await;
    assert_eq!(fixture.confirm(&ticket).await.status(), StatusCode::OK);
    let operation = fixture.terminal().await;
    assert_eq!(operation["success"], true, "{operation}");
    if !crate::runtime_mode::is_hitl_or_test_fire() {
        // The reset's own Idle proposal can lose one nonwaiting SDK offer;
        // the sequence tick re-proposes it after Startup cleanup.
        let state = fixture.state();
        normal_sequence_ticks_until(&state, || {
            state.local_flight_state_snapshot() == crate::types::FlightState::Idle
        })
        .await
        .expect("existing normal power-up policy must reach Idle after Startup cleanup");
    }
    let mut observed_startup = false;
    let mut observed_idle_after_startup = false;
    while let Ok(message) = publications.try_recv() {
        if message.state == crate::types::FlightState::Startup {
            observed_startup = true;
        }
        if message.state == crate::types::FlightState::Idle && observed_startup {
            observed_idle_after_startup = true;
        }
    }
    assert!(
        observed_startup,
        "actual Startup publication must precede policy refresh"
    );
    assert_eq!(operation["reset_applied_state"], 0);
    if crate::runtime_mode::is_hitl() {
        assert_eq!(
            fixture.http.state.local_flight_state_snapshot(),
            crate::types::FlightState::Idle,
            "HITL reset finishes at Idle"
        );
    } else if crate::runtime_mode::is_test_fire() {
        assert!(
            !observed_idle_after_startup,
            "TF reset cleanup must not invent a fresh MCU readiness receipt"
        );
        assert_eq!(
            fixture.http.state.local_flight_state_snapshot(),
            crate::types::FlightState::Startup
        );
        assert_tf_idle_from_fresh_mcu_receipts(&fixture).await;
    } else {
        assert!(
            observed_idle_after_startup,
            "existing normal power-up policy must run AFTER actual Startup cleanup"
        );
        assert_eq!(
            fixture.http.state.local_flight_state_snapshot(),
            crate::types::FlightState::Idle
        );
    }
    assert_eq!(
        fixture
            .http
            .state
            .operator_admission_barrier
            .load(Ordering::Acquire),
        0
    );
    for (_, model) in &fixture.models {
        let m = model.lock().unwrap();
        assert_eq!((m.state, m.epoch, m.applied), (0, 9, 1));
        assert!(m.requests.iter().filter(|p| p.payload()[1] == 0).count() >= 3);
    }
    let history = fixture.http.state.launch_history.lock().unwrap();
    let current = history.snapshot();
    {
        assert_ne!(
            original.session, current.session,
            "operator reset starts a new T-clock session"
        );
        assert_eq!(current.t0_utc_ms, None);
        assert_eq!(
            current.clock.kind,
            crate::telemetry_db::LaunchClockKind::Idle
        );
        assert!(!fixture.http.state.launch_indicator_latched());
    }
    // One revision for recovery, one for the operator reset's T-clock reset.
    assert_eq!(current.revision, original.revision + 2);
    let marker = history.recovery_pending().unwrap();
    assert!(marker.published);
    for (_, model) in &fixture.models {
        let model = model.lock().unwrap();
        for packet in model
            .requests
            .iter()
            .filter(|packet| packet.payload()[1] == 1)
        {
            assert_eq!(
                packet.timestamp(),
                marker.origin_utc_ms,
                "all seven targets/polls must retain exact CONFIRM boundary"
            );
        }
    }
    assert!(
        !history.automatic_actions_inhibited(),
        "verified Reset ALL must rearm only after actual durable publication acknowledgement"
    );
    drop(history);
    let reopened = crate::launch_history::Store::open(
        fixture.http.directory.join("clock.json"),
        false,
        None,
        10000,
        0,
    )
    .unwrap();
    assert_eq!(reopened.restored_recovery_barrier(), (0, 2));
}
