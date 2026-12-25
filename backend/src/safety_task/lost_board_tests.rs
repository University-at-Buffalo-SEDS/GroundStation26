//! The lost-board watch with the station's own supervisor: the Valve Board
//! in Normal (to-do 216), Test Fire's watch of AB, VB and the Gateway before
//! the Fire commitment (212), the watch running again after an automatic
//! abort has ended (167), no abort for a lost client (msg439), and which
//! boards a run arms (`armed`): only those heard within 12 s of its start,
//! and while aborts are closed only those still heard.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The case runs alone in a fresh process: the supervisor follows the
/// process-wide station mode and the abort owner's latch.
fn in_own_process(name: &str) -> bool {
    const CHILD: &str = "GS_LOST_BOARD_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let full = format!("safety_task::lost_board_tests::{name}");
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &full, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("GS_SIM_MODE", "0")
        .env("GS_RRLS_ROLE", "primary")
        .env_remove("GS_SIM_CLOCK_FILE")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.status.success(), "{text}");
    assert!(text.contains("1 passed"), "the case did not run: {text}");
    true
}

struct Scene {
    state: Arc<AppState>,
    router: Arc<Router>,
    aborts: Arc<AtomicUsize>,
    stop: broadcast::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

/// Every board heard now, the station in `stage`, the supervisor running and
/// one check done (so every board is armed).
async fn start_scene(stage: FlightState) -> Scene {
    assert!(!crate::flight_sim::sim_mode_enabled());
    let state = crate::state::tests::test_app_state().await;
    let aborts = Arc::new(AtomicUsize::new(0));
    let seen = aborts.clone();
    let router = Arc::new(Router::new(
        sedsnet::router::RouterConfig::new([sedsnet::router::EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("ABORT"),
            move |packet| {
                if packet.data_type() == crate::telemetry_schema::data_type("ABORT") {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            },
        )])
        .with_sender("GS"),
    ));
    let _ = crate::gse::armed_fixture_for_test(&state, &router);
    if state.topology_router.get().is_none() {
        state.topology_router.set(router.clone()).unwrap();
    }
    crate::telemetry_task::refresh_host_network_time(&router, get_current_timestamp_ms());
    state.set_local_flight_state(stage);
    for board in Board::ALL {
        heard(&state, *board, 0);
    }
    let (stop, receiver) = broadcast::channel(1);
    let task = tokio::spawn(safety_supervisor(state.clone(), router.clone(), receiver));
    let scene = Scene {
        state,
        router,
        aborts,
        stop,
        task,
    };
    scene.next_check(Board::ALL).await;
    scene
}

/// `board` was last heard `silent_ms` ago.
fn heard(state: &AppState, board: Board, silent_ms: u64) {
    let mut boards = state.board_status.lock().unwrap();
    let status = boards.get_mut(&board).unwrap();
    status.last_seen_ms = Some(get_current_timestamp_ms() - silent_ms);
    status.last_seen_model_ms = None;
    status.last_seen_instant =
        std::time::Instant::now().checked_sub(Duration::from_millis(silent_ms));
}

fn never_heard(state: &AppState, board: Board) {
    let mut boards = state.board_status.lock().unwrap();
    let status = boards.get_mut(&board).unwrap();
    status.last_seen_ms = None;
    status.last_seen_model_ms = None;
    status.last_seen_instant = None;
}

impl Scene {
    /// Runs `ms` while `fresh` is heard continuously; true when an ABORT
    /// (another than the `before` already counted) was sent.
    async fn aborts_within(&self, ms: u64, fresh: &[Board], before: usize) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(ms) {
            for board in fresh {
                heard(&self.state, *board, 0);
            }
            if self.aborts.load(Ordering::SeqCst) > before {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.aborts.load(Ordering::SeqCst) > before
    }
    /// Waits for the watch's next check while `fresh` is heard.
    async fn next_check(&self, fresh: &[Board]) {
        let before = self.state.gse.abort_watch_cycles_for_test();
        let start = std::time::Instant::now();
        while self.state.gse.abort_watch_cycles_for_test() == before {
            assert!(start.elapsed() < Duration::from_secs(5), "no check ran");
            for board in fresh {
                heard(&self.state, *board, 0);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    async fn end(self) {
        let _ = self.stop.send(());
        let _ = tokio::time::timeout(Duration::from_secs(3), self.task).await;
        drop(self.router);
    }
}

fn others(lost: &[Board]) -> Vec<Board> {
    Board::ALL
        .iter()
        .copied()
        .filter(|board| !lost.contains(board))
        .collect()
}

/// Normal: the Valve Board lost for longer than 12 s aborts, as AB, DAQ and
/// the Gateway already do (msg182 item 11).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_aborts_for_a_lost_valve_board() {
    crate::mode_suite!(Normal);
    if in_own_process("normal_aborts_for_a_lost_valve_board") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    heard(&scene.state, Board::ValveBoard, 13_000);
    let aborted = scene
        .aborts_within(3_000, &others(&[Board::ValveBoard]), 0)
        .await;
    scene.end().await;
    assert!(aborted, "a Valve Board lost for 13 s in Normal must abort");
}

/// Testing keeps the Valve Board a warning (approved for Normal only).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn testing_still_only_warns_for_a_lost_valve_board() {
    crate::mode_suite!(Testing);
    if in_own_process("testing_still_only_warns_for_a_lost_valve_board") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    heard(&scene.state, Board::ValveBoard, 13_000);
    let aborted = scene
        .aborts_within(2_500, &others(&[Board::ValveBoard]), 0)
        .await;
    scene.end().await;
    assert!(!aborted);
}

/// Test Fire, Idle and during a fill: AB, VB or the Gateway lost for 12 s
/// aborts (msg182 item 9). DAQ loss does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_fire_aborts_for_a_lost_control_board() {
    crate::mode_suite!(TestFire);
    if in_own_process("test_fire_aborts_for_a_lost_control_board") {
        return;
    }
    for (stage, board, expect) in [
        (FlightState::Idle, Board::ActuatorBoard, true),
        (FlightState::NitrousFill, Board::ValveBoard, true),
        (FlightState::Armed, Board::GatewayBoard, true),
        (FlightState::NitrousFill, Board::DaqBoard, false),
    ] {
        let scene = start_scene(stage).await;
        heard(&scene.state, board, 12_500);
        let aborted = scene.aborts_within(2_500, &others(&[board]), 0).await;
        scene.end().await;
        assert_eq!(aborted, expect, "{stage:?} {board:?}");
    }
}

/// Test Fire: 11 s of silence is not yet a loss (the boards decide at 10 s,
/// the station at 12 s), a board never heard is not lost, and from the Fire
/// commitment (the Launch press) on nothing aborts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_fire_waits_12_s_needs_contact_and_stops_at_launch() {
    crate::mode_suite!(TestFire);
    if in_own_process("test_fire_waits_12_s_needs_contact_and_stops_at_launch") {
        return;
    }
    let scene = start_scene(FlightState::NitrousFill).await;
    heard(&scene.state, Board::ActuatorBoard, 10_000);
    // Heard again before 12 s: no abort.
    assert!(
        !scene
            .aborts_within(1_200, &others(&[Board::ActuatorBoard]), 0)
            .await
    );
    heard(&scene.state, Board::ActuatorBoard, 0);
    assert!(!scene.aborts_within(1_500, Board::ALL, 0).await);
    scene.end().await;

