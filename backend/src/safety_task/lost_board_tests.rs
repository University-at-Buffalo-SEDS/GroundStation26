//! The lost-board watch with the station's own supervisor: the Valve Board
//! in Normal (to-do 216), Test Fire's watch of AB, VB and the Gateway before
//! the Fire commitment (212), the watch running again after an automatic
//! abort has ended (167), no abort for a lost client (msg439), and the
//! pre-launch / post-launch rule (`armed`): before a launch every board heard
//! since the station started can be lost; one that goes down from the Launch
//! press on only warns until it is heard again.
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
    /// As `aborts_within`, but returns how long the ABORT took and how many
    /// watch checks ran meanwhile (None: no ABORT within `ms`).
    async fn abort_latency(
        &self,
        ms: u64,
        fresh: &[Board],
        before: usize,
    ) -> Option<(Duration, usize)> {
        let start = std::time::Instant::now();
        let cycles = self.state.gse.abort_watch_cycles_for_test();
        self.aborts_within(ms, fresh, before).await.then(|| {
            (
                start.elapsed(),
                self.state.gse.abort_watch_cycles_for_test() - cycles,
            )
        })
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

/// Clear GSE abort as the operator does, retrying while the ABORT's delivery
/// still holds the clear (at most 5 s); the station is back in Idle.
async fn clear_gse_abort(scene: &Scene, fresh: &[Board], before: usize) {
    let start = std::time::Instant::now();
    loop {
        match crate::gse::clear_ground_abort_for_test(&scene.state) {
            Ok(()) => break,
            Err(why) if start.elapsed() < Duration::from_secs(8) => {
                eprintln!("Clear GSE abort refused for now: {why}");
                scene.aborts_within(250, fresh, before).await;
            }
            Err(why) => panic!("Clear GSE abort: {why}"),
        }
    }
    scene.state.set_local_flight_state(FlightState::Idle);
}

/// After this watch's own automatic abort has been cleared it runs again: a
/// board heard again and then lost aborts again. A board silent at the
/// restart is not lost until it has been heard, so the clear does not repeat
/// the abort at once (to-do 167).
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
    clear_gse_abort(&scene, &fresh, first).await;
    assert!(
        !scene.aborts_within(2_000, &fresh, first).await,
        "a board silent since before the restart only warns"
    );
    // The lost board is heard again, then lost again.
    heard(&scene.state, lost, 0);
    assert!(!scene.aborts_within(1_500, &fresh, first).await);
    heard(&scene.state, lost, 13_000);
    // Returns at the abort; latency is asserted below.
    let again = scene
        .abort_latency(15_000, &others(&[lost, Board::GatewayBoard]), first)
        .await;
    scene.end().await;
    let (took, checks) = again.expect("the watch must run again after the abort was cleared");
    assert_latency("restart", took, checks, RESTART_LATENCY);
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
/// Round 5 SHOULD 1: after this watch's own abort is cleared, a different
/// board, last heard 2 s before the restart and dying at that moment, is
/// still watched: only boards already offline at the restart are left out.
async fn a_board_dying_at_the_clear_aborts(lost: Board) {
    let scene = start_scene(FlightState::Idle).await;
    heard(&scene.state, lost, 13_000);
    assert!(
        scene.aborts_within(3_000, &others(&[lost]), 0).await,
        "first abort"
    );
    scene.state.gse.abort.settle();
    let first = scene.aborts.load(Ordering::SeqCst);
    let fresh = others(&[lost, Board::GatewayBoard]);
    clear_gse_abort(&scene, &others(&[lost]), first).await;
    heard(&scene.state, Board::GatewayBoard, 2_000);
    // Returns at the abort; latency is asserted below.
    let aborted = scene.abort_latency(30_000, &fresh, first).await;
    scene.end().await;
    let (took, checks) = aborted.expect("a board heard at the restart and lost then aborts");
    assert_latency("dying", took, checks, DYING_LATENCY);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_a_board_dying_at_the_clear_aborts() {
    crate::mode_suite!(Normal);
    if in_own_process("normal_a_board_dying_at_the_clear_aborts") {
        return;
    }
    a_board_dying_at_the_clear_aborts(Board::ValveBoard).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_fire_a_board_dying_at_the_clear_aborts() {
    crate::mode_suite!(TestFire);
    if in_own_process("test_fire_a_board_dying_at_the_clear_aborts") {
        return;
    }
    a_board_dying_at_the_clear_aborts(Board::ActuatorBoard).await;
}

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

/// Round 4 (a): a board heard earlier and silent for longer than 12 s when the
/// station switches into Test Fire is lost: the switch aborts for it (before
/// a launch every board heard since the station started counts).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_into_test_fire_aborts_for_a_board_lost_earlier() {
    crate::mode_suite!(Testing);
    if in_own_process("a_switch_into_test_fire_aborts_for_a_board_lost_earlier") {
        return;
    }
    // Testing only warns for the Valve Board; it leaves.
    let scene = start_scene(FlightState::Idle).await;
    heard(&scene.state, Board::ValveBoard, 13_000);
    let fresh = others(&[Board::ValveBoard]);
    assert!(!scene.aborts_within(1_000, &fresh, 0).await);
    crate::runtime_mode::switch_to(crate::station_mode::Mode::TestFire, || Ok(()), |_| {})
        .expect("switch into Test Fire");
    let aborted = scene.aborts_within(3_000, &fresh, 0).await;
    scene.end().await;
    assert!(
        aborted,
        "a board lost before the switch aborts in Test Fire"
    );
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

/// Round 4 (b), round 5 LOW: a board that goes down while Launch is locked
/// (the burn) only warns, also once the lock is released after the burn and
/// the next attempt is prepared; the notice names it then too. Heard again,
/// it is watched again and its loss aborts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_board_lost_after_launch_only_warns_after_the_release() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_board_lost_after_launch_only_warns_after_the_release") {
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
    assert_eq!(
        crate::gse::launch_happened(&scene.state),
        Some(false),
        "pre-launch again"
    );
    assert!(
        names_offline_since_launch(&scene.state, Board::ActuatorBoard),
        "named before the next attempt"
    );
    heard(&scene.state, Board::ActuatorBoard, 0);
    scene.next_check(Board::ALL).await;
    assert!(
        notice_within(&scene, 2_000, Board::ALL, Board::ActuatorBoard, false).await,
        "heard again, no longer named"
    );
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

/// Round 4 (c): a board lost while a reset is open (also one that failed and
/// stays open) gives no abort while it is open, and aborts once it has
/// ended, before a launch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_board_lost_during_a_reset_aborts_once_it_ends() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_board_lost_during_a_reset_aborts_once_it_ends") {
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
    let aborted = scene.aborts_within(3_000, &fresh, 0).await;
    scene.end().await;
    assert!(aborted, "the board lost during the reset aborts after it");
}

/// Round 4: a board lost while another automatic abort is latched aborts
/// once that abort has been cleared, before a launch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_board_lost_during_another_abort_aborts_once_it_is_cleared() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_board_lost_during_another_abort_aborts_once_it_is_cleared") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    let claim = crate::gse::claim_automatic_abort(&scene.state).expect("another abort");
    drop(claim);
    scene.state.gse.abort.settle();
    heard(&scene.state, Board::ActuatorBoard, 13_000);
    let fresh = others(&[Board::ActuatorBoard]);
    assert!(!scene.aborts_within(2_000, &fresh, 0).await, "latched");
    let before = scene.aborts.load(Ordering::SeqCst);
    clear_gse_abort(&scene, &fresh, before).await;
    let aborted = scene.aborts_within(4_000, &fresh, before).await;
    scene.end().await;
    assert!(
        aborted,
        "the board lost during the other abort aborts after it"
    );
}

/// Round 4 (d): a board never heard since the station started is not lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_board_never_heard_is_not_lost() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_board_never_heard_is_not_lost") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    never_heard(&scene.state, Board::ActuatorBoard);
    let aborted = scene
        .aborts_within(3_000, &others(&[Board::ActuatorBoard]), 0)
        .await;
    scene.end().await;
    assert!(!aborted, "a board never heard is not lost");
}

