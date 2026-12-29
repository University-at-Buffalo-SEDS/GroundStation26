//! The launch lock's start and every end, as the command gate sees them.
use super::*;
use crate::types::TelemetryCommand as C;

/// Every igniter and valve command by hand, both directions.
fn by_hand() -> [TelemetryCommand; 9] {
    [
        C::Dump,
        C::NormallyOpen,
        C::Pilot,
        C::Igniter,
        C::IgniterSequence,
        C::Nitrogen,
        C::NitrogenClose,
        C::Nitrous,
        C::NitrousClose,
    ]
}

#[track_caller]
fn locked(state: &AppState) {
    for cmd in by_hand() {
        assert_eq!(
            command_refusal(state, &cmd),
            Some(REASON),
            "{cmd:?} must be locked"
        );
        assert!(!state.is_command_allowed(&cmd), "{cmd:?} must be refused");
    }
    // The sequences that move valves, with their own reason.
    for cmd in [
        C::StartFill,
        C::ContinueFillSequence,
        C::NitrogenTest,
        C::ValveSelfTest,
        C::Turbocharge,
        C::StartFillDumpTest,
        C::OpenDumpForTest,
    ] {
        assert_eq!(
            command_refusal(state, &cmd),
            Some(SEQUENCE_REASON),
            "{cmd:?}"
        );
        assert!(!state.is_command_allowed(&cmd), "{cmd:?} must be refused");
    }
    // Auto cold flow has its own routes; they ask by name (gse::cold_flow).
    assert_eq!(refusal(state, "AutoColdFlow"), Some(SEQUENCE_REASON));
    // ABORT is never locked, nor are Cancel, Pause and the Launch itself.
    for cmd in [
        C::Abort,
        C::Launch,
        C::CancelFill,
        C::PauseFill,
        C::EndFillDumpTest,
        C::RetractPlumbing,
    ] {
        assert_eq!(command_refusal(state, &cmd), None, "{cmd:?}");
    }
}

#[track_caller]
fn released(state: &AppState) {
    for cmd in by_hand().into_iter().chain([C::StartFill, C::Turbocharge]) {
        assert_eq!(command_refusal(state, &cmd), None, "{cmd:?} must be free");
    }
    assert!(!active(state));
}

#[tokio::test]
async fn abort_is_allowed_while_locked() {
    let state = crate::state::tests::test_app_state().await;
    let abort_before = state.is_command_allowed(&C::Abort);
    sent(&state);
    locked(&state);
    assert_eq!(state.is_command_allowed(&C::Abort), abort_before);
    assert!(
        state.is_command_allowed(&C::Abort),
        "ABORT is always allowed"
    );
}

#[tokio::test]
async fn a_sent_launch_locks_until_the_valve_board_reports_its_end() {
    let state = crate::state::tests::test_app_state().await;
    released(&state);
    sent(&state);
    locked(&state);
    // Before it takes the Launch the board still reports "not running".
    report(&state, false);
    locked(&state);
    report(&state, true);
    locked(&state);
    report(&state, false);
    released(&state);
}

#[tokio::test]
async fn an_abort_press_ends_the_lock_at_once() {
    let state = crate::state::tests::test_app_state().await;
    sent(&state);
    locked(&state);
    state.manual_abort_intent.request();
    released(&state);
}

#[tokio::test]
async fn a_latched_abort_or_an_aborted_flight_state_ends_the_lock() {
    let state = crate::state::tests::test_app_state().await;
    sent(&state);
    state.set_abort_indicator_latched(true);
    released(&state);

    let state = crate::state::tests::test_app_state().await;
    sent(&state);
    *state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    released(&state);
}

#[tokio::test]
async fn vent_and_dump_are_never_locked_for_good() {
    let state = crate::state::tests::test_app_state().await;
    sent(&state);
    age_for_test(&state, LONGEST_MS - 1_000);
    locked(&state);
    age_for_test(&state, 1_000);
    released(&state);
}

