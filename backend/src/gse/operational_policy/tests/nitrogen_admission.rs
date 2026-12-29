// Nitrogen admission, self-test and incompatible reports.

#[tokio::test]
async fn nitrogen_admission_rejects_real_elapsed_stale_pressure_until_new_sample() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    let original_pressure = {
        let mut rt = state.gse.lock().unwrap();
        real_clock(&mut rt);
        rt.observe_pressure(Some(0.0));
        assert!(
            rt.test_now_ms.is_none(),
            "negative must use real monotonic time"
        );
        rt.operational.running = true;
        rt.engine.status.phase = Phase::Idle;
        let input = rt.input(true, true);
        complete_operational_milestones(&mut rt, Phase::SelfFinish, input);
        assert!(
            rt.operational
                .saved
                .qualification
                .completed(Milestone::SelfTest)
        );
        rt.observe_pressure(Some(0.0));
        rt.pressure.unwrap()
    };
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::NitrogenTest),
        Some(true)
    );
    tokio::time::sleep(std::time::Duration::from_millis(2001)).await;
    {
        let rt = state.gse.lock().unwrap();
        assert!(rt.test_now_ms.is_none());
        assert_eq!(rt.pressure.unwrap().at_ms, original_pressure.at_ms);
        let input = rt.input(true, true);
        let age_ms = input.now_ms.checked_sub(original_pressure.at_ms).unwrap();
        assert!(age_ms >= 2001, "actual elapsed age={age_ms}");
        assert!(rt.engine.config.validate().is_ok());
        assert!(operational_action_allowed(&rt, Action::NitrogenTest));
        assert!(!rt.engine.allows(Action::NitrogenTest, input));
        assert_eq!(rt.engine.status.phase, Phase::Idle);
    }
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::NitrogenTest),
        Some(false)
    );
    state.gse.lock().unwrap().observe_pressure(Some(0.0));
    // The fill boards kept reporting through the real 2 s wait (a loaded
    // host can stretch it toward their 5 s presence window); only the
    // pressure sample is the stale input under test.
    for board in [
        Board::GatewayBoard,
        Board::ValveBoard,
        Board::ActuatorBoard,
        Board::DaqBoard,
    ] {
        state.mark_board_seen(
            board.sender_id(),
            crate::telemetry_task::get_current_timestamp_ms(),
        );
    }
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::NitrogenTest),
        Some(true)
    );
    cleanup(&state);
}
#[tokio::test]
async fn runtime_requires_self_test_before_nitrogen_and_saves_completion() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::NitrogenTest),
        Some(false)
    );
    {
        let mut rt = state.gse.lock().unwrap();
        rt.operational.running = true;
        rt.engine.status.phase = Phase::Idle;
        let reporting_input = rt.input(true, true);
        complete_operational_milestones(&mut rt, Phase::SelfFinish, reporting_input);
        let saved = operational::Saved::load(rt.operational.path.as_ref().unwrap()).unwrap();
        assert!(saved.qualification.completed(Milestone::SelfTest));
    }
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::NitrogenTest),
        Some(true)
    );
    handle_command(&state, &TelemetryCommand::NitrogenTest);
    assert_eq!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::BaselineSetup
    );
    cleanup(&state);
}
#[tokio::test]
async fn incompatible_nitrogen_report_pauses_closed_immediately_but_never_after_launch() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    {
        let mut rt = state.gse.lock().unwrap();
        rt.operational.running = true;
        rt.engine.status.phase = Phase::Filling;
        rt.observe_valve(9, true);
    }
    check_report_safety(&state);
    {
        // An unexpected report alone, below the pressure limit: close both
        // supplies and pause for the operator, without relief or a latch.
        let rt = state.gse.lock().unwrap();
        assert_eq!(rt.engine.status.phase, Phase::PauseSetup);
        assert_eq!(
            rt.engine.failure(),
            Some("Nitrogen opened during nitrous fill")
        );
        assert_eq!(rt.operational.saved.qualification.fault(), None);
        assert!(!operational_launch_allowed(&state, &rt));
    }
    assert_eq!(state.get_pending_umbilical_valve_state(9), Some(false));
    assert_eq!(state.get_pending_umbilical_valve_state(10), Some(false));
    assert_ne!(state.get_pending_umbilical_valve_state(1), Some(true));
    assert_ne!(state.get_pending_umbilical_valve_state(2), Some(true));
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    {
        let mut rt = state.gse.lock().unwrap();
        rt.operational.saved = Default::default();
        rt.engine.status.phase = Phase::Filling;
        rt.operational.running = true;
    }
    check_report_safety(&state);
    assert!(operational_tick(&state, false));
    assert_eq!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::Filling
    );
    assert_eq!(
        state
            .gse
            .lock()
            .unwrap()
            .operational
            .saved
            .qualification
            .fault(),
        None
    );
    cleanup(&state);
}
#[tokio::test]
async fn resting_valve_mismatch_is_corrected_without_reopening_supplies_or_after_launch() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.status.phase = Phase::Paused;
        rt.observe_valve(1, true); // Vent must stay closed on a filled hold.
    }
    check_report_safety(&state);
    assert_eq!(state.get_pending_umbilical_valve_state(1), Some(false));
    assert_eq!(state.get_pending_umbilical_valve_state(9), None);
    assert_eq!(state.get_pending_umbilical_valve_state(10), None);
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    state.set_pending_umbilical_valve_state(1, true);
    check_report_safety(&state);
    assert_eq!(state.get_pending_umbilical_valve_state(1), Some(true));
    cleanup(&state);
}
#[tokio::test]
async fn nitrous_opening_during_nitrogen_test_closes_both_supplies_and_pauses() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.status.phase = Phase::Raising;
        rt.operational.running = true;
        rt.observe_valve(9, true);
        rt.observe_valve(10, true);
    }
    check_report_safety(&state);
    {
        let rt = state.gse.lock().unwrap();
        assert_eq!(rt.operational.saved.qualification.fault(), None);
        assert_eq!(rt.engine.status.phase, Phase::PauseSetup);
        assert_eq!(
            rt.engine.failure(),
            Some("Nitrous opened outside nitrous fill")
        );
    }
    assert_eq!(state.get_pending_umbilical_valve_state(9), Some(false));
    assert_eq!(state.get_pending_umbilical_valve_state(10), Some(false));
    assert_ne!(state.get_pending_umbilical_valve_state(1), Some(true));
    assert_ne!(state.get_pending_umbilical_valve_state(2), Some(true));
    cleanup(&state);
}
#[tokio::test]
async fn unexpected_supply_at_the_pressure_limit_keeps_crossflow_relief() {
    crate::mode_suite!(Normal, TestFire, Testing);
    for phase in [Phase::Filling, Phase::Raising, Phase::Paused] {
        let state = fixture().await;
        {
            let mut rt = state.gse.lock().unwrap();
            rt.engine.status.phase = phase;
            rt.operational.running = true;
            // At or above the 500 + 100 psi session limit.
            rt.observe_pressure(Some(600.0));
            rt.observe_valve(9, true);
            if phase == Phase::Raising {
                rt.observe_valve(10, true);
            }
        }
        check_report_safety(&state);
        let rt = state.gse.lock().unwrap();
        assert_eq!(rt.engine.status.phase, Phase::Fault, "{phase:?}");
        assert_eq!(
            rt.operational.saved.qualification.fault(),
            Some(Fault::UnsafeSupplyFlow)
        );
        drop(rt);
        assert_eq!(state.get_pending_umbilical_valve_state(1), Some(true));
        assert_eq!(state.get_pending_umbilical_valve_state(2), Some(true));
        cleanup(&state);
    }
}
#[tokio::test]
async fn stale_cached_qd_status_and_wrong_sender_never_start_settling() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    let key = crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8;
    {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        rt.operational.qd.dispatched(now);
        rt.operational.qd_dispatch_stamp = Some(crate::network_stamp::Stamp::raw(1000));
    }
    for (sender, on, time) in [("AB", true, 999), ("VB", true, 1001), ("AB", false, 1001)] {
        super::super::qd_confirmation(
            &state,
            sender,
            key,
            on,
            crate::network_stamp::Stamp::raw(time),
        );
    }
    assert_eq!(
        state.gse.lock().unwrap().operational.qd.status(3000),
        QdStatus::AwaitingAck
    );
    super::super::qd_confirmation(
        &state,
        "AB",
        key,
        true,
        crate::network_stamp::Stamp::raw(1001),
    );
    assert!(matches!(
        state.gse.lock().unwrap().operational.qd.status(3000),
        QdStatus::Settling { remaining_ms: 5000 }
    ));
    cleanup(&state);
}
#[tokio::test]
async fn durable_armed_publication_is_mode_sensitive_and_once_only() {
    crate::mode_suite!(Normal, TestFire, Testing);
    if crate::operator_queue::isolated_case(
        module_path!(),
        "durable_armed_publication_is_mode_sensitive_and_once_only",
    ) {
        return;
    }
    let state = fixture().await;
    // The final phase now requires actual SDK admission, not just the old
    // RAM mutation before a failed unknown-clock submission. Match main's
    // initialized managed registry and this fixture's known native UTC.
    let _ = crate::network_variables::flight_state();
    let router = state.topology_router.get().unwrap();
    router
        .try_set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
            1_793_000_000_000,
        ))
        .unwrap();
    crate::network_variables::initialize_for_state(&state, router).unwrap();
    let mut updates = state.state_tx.subscribe();
    publish_qualified_flight_armed(&state);
    assert!(
        updates.try_recv().is_err(),
        "Incomplete qualification must not arm FC"
    );
    {
        let mut rt = state.gse.lock().unwrap();
        for milestone in [
            Milestone::SelfTest,
            Milestone::NitrogenTest,
            Milestone::FillTarget,
        ] {
            rt.operational
                .saved
                .qualification
                .complete(milestone, 0)
                .unwrap();
        }
        rt.engine.status.phase = Phase::Paused;
        rt.operational.persist_error = Some("simulated durable write failure".into());
    }
    publish_qualified_flight_armed(&state);
    assert!(
        updates.try_recv().is_err(),
        "A failed durable save must not arm FC"
    );
    state.gse.lock().unwrap().operational.persist_error = None;
    publish_qualified_flight_armed(&state);
    if crate::runtime_mode::is_test_fire() {
        assert!(updates.try_recv().is_err());
        assert_eq!(state.local_flight_state_snapshot(), FlightState::Idle);
    } else {
        assert_eq!(updates.try_recv().unwrap().state, FlightState::Armed);
        publish_qualified_flight_armed(&state);
        assert!(
            updates.try_recv().is_err(),
            "Repeated ticks must not republish Armed"
        );
    }
    cleanup(&state);
}
#[cfg(feature = "firmware_sim")]
#[test]
fn qd_dispatch_uses_the_explicit_model_source_epoch_without_changing_wall_mode() {
    crate::mode_suite!(Normal, TestFire, Testing);
    const NAME: &str = "gse::operational_policy::tests::qd_dispatch_uses_the_explicit_model_source_epoch_without_changing_wall_mode";
    if let Ok(mode) = std::env::var("GS_QD_CLOCK_CHILD") {
        if mode == "model" {
            assert_eq!(qd_dispatch_stamp(None).ms, 1_767_225_612_345);
            assert_eq!(
                qd_dispatch_stamp(None).ms,
                1_767_225_612_345,
                "Paused model must not advance the dispatch watermark"
            );
        } else {
            let before = crate::telemetry_task::get_current_timestamp_ms();
            let dispatched = qd_dispatch_stamp(None).ms as u64;
            let after = crate::telemetry_task::get_current_timestamp_ms();
            assert!((before..=after).contains(&dispatched));
        }
        return;
    }
    let dir = std::env::temp_dir().join(format!("gse-qd-clock-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("clock");
    std::fs::write(&path, "12345").unwrap();
    for mode in ["model", "wall"] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", NAME, "--test-threads=1"])
            .env("GS_QD_CLOCK_CHILD", mode)
            .env("GS_SIM_NETWORK_EPOCH_MS", "1767225600000");
        if mode == "model" {
            child.env("GS_SIM_CLOCK_FILE", &path);
        } else {
            child.env_remove("GS_SIM_CLOCK_FILE");
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}
#[tokio::test]
async fn flight_launch_waits_five_seconds_from_qd_ack_and_rechecks_live_gates() {
    crate::mode_suite!(Normal, Testing);
    const NAME: &str = "gse::operational_policy::tests::flight_launch_waits_five_seconds_from_qd_ack_and_rechecks_live_gates";
    if std::env::var_os("GS_QD_GATES_CHILD").is_none() {
        let clock = std::env::temp_dir().join(format!("gse-qd-gates-clock-{}", std::process::id()));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", NAME, "--test-threads=1"])
            .env("GS_QD_GATES_CHILD", "1")
            .env("GS_SIM_MODE", "0");
        if cfg!(feature = "firmware_sim") {
            std::fs::write(&clock, "0").unwrap();
            child
                .env("GS_SIM_CLOCK_FILE", &clock)
                .env("GS_SIM_NETWORK_EPOCH_MS", "1767225600000");
        } else {
            child.env_remove("GS_SIM_CLOCK_FILE");
        }
        let output = child.output().unwrap();
        if cfg!(feature = "firmware_sim") {
            std::fs::remove_file(clock).unwrap();
        }
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    for revoke in [
        "none",
        "gps",
        "fc-route",
        "five-second-valves",
        "ten-second-valves",
        "one-second-valves",
        "board-abort-clear",
        "host-stop-clear",
    ] {
        queued_flight_launch_scenario(revoke).await;
    }
}
async fn queued_flight_launch_scenario(revoke: &str) {
    let (commands, mut received) = tokio::sync::mpsc::channel(8);
    let (state, modeled_fill_side) = fixture_with_status_sender(commands).await;
    let mut notices = state.notifications_tx.subscribe();
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    {
        let mut rt = state.gse.lock().unwrap();
        for milestone in [
            Milestone::SelfTest,
            Milestone::NitrogenTest,
            Milestone::FillTarget,
        ] {
            rt.operational
                .saved
                .qualification
                .complete(milestone, 0)
                .unwrap();
        }
        rt.operational.saved.fill_target_kg = Some(target);
        rt.engine.status.phase = Phase::Paused;
        rt.observe_mass(Some(target));
        assert!(
            !operational_launch_allowed(&state, &rt),
            "flight requires FC routes and GPS, even with completed fill checks"
        );
    }
    let router = state.topology_router.get().unwrap();
    let radio = router.add_side_packed("simulated_radio", |_| Ok(()));
    let announce = sedsnet::discovery::build_discovery_announce(
        "FC",
        123,
        &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
    )
    .unwrap();
    router
        .rx_packed_from_side(&sedsnet::wire_format::pack_packet(&announce), radio)
        .unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    state.mark_board_seen("FC", crate::telemetry_task::get_current_timestamp_ms());
    crate::antenna::observe(&crate::types::TelemetryRow {
        timestamp_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
        data_type: "GPS_DATA".into(),
        sender_id: "RF".into(),
        values: vec![Some(43.0), Some(-78.0), Some(150.0)],
        over_range: 0,
        over_range_low: 0,
    });
    crate::igt::ready_for_test(&state);
    assert!(operational_launch_allowed(
        &state,
        &state.gse.lock().unwrap()
    ));
    crate::gse::qualified_launch_proofs_for_test(&state);
    // Isolate the inherited ACK+five-second settle policy with a modeled
    // already-accepted legacy dispatch. Actual public/GSE retraction now
    // owns durable MotionV2 provenance and the independent 25 s gate; its
    // real SDK path is exercised by actuator_plumbing::http_tests.
    {
        let mut rt = state.gse.lock().unwrap();
        let now = rt.now();
        rt.operational.qd.dispatched(now);
        rt.operational.qd_dispatch_stamp = Some(qd_dispatch_stamp(None));
        rt.operational.qd_launch_admission = None;
        assert_eq!(rt.operational.qd.status(now), QdStatus::AwaitingAck);
    }
    assert!(handle_operational_command(
        &state,
        &TelemetryCommand::Launch,
        None,
        crate::board_abort::capture_launch_revision_named(&state, "Launch"),
    ));
    assert!(
        received.try_recv().is_err(),
        "queued launch cannot run before a fresh QD ACK"
    );
    assert!(
        crate::launch_lock::active(&state),
        "valves and igniter by hand are locked while the Launch waits"
    );
    let mut seen = Vec::new();
    while let Ok(messages) = notices.try_recv() {
        seen.extend(messages);
    }
    assert!(
        seen.iter()
            .any(|notice| notice.message.contains("waiting for QD acknowledgement"))
    );
    let dispatched = state
        .gse
        .lock()
        .unwrap()
        .operational
        .qd_dispatch_stamp
        .unwrap();
    super::super::qd_confirmation(
        &state,
        "AB",
        crate::rocket_commands::ActuatorBoardCommands::RetractPlumbing as u8,
        true,
        crate::network_stamp::Stamp::new(dispatched.epoch, dispatched.ms + 1),
    );
    let acknowledged_at = state.gse.lock().unwrap().now();
    assert!(handle_operational_command(
        &state,
        &TelemetryCommand::Launch,
        None,
        crate::board_abort::capture_launch_revision_named(&state, "Launch"),
    ));
    let mut seen = Vec::new();
    while let Ok(messages) = notices.try_recv() {
        seen.extend(messages);
    }
    assert!(
        seen.iter()
            .any(|notice| notice.message.contains("QD settling")
                && notice.message.contains("seconds remaining"))
    );
    let original = state
        .gse
        .lock()
        .unwrap()
        .operational
        .qd_launch_admission
        .unwrap();
    let exact_model = crate::simulation_clock_ms().is_some();
    let before = if exact_model { 4999 } else { 4900 };
    let ready = if exact_model { 5000 } else { 5100 };
    for (advance, should_launch) in [
        (before, false),
        (ready, matches!(revoke, "none" | "one-second-valves")),
    ] {
        if exact_model {
            let clock = std::path::PathBuf::from(std::env::var_os("GS_SIM_CLOCK_FILE").unwrap());
            let next = clock.with_extension("next");
            std::fs::write(&next, (acknowledged_at + advance).to_string()).unwrap();
            std::fs::rename(next, clock).unwrap();
            for board in [
                Board::GatewayBoard,
                Board::ValveBoard,
                Board::ActuatorBoard,
                Board::DaqBoard,
                Board::FlightComputer,
            ] {
                state.mark_board_seen(
                    board.sender_id(),
                    crate::telemetry_task::get_current_timestamp_ms(),
                );
            }
        }
        if advance == ready {
            match revoke {
                "gps" => crate::antenna::clear_rocket_fix_for_test(),
                "fc-route" => {
                    router.remove_side(radio).unwrap();
                }
                "board-abort-clear" => {
                    let board = Board::ActuatorBoard;
                    state
                        .board_abort
                        .observe_abort(board, Instant::now(), 10_000);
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
                        10_001,
                    );
                    assert_eq!(state.board_abort.masks().0, 0);
                }
                "host-stop-clear" => {
                    state.manual_abort_intent.request_untimed();
                    state.manual_abort_intent.try_claim().unwrap().accepted();
                    crate::board_abort::synchronize_stop_revision(&state);
                    assert_eq!(state.board_abort.masks().0, 0);
                }
                _ => (),
            }
        }
        let mut rt = state.gse.lock().unwrap();
        rt.clock = Instant::now() - std::time::Duration::from_millis(acknowledged_at + advance);
        rt.observe_pressure(Some(0.0));
        rt.observe_mass(Some(target));
        for key in KEYS {
            rt.observe_valve(key, false);
        }
        if matches!(
            revoke,
            "five-second-valves" | "ten-second-valves" | "one-second-valves"
        ) {
            let period = match revoke {
                "five-second-valves" => 5000,
                "ten-second-valves" => 10000,
                _ => 1000,
            };
            // Periodic closed reports begin at t=1000. At QD Ready t=5000,
            // old5s/10s cadences have only t=1000 evidence;1Hz has t=5000.
            let now = rt.now();
            let stamp = 1000 + now.saturating_sub(1000) / period * period;
            for valve in rt.valves.iter_mut().flatten() {
                valve.at_ms = stamp;
            }
        }
        drop(rt);
        operational_tick(&state, true);
        crate::gse::tick::renew_launch_wait(&state);
        if should_launch {
            let queued = received.try_recv();
            assert!(matches!(&queued,
                Ok(TelemetryCommand::QueuedOperator { generation, command , .. })
                    if *generation == crate::gse::automatic_generation(&state)
                        && matches!(**command, TelemetryCommand::Launch)));
            // Handed to the worker: locked until it takes it, however long.
            crate::launch_lock::age_for_test(&state, 10_000);
            assert!(crate::launch_lock::active(&state), "{revoke}: handed over");
            // The worker takes it (and here sends nothing): the lock ends.
            drop(crate::launch_lock::dequeued(&state, &queued.unwrap()));
            assert!(!crate::launch_lock::active(&state), "{revoke}: taken");
        } else {
            assert!(received.try_recv().is_err());
            assert_eq!(
                crate::launch_lock::active(&state),
                advance == before,
                "{revoke} at {advance}: locked only while the Launch waits"
            );
        }
    }
    if !matches!(revoke, "none" | "one-second-valves") {
        assert!(
            !state.gse.lock().unwrap().operational.qd.queued(),
            "Lost live prerequisites must cancel the queued launch"
        );
        assert_ne!(
            state
                .gse
                .lock()
                .unwrap()
                .operational
                .saved
                .qualification
                .stage(),
            gse_sequence::qualification::MissionStage::Fire
        );
    }
    operational_tick(&state, true);
    assert!(
        received.try_recv().is_err(),
        "the queued launch is dispatched once"
    );
    if matches!(revoke, "board-abort-clear" | "host-stop-clear") {
        assert!(!original.remains_current(&state));
        // Independent final-admission proof: every real SDK launch queue
        // call rejects the original revision even though Abort is cleared.
        assert!(
            !crate::gse::queue_controller_with_launch_revision(
                &state,
                router,
                crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
                &[1],
                Some(original.board_abort_revision)
            )
            .unwrap()
        );
        // Only the independent fresh SDK-positive premise changes. All
        // earlier QD/GPS/route/revision/Abort/Stop negatives above remain
        // modeled with their original clocks and assertions.
        router.remove_side(modeled_fill_side).unwrap();
        for board in crate::board_abort::BOARDS {
            if matches!(board, Board::ActuatorBoard | Board::ValveBoard) {
                continue;
            }
            let at = Instant::now();
            state.board_abort.observe_status(
                board,
                42,
                8,
                2,
                Some(1),
                false,
                true,
                at,
                state.board_abort.query_revision(board),
                at,
                10_002,
            );
        }
        // Other five board prerequisites remain explicitly MODELED. The
        // ignition pair alone is now genuine queried SDK evidence on the
        // exact enqueue Router, with no competing fake GB controller route.
        let _actual_pair =
            crate::ignition_pair::fixture::Peers::warm_pair_only(&state, router.clone()).await;
        assert!(state.board_abort.ignition_pair_current());
        let fresh = crate::board_abort::capture_launch_revision_named(&state, "Launch");
        assert!(
            crate::gse::queue_controller_with_launch_revision(
                &state,
                router,
                crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
                &[1],
                fresh
            )
            .unwrap(),
            "a distinct explicit intent still reaches the actual SDK owner"
        );
    }
    cleanup(&state);
}