/// Review round 3 SHOULD A: the run before a mode switch notices it only at
/// its next check and stops there without deciding. A board silent for 11.8 s
/// at the switch reaches the new run past 12 s; its loss still aborts.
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

fn names_offline_since_launch(state: &AppState, board: Board) -> bool {
    state.notifications_snapshot().iter().any(|note| {
        note.message
            .starts_with("Board offline since the launch: automatic abort off until heard:")
            && note.message.contains(board.as_str())
    })
}

async fn notice_within(scene: &Scene, ms: u64, fresh: &[Board], board: Board, shown: bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_millis(ms) {
        if names_offline_since_launch(&scene.state, board) == shown {
            return true;
        }
        scene.aborts_within(50, fresh, 0).await;
    }
    names_offline_since_launch(&scene.state, board) == shown
}

/// A board that went down after a launch is named in a persistent notice
/// (its automatic abort is off, warning only), while Launch is locked and
/// after the release, until it is heard again; then the notice goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_board_lost_after_launch_is_named() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_board_lost_after_launch_is_named") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    let fresh = others(&[Board::ActuatorBoard]);
    assert!(notice_within(&scene, 1_000, Board::ALL, Board::ActuatorBoard, false).await);
    lock_launch(&scene.state);
    heard(&scene.state, Board::ActuatorBoard, 13_000);
    assert!(
        notice_within(&scene, 3_000, &fresh, Board::ActuatorBoard, true).await,
        "named while Launch is locked"
    );
    assert!(!names_offline_since_launch(&scene.state, Board::ValveBoard));
    scene
        .state
        .launch_history
        .lock()
        .unwrap()
        .release_launch_lock()
        .unwrap();
    scene.aborts_within(1_000, &fresh, 0).await;
    assert!(
        names_offline_since_launch(&scene.state, Board::ActuatorBoard),
        "still named after the release"
    );
    heard(&scene.state, Board::ActuatorBoard, 0);
    let gone = notice_within(&scene, 3_000, Board::ALL, Board::ActuatorBoard, false).await;
    let aborts = scene.aborts.load(Ordering::SeqCst);
    scene.end().await;
    assert!(gone, "heard again, it is no longer named");
    assert_eq!(aborts, 0);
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

