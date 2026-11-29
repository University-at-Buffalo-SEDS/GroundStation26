use super::*;
fn row(board: Board, state: u8, flags: u8, epoch: u32) -> Observation {
    // Sampled a moment ago, so a later "now" sees it fresh.
    let now = Stamp::now() - Duration::from_secs(1);
    Observation {
        received: now,
        observed_after: now,
        value: Readback {
            result: 0,
            state: Some(state),
            flags,
            nonce: 9,
            boot: 42,
            epoch,
            uptime: 1,
            outputs: safe_output_mask(board).unwrap_or(0),
            issuer: 1,
        },
    }
}
const PHYSICAL_OK: u8 = 0x04 | 0x20 | STATE_VALID | OUTPUTS_VALID | 2;
const METADATA_OK: u8 = 0x04 | 0x20 | STATE_VALID;
fn target(board: Board, epoch: u32) -> crate::launch_history::RecoveryTarget {
    crate::launch_history::RecoveryTarget {
        board: board.sender_id().into(),
        desired: 0,
        boot: 42,
        epoch,
        intent: crate::launch_history::RecoveryIntent {
            body: [0; 32],
            source_utc_ms: 1,
            backend: "0".repeat(32),
            principal_context: "0".repeat(32),
            source_epoch: 0,
        },
        kind: crate::launch_history::RecoveryIntentKind::Normal,
        original_first: None,
        uncertain_first: None,
    }
}
#[test]
fn healthy_idle_needs_no_abort_startup_or_idle_and_safe_outputs() {
    let now = Stamp::now();
    assert!(readback_healthy_idle(
        Board::ActuatorBoard,
        &row(Board::ActuatorBoard, 0, PHYSICAL_OK, 3),
        now
    ));
    assert!(readback_healthy_idle(
        Board::ValveBoard,
        &row(Board::ValveBoard, 1, PHYSICAL_OK, 3),
        now
    ));
    assert!(readback_healthy_idle(
        Board::DaqBoard,
        &row(Board::DaqBoard, 1, METADATA_OK, 3),
        now
    ));
    assert!(
        !readback_healthy_idle(
            Board::ActuatorBoard,
            &row(Board::ActuatorBoard, 0, PHYSICAL_OK | 1, 3),
            now
        ),
        "aborted"
    );
    assert!(
        !readback_healthy_idle(
            Board::ActuatorBoard,
            &row(Board::ActuatorBoard, 7, PHYSICAL_OK, 3),
            now
        ),
        "Launch state"
    );
    assert!(
        !readback_healthy_idle(
            Board::ActuatorBoard,
            &row(Board::ActuatorBoard, 0, PHYSICAL_OK & !2, 3),
            now
        ),
        "unsafe outputs"
    );
    let mut unsafe_outputs = row(Board::ValveBoard, 1, PHYSICAL_OK, 3);
    unsafe_outputs.value.outputs = 1;
    assert!(!readback_healthy_idle(
        Board::ValveBoard,
        &unsafe_outputs,
        now
    ));
    assert!(
        !readback_healthy_idle(
            Board::ActuatorBoard,
            &row(Board::ActuatorBoard, 0, PHYSICAL_OK, 3),
            now + READBACK_TTL + Duration::from_millis(1)
        ),
        "stale"
    );
}
#[test]
fn pending_target_is_satisfied_only_by_a_fresh_healthy_readback() {
    let now = Stamp::now();
    let ab = Board::ActuatorBoard;
    assert!(
        pending_target_satisfied(
            ab,
            &target(ab, 3),
            Some(&row(ab, 0, PHYSICAL_OK, 3)),
            true,
            now
        ),
        "same epoch"
    );
    assert!(
        pending_target_satisfied(
            ab,
            &target(ab, 3),
            Some(&row(ab, 1, PHYSICAL_OK, 4)),
            true,
            now
        ),
        "newer epoch"
    );
    assert!(
        !pending_target_satisfied(
            ab,
            &target(ab, 4),
            Some(&row(ab, 0, PHYSICAL_OK, 3)),
            true,
            now
        ),
        "older epoch"
    );
    assert!(
        !pending_target_satisfied(
            ab,
            &target(ab, 3),
            Some(&row(ab, 0, PHYSICAL_OK | 1, 3)),
            true,
            now
        ),
        "aborted"
    );
    assert!(
        !pending_target_satisfied(
            ab,
            &target(ab, 3),
            Some(&row(ab, 0, PHYSICAL_OK, 3)),
            false,
            now
        ),
        "endpoint unverified"
    );
    assert!(
        !pending_target_satisfied(ab, &target(ab, 3), None, true, now),
        "no readback"
    );
    let mut rebooted = row(ab, 0, PHYSICAL_OK, 3);
    rebooted.value.boot = 43;
    assert!(
        pending_target_satisfied(ab, &target(ab, 3), Some(&rebooted), true, now),
        "power-cycled board back healthy"
    );
    let mut rebooted_low_epoch = row(ab, 0, PHYSICAL_OK, 1);
    rebooted_low_epoch.value.boot = 43;
    assert!(
        pending_target_satisfied(ab, &target(ab, 3), Some(&rebooted_low_epoch), true, now),
        "new boot restarts its epoch"
    );
    let mut rebooted_aborted = row(ab, 0, PHYSICAL_OK | 1, 3);
    rebooted_aborted.value.boot = 43;
    assert!(
        !pending_target_satisfied(ab, &target(ab, 3), Some(&rebooted_aborted), true, now),
        "power-cycled but aborted"
    );
    let mut rebooted_unsafe = row(ab, 0, PHYSICAL_OK & !2, 3);
    rebooted_unsafe.value.boot = 43;
    assert!(
        !pending_target_satisfied(ab, &target(ab, 3), Some(&rebooted_unsafe), true, now),
        "power-cycled, unsafe outputs"
    );
    let mut first = target(ab, 3);
    first.kind = crate::launch_history::RecoveryIntentKind::First;
    assert!(
        !pending_target_satisfied(ab, &first, Some(&row(ab, 0, PHYSICAL_OK, 3)), true, now),
        "commissioning uncertainty"
    );
    assert!(
        !pending_target_satisfied(
            Board::ValveBoard,
            &target(ab, 3),
            Some(&row(Board::ValveBoard, 0, PHYSICAL_OK, 3)),
            true,
            now
        ),
        "other board"
    );
}
#[test]
fn pending_blockers_ignore_unexpected_boards_and_name_absent_ones() {
    let ab = index(Board::ActuatorBoard).unwrap();
    let vb = index(Board::ValveBoard).unwrap();
    let fc = index(Board::FlightComputer).unwrap();
    let targets = [
        target(Board::ActuatorBoard, 3),
        target(Board::ValveBoard, 3),
        target(Board::FlightComputer, 3),
    ];
    let test_fire = scope::mode_scope(crate::station_mode::Mode::TestFire);
    let hitl = scope::mode_scope(crate::station_mode::Mode::Hitl);
    // Test fire never expects the AV bay: an unreadable FC target does not block.
    let out = pending_blockers_from(&targets, 1 << ab | 1 << vb, test_fire, |at, _, _| at != fc);
    assert_eq!(out, PendingBlockers::default());
    // HITL expects the FC: absent and unsatisfied, it blocks and is named absent.
    let out = pending_blockers_from(&targets, 1 << ab | 1 << vb, hitl, |at, _, _| at != fc);
    assert_eq!(
        out,
        PendingBlockers {
            unsatisfied: 1 << fc,
            absent: 1 << fc
        }
    );
    // A present unsatisfied board is never reported absent.
    let out = pending_blockers_from(&targets, 1 << ab | 1 << vb, hitl, |at, _, _| at == ab);
    assert_eq!(
        out,
        PendingBlockers {
            unsatisfied: 1 << vb | 1 << fc,
            absent: 1 << fc
        }
    );
    let mut unknown = target(Board::ActuatorBoard, 3);
    unknown.board = "XX".into();
    assert_eq!(
        pending_blockers_from(&[unknown], 0x7f, hitl, |_, _, _| true).unsatisfied,
        0x80
    );
    assert_eq!(
        board_names(1 << fc | 1 << vb),
        vec![
            Board::FlightComputer.sender_id(),
            Board::ValveBoard.sender_id()
        ]
    );
}
#[test]
fn launch_lock_releases_only_when_every_present_required_board_is_healthy() {
    let ab = 1 << index(Board::ActuatorBoard).unwrap();
    let vb = 1 << index(Board::ValveBoard).unwrap();
    let daq = 1 << index(Board::DaqBoard).unwrap();
    assert!(launch_lock_release_ready(true, ab | vb, ab | vb));
    assert!(
        launch_lock_release_ready(true, ab | vb, ab | vb | daq),
        "a missing board does not block"
    );
    assert!(
        !launch_lock_release_ready(true, ab | vb, ab),
        "an aborted or unproven board blocks"
    );
    assert!(
        !launch_lock_release_ready(true, 0, 0),
        "an empty network never unlocks Launch"
    );
    assert!(
        !launch_lock_release_ready(false, ab, ab),
        "station not in Startup/Idle or a board Abort/missed reset"
    );
}
#[tokio::test]
async fn tclock_reset_alone_never_releases_and_an_aborted_board_still_blocks() {
    let state = crate::state::tests::test_app_state().await;
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    state.try_reset_launch_clock().ok();
    assert!(
        !try_release_launch_lock(&state),
        "no fresh board proof: a T-clock reset cannot unlock"
    );
    assert!(state.launch_history.lock().unwrap().launch_locked());
    // A board readback that reports Abort is never healthy.
    state.board_recovery.inner.lock().unwrap().values[index(Board::ActuatorBoard).unwrap()] =
        Some(row(Board::ActuatorBoard, 15, PHYSICAL_OK | 1, 3));
    assert!(!try_release_launch_lock(&state));
    assert!(state.launch_history.lock().unwrap().launch_locked());
}