    let scene = start_scene(FlightState::Idle).await;
    never_heard(&scene.state, Board::ValveBoard);
    assert!(
        !scene
            .aborts_within(2_500, &others(&[Board::ValveBoard]), 0)
            .await
    );
    scene.end().await;

    // The Fire commitment, as the Launch press records it before sending.
    let scene = start_scene(FlightState::Armed).await;
    let revision = crate::board_abort::capture_launch_revision_named(&scene.state, "Launch");
    let _attempt = crate::gse::record_fire_intent_for_pressed_launch(&scene.state, revision, None)
        .expect("the Fire commitment is recorded");
    heard(&scene.state, Board::ActuatorBoard, 13_000);
    assert!(
        !scene
            .aborts_within(2_500, &others(&[Board::ActuatorBoard]), 0)
            .await
    );
    scene.end().await;
}

/// After an automatic abort has been cleared the watch runs again: a board
/// heard again and then lost aborts again. A board silent since before the
/// restart is not lost until it has been heard (as after a station start).
async fn watch_restarts(lost: Board) {
    let scene = start_scene(FlightState::Idle).await;
    heard(&scene.state, lost, 13_000);
    assert!(
        scene.aborts_within(3_000, &others(&[lost]), 0).await,
        "first abort"
    );
    scene.state.gse.abort.settle();
    let first = scene.aborts.load(Ordering::SeqCst);
    // Clear GSE abort, as the operator does, with the lost board still away
    // and the Gateway silent since before the clear.
    heard(&scene.state, Board::GatewayBoard, 30_000);
    let fresh = others(&[lost, Board::GatewayBoard]);
    // The operator retries while the ABORT's delivery still holds the clear
    // (at most 5 s).
    let start = std::time::Instant::now();
    loop {
        match crate::gse::clear_ground_abort_for_test(&scene.state) {
            Ok(()) => break,
            Err(why) if start.elapsed() < Duration::from_secs(8) => {
                eprintln!("Clear GSE abort refused for now: {why}");
                scene.aborts_within(250, &fresh, first).await;
            }
            Err(why) => panic!("Clear GSE abort: {why}"),
        }
    }
    scene.state.set_local_flight_state(FlightState::Idle);
    assert!(
        !scene.aborts_within(2_000, &fresh, first).await,
        "a board silent since before the restart only warns"
    );
    // The lost board is heard again, then lost again.
    heard(&scene.state, lost, 0);
    assert!(!scene.aborts_within(1_500, &fresh, first).await);
    heard(&scene.state, lost, 13_000);
    let again = scene
        .aborts_within(4_000, &others(&[lost, Board::GatewayBoard]), first)
        .await;
    scene.end().await;
    assert!(
        again,
        "the watch must run again after the abort was cleared"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_watch_runs_again_after_a_cleared_abort() {
    crate::mode_suite!(Normal);
    if in_own_process("normal_watch_runs_again_after_a_cleared_abort") {
        return;
    }
    watch_restarts(Board::ActuatorBoard).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_fire_watch_runs_again_after_a_cleared_abort() {
    crate::mode_suite!(TestFire);
    if in_own_process("test_fire_watch_runs_again_after_a_cleared_abort") {
        return;
    }
    watch_restarts(Board::ValveBoard).await;
}

/// msg439: "one app going down should not abort the entire rocket". Apps,
/// viewers, streamers and stream managers are no boards: their silence never
/// counts. Only the board table is watched; a sender that is no board (an
/// app's network name) lands in network health, and the station's own
/// "Ground Station" entry is no board that can be lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_client_never_aborts() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_lost_client_never_aborts") {
        return;
    }
    let scene = start_scene(FlightState::NitrousFill).await;
    let long_ago = get_current_timestamp_ms() - 60_000;
    for client in ["@10.0.0.9:viewer", "APP", "STREAM_MANAGER", "WATCH"] {
        scene.state.mark_board_seen(client, long_ago);
        assert!(scene.state.board_from_network_sender(client).is_none());
    }
    heard(&scene.state, Board::GroundStation, 60_000);
    let aborted = scene
        .aborts_within(3_000, &others(&[Board::GroundStation]), 0)
        .await;
    scene.end().await;
    assert!(!aborted, "a client or the station itself is no lost board");
}

/// Review SHOULD 1: switching into Test Fire while a control board has been
/// gone for longer than 12 s gives no abort; the board only warns until it is
/// heard. Heard again and then silent for 13 s, it aborts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_into_test_fire_arms_only_boards_heard_lately() {
    crate::mode_suite!(Testing);
    if in_own_process("switching_into_test_fire_arms_only_boards_heard_lately") {
        return;
    }
    // Testing only warns for the Valve Board; it leaves.
    let scene = start_scene(FlightState::Idle).await;
    heard(&scene.state, Board::ValveBoard, 13_000);
    let fresh = others(&[Board::ValveBoard]);
    assert!(!scene.aborts_within(1_000, &fresh, 0).await);
    crate::runtime_mode::switch_to(crate::station_mode::Mode::TestFire, || Ok(()), |_| {})
        .expect("switch into Test Fire");
    assert!(
        !scene.aborts_within(3_000, &fresh, 0).await,
        "a board gone before the switch only warns"
    );
    heard(&scene.state, Board::ValveBoard, 0);
    scene.next_check(Board::ALL).await;
    scene.next_check(Board::ALL).await;
    heard(&scene.state, Board::ValveBoard, 13_000);
    let aborted = scene.aborts_within(3_000, &fresh, 0).await;
    scene.end().await;
    assert!(aborted, "heard after the switch and then lost, it aborts");
}

/// A saved launch journal (the test station's is in memory only and cannot
/// release), then Launch locked as by a real attempt.
fn lock_launch(state: &AppState) {
    let path = std::env::temp_dir().join(format!(
        "gs-lost-board-{:032x}.json",
        rand::random::<u128>()
    ));
    let now = get_current_timestamp_ms() as i64;
    let mut history = state.launch_history.lock().unwrap();
    *history = crate::launch_history::Store::open(path, false, None, now, 0).unwrap();
    history.inhibit_automatic_actions().unwrap();
}

/// Review LOW 7: a board that drops out while Launch is locked (the burn) is
/// not armed when the lock is released; it must be heard again first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn launch_lock_release_arms_only_boards_heard_since() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("launch_lock_release_arms_only_boards_heard_since") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    lock_launch(&scene.state);
    heard(&scene.state, Board::ActuatorBoard, 13_000);
    let fresh = others(&[Board::ActuatorBoard]);
    assert!(
        !scene.aborts_within(1_500, &fresh, 0).await,
        "Launch locked"
    );
    assert!(
        scene
            .state
            .launch_history
            .lock()
            .unwrap()
            .release_launch_lock()
            .unwrap()
    );
    assert!(
        !scene.aborts_within(3_000, &fresh, 0).await,
        "a board lost while Launch was locked only warns after the release"
    );
    heard(&scene.state, Board::ActuatorBoard, 0);
    scene.next_check(Board::ALL).await;
    heard(&scene.state, Board::ActuatorBoard, 13_000);
    let aborted = scene.aborts_within(3_000, &fresh, 0).await;
    scene.end().await;
    assert!(aborted, "heard after the release and then lost, it aborts");
}