/// Follow-up LOW 1: a board that passes 12 s while a Launch is pending which
/// is then undone (none of its packets was taken) is lost like before the
/// press: the undo removes it from the boards that went down after a launch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_board_lost_during_an_undone_launch_aborts() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_board_lost_during_an_undone_launch_aborts") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    heard(&scene.state, Board::ActuatorBoard, 11_000);
    lock_launch(&scene.state);
    let mark = scene
        .state
        .launch_history
        .lock()
        .unwrap()
        .launch_attempt_mark();
    let fresh = others(&[Board::ActuatorBoard]);
    assert!(
        !scene.aborts_within(2_000, &fresh, 0).await,
        "Launch pending"
    );
    let pending = scene
        .state
        .launch_history
        .lock()
        .unwrap()
        .undo_unsent_launch(
            mark,
            crate::launch_history::UndoneLaunch {
                utc_ms: get_current_timestamp_ms(),
                mode: crate::station_mode::local_mode(),
                packets: 3,
                reason: "nothing was taken".into(),
            },
        )
        .unwrap();
    if let Some((writer, ticket)) = pending {
        writer.wait(ticket).unwrap();
    }
    let aborted = scene.aborts_within(3_000, &fresh, 0).await;
    scene.end().await;
    assert!(
        aborted,
        "after the undo the board is lost as before the press"
    );
}

