// Launch qualification, lost boards and cold-flow overrides.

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
