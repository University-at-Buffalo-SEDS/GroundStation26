use super::*;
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
    let path = std::env::temp_dir().join(format!("gse-procedure-{}.json", rand::random::<u128>()));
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
        if should_launch {
            assert!(matches!(received.try_recv(),
                Ok(TelemetryCommand::QueuedOperator { generation, command , .. })
                    if generation == crate::gse::automatic_generation(&state)
                        && matches!(*command, TelemetryCommand::Launch)));
        } else {
            assert!(received.try_recv().is_err());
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
#[tokio::test]
async fn stabilized_below_target_does_not_qualify_launch() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    let mut rt = state.gse.lock().unwrap();
    rt.operational
        .saved
        .qualification
        .complete(Milestone::SelfTest, 0)
        .unwrap();
    rt.operational.saved.baseline = Some(gse_sequence::Baseline {
        average_psi: 0.0,
        min_psi: 0.0,
        max_psi: 0.0,
        noise_psi: 0.1,
        samples: 20,
    });
    rt.operational
        .saved
        .qualification
        .complete(Milestone::NitrogenTest, 0)
        .unwrap();
    rt.operational.running = true;
    rt.engine.status.phase = Phase::Paused;
    let reporting_input = rt.input(true, true);
    complete_operational_milestones(&mut rt, Phase::PauseSetup, reporting_input);
    assert!(!rt.operational.saved.qualification.launch_qualified());
    drop(rt);
    cleanup(&state);
}
#[tokio::test]
async fn lost_fill_board_latches_fault_and_cancels_pending_launch() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    state.gse.lock().unwrap().operational.running = true;
    state
        .board_status
        .lock()
        .unwrap()
        .get_mut(&Board::ValveBoard)
        .unwrap()
        .last_seen_instant = Some(Instant::now() - std::time::Duration::from_secs(6));
    assert!(operational_tick(&state, true));
    assert_eq!(
        state
            .gse
            .lock()
            .unwrap()
            .operational
            .saved
            .qualification
            .fault(),
        Some(Fault::TopologyLost)
    );
    cleanup(&state);
}
mod inherited_freshness_diagnostic {
    use super::*;
    use std::time::{Duration, Instant};
    async fn ready() -> Arc<AppState> {
        let state = fixture().await;
        let mut rt = state.gse.lock().unwrap();
        real_clock(&mut rt);
        assert!(
            rt.test_now_ms.is_none(),
            "must exercise real monotonic clock"
        );
        rt.operational
            .saved
            .qualification
            .complete(Milestone::SelfTest, 0)
            .unwrap();
        rt.operational.saved.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.,
            min_psi: 0.,
            max_psi: 0.,
            noise_psi: 0.1,
            samples: 50,
        });
        rt.observe_pressure(Some(0.));
        for key in KEYS {
            rt.observe_valve(key, false);
        }
        drop(rt);
        state
    }
    fn facts(rt: &Runtime, input: Inputs) -> serde_json::Value {
        let fresh = input.pressure.filter(|p| {
            p.value.is_finite() && p.at_ms <= input.now_ms && input.now_ms - p.at_ms <= 2000
        });
        let config_valid = rt.engine.config.validate().is_ok();
        let limit = rt
            .engine
            .config
            .pressure_limit(rt.engine.nitrous_target_psi, 50.)
            .is_ok_and(|limit| limit > rt.engine.nitrous_target_psi);
        let nitrogen = rt.engine.status.nitrogen_passed || rt.engine.status.nitrogen_overridden;
        let phase = matches!(rt.engine.status.phase, Phase::Passed | Phase::Paused);
        let zero = fresh.is_some_and(|p| {
            rt.engine
                .status
                .baseline
                .as_ref()
                .is_some_and(|b| b.is_zero(p.value))
        });
        let actual = rt.engine.allows(Action::StartFill, input);
        assert_eq!(
            actual,
            input.prelaunch
                && input.interlock
                && config_valid
                && fresh.is_some()
                && limit
                && nitrogen
                && phase
                && zero
        );
        serde_json::json!({"now_ms":input.now_ms,"pressure_at_ms":input.pressure.map(|p|p.at_ms),"pressure_age_ms":input.pressure.map(|p|input.now_ms.saturating_sub(p.at_ms)),"prelaunch":input.prelaunch,"interlock":input.interlock,"config_valid":config_valid,"fresh_pressure":fresh.is_some(),"pressure_limit":limit,"nitrogen_evidence":nitrogen,"phase":phase,"zero_baseline_with_fresh_pressure":zero,"allows":actual})
    }
    #[tokio::test]
    async fn real_persist_hold_expires_old_input_then_new_reports_restore_current_context() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = ready().await;
        let (path, original) = {
            let rt = state.gse.lock().unwrap();
            (rt.operational.path.clone().unwrap(), rt.pressure.unwrap())
        };
        let (entered, release) = operational::persist_diagnostic::arm(path);
        let helper = std::thread::spawn(move || {
            let at = entered.recv_timeout(Duration::from_secs(10)).unwrap();
            std::thread::sleep(Duration::from_millis(2200));
            let held = at.elapsed();
            release.send(()).unwrap();
            held
        });
        let wall = Instant::now();
        apply_cold_flow_override(&state, "alice", "Diagnostic real persistence hold").unwrap();
        let held = helper.join().unwrap();
        assert!(held >= Duration::from_millis(2200));
        let mut rt = state.gse.lock().unwrap();
        assert_eq!(rt.pressure.unwrap().at_ms, original.at_ms);
        let old_input = rt.input(true, true);
        let old = facts(&rt, old_input);
        assert_eq!(old["allows"], false);
        assert_eq!(old["fresh_pressure"], false);
        for field in [
            "prelaunch",
            "interlock",
            "config_valid",
            "pressure_limit",
            "nitrogen_evidence",
            "phase",
        ] {
            assert_eq!(old[field], true, "{field}");
        }
        println!(
            "PERSIST_FRESHNESS old={old} actual_barrier_ms={} total_wall_ms={}",
            held.as_millis(),
            wall.elapsed().as_millis()
        );
        // A new receipt through the actual observer, not a mutation of old Sample.at_ms.
        rt.observe_pressure(Some(0.));
        for key in KEYS {
            rt.observe_valve(key, false);
        }
        let new_sample = rt.pressure.unwrap();
        assert!(new_sample.at_ms > original.at_ms);
        assert_eq!(original.at_ms, old_input.pressure.unwrap().at_ms);
        let new_input = rt.input(true, true);
        let new = facts(&rt, new_input);
        assert_eq!(new["allows"], true);
        println!(
            "PERSIST_FRESHNESS genuine_new_reports={new} original_stamp_retained={}",
            original.at_ms
        );
        drop(rt);
        cleanup(&state);
    }
    #[tokio::test]
    async fn fresh_reports_do_not_repair_changed_prelaunch_or_interlock() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = ready().await;
        apply_cold_flow_override(&state, "alice", "Context negative control").unwrap();
        let mut rt = state.gse.lock().unwrap();
        rt.observe_pressure(Some(0.));
        for key in KEYS {
            rt.observe_valve(key, false);
        }
        let input = rt.input(true, true);
        assert_eq!(facts(&rt, input)["allows"], true);
        drop(rt);
        state.set_local_flight_state(FlightState::Ascent);
        {
            let mut rt = state.gse.lock().unwrap();
            rt.observe_pressure(Some(0.));
            let changed_state = rt.input(
                prelaunch(&state),
                interlock(&state, &state.action_policy_snapshot()),
            );
            let denied = facts(&rt, changed_state);
            assert_eq!(denied["allows"], false);
            assert_eq!(denied["fresh_pressure"], true);
            assert_eq!(denied["prelaunch"], false);
            println!("PERSIST_FRESHNESS actual_state_Ascent={denied}");
        }
        state.set_local_flight_state(FlightState::Idle);
        // Production policy decoration acquires GSE; never call it while
        // the test already holds that mutex.
        let mut policy = state.action_policy_snapshot();
        policy.key_enabled = false;
        state.set_action_policy(policy);
        {
            let mut rt = state.gse.lock().unwrap();
            rt.observe_pressure(Some(0.));
            let changed_interlock = rt.input(
                prelaunch(&state),
                interlock(&state, &state.action_policy_snapshot()),
            );
            let denied = facts(&rt, changed_interlock);
            assert_eq!(denied["allows"], false);
            assert_eq!(denied["fresh_pressure"], true);
            assert_eq!(denied["interlock"], false);
            println!("PERSIST_FRESHNESS actual_key_interlock_disabled={denied}");
        }
        cleanup(&state);
    }
    #[tokio::test]
    async fn fresh_reports_do_not_repair_unsafe_changed_ceiling() {
        crate::mode_suite!(Normal, TestFire, Testing);
        let state = ready().await;
        apply_cold_flow_override(&state, "alice", "Configuration negative control").unwrap();
        let mut rt = state.gse.lock().unwrap();
        rt.engine.config.pressure_ceiling_psi = Some(1.);
        rt.observe_pressure(Some(0.));
        for key in KEYS {
            rt.observe_valve(key, false);
        }
        let input = rt.input(true, true);
        let denied = facts(&rt, input);
        assert_eq!(denied["allows"], false);
        assert_eq!(denied["fresh_pressure"], true);
        println!("PERSIST_FRESHNESS changed_ceiling={denied}");
        drop(rt);
        cleanup(&state);
    }
}
#[tokio::test]
async fn cold_flow_override_requires_real_self_test_and_live_safe_inputs() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    assert!(apply_cold_flow_override(&state, "alice", "External cold flow reviewed").is_err());
    {
        let mut rt = state.gse.lock().unwrap();
        rt.operational
            .saved
            .qualification
            .complete(Milestone::SelfTest, 0)
            .unwrap();
        rt.operational.saved.baseline = Some(gse_sequence::Baseline {
            average_psi: 0.0,
            min_psi: 0.0,
            max_psi: 0.0,
            noise_psi: 0.1,
            samples: 50,
        });
        rt.observe_valve(9, true);
    }
    assert!(apply_cold_flow_override(&state, "alice", "External cold flow reviewed").is_err());
    {
        let mut rt = state.gse.lock().unwrap();
        rt.observe_valve(9, false);
        rt.observe_pressure(Some(2.0));
    }
    assert!(apply_cold_flow_override(&state, "alice", "External cold flow reviewed").is_err());
    state.gse.lock().unwrap().observe_pressure(Some(0.0));
    apply_cold_flow_override(&state, "alice", "External cold flow reviewed").unwrap();
    // The positive assertion models continuing telemetry after durable I/O.
    // Emit new observations; never renew the timestamp of the old sample.
    {
        let mut rt = state.gse.lock().unwrap();
        rt.observe_pressure(Some(0.0));
        for key in KEYS {
            rt.observe_valve(key, false);
        }
    }
    let rt = state.gse.lock().unwrap();
    assert!(!rt.engine.status.nitrogen_passed);
    assert!(rt.engine.status.nitrogen_overridden);
    assert!(rt.engine.allows(Action::StartFill, rt.input(true, true)));
    let saved = operational::Saved::load(rt.operational.path.as_ref().unwrap()).unwrap();
    assert_eq!(
        saved.qualification.nitrogen_override().unwrap().operator,
        "alice"
    );
    assert!(!saved.qualification.completed(Milestone::NitrogenTest));
    drop(rt);
    cleanup(&state);
}
#[tokio::test]
async fn durable_fire_intent_is_once_only_and_prevents_restart_abort_or_valve_setup() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    let path = armed_fixture_for_test(&state, state.topology_router.get().unwrap());
    commit_fire_intent(&state).unwrap();
    assert!(commit_fire_intent(&state).is_err());
    let saved = operational::Saved::load(&path).unwrap();
    assert_eq!(
        saved.qualification.stage(),
        gse_sequence::qualification::MissionStage::Fire
    );
    assert!(!saved.qualification.nitrogen_satisfied());
    assert!(saved.pending_checklists.is_empty());
    // Missing FC flight state immediately after restart must not reactivate GSE automation.
    state.set_local_flight_state(FlightState::Idle);
    assert!(!automatic_abort_allowed(&state));
    assert!(
        crate::telemetry_task::command_at_dispatch(
            &state,
            TelemetryCommand::AutomaticAbort {
                generation: crate::gse::automatic_generation(&state)
            }
        )
        .is_none(),
        "Delayed automatic abort must stay blocked after durable Fire even if local state restarted Idle"
    );
    assert!(
        matches!(
            crate::telemetry_task::command_at_dispatch(&state, TelemetryCommand::Abort),
            Some(TelemetryCommand::Abort)
        ),
        "Manual abort authority remains explicit"
    );
    assert!(operational_tick(&state, false));
    check_report_safety(&state);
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
    assert!(state.gse.lock().unwrap().engine.claimed);
    cleanup(&state);
    let _ = std::fs::remove_file(path);
}
#[tokio::test]
async fn paused_fill_and_armed_mission_keep_connectivity_protection_while_fc_state_is_idle() {
    crate::mode_suite!(Normal, TestFire, Testing);
    for armed in [false, true] {
        let state = fixture().await;
        {
            let mut rt = state.gse.lock().unwrap();
            for milestone in [Milestone::SelfTest, Milestone::NitrogenTest] {
                rt.operational
                    .saved
                    .qualification
                    .complete(milestone, 0)
                    .unwrap();
            }
            rt.operational.saved.baseline = Some(gse_sequence::Baseline {
                average_psi: 0.0,
                min_psi: 0.0,
                max_psi: 0.0,
                noise_psi: 0.1,
                samples: 50,
            });
            rt.operational.saved.qualification.begin_fill(0).unwrap();
            if armed {
                rt.operational
                    .saved
                    .qualification
                    .complete(Milestone::FillTarget, 0)
                    .unwrap();
                rt.operational.saved.fill_target_kg = Some(8.0);
            }
            rt.operational.running = false;
            rt.engine.status.phase = Phase::Paused;
        }
        state
            .board_status
            .lock()
            .unwrap()
            .get_mut(&Board::ValveBoard)
            .unwrap()
            .last_seen_instant = Some(Instant::now() - std::time::Duration::from_secs(6));
        assert!(operational_tick(&state, true));
        {
            // Lost routes are missing data: the filled hold re-closes and
            // waits for the operator; no relief and no qualification latch.
            let rt = state.gse.lock().unwrap();
            assert_eq!(rt.operational.saved.qualification.fault(), None);
            assert_eq!(rt.engine.status.phase, Phase::PauseSetup);
            assert_eq!(rt.engine.failure(), Some("Fill-system connectivity lost"));
            assert!(!operational_launch_allowed(&state, &rt));
        }
        assert_eq!(state.get_pending_umbilical_valve_state(9), Some(false));
        assert_eq!(state.get_pending_umbilical_valve_state(10), Some(false));
        assert_ne!(state.get_pending_umbilical_valve_state(1), Some(true));
        assert_ne!(state.get_pending_umbilical_valve_state(2), Some(true));
        // Repeated unhealthy ticks do not re-issue the pause.
        state.pending_umbilical_valve_states.lock().unwrap().clear();
        operational_tick(&state, true);
        assert!(
            state
                .pending_umbilical_valve_states
                .lock()
                .unwrap()
                .is_empty()
        );
        cleanup(&state);
    }
}
#[tokio::test]
async fn accepted_mass_cutoff_can_arm_without_requiring_an_unreachable_exact_float_target() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = fixture().await;
    let target = state.fill_targets_snapshot().nitrous.target_mass_kg;
    let mut rt = state.gse.lock().unwrap();
    for milestone in [Milestone::SelfTest, Milestone::NitrogenTest] {
        rt.operational
            .saved
            .qualification
            .complete(milestone, 0)
            .unwrap();
    }
    rt.operational.saved.baseline = Some(gse_sequence::Baseline {
        average_psi: 0.0,
        min_psi: 0.0,
        max_psi: 0.0,
        noise_psi: 0.1,
        samples: 50,
    });
    rt.operational.saved.qualification.begin_fill(0).unwrap();
    rt.operational.running = true;
    rt.operational.target_reached = Some(target);
    rt.engine.status.phase = Phase::Paused;
    rt.observe_mass(Some(target * 0.996));
    let reporting_input = rt.input(true, true);
    complete_operational_milestones(&mut rt, Phase::PauseSetup, reporting_input);
    assert_eq!(
        rt.operational.saved.qualification.stage(),
        gse_sequence::qualification::MissionStage::Armed
    );
    assert!(rt.operational.saved.qualification.launch_qualified());
    assert!(rt.fill_cutoff.target_met(target * 0.996, target));
    assert!(!rt.fill_cutoff.target_met(target * 0.98, target));
    assert!(!rt.fill_cutoff.target_met(f32::NAN, target));
    drop(rt);
    cleanup(&state);
}