/// Follow-up LOW 2 (msg441): after this watch's own abort, a mode switch
/// watches every board heard again, also the one still silent: once the
/// abort is cleared in the new mode, its loss aborts there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mode_switch_after_an_own_abort_watches_every_board() {
    crate::mode_suite!(Normal);
    if in_own_process("a_mode_switch_after_an_own_abort_watches_every_board") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    heard(&scene.state, Board::ActuatorBoard, 13_000);
    let fresh = others(&[Board::ActuatorBoard]);
    assert!(scene.aborts_within(3_000, &fresh, 0).await, "first abort");
    scene.state.gse.abort.settle();
    let first = scene.aborts.load(Ordering::SeqCst);
    // The run has ended after its abort (no check for 1.5 s): the supervisor
    // now waits for the abort to end, and the switch comes in that wait.
    let mut cycles = scene.state.gse.abort_watch_cycles_for_test();
    let mut still = std::time::Instant::now();
    while still.elapsed() < Duration::from_millis(1_500) {
        scene.aborts_within(100, &fresh, first).await;
        let now = scene.state.gse.abort_watch_cycles_for_test();
        if now != cycles {
            cycles = now;
            still = std::time::Instant::now();
        }
    }
    crate::runtime_mode::switch_to(crate::station_mode::Mode::TestFire, || Ok(()), |_| {})
        .expect("switch into Test Fire");
    scene.aborts_within(500, &fresh, first).await;
    clear_gse_abort(&scene, &fresh, first).await;
    let aborted = scene.aborts_within(4_000, &fresh, first).await;
    scene.end().await;
    assert!(
        aborted,
        "the board still silent is watched after the switch"
    );
}

/// Every board's wall time is `wall_ms` old and its monotonic time `silent_ms`.
fn heard_with_wall(state: &AppState, board: Board, wall_ms: u64, silent_ms: u64) {
    let mut boards = state.board_status.lock().unwrap();
    let status = boards.get_mut(&board).unwrap();
    status.last_seen_ms = Some(get_current_timestamp_ms() - wall_ms);
    status.last_seen_model_ms = None;
    status.last_seen_instant =
        std::time::Instant::now().checked_sub(Duration::from_millis(silent_ms));
}

/// Follow-up LOW 3: board ages are monotonic. A forward wall-clock step of
/// 30 s (every board heard on time, its wall time 30 s old) aborts nothing;
/// a board really silent for 13 s still aborts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wall_clock_step_does_not_abort_but_real_silence_does() {
    crate::mode_suite!(Normal, TestFire);
    if in_own_process("a_wall_clock_step_does_not_abort_but_real_silence_does") {
        return;
    }
    let scene = start_scene(FlightState::Idle).await;
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        for board in Board::ALL {
            heard_with_wall(&scene.state, *board, 30_000, 0);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let stepped = scene.aborts.load(Ordering::SeqCst);
    let start = std::time::Instant::now();
    heard_with_wall(&scene.state, Board::ActuatorBoard, 43_000, 13_000);
    while start.elapsed() < Duration::from_secs(3) && scene.aborts.load(Ordering::SeqCst) == 0 {
        for board in others(&[Board::ActuatorBoard]) {
            heard_with_wall(&scene.state, board, 30_000, 0);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let aborts = scene.aborts.load(Ordering::SeqCst);
    scene.end().await;
    assert_eq!(stepped, 0, "a wall-clock step is not a lost board");
    assert!(aborts > 0, "a board silent for 13 s still aborts");
}

/// How fast the restarted watch must abort: (wall time, watch checks run
/// meanwhile). The waits above are longer so a slow abort is reported with
/// its latency instead of as never. Measured on an idle host: the restart
/// case aborts in ~0.1 s (0 checks), the dying case in ~10.2 s (19 checks,
/// one per ~0.5 s: GW heard 2 s before the clear, 6 s trigger). The check
/// count catches a watch that decides late while it keeps checking,
/// whatever the host load (one deciding at ~28 s makes ~56 checks); the
/// wall bound catches a watch whose checks themselves slow down, with room
/// for a loaded host on the dying case.
const RESTART_LATENCY: (Duration, usize) = (Duration::from_secs(4), 4);
const DYING_LATENCY: (Duration, usize) = (Duration::from_secs(25), 24);

fn assert_latency(what: &str, took: Duration, checks: usize, bound: (Duration, usize)) {
    assert!(
        took <= bound.0 && checks <= bound.1,
        "{what}: the abort took {took:?} and {checks} watch checks (bound {bound:?})"
    );
}