/// Review LOW 8: a loss found while no abort can be claimed is never sent
/// later. A board lost while Launch is locked and back before the release is
/// not aborted for afterwards. (The arming rule already drops the board while
/// aborts are closed; `SafetyDispatch::Refused` clearing the pending abort is
/// the backstop for a claim that closes between the two.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_abort_is_dropped_when_the_board_returns() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_refused_abort_is_dropped_when_the_board_returns") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    lock_launch(&scene.state);
    heard(&scene.state, Board::ActuatorBoard, 13_000);
    let fresh = others(&[Board::ActuatorBoard]);
    // Several checks select the loss and have it refused.
    for _ in 0..3 {
        scene.next_check(&fresh).await;
    }
    heard(&scene.state, Board::ActuatorBoard, 0);
    scene.next_check(Board::ALL).await;
    scene
        .state
        .launch_history
        .lock()
        .unwrap()
        .release_launch_lock()
        .unwrap();
    let aborted = scene.aborts_within(3_000, Board::ALL, 0).await;
    scene.end().await;
    assert!(!aborted, "a refused abort must not be sent later");
}

/// Review LOW 8: an open reset (also one that failed and stays open) keeps
/// the watch off, in Test Fire without any abort before it. Once it has
/// ended the watch runs again, with the start rule: a board silent since
/// before only warns until it is heard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reset_keeps_the_watch_off_until_it_ends() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_reset_keeps_the_watch_off_until_it_ends") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    let barrier = &scene.state.operator_admission_barrier;
    barrier.store(77, Ordering::Release);
    heard(&scene.state, Board::ActuatorBoard, 13_000);
    let fresh = others(&[Board::ActuatorBoard]);
    assert!(
        !scene.aborts_within(3_000, &fresh, 0).await,
        "no abort while the reset is open"
    );
    barrier.store(0, Ordering::Release);
    assert!(
        !scene.aborts_within(2_000, &fresh, 0).await,
        "a board silent since before the reset ended only warns"
    );
    heard(&scene.state, Board::ActuatorBoard, 0);
    scene.next_check(Board::ALL).await;
    scene.next_check(Board::ALL).await;
    heard(&scene.state, Board::ActuatorBoard, 13_000);
    let aborted = scene.aborts_within(3_000, &fresh, 0).await;
    scene.end().await;
    assert!(aborted, "the watch runs again after the reset");
}

