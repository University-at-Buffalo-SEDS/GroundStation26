// Fixtures, leak tests and trim failures.

pub(in crate::gse) async fn fixture() -> Arc<AppState> {
    let state = crate::state::tests::test_app_state().await;
    state.set_local_flight_state(FlightState::Idle);
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([]),
    ));
    let side = router.add_side_packed("simulated_fill", |_| Ok(()));
    let announce = sedsnet::discovery::build_discovery_announce(
        "GB",
        123,
        &[
            crate::telemetry_schema::endpoint("VALVE_BOARD"),
            crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
        ],
    )
    .unwrap();
    router
        .rx_packed_from_side(&sedsnet::wire_format::pack_packet(&announce), side)
        .unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    state.topology_router.set(router).unwrap();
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
    let (_, key) = topology(&state);
    let mut rt = state.gse.lock().unwrap();
    rt.clock = Instant::now() - std::time::Duration::from_secs(3);
    rt.operational.topology(0, true, key.clone());
    rt.operational.topology(3000, true, key);
    rt.operational.startup_configured = true;
    rt.operational.path = Some(std::env::temp_dir().join(format!(
        "gse-runtime-{}-{}.json",
        std::process::id(),
        rand::random::<u128>()
    )));
    rt.engine.config.maximum_zero_offset_psi = Some(5.0);
    rt.engine.config.dry_self_test_confirmed = true;
    // The modeled readings stay current for the whole test: the sequence
    // clock is held where they were observed. Real disk saves (fsync) on a
    // loaded host can otherwise outlast the 2 s freshness window between
    // setup and the check. Tests of real elapsed staleness release it.
    rt.test_now_ms = Some(rt.now());
    rt.observe_pressure(Some(0.0));
    rt.observe_mass(Some(0.0));
    for (key, open) in KEYS.into_iter().zip(gse_sequence::CLOSED) {
        rt.observe_valve(key, open);
    }
    drop(rt);
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    state
}
/// Return the fixture to the real monotonic sequence clock.
fn real_clock(rt: &mut Runtime) {
    rt.test_now_ms = None;
}
// Scenario-only factory: retain every modeled QD/operational prerequisite,
// but install the real status ingress before the final independent SDK proof.
async fn fixture_with_status_sender(
    commands: tokio::sync::mpsc::Sender<TelemetryCommand>,
) -> (Arc<AppState>, usize) {
    let mut state = crate::state::tests::test_app_state().await;
    // Must precede the status handler's Weak binding: Arc::get_mut then
    // remains legal and the command channel is identical to the old case.
    Arc::get_mut(&mut state).unwrap().cmd_tx = commands;
    state.set_local_flight_state(FlightState::Idle);
    let router = Arc::new(sedsnet::router::Router::new(
        sedsnet::router::RouterConfig::new([crate::ignition_pair::fixture::handler(
            &state,
            |_| Ok(()),
        )])
        .with_sender("GS"),
    ));
    let side = router.add_side_packed("simulated_fill", |_| Ok(()));
    let announce = sedsnet::discovery::build_discovery_announce(
        "GB",
        123,
        &[
            crate::telemetry_schema::endpoint("VALVE_BOARD"),
            crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
        ],
    )
    .unwrap();
    router
        .rx_packed_from_side(&sedsnet::wire_format::pack_packet(&announce), side)
        .unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    state.topology_router.set(router).unwrap();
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
    let (_, key) = topology(&state);
    let mut rt = state.gse.lock().unwrap();
    rt.clock = Instant::now() - std::time::Duration::from_secs(3);
    rt.operational.topology(0, true, key.clone());
    rt.operational.topology(3000, true, key);
    rt.operational.startup_configured = true;
    rt.operational.path = Some(std::env::temp_dir().join(format!(
        "gse-runtime-{}-{}.json",
        std::process::id(),
        rand::random::<u128>()
    )));
    rt.engine.config.maximum_zero_offset_psi = Some(5.0);
    rt.engine.config.dry_self_test_confirmed = true;
    rt.observe_pressure(Some(0.0));
    rt.observe_mass(Some(0.0));
    for (key, open) in KEYS.into_iter().zip(gse_sequence::CLOSED) {
        rt.observe_valve(key, open);
    }
    drop(rt);
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    (state, side)
}
#[tokio::test]
async fn cancelled_leak_test_invalidates_old_pass_without_aborting_vehicle() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    {
        let mut rt = state.gse.lock().unwrap();
        let generation = rt.operational.saved.qualification.generation();
        for milestone in [
            Milestone::SelfTest,
            Milestone::NitrogenTest,
            Milestone::FillTarget,
        ] {
            rt.operational
                .saved
                .qualification
                .complete(milestone, generation)
                .unwrap();
        }
        rt.operational.running = true;
        rt.engine.status.phase = Phase::Holding;
        let now = rt.now();
        let _ = rt.engine.cancel_failed_test(now, "small hold leak");
        let reporting_input = rt.input(true, true);
        complete_operational_milestones(&mut rt, Phase::Holding, reporting_input);
        assert!(rt.operational.saved.qualification.generation() > generation);
        assert!(rt.operational.saved.qualification.fault().is_none());
        assert!(
            rt.operational
                .saved
                .qualification
                .completed(Milestone::SelfTest)
        );
        assert!(!rt.operational.saved.qualification.nitrogen_satisfied());
        assert!(
            !rt.operational
                .saved
                .qualification
                .completed(Milestone::FillTarget)
        );
        assert!(
            rt.operational
                .saved
                .qualification
                .complete(Milestone::NitrogenTest, generation)
                .is_err(),
            "a delayed completion from the cancelled test cannot restore its pass"
        );
        rt.engine.status.phase = Phase::Cancelled;
        let reporting_input = rt.input(true, true);
        complete_operational_milestones(&mut rt, Phase::CancelSetup, reporting_input);
        assert_eq!(
            rt.engine.status.phase,
            Phase::Cancelled,
            "old pass must not restore Passed"
        );
    }
    assert!(!state.abort_indicator_latched());
    cleanup(&state);
}
fn cleanup(state: &AppState) {
    if let Some(path) = &state.gse.lock().unwrap().operational.path {
        let _ = std::fs::remove_file(path);
    }
}
#[tokio::test]
async fn trim_data_failure_pauses_closed_without_relief_or_latch() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    {
        let mut rt = state.gse.lock().unwrap();
        let (controller, _) =
            gse_sequence::fill_trim::Controller::start(rt.now(), 5., 200., &rt.engine.config)
                .unwrap();
        rt.fill_trim = Some(controller);
        rt.engine.status.phase = Phase::PauseSetup;
        rt.operational.running = true;
        rt.observe_mass(None);
    }
    tick(&state, true);
    {
        let rt = state.gse.lock().unwrap();
        assert_eq!(rt.engine.status.phase, Phase::PauseSetup);
        assert_eq!(
            rt.engine.failure(),
            Some("Fill mass is missing, invalid or stale")
        );
        assert_eq!(rt.operational.saved.qualification.fault(), None);
        assert!(rt.fill_trim.is_none());
    }
    assert_eq!(state.get_pending_umbilical_valve_state(9), Some(false));
    assert_eq!(state.get_pending_umbilical_valve_state(10), Some(false));
    for key in [1, 2] {
        assert_ne!(state.get_pending_umbilical_valve_state(key), Some(true));
    }
    // Fresh closed reports complete the hold: Paused, everything closed.
    for _ in 0..12 {
        {
            let mut rt = state.gse.lock().unwrap();
            let now = rt.now() + 10;
            rt.test_now_ms = Some(now);
            for key in KEYS {
                rt.observe_valve(key, false);
            }
            rt.observe_pressure(Some(0.0));
        }
        tick(&state, true);
    }
    assert_eq!(state.gse.lock().unwrap().engine.status.phase, Phase::Paused);
    cleanup(&state);
}
fn assert_paused_closed_without_relief(state: &AppState, reason: &str) {
    {
        let rt = state.gse.lock().unwrap();
        assert_eq!(
            rt.engine.status.phase,
            Phase::PauseSetup,
            "{}",
            rt.engine.status.message
        );
        assert_eq!(rt.engine.failure(), Some(reason));
        assert_eq!(rt.operational.saved.qualification.fault(), None);
        assert!(!operational_launch_allowed(state, &rt));
    }
    assert_eq!(state.get_pending_umbilical_valve_state(9), Some(false));
    assert_eq!(state.get_pending_umbilical_valve_state(10), Some(false));
    for key in [1, 2] {
        assert_ne!(state.get_pending_umbilical_valve_state(key), Some(true));
    }
}
#[tokio::test]
async fn stale_fill_mass_during_fill_pauses_closed_without_relief() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.status.phase = Phase::Filling;
        rt.engine.claimed = true;
        rt.operational.running = true;
        rt.observe_mass(None);
        // This is the engine's stale-weight pause: the fill mass limit's own
        // pause when its cell is not watched is another test's.
        rt.mass_lock.assume_watched_for_test();
    }
    tick(&state, true);
    assert_paused_closed_without_relief(
        &state,
        "Automatic fill stopped: fresh calibrated fill weight is required",
    );
    cleanup(&state);
}
#[tokio::test]
async fn unclassified_board_error_pauses_an_active_fill_instead_of_dumping() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.status.phase = Phase::Filling;
        rt.engine.claimed = true;
        rt.operational.running = true;
    }
    super::super::pause_fill_for_recoverable_fault(&state, "board reported an unclassified error");
    assert_paused_closed_without_relief(&state, "board reported an unclassified error");
    cleanup(&state);
}
#[tokio::test]
async fn trim_pressure_limit_uses_existing_emergency_relief_without_waiting_for_ack() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    {
        let mut rt = state.gse.lock().unwrap();
        let (controller, _) =
            gse_sequence::fill_trim::Controller::start(rt.now(), 5., 200., &rt.engine.config)
                .unwrap();
        rt.fill_trim = Some(controller);
        rt.engine.status.phase = Phase::PauseSetup;
        rt.operational.running = true;
        rt.observe_mass(Some(5.0));
        rt.observe_pressure(Some(200.0));
    }
    tick(&state, true);
    assert_eq!(state.gse.lock().unwrap().engine.status.phase, Phase::Fault);
    for (key, requested) in KEYS.into_iter().zip(gse_sequence::RELIEVED) {
        assert_eq!(
            state.get_pending_umbilical_valve_state(key),
            Some(requested)
        );
    }
    assert!(state.gse.lock().unwrap().fill_trim.is_none());
    cleanup(&state);
}
#[tokio::test]
async fn changed_plans_revoke_only_affected_qualification_without_outputs() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    let path = armed_fixture_for_test(&state, state.topology_router.get().unwrap());
    let mut rt = state.gse.lock().unwrap();
    // A representation-only editor round trip preserves the proven plan.
    let mut config = rt.engine.config.clone();
    config.nitrogen_steps = config.nitrogen_plan().unwrap();
    assert!(!nitrogen_configuration_changed(&rt.engine.config, &config));
    // A Launch mass window change keeps the completed fill.
    assert!(
        rt.operational
            .saved
            .qualification
            .completed(Milestone::FillTarget)
    );
    for change in [(|c| c.launch_mass_min_kg = 3.5) as fn(&mut Config), |c| {
        c.launch_mass_max_kg = 9.5
    }] {
        let mut window = config.clone();
        change(&mut window);
        assert!(!fill_configuration_changed(&config, &window));
        assert!(!nitrogen_configuration_changed(&config, &window));
        invalidate_changed_configuration(&mut rt, &window).unwrap();
        let saved = operational::Saved::load(&path).unwrap();
        assert!(saved.qualification.completed(Milestone::FillTarget));
    }
    config.fill_settle_ms += 1000;
    invalidate_changed_configuration(&mut rt, &config).unwrap();
    let saved = operational::Saved::load(&path).unwrap();
    assert!(saved.qualification.completed(Milestone::SelfTest));
    assert!(saved.qualification.nitrogen_satisfied());
    assert!(!saved.qualification.completed(Milestone::FillTarget));
    rt.engine.config = config.clone();
    config.nitrogen_steps[0].hold_ms += 1000;
    invalidate_changed_configuration(&mut rt, &config).unwrap();
    let saved = operational::Saved::load(&path).unwrap();
    assert!(saved.qualification.completed(Milestone::SelfTest));
    assert!(!saved.qualification.nitrogen_satisfied());
    assert!(!saved.qualification.completed(Milestone::FillTarget));
    assert!(
        state
            .pending_umbilical_valve_states
            .lock()
            .unwrap()
            .is_empty()
    );
    drop(rt);
    cleanup(&state);
}
#[tokio::test]
async fn manual_handoff_preserves_reports_and_nitrous_crossflow_guard() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    apply_cold_flow_test_prerequisites(&state);
    {
        let mut rt = state.gse.lock().unwrap();
        let input = rt.input(true, true);
        rt.engine.request(Action::StartFill, input).unwrap();
        rt.engine.status.phase = Phase::Filling;
        rt.observe_valve(10, true);
        rt.operational.running = true;
    }
    state.set_umbilical_valve_state(0, false);
    let mut policy = state.action_policy_snapshot();
    policy.controls.retain(|control| control.cmd != "Pilot");
    policy.controls.push(ActionControl {
attempt_message: None,
confirm: None,
        disabled_reason: None,
        requested: None,
        network_note: None,
        progress: None,
        cmd: "Pilot".into(),
        enabled: true,
        blink: BlinkMode::None,
        actuated: Some(false),
    });
    state.set_action_policy(policy);
    assert!(
        state.is_command_allowed(&TelemetryCommand::Pilot),
        "manual override must be reachable during fill: gate={:?} policy={:?}",
        command_allowed(&state, &TelemetryCommand::Pilot),
        state.action_policy_snapshot()
    );
    let before = state.gse.lock().unwrap().valves;
    assert!(!handle_command(&state, &TelemetryCommand::Pilot));
    {
        let rt = state.gse.lock().unwrap();
        assert_eq!(rt.engine.status.phase, Phase::Idle);
        assert!(!rt.engine.claimed);
        assert!(rt.manual_control);
        assert!(!rt.operational.running);
        assert_eq!(
            rt.valves.map(|v| v.map(|v| (v.open, v.at_ms))),
            before.map(|v| v.map(|v| (v.open, v.at_ms)))
        );
        assert!(rt.engine.nitrous_session());
        assert!(rt.engine.status.nitrogen_passed);
        assert!(rt.engine.status.self_test_locked);
    }
    assert!(
        state
            .pending_umbilical_valve_states
            .lock()
            .unwrap()
            .is_empty(),
        "handoff must not issue CLOSED/RELIEVED"
    );
    assert_eq!(
        command_allowed(&state, &TelemetryCommand::Nitrogen),
        Some(false)
    );
    tick(&state, true);
    assert_eq!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::Idle,
        "no startup or legacy takeover"
    );
    state.gse.lock().unwrap().observe_valve(9, true);
    report_safety(&state);
    assert_eq!(
        state.gse.lock().unwrap().engine.status.phase,
        Phase::Fault,
        "manual mode must retain crossflow protection"
    );
    cleanup(&state);
}
fn apply_cold_flow_test_prerequisites(state: &AppState) {
    let mut rt = state.gse.lock().unwrap();
    rt.engine.status.nitrogen_passed = true;
    rt.engine.status.self_test_locked = true;
    rt.engine.status.phase = Phase::Passed;
    rt.engine.status.baseline = Some(gse_sequence::Baseline {
        average_psi: 0.,
        min_psi: 0.,
        max_psi: 0.,
        noise_psi: 0.1,
        samples: 50,
    });
}
#[tokio::test]
async fn operator_procedure_completes_over_routed_commands_and_persists_each_check() {
    crate::mode_suite!(Normal, TestFire, Testing);
    use crate::gse::tests::{button_test_state, confirm_test_valves, pump_test_link};
    let (state, sent, peer) = button_test_state().await;
    // Not about the fill mass limit: its 50 kg cell counts as watched.
    state.gse.lock().unwrap().mass_lock.assume_watched_for_test();
    let path = crate::test_tmp::file("gse-procedure", "procedure.json");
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
    let (_, key) = topology(&state);
    {
        let mut rt = state.gse.lock().unwrap();
        // This routed plant advances explicit modeled 100ms steps below.
        // Persistence wall time must not advance that modeled sensor clock.
        rt.test_now_ms = Some(3000);
        rt.operational.path = Some(path.clone());
        rt.operational.topology(0, true, key.clone());
        rt.operational.topology(3000, true, key);
        rt.operational.startup_configured = true;
        rt.engine.config.dry_self_test_confirmed = true;
    }
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    state.set_action_policy(policy);
    let mut valves = gse_sequence::RELIEVED;
    confirm_test_valves(&state, valves);
    let mut elapsed = 3000;
    let mut consumed = 0;
    // The fake routed peer does not emit board heartbeats. Model them
    // explicitly for this connected-procedure scenario, including slow Pi
    // test runners; production freshness deadlines remain unchanged.
    let refresh_boards = || {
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
    };
    for (command, milestone, done) in [
        ("ValveSelfTest", Milestone::SelfTest, Phase::Idle),
        ("NitrogenTest", Milestone::NitrogenTest, Phase::Passed),
        ("StartFill", Milestone::FillTarget, Phase::Paused),
    ] {
        let cmd: TelemetryCommand = serde_json::from_value(serde_json::json!(command)).unwrap();
        refresh_boards();
        // The routed fixture has no physical panel. A policy refresh on
        // Raspberry Pi correctly fails closed for its absent enable input;
        // supply the operator's simulated enable before each request.
        let mut policy = state.action_policy_snapshot();
        policy.key_enabled = true;
        policy.software_buttons_enabled = true;
        state.set_action_policy(policy);
        assert_eq!(
            command_allowed(&state, &cmd),
            Some(true),
            "{command}: {}",
            {
                let rt = state.gse.lock().unwrap();
                format!(
                    "phase={:?} pressure={:?} baseline={:?} nitrogen_passed={} prelaunch={} operational={} engine={}",
                    rt.engine.status.phase,
                    rt.pressure,
                    rt.engine.status.baseline,
                    rt.engine.status.nitrogen_passed,
                    prelaunch(&state),
                    operational_action_allowed(&rt, action(&cmd).unwrap()),
                    rt.engine
                        .allows(action(&cmd).unwrap(), rt.input(prelaunch(&state), true))
                )
            }
        );
        assert!(handle_command(&state, &cmd));
        for _ in 0..1200 {
            pump_test_link(&state, &peer);
            refresh_boards();
            {
                let commands = sent.lock().unwrap();
                for (kind, bytes) in &commands[consumed..] {
                    assert_eq!(bytes.len(), 1);
                    assert_ne!(
                        bytes[0] & 0x80,
                        0,
                        "routed automatic valves retain their origin"
                    );
                    let command = bytes[0] & 0x7f;
                    let candidates = if kind == "VALVE_COMMAND" { 0..3 } else { 3..5 };
                    let index = candidates
                        .into_iter()
                        .find(|&i| command == OPEN[i] || command == CLOSE[i])
                        .expect("only GSE valves are actuated");
                    valves[index] = command == OPEN[index];
                }
                consumed = commands.len();
            }
            elapsed += 100;
            {
                let mut rt = state.gse.lock().unwrap();
                rt.test_now_ms = Some(elapsed);
            }
            confirm_test_valves(&state, valves);
            {
                let mut rt = state.gse.lock().unwrap();
                let phase = rt.engine.status.phase;
                let pressure = if matches!(phase, Phase::Raising | Phase::Settling | Phase::Holding)
                {
                    rt.engine.status.current_step_psi
                } else {
                    0.0
                };
                rt.observe_pressure(Some(pressure));
                let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
                let mass = if phase == Phase::Filling {
                    target + target.signum() * rt.engine.config.fill_overfill_kg
                } else if matches!(phase, Phase::PauseSetup | Phase::Paused) {
                    target
                } else {
                    0.0
                };
                rt.observe_mass(Some(mass));
                if phase == Phase::Raising && valves[3] {
                    assert_eq!(valves, [false, false, false, true, false]);
                }
                if phase == Phase::Holding {
                    assert_eq!(valves, gse_sequence::CLOSED);
                }
            }
            tick(&state, true);
            let rt = state.gse.lock().unwrap();
            assert_ne!(
                rt.engine.status.phase,
                Phase::Fault,
                "{command}: {}",
                rt.engine.status.message
            );
            if !rt.operational.running && rt.engine.status.phase == done {
                break;
            }
            // The operator's Dump choice at the passed nitrogen-test hold.
            let hold = rt.engine.status.phase == Phase::Paused
                && rt.engine.test_hold() == Some(&gse_sequence::TestHold::Passed);
            drop(rt);
            if hold {
                let _dispatch = dispatch_gate();
                super::super::dump_test_hold_under_dispatch(&state).unwrap();
            }
        }
        let saved = operational::Saved::load(&path).unwrap();
        assert!(
            saved.qualification.completed(milestone),
            "{command} must persist completion"
        );
    }
    assert_eq!(valves, gse_sequence::CLOSED);
    assert!(
        operational::Saved::load(&path)
            .unwrap()
            .qualification
            .launch_qualified()
    );
    assert!(
        consumed > 10,
        "the test must exercise routed valve commands"
    );
    cleanup(&state);
}