#[tokio::test]
async fn a_valve_board_recovery_ends_the_lock_and_other_resets_do_not() {
    let state = crate::state::tests::test_app_state().await;
    sent(&state);
    locked(&state);
    // A recovery without the Valve Board (an FC reset) moves the reset
    // generation on; the Valve Board's sequence may still run.
    state
        .automatic_generation
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    locked(&state);
    valve_board_recovered(&state);
    released(&state);
    // A newer press begins it again.
    let held = press(&state);
    locked(&state);
    drop(held);
}

#[tokio::test]
async fn a_press_in_hand_locks_and_a_refused_press_releases() {
    let state = crate::state::tests::test_app_state().await;
    let held = press(&state);
    locked(&state);
    drop(held);
    released(&state);
    // Sent, but the network took none of its packets: it reached no board.
    let held = press(&state);
    let attempt = sent(&state);
    unsent(&state, attempt);
    drop(held);
    released(&state);
}

#[tokio::test]
async fn a_later_refused_press_keeps_the_first_launchs_lock() {
    let state = crate::state::tests::test_app_state().await;
    sent(&state);
    report(&state, true);
    age_for_test(&state, 5_000);
    // A second press is refused with none of its packets taken.
    let held = press(&state);
    let attempt = sent(&state);
    unsent(&state, attempt);
    drop(held);
    locked(&state);
    // The first Launch's time goes on: not restarted, not ended.
    // (A second of margin: the real clock runs on meanwhile.)
    age_for_test(&state, LONGEST_MS - 5_000 - 1_000);
    locked(&state);
    age_for_test(&state, 1_000);
    released(&state);
    // And so does its board report: the end it reports still ends it.
    let state = crate::state::tests::test_app_state().await;
    sent(&state);
    report(&state, true);
    let attempt = sent(&state);
    unsent(&state, attempt);
    locked(&state);
    report(&state, false);
    released(&state);
}

#[tokio::test]
async fn a_press_admitted_at_the_door_locks_until_the_worker_is_done() {
    let state = crate::state::tests::test_app_state().await;
    let hold = state.launch_mode_gate.admit().unwrap();
    begin(&state);
    locked(&state);
    drop(hold);
    released(&state);
}

#[tokio::test]
async fn an_abort_press_ends_the_lock_at_once_while_a_press_is_admitted_or_in_hand() {
    // Admitted at the door (as `gpio_panel` admits it), not yet in hand.
    let state = crate::state::tests::test_app_state().await;
    let hold = state.launch_mode_gate.admit().unwrap();
    begin(&state);
    locked(&state);
    state.manual_abort_intent.request();
    released(&state);
    // The worker takes it now: it does not begin the lock again.
    let cmd = C::QueuedOperator {
        launch_hold: None,
        recovery_origin: None,
        launch_revision: None,
        plumbing_origin: None,
        generation: crate::gse::automatic_generation(&state),
        command: Box::new(C::Launch),
    };
    let taken = dequeued(&state, &cmd).expect("a Launch press");
    released(&state);
    drop((taken, hold));
    // In the worker's hands, held for the loadcell zero, and sent.
    let state = crate::state::tests::test_app_state().await;
    let held = press(&state);
    locked(&state);
    state.manual_abort_intent.request();
    released(&state);
    sent(&state);
    released(&state);
    drop(held);
    released(&state);
    // A newer press begins it again.
    let held = press(&state);
    locked(&state);
    drop(held);
}

#[tokio::test]
async fn a_lock_ended_by_an_abort_stays_ended_when_the_abort_is_cleared() {
    let state = crate::state::tests::test_app_state().await;
    sent(&state);
    let held = press(&state);
    state.set_abort_indicator_latched(true);
    released(&state);
    state.set_abort_indicator_latched(false);
    released(&state);
    drop(held);
    released(&state);

    let state = crate::state::tests::test_app_state().await;
    let before = *state.state.lock().unwrap();
    sent(&state);
    *state.state.lock().unwrap() = crate::types::FlightState::Aborted;
    released(&state);
    *state.state.lock().unwrap() = before;
    released(&state);
    // A newer Launch press locks again.
    let held = press(&state);
    locked(&state);
    drop(held);
}

