//! The launch lock with the production Launch handlers and an actual SDK
//! router with warm ignition-pair peers: from the accepted Launch on, every
//! valve and igniter command by hand is refused, ABORT never is.
use super::*;
use crate::launch_lock::REASON;

const BY_HAND: [TelemetryCommand; 9] = [
    TelemetryCommand::Dump,
    TelemetryCommand::NormallyOpen,
    TelemetryCommand::Pilot,
    TelemetryCommand::Igniter,
    TelemetryCommand::IgniterSequence,
    TelemetryCommand::Nitrogen,
    TelemetryCommand::NitrogenClose,
    TelemetryCommand::Nitrous,
    TelemetryCommand::NitrousClose,
];

macro_rules! isolated {
    ($name:ident) => {
        if crate::operator_queue::isolated_native_case(module_path!(), stringify!($name)) {
            return;
        }
    };
}

#[track_caller]
fn locked(state: &AppState) {
    for cmd in BY_HAND {
        assert!(!state.is_command_allowed(&cmd), "{cmd:?} must be refused");
        assert_eq!(
            crate::launch_lock::command_refusal(state, &cmd),
            Some(REASON),
            "{cmd:?}"
        );
    }
    assert!(state.is_command_allowed(&TelemetryCommand::Abort));
}

#[tokio::test]
async fn accepted_launch_locks_valves_and_igniter_until_the_sequence_ends() {
    isolated!(accepted_launch_locks_valves_and_igniter_until_the_sequence_ends);
    let rig = super::held_launch_tests::rig_with(false, None).await;
    let state = rig.state.clone();
    for cmd in BY_HAND {
        assert_eq!(crate::launch_lock::command_refusal(&state, &cmd), None);
    }
    super::held_launch_tests::immediate(&rig).await;
    assert!(
        state.launch_indicator_latched(),
        "{:?}",
        state.notifications_snapshot()
    );
    locked(&state);
    let policy = state.action_policy_snapshot();
    for control in &policy.controls {
        if crate::launch_lock::LOCKED.contains(&control.cmd.as_str()) {
            assert!(!control.enabled, "{}", control.cmd);
            assert_eq!(control.disabled_reason.as_deref(), Some(REASON));
        }
    }
    // The Valve Board reports its sequence running, then ended.
    crate::launch_lock::report(&state, true);
    locked(&state);
    crate::launch_lock::report(&state, false);
    for cmd in BY_HAND {
        assert_eq!(crate::launch_lock::command_refusal(&state, &cmd), None);
    }
    // As before this lock: Dump is available after an accepted Launch.
    assert!(state.is_command_allowed(&TelemetryCommand::Dump));
    state.request_shutdown();
}

#[tokio::test]
async fn abort_after_an_accepted_launch_ends_the_lock() {
    isolated!(abort_after_an_accepted_launch_ends_the_lock);
    let rig = super::held_launch_tests::rig_with(false, None).await;
    let state = rig.state.clone();
    super::held_launch_tests::immediate(&rig).await;
    assert!(state.launch_indicator_latched());
    locked(&state);
    state.manual_abort_intent.request();
    for cmd in BY_HAND {
        assert_eq!(crate::launch_lock::command_refusal(&state, &cmd), None);
    }
    assert!(state.is_command_allowed(&TelemetryCommand::Abort));
    state.request_shutdown();
}

#[tokio::test]
async fn refused_launch_press_leaves_no_lock() {
    isolated!(refused_launch_press_leaves_no_lock);
    // HITL has no open-Vent refusal of the press.
    if crate::runtime_mode::is_hitl() {
        return;
    }
    let rig = super::held_launch_tests::rig_with(false, None).await;
    let state = rig.state.clone();
    // Vent reported open: the press is refused.
    state.set_umbilical_valve_state(ValveBoardCommands::NormallyOpenOpen as u8, true);
    super::held_launch_tests::immediate(&rig).await;
    assert!(!state.launch_indicator_latched());
    for cmd in BY_HAND {
        assert_eq!(crate::launch_lock::command_refusal(&state, &cmd), None);
    }
    state.request_shutdown();
}

async fn until(done: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !done() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    done()
}

/// The command worker itself: a queued Launch press is in hand from the
/// moment the worker takes it and through the Launch branch; once accepted,
/// a valve command by hand queued behind it is refused with the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_worker_takes_the_launch_press_in_hand_and_names_the_lock_when_it_refuses() {
    isolated!(the_worker_takes_the_launch_press_in_hand_and_names_the_lock_when_it_refuses);
    let (tx, commands) = mpsc::channel(8);
    let rig = super::held_launch_tests::rig_with(false, Some(tx.clone())).await;
    let state = rig.state.clone();
    let (_db_tx, db_rx) = mpsc::channel(8);
    let worker = tokio::spawn(super::telemetry_task(
        state.clone(),
        rig.router.clone(),
        vec![],
        commands,
        db_rx,
        state.shutdown_subscribe(),
    ));
    let queued = |command: TelemetryCommand| TelemetryCommand::QueuedOperator {
        launch_hold: None,
        recovery_origin: None,
        launch_revision: crate::board_abort::capture_launch_revision_named(
            &state,
            crate::sequences::command_name(&command),
        ),
        plumbing_origin: None,
        generation: crate::gse::automatic_generation(&state),
        command: Box::new(command),
    };
    let launch = if crate::runtime_mode::is_test_fire() {
        TelemetryCommand::GroundStationLaunch
    } else {
        TelemetryCommand::Launch
    };
    let before = crate::launch_lock::presses_taken_for_test(&state);
    tx.send(queued(launch)).await.unwrap();
    let accepted = until(|| state.launch_indicator_latched()).await;
    let taken = crate::launch_lock::presses_taken_for_test(&state) - before;
    let locked_after = crate::launch_lock::active(&state);
    tx.send(queued(TelemetryCommand::Dump)).await.unwrap();
    let expected = format!("Dump not sent: {REASON}");
    let named = until(|| {
        state
            .notifications_snapshot()
            .iter()
            .any(|n| n.message == expected)
    })
    .await;
    state.request_shutdown();
    tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .unwrap()
        .unwrap();
    assert!(accepted, "{:?}", state.notifications_snapshot());
    // Taken off the queue, then in the Launch branch.
    assert!(taken >= 2, "presses taken: {taken}");
    assert!(locked_after);
    assert!(named, "{:?}", state.notifications_snapshot());
}
