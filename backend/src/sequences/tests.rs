#[tokio::test]
async fn captured_normal_startup_reset_policy_republishes_idle_but_hitl_preserves_startup() {
    if crate::operator_queue::isolated_case(
        module_path!(),
        "captured_normal_startup_reset_policy_republishes_idle_but_hitl_preserves_startup",
    ) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let state = crate::state::tests::test_app_state().await;
    for board in crate::types::Board::ALL {
        state.mark_board_seen(board.sender_id(), 1);
    }
    assert!(state.all_required_boards_seen());
    let router = std::sync::Arc::new(sedsnet::router::Router::new(Default::default()));
    crate::telemetry_task::refresh_host_network_time(
        &router,
        crate::telemetry_task::get_current_timestamp_ms(),
    );
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    router
        .enable_network_variable(ty, sedsnet::router::NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    state
        .topology_router
        .set(router.clone())
        .unwrap_or_else(|_| panic!("empty router slot"));
    assert_eq!(
        state.local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    let next = super::maybe_drive_local_prelaunch_state(
        &state,
        &super::SequenceRuntime::default(),
        super::ValveSnapshot::default(),
        crate::types::FlightState::Startup,
    );
    if crate::runtime_mode::is_hitl() || crate::runtime_mode::is_test_fire() {
        assert_eq!(next, crate::types::FlightState::Startup);
        assert_eq!(
            state.local_flight_state_snapshot(),
            crate::types::FlightState::Startup
        );
        assert!(router.get_cached_network_variable(ty).unwrap().is_none());
        println!("POLICY_PROOF operator-mode keepsStartup0; no automaticIdle1 publication");
    } else {
        assert_eq!(next, crate::types::FlightState::Idle);
        assert_eq!(
            state.local_flight_state_snapshot(),
            crate::types::FlightState::Idle
        );
        assert_eq!(
            router
                .get_cached_network_variable(ty)
                .unwrap()
                .unwrap()
                .payload(),
            &[1]
        );
        println!(
            "POLICY_PROOF normal ready Startup0->Idle1 invokes real AppState+managedpublisher; no output side or hardware"
        );
    }
}
#[test]
fn one_button_fill_uses_main_target_and_plateau_rules() {
    let mut monitor = super::FillCutoff::default();
    monitor.cfg.nitrous_weight_rise_epsilon_kg = 0.03;
    monitor.cfg.nitrous_pressure_min_psi = 100.0;
    monitor.cfg.nitrous_rise_epsilon_psi = 1.0;
    monitor.cfg.nitrous_level_duration = std::time::Duration::from_secs(3);
    let now = std::time::Instant::now();
    assert!(monitor.reached(now, 10.0, 90.0, 10.0));
    assert!(monitor.reached(now, -10.0, 90.0, -10.0));
    monitor.reset();
    assert!(!monitor.reached(now, 5.0, 110.0, 10.0));
    assert!(!monitor.reached(now + std::time::Duration::from_secs(2), 5.0, 110.0, 10.0));
    assert!(monitor.reached(now + std::time::Duration::from_secs(3), 5.0, 110.0, 10.0));
    assert!(!monitor.reached(now + std::time::Duration::from_secs(4), 6.0, 110.0, 10.0));
    assert!(!monitor.reached(now + std::time::Duration::from_secs(5), 6.0, 90.0, 10.0));
    assert!(!monitor.reached(now, f32::NAN, 110.0, 10.0));
}
use super::*;

#[test]
fn test_fire_sequence_starts_with_nitrous_fill_after_setup() {
    crate::mode_suite!(TestFire);
    assert_eq!(first_fill_step_after_setup(true), SequenceStep::OpenNitrous);
}

#[test]
fn test_fire_setup_does_not_require_closing_vent_valve() {
    crate::mode_suite!(TestFire);
    assert!(!sequence_expects_normally_closed(
        SequenceStep::SetupValves,
        true
    ));
    assert!(!sequence_blocks_until_normally_closed(
        SequenceStep::SetupValves,
        true
    ));
    assert!(!sequence_expects_normally_closed(
        SequenceStep::NitrousSoak,
        true
    ));
    assert!(!sequence_blocks_until_normally_closed(
        SequenceStep::NitrousSoak,
        true
    ));
    assert!(setup_valves_ready(
        ValveSnapshot {
            normally_open: Some(true),
            dump_open: Some(false),
            ..ValveSnapshot::default()
        },
        true
    ));
}

#[test]
fn test_fire_prompts_vent_close_after_nitrous_closes() {
    crate::mode_suite!(TestFire);
    assert_eq!(
        step_after_nitrous_valve_closed(),
        SequenceStep::CloseNormallyOpen
    );
}

#[test]
fn armed_launch_requires_closed_vent_valve() {
    assert!(!vent_closed_for_launch(ValveSnapshot {
        normally_open: Some(true),
        ..ValveSnapshot::default()
    }));
    assert!(!vent_closed_for_launch(ValveSnapshot::default()));
    assert!(vent_closed_for_launch(ValveSnapshot {
        normally_open: Some(false),
        ..ValveSnapshot::default()
    }));
    assert!(!vent_closed_for_launch(ValveSnapshot {
        normally_open: Some(true),
        pending_normally_open: Some(false),
        ..ValveSnapshot::default()
    }));
}

#[test]
fn normal_sequence_starts_with_nitrogen_fill_after_setup() {
    crate::mode_suite!(Normal, Hitl, Testing);
    assert_eq!(
        first_fill_step_after_setup(false),
        SequenceStep::NitrogenFill
    );
}

#[test]
fn sequence_prompts_vent_close_after_nitrous_closes() {
    assert_eq!(
        step_after_nitrous_valve_closed(),
        SequenceStep::CloseNormallyOpen
    );
}

#[test]
fn nitrous_pending_close_is_not_confirmed_closed() {
    assert!(!nitrous_close_accepted_for_vent_prompt(ValveSnapshot {
        nitrous_open: Some(true),
        pending_nitrous_open: Some(false),
        ..ValveSnapshot::default()
    }));
}

#[test]
fn key_pressed_keeps_launch_controls_enabled() {
    let inputs = PolicyInputs {
        flight_state: FlightState::Coast,
        key_enabled: true,
        software_buttons_enabled: true,
        valves: ValveSnapshot::default(),
        now_ms: 0,
    };
    let mut policy = policy_with_overrides(true, true, inputs.valves, HashMap::new());
    set_control_enabled(&mut policy, "Launch", false);
    set_control_enabled(&mut policy, "GroundStationLaunch", false);

    enable_launch_when_key_pressed(&mut policy, inputs);

    let enabled = |cmd: &str| {
        policy
            .controls
            .iter()
            .find(|control| control.cmd == cmd)
            .map(|control| control.enabled)
    };
    assert_eq!(enabled("Launch"), Some(true));
    if crate::runtime_mode::is_hitl_or_test_fire() {
        assert_eq!(enabled("GroundStationLaunch"), Some(true));
    }
}

#[test]
fn hitl_policy_enables_manual_igniter_sequence() {
    crate::mode_suite!(Hitl);
    let policy = default_action_policy();
    let enabled = |cmd: &str| {
        policy
            .controls
            .iter()
            .find(|control| control.cmd == cmd)
            .map(|control| control.enabled)
    };

    assert_eq!(enabled("GroundStationLaunch"), Some(true));
    assert_eq!(enabled("IgniterSequence"), Some(true));
}
