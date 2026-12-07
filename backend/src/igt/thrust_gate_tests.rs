//! The thrust source's station gates (docs/integrated-ground-test.md 13.2, 13.6).
use super::*;
use crate::runtime_mode::test_support::thread_mode;
use crate::station_mode::Mode;

fn thrust_status(state: &AppState, fc_state: u8) {
    let mut p = [0u8; thrust_stream::STATUS_BYTES];
    p[1] = fc_state;
    p[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
    state
        .igt
        .thrust_stream
        .observe_status(&p, crate::telemetry_task::get_current_timestamp_ms() as i64);
}

fn ready_for_enter(state: &AppState) {
    state.igt.observe(
        Report {
            supported: true,
            mode: FcMode::Off,
            ..Report::UNSUPPORTED
        },
        Instant::now(),
        1,
    );
    crate::fc_phase::observe(state, 0, crate::fc_phase::Source::FcFlightState, 1);
}

#[tokio::test]
async fn each_image_takes_only_its_own_enter() {
    let _mode = thread_mode(Mode::IntegratedGroundTest);
    let state = crate::state::tests::test_app_state().await;
    ready_for_enter(&state);
    let thrust = TelemetryCommand::IgtThrust;
    // the CSV image (no thrust status heard): Enter only
    assert_eq!(
        command_gate(&state, &TelemetryCommand::IgtEnter),
        Some(Ok(()))
    );
    let refused = command_gate(&state, &thrust).unwrap().unwrap_err();
    assert!(refused.contains("--ground-test-thrust"), "{refused}");
    // the thrust image announces itself while off: IgtThrust only
    thrust_status(&state, 0);
    assert_eq!(command_gate(&state, &thrust), Some(Ok(())));
    let refused = command_gate(&state, &TelemetryCommand::IgtEnter)
        .unwrap()
        .unwrap_err();
    assert!(refused.contains("Enter ground test (thrust)"), "{refused}");
    // ticketed, and never from the plain command path
    assert!(requires_ticket(&thrust));
    // the ground-test gates of Enter apply
    state.set_local_flight_state(FlightState::Armed);
    assert!(
        command_gate(&state, &thrust)
            .unwrap()
            .unwrap_err()
            .contains("before Armed")
    );
    state.set_local_flight_state(FlightState::Idle);
    // no thrust stream view while the FC reports the source off
    assert!(state.igt.status().thrust_stream.is_none());
    thrust_status(&state, 1);
    assert_eq!(state.igt.status().thrust_stream.unwrap().state, "loading");
}

#[tokio::test]
async fn the_thrust_source_is_integrated_ground_test_only() {
    for mode in [Mode::Hitl, Mode::Normal, Mode::TestFire, Mode::Testing] {
        let _mode = thread_mode(mode);
        let state = crate::state::tests::test_app_state().await;
        assert!(
            serde_json::from_value::<TelemetryCommand>(serde_json::json!("IgtThrust")).is_err(),
            "{mode:?}"
        );
        assert!(
            !crate::sequences::all_command_names().contains(&"IgtThrust"),
            "{mode:?}"
        );
        let layout = crate::layout::load_layout().unwrap();
        assert!(
            layout
                .actions_tab
                .actions
                .iter()
                .all(|a| a.cmd != "IgtThrust"),
            "{mode:?}"
        );
        drop(state);
    }
    let _mode = thread_mode(Mode::IntegratedGroundTest);
    assert!(crate::sequences::all_command_names().contains(&"IgtThrust"));
    let layout = crate::layout::load_layout().unwrap();
    let cmds: Vec<_> = layout
        .actions_tab
        .actions
        .iter()
        .map(|a| a.cmd.as_str())
        .collect();
    assert_eq!(
        &cmds[..5],
        &[
            "IgtEnter",
            "IgtLivePyro",
            "IgtDryRun",
            "IgtExit",
            "IgtThrust"
        ]
    );
    assert_eq!(
        crate::sequences::control_section("IgtThrust"),
        Some(crate::sequences::ControlSection::GroundTest)
    );
    assert_eq!(crate::igt::fc_byte(&TelemetryCommand::IgtThrust), Some(37));
}
