//! Launch clock anchors and GSE action policy.

use super::*;

#[test]
fn ascent_uses_prior_t0_when_following_launch_countdown() {
    let current = LaunchClockMsg {
        kind: LaunchClockKind::TMinus,
        anchor_timestamp_ms: Some(10_000),
        duration_ms: Some(LAUNCH_COUNTDOWN_DURATION_MS),
    };

    let next = launch_clock_for_transition(&current, FlightState::Ascent, 20_800)
        .expect("ascent transition should produce a launch clock");

    assert_eq!(next.kind, LaunchClockKind::TPlus);
    assert_eq!(next.anchor_timestamp_ms, Some(20_000));
    assert_eq!(next.duration_ms, None);
}
#[test]
fn ascent_falls_back_to_transition_time_without_prior_countdown() {
    let current = LaunchClockMsg::idle();

    let next = launch_clock_for_transition(&current, FlightState::Ascent, 15_800)
        .expect("ascent transition should produce a launch clock");

    assert_eq!(next.kind, LaunchClockKind::TPlus);
    assert_eq!(next.anchor_timestamp_ms, Some(15_800));
    assert_eq!(next.duration_ms, None);
}
#[test]
fn ascent_keeps_existing_t_plus_anchor_on_repeated_packets() {
    let current = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(20_000),
        duration_ms: None,
    };

    let next = launch_clock_for_transition(&current, FlightState::Ascent, 20_850)
        .expect("repeated ascent packet should preserve launch clock");

    assert_eq!(next.kind, LaunchClockKind::TPlus);
    assert_eq!(next.anchor_timestamp_ms, Some(20_000));
    assert_eq!(next.duration_ms, None);
}
#[test]
fn launch_keeps_running_countdown_when_flight_state_packet_arrives_late() {
    let current = launch_countdown_clock(10_000);

    let next = launch_clock_for_transition(&current, FlightState::Launch, 15_000)
        .expect("launch transition should produce a launch clock");

    assert_eq!(next.kind, LaunchClockKind::TMinus);
    assert_eq!(next.anchor_timestamp_ms, Some(10_000));
    assert_eq!(next.duration_ms, Some(LAUNCH_COUNTDOWN_DURATION_MS));
}
#[test]
fn active_countdown_ignores_late_prelaunch_state_packets() {
    let current = launch_countdown_clock(10_000);

    for state in [
        FlightState::Startup,
        FlightState::Idle,
        FlightState::PreFill,
        FlightState::FillTest,
        FlightState::NitrogenFill,
        FlightState::NitrousFill,
        FlightState::Armed,
    ] {
        let next = launch_clock_for_transition(&current, state, 20_500)
            .expect("prelaunch state should preserve active countdown");

        assert_eq!(next.kind, LaunchClockKind::TMinus);
        assert_eq!(next.anchor_timestamp_ms, Some(10_000));
        assert_eq!(next.duration_ms, Some(LAUNCH_COUNTDOWN_DURATION_MS));
    }
}
#[test]
fn t_plus_ignores_late_launch_and_prelaunch_state_packets() {
    let current = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(20_000),
        duration_ms: None,
    };

    for state in [
        FlightState::Startup,
        FlightState::Idle,
        FlightState::PreFill,
        FlightState::FillTest,
        FlightState::NitrogenFill,
        FlightState::NitrousFill,
        FlightState::Armed,
        FlightState::Launch,
        FlightState::Ascent,
    ] {
        let next = launch_clock_for_transition(&current, state, 30_000)
            .expect("late state packet should preserve t-plus clock");

        assert_eq!(next, current);
    }
}
#[tokio::test]
async fn gse_actions_cannot_bypass_software_or_key_interlocks() {
    crate::mode_suite!(Normal, TestFire, Testing);
    let state = test_app_state().await;
    crate::gse::set_operational_prerequisites_for_test(&state);
    *state.state.lock().unwrap() = FlightState::Idle;
    {
        let mut rt = state.gse.lock().unwrap();
        rt.engine.config.nitrogen_target_psi = 120.0; // Preserve this low-pressure test fixture.
        rt.engine.config.pressure_ceiling_psi = Some(200.0);
        rt.engine.config.maximum_zero_offset_psi = Some(3.0);
        rt.observe_pressure(Some(0.0));
    }
    for (key, software) in [(false, true), (true, false), (true, true)] {
        let mut policy = state.action_policy.lock().unwrap();
        policy.key_enabled = key;
        policy.software_buttons_enabled = software;
        drop(policy);
        assert_eq!(
            state.is_command_allowed(&TelemetryCommand::NitrogenTest),
            key && software
        );
        assert!(state.is_command_allowed(&TelemetryCommand::CancelFill));
    }
}
#[tokio::test]
async fn station_utilities_remain_available_in_every_flight_state() {
    let state = test_app_state().await;
    for value in 0..=15 {
        *state.state.lock().unwrap() = crate::types::u8_to_flight_state(value).unwrap();
        let mut policy = crate::sequences::default_action_policy();
        policy.key_enabled = false;
        for control in &mut policy.controls {
            control.enabled = false;
        }
        state.set_action_policy(policy);
        let policy = state.action_policy_snapshot();
        for command in [
            TelemetryCommand::ToggleAvBayUnderglow,
            TelemetryCommand::ToggleFlightBuzzer,
            TelemetryCommand::ResetTClock,
        ] {
            let name = crate::sequences::command_name(&command);
            assert!(state.is_command_allowed(&command), "{name}, state {value}");
            assert!(
                policy.controls.iter().any(|c| c.cmd == name && c.enabled),
                "{name} missing or disabled in state {value}"
            );
        }
    }
}
#[tokio::test]
async fn hitl_published_gse_buttons_follow_manual_valve_availability() {
    crate::mode_suite!(Hitl);
    let state = test_app_state().await;
    // Not about the fill mass limit: its 50 kg cell counts as watched.
    state
        .gse
        .lock()
        .unwrap()
        .mass_lock
        .assume_watched_for_test();
    for flight_state in [
        FlightState::Startup,
        FlightState::Idle,
        FlightState::PreFill,
        FlightState::FillTest,
        FlightState::NitrogenFill,
        FlightState::NitrousFill,
        FlightState::Armed,
    ] {
        *state.state.lock().unwrap() = flight_state;
        crate::sequences::refresh_action_policy_now(&state);
        let policy = state.action_policy_snapshot();
        let enabled = |name: &str| {
            policy
                .controls
                .iter()
                .find(|control| control.cmd == name)
                .is_some_and(|control| control.enabled)
        };
        assert!(policy.software_buttons_enabled);
        assert!(enabled("Dump"));
        for (name, cmd) in [
            ("StartFill", TelemetryCommand::StartFill),
            ("PauseFill", TelemetryCommand::PauseFill),
            ("CancelFill", TelemetryCommand::CancelFill),
            ("NitrogenTest", TelemetryCommand::NitrogenTest),
        ] {
            assert!(enabled(name), "{name} must be enabled in {flight_state:?}");
            assert!(state.is_command_allowed(&cmd));
        }
        assert!(enabled("ToggleGroundStationControl"));
        assert!(!enabled("ValveSelfTest"));
    }
    state
        .gse
        .lock()
        .unwrap()
        .engine
        .config
        .dry_self_test_confirmed = true;
    crate::sequences::refresh_action_policy_now(&state);
    assert!(
        state
            .action_policy_snapshot()
            .controls
            .iter()
            .any(|control| control.cmd == "ValveSelfTest" && control.enabled)
    );
}
pub(super) async fn active_gse_with_enabled_manual_policy(
    confirmed_feedback: bool,
) -> Arc<AppState> {
    let state = test_app_state().await;
    *state.state.lock().unwrap() = FlightState::Idle;
    if confirmed_feedback {
        // Publish the policy only after real feedback exists: unknown
        // positions must continue disabling ambiguous manual toggles.
        for key in [0, 1, 2, 9, 10] {
            state.set_umbilical_valve_state(key, false);
        }
    }
    let mut policy = state.action_policy_snapshot();
    policy.key_enabled = true;
    policy.software_buttons_enabled = true;
    for control in &mut policy.controls {
        control.enabled = true;
    }
    state.set_action_policy(policy);
    state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Filling;
    state
}
#[tokio::test]
async fn gse_active_sequence_blocks_ignition_and_retract_even_with_enabled_policy() {
    let state = active_gse_with_enabled_manual_policy(true).await;
    let mut cmds = vec![TelemetryCommand::Launch];
    if crate::runtime_mode::is_hitl_or_test_fire() {
        cmds.push(TelemetryCommand::GroundStationLaunch);
    }
    cmds.push(TelemetryCommand::Igniter);
    if crate::runtime_mode::is_hitl() {
        cmds.push(TelemetryCommand::IgniterSequence);
    }
    cmds.extend([
        TelemetryCommand::Postinit,
        TelemetryCommand::RetractPlumbing,
    ]);
    for cmd in cmds {
        assert!(
            !state.is_command_allowed(&cmd),
            "active GSE must block {cmd:?}"
        );
    }
    assert!(state.is_command_allowed(&TelemetryCommand::CancelFill));
}
#[tokio::test]
async fn gse_active_sequence_hands_admitted_manual_valves_to_operator_without_changing_reports() {
    for cmd in [TelemetryCommand::Dump, TelemetryCommand::Pilot] {
        let state = active_gse_with_enabled_manual_policy(true).await;
        state.set_umbilical_valve_state(0, false);
        state.set_umbilical_valve_state(2, false);
        {
            let mut rt = state.gse.lock().unwrap();
            rt.engine.status.nitrogen_passed = true;
            rt.engine.status.self_test_locked = true;
        }
        assert!(
            state.is_command_allowed(&cmd),
            "explicit manual policy must admit {cmd:?}"
        );
        assert!(
            !crate::gse::handle_command(&state, &cmd),
            "handoff leaves the requested command to normal dispatch"
        );
        {
            let rt = state.gse.lock().unwrap();
            assert!(!rt.engine.active());
            assert_eq!(rt.engine.status.phase, gse_sequence::Phase::Idle);
            assert!(!rt.engine.claimed);
            assert!(rt.engine.status.nitrogen_passed);
            assert!(rt.engine.status.self_test_locked);
        }
        assert!(
            crate::gse::claimed(&state),
            "operator handoff remains explicit"
        );
        assert_eq!(state.get_umbilical_valve_state(0), Some(false));
        assert_eq!(state.get_umbilical_valve_state(2), Some(false));
        assert!(
            state
                .pending_umbilical_valve_states
                .lock()
                .unwrap()
                .is_empty(),
            "cancellation alone must not manufacture a valve command or report"
        );
    }
}
#[tokio::test]
async fn gse_active_sequence_preserves_supply_feedback_interlocks_and_explicit_closes() {
    let state = active_gse_with_enabled_manual_policy(false).await;
    if crate::runtime_mode::is_hitl() {
        state.toggle_hitl_safety_interlock(2); // Explicitly qualify enabled supply-feedback enforcement.
    }
    for cmd in [TelemetryCommand::Nitrogen, TelemetryCommand::Nitrous] {
        assert!(
            !state.is_command_allowed(&cmd),
            "unknown counterpart feedback blocks {cmd:?}"
        );
    }
    state.set_umbilical_valve_state(10, true);
    assert!(
        !state.is_command_allowed(&TelemetryCommand::Nitrogen),
        "nitrous supply open blocks nitrogen opening"
    );
    state.set_umbilical_valve_state(10, false);
    state.set_umbilical_valve_state(9, true);
    assert!(
        !state.is_command_allowed(&TelemetryCommand::Nitrous),
        "nitrogen supply open blocks nitrous opening"
    );
    for cmd in [
        TelemetryCommand::NitrogenClose,
        TelemetryCommand::NitrousClose,
    ] {
        assert!(
            state.is_command_allowed(&cmd),
            "explicit supply closure remains available: {cmd:?}"
        );
    }
}
#[tokio::test]
async fn gse_panel_group_mapping_can_be_restored_to_manual() {
    let state = test_app_state().await;
    for (manual, sequence) in [
        ("Dump", "CancelFill"),
        ("NormallyOpen", "PauseFill"),
        ("Pilot", "ValveSelfTest"),
        ("Nitrogen", "NitrogenTest"),
        ("Nitrous", "StartFill"),
    ] {
        assert_eq!(crate::gse::panel_name(&state, manual), sequence);
    }
    state.gse.lock().unwrap().engine.config.grouped_panel = false;
    assert_eq!(crate::gse::panel_name(&state, "Dump"), "Dump");
}
#[tokio::test]
async fn network_health_observes_runtime_senders_and_respects_mode() {
    let state = test_app_state().await;
    state.mark_board_seen("RUNTIME_SENSOR", 10);
    state.mark_board_seen("FC", 10);
    state.mark_board_seen("VB", 10);
    let snapshot = state.network_topology_snapshot(11);
    assert!(
        snapshot
            .health
            .iter()
            .any(|r| r.sender_id == "RUNTIME_SENSOR" && r.healthy)
    );
    assert!(snapshot.health.iter().any(|r| r.sender_id == "VB"));
    assert_eq!(
        snapshot.health.iter().any(|r| r.sender_id == "FC"),
        !crate::runtime_mode::is_test_fire()
    );
    state.clear_runtime_data_for_sim_reset();
    assert!(state.network_topology_snapshot(12).health.is_empty());
}
#[tokio::test]
async fn explicit_supply_close_uses_only_fresh_confirmed_inverse_without_changing_gates() {
    const CHILD: &str = "GS_CLOSE_PRESENTATION_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result=std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","state::tests::launch_clock_and_gse::explicit_supply_close_uses_only_fresh_confirmed_inverse_without_changing_gates","--nocapture","--test-threads=1"])
                .env(CHILD,"1").env("GS_RRLS_ROLE","primary").env("GS_SIM_MODE","0").env_remove("GS_SIM_CLOCK_FILE").output().unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let state = test_app_state().await;
    // One controllable SDK clock supplies both the source captures and
    // ingress receipt UTC. Wall-millisecond rounding must not turn a new
    // capture into an older-than-runtime sample at backend startup.
    let capture_clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let router_clock = capture_clock.clone();
    let router = Arc::new(sedsnet::router::Router::new_with_clock(
        sedsnet::router::RouterConfig::new([]),
        Box::new(move || router_clock.load(std::sync::atomic::Ordering::Relaxed)),
    ));
    router.set_local_network_time(sedsnet::timesync::PartialNetworkTime::from_unix_ms(
        1_798_000_000_000,
    ));
    crate::telemetry_task::set_network_time_router(router.clone());
    let report = |key: u8, on: bool| {
        capture_clock.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let captured_ms = router.network_time().unwrap().unix_time_ms.unwrap();
        assert_eq!(
            crate::telemetry_task::recording_network_utc_ms(),
            Some(captured_ms as i64)
        );
        let packet = sedsnet::packet::Packet::new(
            crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            "AB",
            captured_ms,
            Arc::<[u8]>::from(vec![key, u8::from(on)]),
        )
        .unwrap();
        crate::telemetry_task::apply_umbilical_status_at_ingress(&state, &packet).unwrap();
    };
    let close = |name: &str| {
        state
            .action_policy_snapshot()
            .controls
            .into_iter()
            .find(|c| c.cmd == name)
            .unwrap()
    };
    state.set_action_policy(crate::sequences::default_action_policy());
    for (key, name) in [(9, "NitrogenClose"), (10, "NitrousClose")] {
        let initial = close(name);
        assert_eq!(initial.actuated, None, "absence is not CLOSED");
        for on in [true, false] {
            report(key, on);
            let current = close(name);
            assert_eq!(
                current.actuated,
                Some(!on),
                "{name} follows actual fresh position"
            );
            assert_eq!(
                current.enabled, initial.enabled,
                "presentation cannot change command gate"
            );
        }
        state.set_pending_umbilical_valve_state(key, false);
        state.set_action_policy(crate::sequences::default_action_policy());
        assert_eq!(
            close(name).actuated,
            None,
            "pending CLOSE cannot confirm its own target"
        );
        report(key, true);
        assert_eq!(state.get_pending_umbilical_valve_state(key), Some(false));
        assert_eq!(
            close(name).actuated,
            None,
            "contradictory report remains pending"
        );
        report(key, false);
        assert_eq!(state.get_pending_umbilical_valve_state(key), None);
        assert_eq!(close(name).actuated, Some(true));
        state
            .umbilical_valve_states
            .lock()
            .unwrap()
            .get_mut(&key)
            .unwrap()
            .received_at = std::time::Instant::now()
            - UMBILICAL_PENDING_VALVE_TIMEOUT
            - std::time::Duration::from_millis(1);
        state.set_action_policy(crate::sequences::default_action_policy());
        assert_eq!(close(name).actuated, None, "expired feedback is not CLOSED");
        assert_eq!(close(name).enabled, initial.enabled);
    }
}