#[tokio::test]
async fn a_restart_with_a_launch_on_record_locks_until_the_board_reports_the_end() {
    let state = crate::state::tests::test_app_state().await;
    restore(&state);
    released(&state);
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    assert!(state.launch_history.lock().unwrap().launch_locked());
    restore(&state);
    locked(&state);
    // Its first report that the sequence is not running ends it.
    report(&state, false);
    released(&state);
    // Never for good: the longest time counts from the start.
    restore(&state);
    age_for_test(&state, LONGEST_MS);
    released(&state);
}

#[tokio::test]
async fn a_launch_waiting_for_the_quick_disconnect_locks_until_cancelled_or_sent() {
    let state = crate::state::tests::test_app_state().await;
    waits(&state);
    locked(&state);
    // Cancelled: the tick finds no waiting Launch any more.
    waits_no_longer(&state);
    released(&state);
    // Not renewed by a tick: it ends by itself.
    waits(&state);
    age_for_test(&state, WAIT_MS);
    released(&state);
    // Ready: handed to the worker, which takes it and sends it. The lock
    // holds through the hand-over, however long the worker takes.
    waits(&state);
    handed(&state);
    waits_no_longer(&state);
    age_for_test(&state, WAIT_MS * 5);
    locked(&state);
    let held = press(&state);
    locked(&state);
    sent(&state);
    drop(held);
    locked(&state);
    report(&state, true);
    report(&state, false);
    released(&state);
    // Handed over, but the queue refused it.
    waits(&state);
    handed(&state);
    not_handed(&state);
    released(&state);
    // Handed over, but the worker never took it: released at the longest.
    waits(&state);
    handed(&state);
    // (A second of margin: the real clock runs on meanwhile.)
    age_for_test(&state, LONGEST_MS - 1_000);
    locked(&state);
    age_for_test(&state, 1_000);
    released(&state);
    // An ABORT press ends a handed-over wait at once.
    waits(&state);
    handed(&state);
    state.manual_abort_intent.request();
    released(&state);
}

#[tokio::test]
async fn the_buttons_show_the_reason_while_locked() {
    let state = crate::state::tests::test_app_state().await;
    let reasons = |state: &AppState| {
        state
            .action_policy_snapshot()
            .controls
            .into_iter()
            .map(|c| (c.cmd, c.enabled, c.disabled_reason))
            .collect::<Vec<_>>()
    };
    assert!(
        reasons(&state)
            .iter()
            .all(|(_, _, reason)| reason.as_deref() != Some(REASON))
    );
    sent(&state);
    let controls = reasons(&state);
    let mut seen = 0;
    for (cmd, enabled, reason) in &controls {
        if LOCKED.contains(&cmd.as_str()) {
            seen += 1;
            assert!(!enabled, "{cmd}");
            assert_eq!(reason.as_deref(), Some(REASON), "{cmd}");
        } else {
            assert_ne!(reason.as_deref(), Some(REASON), "{cmd}");
        }
    }
    assert!(
        seen >= 5,
        "the valve and igniter buttons are served: {controls:?}"
    );
    report(&state, true);
    report(&state, false);
    assert!(
        reasons(&state)
            .iter()
            .all(|(_, _, reason)| reason.as_deref() != Some(REASON))
    );
}

#[tokio::test]
async fn the_stations_own_supply_closes_are_not_locked() {
    let state = crate::state::tests::test_app_state().await;
    let before = [C::NitrogenClose, C::NitrousClose].map(|c| state.is_automatic_close_allowed(&c));
    assert_eq!(before, [true, true], "allowed before the Launch");
    sent(&state);
    locked(&state);
    assert_eq!(
        [C::NitrogenClose, C::NitrousClose].map(|c| state.is_automatic_close_allowed(&c)),
        before
    );
}

#[tokio::test]
async fn observe_broadcasts_when_the_lock_begins_and_ends() {
    let state = crate::state::tests::test_app_state().await;
    observe(&state);
    assert!(!lock(&state).shown.load(SeqCst));
    sent(&state);
    observe(&state);
    assert!(lock(&state).shown.load(SeqCst));
    state.manual_abort_intent.request();
    observe(&state);
    assert!(!lock(&state).shown.load(SeqCst));
}
