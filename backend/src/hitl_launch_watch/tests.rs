//! The HITL valve-press warning (to-do 413): set on a Launch, cleared only by
//! Reset all boards, shown only in HITL, and never a change to any control.
use super::*;
use crate::station_mode::Mode;

#[test]
fn a_launch_latch_or_flight_state_in_hitl_sets_it_until_reset_all() {
    let watch = Watch::default();
    assert!(!watch.observe(true, false, FlightState::Idle, 1));
    assert_eq!(watch.warning(true), None);
    assert!(watch.observe(true, true, FlightState::Idle, 2));
    let warning = watch.warning(true).unwrap();
    assert_eq!(warning.launch_seen_utc_ms, 2);
    assert_eq!(warning.message, MESSAGE);
    assert_eq!(warning.commands, VALVE_COMMANDS.to_vec());
    // The latch going away (the HITL release) does not clear it.
    assert!(!watch.observe(true, false, FlightState::Landed, 3));
    assert!(!watch.observe(true, false, FlightState::Idle, 4));
    assert_eq!(watch.warning(true).unwrap().launch_seen_utc_ms, 2);
    // Only a completed Reset all boards clears it.
    assert!(watch.note_reset_all_completed());
    assert_eq!(watch.warning(true), None);
    assert!(!watch.note_reset_all_completed());

    // Entering a flight state also counts (the FC reported the launch).
    assert!(watch.observe(true, false, FlightState::InFlight, 5));
    assert_eq!(watch.warning(true).unwrap().launch_seen_utc_ms, 5);
}

#[test]
fn only_a_rising_edge_marks_so_a_reset_in_landed_stays_cleared() {
    let watch = Watch::default();
    assert!(watch.observe(true, true, FlightState::Ascent, 1));
    assert!(watch.note_reset_all_completed());
    // Still in a flight state and latched after the reset: no new edge.
    assert!(!watch.observe(true, true, FlightState::Ascent, 2));
    assert!(!watch.observe(true, false, FlightState::Landed, 3));
    assert_eq!(watch.warning(true), None);
}

#[test]
fn outside_hitl_it_is_never_set_and_never_shown() {
    let watch = Watch::default();
    for flight in [FlightState::Launch, FlightState::InFlight] {
        assert!(!watch.observe(false, true, flight, 1));
    }
    assert_eq!(watch.warning(false), None);
    assert_eq!(watch.warning(true), None);
    // Set in HITL, it is hidden in other modes and comes back in HITL.
    let watch = Watch::default();
    assert!(watch.observe(true, true, FlightState::Launch, 1));
    assert_eq!(watch.warning(false), None);
    assert!(watch.warning(true).is_some());
}

#[test]
fn a_restart_keeps_it_and_an_unreadable_file_keeps_it_on() {
    let dir = std::env::temp_dir().join(format!(
        "gs-hitl-launch-watch-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let path = dir.join("watch.json");
    let watch = Watch::open(path.clone(), 0);
    assert!(watch.warning(true).is_none());
    assert!(watch.observe(true, true, FlightState::Launch, 42));
    watch.persist();
    assert_eq!(
        Watch::open(path.clone(), 0)
            .warning(true)
            .unwrap()
            .launch_seen_utc_ms,
        42
    );
    watch.note_reset_all_completed();
    watch.persist();
    assert!(Watch::open(path.clone(), 0).warning(true).is_none());
    std::fs::write(&path, b"not json").unwrap();
    assert_eq!(
        Watch::open(path.clone(), 7)
            .warning(true)
            .unwrap()
            .launch_seen_utc_ms,
        7
    );
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(&dir).unwrap();
}

#[tokio::test]
async fn the_policy_carries_it_in_hitl_and_no_control_changes() {
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let state = crate::state::tests::test_app_state().await;
    let before = state.action_policy_snapshot();
    assert_eq!(before.hitl_launch_reset, None);
    assert!(
        state
            .hitl_launch_watch
            .observe(true, true, FlightState::Launch, 9)
    );
    let after = state.action_policy_snapshot();
    let warning = after.hitl_launch_reset.clone().expect("warning in HITL");
    assert_eq!(warning.launch_seen_utc_ms, 9);
    // Presentation only: every control is exactly as before.
    assert_eq!(before.controls, after.controls);
    assert_eq!(before.key_enabled, after.key_enabled);
    assert_eq!(
        before.software_buttons_enabled,
        after.software_buttons_enabled
    );
    for cmd in VALVE_COMMANDS {
        assert_eq!(
            before
                .controls
                .iter()
                .find(|c| c.cmd == cmd)
                .map(|c| c.enabled),
            after
                .controls
                .iter()
                .find(|c| c.cmd == cmd)
                .map(|c| c.enabled),
            "{cmd}"
        );
    }
    // Serialized for the app under its own key.
    let json = serde_json::to_value(&after).unwrap();
    assert_eq!(json["hitl_launch_reset"]["launch_seen_utc_ms"], 9);
    assert_eq!(json["hitl_launch_reset"]["commands"][0], "Dump");
    // Reset all boards completing clears it.
    reset_all_completed(&state);
    assert_eq!(state.action_policy_snapshot().hitl_launch_reset, None);
}

#[tokio::test]
async fn other_modes_never_publish_it() {
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::TestFire);
    let state = crate::state::tests::test_app_state().await;
    state
        .hitl_launch_watch
        .observe(true, true, FlightState::Launch, 9);
    let json = serde_json::to_value(state.action_policy_snapshot()).unwrap();
    assert!(json.get("hitl_launch_reset").is_none());
}

#[test]
fn the_fill_and_dump_test_presses_are_warned_too() {
    // Q11 on job 413 (to-do 697): Start fill and dump test and Open Dump and
    // Vent move valves, so they get the notice and the post-press alert.
    use crate::sequences::command_name;
    use crate::types::TelemetryCommand;
    for cmd in [
        TelemetryCommand::StartFillDumpTest,
        TelemetryCommand::OpenDumpForTest,
    ] {
        assert!(VALVE_COMMANDS.contains(&command_name(&cmd)), "{cmd:?}");
    }
    // Every listed name is a HITL client command, spelled as the app sends it.
    let hitl = crate::types::client_command_names(Mode::Hitl);
    for listed in VALVE_COMMANDS {
        assert!(hitl.contains(&listed), "{listed}");
    }
    // Still only valve presses: ending the test, ABORT and Launch stay off it.
    for cmd in [
        "EndFillDumpTest",
        "Abort",
        "Launch",
        "StartFill",
        "CancelFill",
    ] {
        assert!(!VALVE_COMMANDS.contains(&cmd), "{cmd}");
    }
    let watch = Watch::default();
    assert!(watch.observe(true, true, FlightState::Launch, 3));
    let commands = watch.warning(true).unwrap().commands;
    assert!(commands.iter().any(|c| c == "StartFillDumpTest"));
    assert!(commands.iter().any(|c| c == "OpenDumpForTest"));
}