/// Review round 3 SHOULD A: the run before a mode switch notices it only at
/// its next check and stops there without deciding. A board heard at its last
/// check and silent for 11.8 s at the switch reaches the new run past 12 s; it
/// stays armed and its loss aborts, as it would have without the switch.
async fn a_switch_keeps_a_board_heard_at_the_last_check(target: crate::station_mode::Mode) {
    let scene = start_scene(FlightState::Idle).await;
    scene.next_check(Board::ALL).await;
    // The check's findings have been read; the old run waits for its next.
    scene.aborts_within(100, Board::ALL, 0).await;
    heard(&scene.state, Board::ActuatorBoard, 11_800);
    crate::runtime_mode::switch_to(target, || Ok(()), |_| {}).expect("switch");
    let aborted = scene
        .aborts_within(3_000, &others(&[Board::ActuatorBoard]), 0)
        .await;
    scene.end().await;
    assert!(
        aborted,
        "a board lost across the switch must abort in {target:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_from_normal_keeps_a_board_heard_at_the_last_check() {
    crate::mode_suite!(Normal);
    if in_own_process("a_switch_from_normal_keeps_a_board_heard_at_the_last_check") {
        return;
    }
    a_switch_keeps_a_board_heard_at_the_last_check(crate::station_mode::Mode::TestFire).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_from_test_fire_keeps_a_board_heard_at_the_last_check() {
    crate::mode_suite!(TestFire);
    if in_own_process("a_switch_from_test_fire_keeps_a_board_heard_at_the_last_check") {
        return;
    }
    a_switch_keeps_a_board_heard_at_the_last_check(crate::station_mode::Mode::Testing).await;
}

fn names_not_watched(state: &AppState, board: Board) -> bool {
    state.notifications_snapshot().iter().any(|note| {
        note.message
            .starts_with("Automatic abort is off until heard:")
            && note.message.contains(board.as_str())
    })
}

async fn notice_within(scene: &Scene, ms: u64, fresh: &[Board], board: Board, shown: bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_millis(ms) {
        if names_not_watched(&scene.state, board) == shown {
            return true;
        }
        scene.aborts_within(50, fresh, 0).await;
    }
    names_not_watched(&scene.state, board) == shown
}

/// Review round 3 SHOULD B: a board whose automatic abort is off (not heard
/// since the run started) is named in a persistent notice, in Normal as in
/// Test Fire, until it is heard; then the notice goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_boards_without_an_automatic_abort_are_named() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("the_boards_without_an_automatic_abort_are_named") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    let fresh = others(&[Board::ActuatorBoard]);
    assert!(notice_within(&scene, 1_000, Board::ALL, Board::ActuatorBoard, false).await);
    // Lost while a reset is open: not armed afterwards.
    let barrier = &scene.state.operator_admission_barrier;
    barrier.store(77, Ordering::Release);
    heard(&scene.state, Board::ActuatorBoard, 13_000);
    scene.aborts_within(1_500, &fresh, 0).await;
    barrier.store(0, Ordering::Release);
    assert!(
        notice_within(&scene, 3_000, &fresh, Board::ActuatorBoard, true).await,
        "the board without an automatic abort is named"
    );
    assert!(!names_not_watched(&scene.state, Board::ValveBoard));
    heard(&scene.state, Board::ActuatorBoard, 0);
    assert!(
        notice_within(&scene, 3_000, Board::ALL, Board::ActuatorBoard, false).await,
        "heard again, it is armed and no longer named"
    );
    scene.end().await;
}

/// Review round 3 LOW: with every board heard the check does not read the
/// launch journal, so a long journal write does not hold up the watch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_launch_journal_does_not_hold_up_the_watch() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_busy_launch_journal_does_not_hold_up_the_watch") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let holder = {
        let state = scene.state.clone();
        std::thread::spawn(move || {
            let _journal = state.launch_history.lock().unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(2_500));
        })
    };
    held_rx.recv().unwrap();
    let before = scene.state.gse.abort_watch_cycles_for_test();
    scene.aborts_within(2_000, Board::ALL, 0).await;
    let checks = scene.state.gse.abort_watch_cycles_for_test() - before;
    holder.join().unwrap();
    scene.end().await;
    assert!(
        checks >= 2,
        "only {checks} checks ran while the journal was held"
    );
}
