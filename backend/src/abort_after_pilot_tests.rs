//! No ABORT repeats once PILOT has opened (to-do 774/358).
use super::*;
use crate::telemetry_db::{LaunchClockKind, LaunchClockMsg};
use sedsnet::router::{EndpointHandler, NetworkVariablePermissions, RouterConfig};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

/// ENDED is one flag per process: a test that sets it runs again in a child
/// process of its own, so no other test sees it. True in the child.
pub(crate) fn in_child(name: &str) -> bool {
    const CHILD: &str = "GS_ABORT_AFTER_PILOT_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// A station whose own Aborted FLIGHT_STATE write is pending: RF owns
/// FLIGHT_STATE but hears nothing, so the write is never acknowledged.
pub(crate) fn pending_aborted_flight_state() -> (Arc<Router>, u64, impl Fn(usize)) {
    crate::telemetry_schema::initialize().unwrap();
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = |n: &Arc<AtomicU64>| {
        let n = n.clone();
        Box::new(move || n.load(Ordering::Relaxed)) as Box<dyn sedsnet::router::Clock + Send + Sync>
    };
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let gs = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        clock(&now),
    ));
    gs.enable_network_variable(ty, NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    let rf = Arc::new(Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_STATE"),
            |_| Ok(()),
        )])
        .with_sender("RF"),
        clock(&now),
    ));
    rf.enable_network_variable(ty, NetworkVariablePermissions::READ_ONLY)
        .unwrap();
    let deaf = Arc::new(AtomicBool::new(false));
    let (to_rf, to_gs) = (
        Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new())),
        Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new())),
    );
    let w = to_rf.clone();
    let gs_side = gs.add_side_packed("rocket_comms", move |b| {
        w.lock().unwrap().push(b.to_vec());
        Ok(())
    });
    let w = to_gs.clone();
    let rf_side = rf.add_side_packed("radio", move |b| {
        w.lock().unwrap().push(b.to_vec());
        Ok(())
    });
    let (g, r, d) = (gs.clone(), rf.clone(), deaf.clone());
    let pump = move |steps: usize| {
        for _ in 0..steps {
            now.fetch_add(10, Ordering::Relaxed);
            let _ = g.process_all_queues();
            let _ = r.process_all_queues();
            for b in std::mem::take(&mut *to_rf.lock().unwrap()) {
                if !d.load(Ordering::Relaxed) {
                    let _ = r.rx_packed_from_side(&b, rf_side);
                }
            }
            for b in std::mem::take(&mut *to_gs.lock().unwrap()) {
                let _ = g.rx_packed_from_side(&b, gs_side);
            }
        }
    };
    gs.announce_discovery().unwrap();
    rf.announce_discovery().unwrap();
    pump(100);
    deaf.store(true, Ordering::Relaxed);
    let own = sedsnet::packet::Packet::new(
        ty,
        &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
        "GS",
        1_767_225_600_000,
        Arc::from([crate::types::NetworkFlightState::Aborted as u8]),
    )
    .unwrap();
    gs.set_network_variable(own).unwrap();
    pump(5);
    let id = gs.own_network_variable(ty).unwrap().packet_id();
    (gs, id, pump)
}

fn pending(router: &Router, id: u64) -> bool {
    router
        .export_reliable_pending_stats()
        .iter()
        .any(|row| row.packet_id == id)
}

/// When PILOT becomes due the station's own pending Aborted FLIGHT_STATE
/// write is completed: SEDSnet sends it no more.
#[test]
fn the_pending_aborted_flight_state_is_dropped_at_pilot() {
    let _serial = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (gs, id, pump) = pending_aborted_flight_state();
    assert!(pending(&gs, id), "RF never acknowledged it");
    assert_eq!(
        drop_queued_aborted_flight_state(&gs, Some(id)),
        0,
        "a post-PILOT press's write is kept"
    );
    assert!(pending(&gs, id));
    assert_eq!(drop_queued_aborted_flight_state(&gs, None), 1);
    assert!(!pending(&gs, id), "completed: SEDSnet sends it no more");
    pump(200);
    assert!(!pending(&gs, id));
}

/// A press while PILOT is open is sent to every board and gets no sticky
/// radio copies; before PILOT it does.
#[test]
fn a_press_after_pilot_gets_no_sticky_radio_copies() {
    const NAME: &str = "abort_after_pilot::tests::a_press_after_pilot_gets_no_sticky_radio_copies";
    if !in_child(NAME) {
        return;
    }
    let resend = crate::manual_abort_resend::AbortResend::default();
    set_ended_for_test(false);
    resend.arm(
        1,
        crate::manual_abort_intent::WirePolicy::Untimed,
        None,
        crate::manual_abort_resend::send_mark_routed_for_test(),
    );
    assert_eq!(resend.active_resends(), Some(0), "before PILOT: armed");
    assert!(
        crate::comms::abort_sticky_owed(),
        "before PILOT: sticky copies"
    );
    let resend = crate::manual_abort_resend::AbortResend::default();
    crate::comms::set_abort_sticky_owed(false);
    set_ended_for_test(true);
    resend.arm(
        2,
        crate::manual_abort_intent::WirePolicy::Untimed,
        None,
        crate::manual_abort_resend::send_mark_routed_for_test(),
    );
    assert!(
        !crate::comms::abort_sticky_owed(),
        "after PILOT: no sticky copies"
    );
}

/// Rows 9 and 10 (and 5): once PILOT is open an Aborted FLIGHT_STATE is not
/// sent again, whatever asks for it (a write dropped behind an exhausted one,
/// the settle copy, the Abort re-send). Before PILOT it is.
#[test]
fn no_aborted_flight_state_is_resent_after_pilot() {
    const NAME: &str = "abort_after_pilot::tests::no_aborted_flight_state_is_resent_after_pilot";
    if !in_child(NAME) {
        return;
    }
    crate::telemetry_schema::initialize().unwrap();
    let ty = crate::telemetry_schema::data_type("FLIGHT_STATE");
    let gs = Router::new(RouterConfig::new([]).with_sender("GS"));
    gs.enable_network_variable(ty, NetworkVariablePermissions::READ_WRITE)
        .unwrap();
    let own = sedsnet::packet::Packet::new(
        ty,
        &[crate::telemetry_schema::endpoint("FLIGHT_STATE")],
        "GS",
        1_767_225_600_000,
        Arc::from([crate::types::NetworkFlightState::Aborted as u8]),
    )
    .unwrap();
    gs.set_network_variable(own).unwrap();
    set_ended_for_test(true);
    assert!(!crate::network_variables::resend_dropped_flight_state(&gs, &[u64::MAX]).unwrap());
    assert!(!crate::network_variables::resend_aborted_flight_state(&gs).unwrap());
    set_ended_for_test(false);
    assert!(
        crate::network_variables::resend_dropped_flight_state(&gs, &[u64::MAX]).unwrap(),
        "before PILOT the dropped Aborted value is sent again"
    );
    assert!(
        crate::network_variables::resend_aborted_flight_state(&gs).unwrap(),
        "before PILOT the Abort re-send sends it again"
    );
}

/// The station and four boards on one bus: FC, VB, AB and RF (which owns the
/// ABORT endpoint here). Each board records the operator ABORTs it receives.
struct Bay {
    gs: Arc<Router>,
    boards: Vec<(&'static str, Arc<Router>, Arc<std::sync::Mutex<Vec<u64>>>)>,
    pump: Box<dyn Fn()>,
}

fn bay() -> Bay {
    crate::telemetry_schema::initialize().unwrap();
    let gs = Arc::new(Router::new(RouterConfig::new([]).with_sender("GS")));
    let to_boards = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let to_gs = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let w = to_boards.clone();
    let gs_side = gs.add_side_packed("bus", move |b| {
        w.lock().unwrap().push(b.to_vec());
        Ok(())
    });
    let mut boards = Vec::new();
    for (name, endpoint) in [
        ("FC", "FLIGHT_CONTROLLER"),
        ("VB", "VALVE_BOARD"),
        ("AB", "ACTUATOR_BOARD"),
        ("RF", "ABORT"),
    ] {
        let got = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = got.clone();
        let board = Arc::new(Router::new(
            RouterConfig::new([EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint(endpoint),
                move |p| {
                    if p.data_type() == crate::telemetry_schema::data_type("ABORT")
                        && p.payload().starts_with(b"SEDS_MANUAL_ABORT_V1:")
                    {
                        seen.lock().unwrap().push(p.packet_id());
                    }
                    Ok(())
                },
            )])
            .with_sender(name),
        ));
        let w = to_gs.clone();
        board.add_side_packed("bus", move |b| {
            w.lock().unwrap().push(b.to_vec());
            Ok(())
        });
        boards.push((name, board, got));
    }
    let (g, b) = (
        gs.clone(),
        boards.iter().map(|(_, r, _)| r.clone()).collect::<Vec<_>>(),
    );
    let pump = Box::new(move || {
        let _ = g.process_all_queues();
        for r in &b {
            let _ = r.process_all_queues();
        }
        for bytes in std::mem::take(&mut *to_boards.lock().unwrap()) {
            for r in &b {
                let _ = r.rx_packed_from_side(&bytes, 0);
            }
        }
        for bytes in std::mem::take(&mut *to_gs.lock().unwrap()) {
            let _ = g.rx_packed_from_side(&bytes, gs_side);
        }
    });
    gs.announce_discovery().unwrap();
    for (_, r, _) in &boards {
        r.announce_discovery().unwrap();
    }
    for _ in 0..50 {
        pump();
    }
    Bay { gs, boards, pump }
}

/// Press ABORT the way the operator's request does and wait until every
/// board received a new operator ABORT. Returns the boards that did not.
fn press_reaches_every_board(state: &Arc<AppState>, bay: &Bay) -> Vec<&'static str> {
    let before: Vec<usize> = bay
        .boards
        .iter()
        .map(|(_, _, got)| got.lock().unwrap().len())
        .collect();
    state.manual_abort_intent.request();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        (bay.pump)();
        let missing: Vec<&'static str> = bay
            .boards
            .iter()
            .zip(&before)
            .filter(|((_, _, got), n)| got.lock().unwrap().len() <= **n)
            .map(|((name, _, _), _)| *name)
            .collect();
        if missing.is_empty() || std::time::Instant::now() > deadline {
            return missing;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Rylan: "manual abort should always get sent to all boards in any state".
/// An operator ABORT reaches FC, VB, AB and RF in Idle, fill, Armed, Launch,
/// flight, recovery and Aborted, and once PILOT is open (sent once there: no
/// re-send is armed for it).
#[tokio::test(flavor = "multi_thread")]
async fn a_manual_abort_reaches_every_board_in_every_state_and_after_pilot() {
    const NAME: &str = "abort_after_pilot::tests::a_manual_abort_reaches_every_board_in_every_state_and_after_pilot";
    if !in_child(NAME) {
        return;
    }
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let bay = bay();
    crate::manual_abort_publisher::spawn(state.clone(), bay.gs.clone()).unwrap();
    for phase in [
        FlightState::Idle,
        FlightState::NitrousFill,
        FlightState::Armed,
        FlightState::Launch,
        FlightState::InFlight,
        FlightState::Descent,
        FlightState::Landed,
        FlightState::Recovery,
        FlightState::Aborted,
    ] {
        state.set_preexisting_flight_state_for_test(phase);
        let missing = press_reaches_every_board(&state, &bay);
        assert!(missing.is_empty(), "{phase:?}: no ABORT at {missing:?}");
        assert!(
            !ended(),
            "{phase:?}: no Launch admitted, so PILOT is not open"
        );
    }
    // A Launch this station admitted and the VB's PILOT-open report: PILOT is
    // open, and the press still reaches every board (once, no sticky copies).
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &bay.gs);
    valve_reports_pilot_open(&state);
    watch(&state, &bay.gs);
    assert!(ended(), "PILOT reported open");
    let missing = press_reaches_every_board(&state, &bay);
    assert!(missing.is_empty(), "after PILOT: no ABORT at {missing:?}");
    assert!(ended(), "a press after PILOT does not end it");
    assert!(!crate::comms::abort_sticky_owed());
}

/// Admit a Launch the way launch admission does (its journal lock), after the
/// watch took its first look (a lock held then is a restored one).
fn admit_launch(state: &AppState, router: &Router) {
    watch(state, router);
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
}

/// The Valve Board reports PILOT open, through the station's report ingress.
fn valve_reports_pilot_open(state: &Arc<AppState>) {
    // A station whose GSE clock started under 1 ms ago (a test state built
    // just now) drops a report whose stamp is one wall-clock ms older than
    // its receipt; a running station's clock is never that young.
    state
        .gse
        .run_at_least_for_test(std::time::Duration::from_secs(1));
    let packet = sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("UMBILICAL_STATUS"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        crate::types::Board::ValveBoard.sender_id(),
        crate::telemetry_task::get_current_timestamp_ms(),
        Arc::from([
            crate::rocket_commands::ValveBoardCommands::PilotOpen as u8,
            1,
        ]),
    )
    .unwrap();
    crate::telemetry_task::apply_umbilical_status_at_ingress(state, &packet);
}

/// The FC reports `phase` in its own FLIGHT_STATE.
fn fc_reports(state: &AppState, phase: crate::types::FlightState) {
    crate::fc_phase::observe(
        state,
        phase as u8,
        crate::fc_phase::Source::FcFlightState,
        crate::telemetry_task::get_current_timestamp_ms() as i64,
    );
}

fn now_ms() -> i64 {
    crate::telemetry_task::procedure_clock::timestamp_ms()
}

fn arm_abort(state: &AppState) {
    state.abort_resend.arm(
        1,
        crate::manual_abort_intent::WirePolicy::Untimed,
        None,
        crate::manual_abort_resend::send_mark_routed_for_test(),
    );
}

/// Review BLOCKER 1: an operator ABORT at T-5 keeps every repeat when the
/// countdown runs past T0 (an Abort does not stop the launch clock) and PILOT
/// never opened.
#[tokio::test]
async fn an_abort_in_the_countdown_keeps_its_repeats_past_t0() {
    const NAME: &str =
        "abort_after_pilot::tests::an_abort_in_the_countdown_keeps_its_repeats_past_t0";
    if !in_child(NAME) {
        return;
    }
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, id, _pump) = pending_aborted_flight_state();
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    *state.launch_clock.lock().unwrap() = crate::state::launch_countdown_clock(now_ms() - 5_000);
    // ABORT at T-5.
    state.set_preexisting_flight_state_for_test(FlightState::Aborted);
    arm_abort(&state);
    watch(&state, &gs);
    assert!(!ended());
    // The clock runs on past T0, then reads T+.
    *state.launch_clock.lock().unwrap() = crate::state::launch_countdown_clock(now_ms() - 10_001);
    watch(&state, &gs);
    *state.launch_clock.lock().unwrap() = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(now_ms() - 30_000),
        duration_ms: None,
    };
    watch(&state, &gs);
    assert!(!ended(), "no PILOT evidence: repeats continue");
    assert_eq!(state.abort_resend.active_resends(), Some(0), "still armed");
    assert!(
        crate::comms::abort_sticky_owed(),
        "sticky radio copies stay"
    );
    assert!(
        pending(&gs, id),
        "the Aborted FLIGHT_STATE is still delivered"
    );
}

/// Review round 2 BLOCKER (rule a): ABORT pressed at T-1, the VB does not
/// get it in time and PILOT opens. Its fresh PILOT-open report counts while
/// the station reads Aborted: the repeats stop, so they cannot keep the FC
/// from firing the parachutes.
#[tokio::test]
async fn an_abort_the_valve_board_missed_at_t_minus_1_ends_at_its_pilot_report() {
    const NAME: &str = "abort_after_pilot::tests::an_abort_the_valve_board_missed_at_t_minus_1_ends_at_its_pilot_report";
    if !in_child(NAME) {
        return;
    }
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, id, _pump) = pending_aborted_flight_state();
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    *state.launch_clock.lock().unwrap() = crate::state::launch_countdown_clock(now_ms() - 9_000);
    // ABORT at T-1.
    state.set_preexisting_flight_state_for_test(FlightState::Aborted);
    arm_abort(&state);
    watch(&state, &gs);
    assert!(!ended(), "no evidence yet: full repeats");
    assert!(crate::comms::abort_sticky_owed());
    // The VB never got it: PILOT opens and it reports so.
    valve_reports_pilot_open(&state);
    watch(&state, &gs);
    assert!(ended(), "the VB's PILOT-open report counts while Aborted");
    assert_eq!(
        state.abort_resend.active_resends(),
        Some(0),
        "repeats stopped; kept only for one further send per board"
    );
    assert!(!crate::comms::abort_sticky_owed(), "no sticky radio copies");
    assert!(!pending(&gs, id), "queued Aborted FLIGHT_STATE dropped");
}

/// Rule (a) while Aborted: only the VB's PILOT-open report counts. An FC
/// that missed the ABORT can report flight while PILOT stayed shut (a
/// replay, a simulation), so its phase is no evidence then.
#[tokio::test]
async fn while_aborted_only_the_valve_board_report_counts() {
    const NAME: &str = "abort_after_pilot::tests::while_aborted_only_the_valve_board_report_counts";
    if !in_child(NAME) {
        return;
    }
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Normal);
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, _id, _pump) = pending_aborted_flight_state();
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    state.set_preexisting_flight_state_for_test(FlightState::Aborted);
    arm_abort(&state);
    watch(&state, &gs);
    assert!(!ended());
    fc_reports(&state, FlightState::Launch);
    fc_reports(&state, FlightState::Ascent);
    watch(&state, &gs);
    assert!(!ended(), "Aborted: the FC's flight phase is no evidence");
    assert_eq!(
        state.abort_resend.active_resends(),
        Some(0),
        "still repeating"
    );
    valve_reports_pilot_open(&state);
    watch(&state, &gs);
    assert!(ended(), "Aborted: the VB's PILOT-open report is");
    assert!(!crate::comms::abort_sticky_owed(), "its repeats stopped");
}

/// Review round 4 BLOCKER: in the integrated ground test the FC's IMU and
/// baro come from the SD replay after Launch, and the replayed liftoff comes
/// at about Launch + 10 s whether PILOT opened or not. ABORT at T-5, the VB
/// aborts (PILOT never opens), the FC missed it: its replayed Ascent is no
/// evidence, in Aborted or not. Only the VB's report counts.
#[tokio::test]
async fn in_the_integrated_ground_test_the_replayed_fc_flight_is_not_pilot() {
    const NAME: &str = "abort_after_pilot::tests::in_the_integrated_ground_test_the_replayed_fc_flight_is_not_pilot";
    if !in_child(NAME) {
        return;
    }
    let _mode = crate::runtime_mode::test_support::thread_mode(
        crate::station_mode::Mode::IntegratedGroundTest,
    );
    assert!(crate::runtime_mode::is_igt());
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, _id, _pump) = pending_aborted_flight_state();
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    // One time base (T-5 at the ABORT, T+0.1 at the replay's Ascent), however
    // long the steps between take.
    let base = now_ms();
    *state.launch_clock.lock().unwrap() = crate::state::launch_countdown_clock(base - 5_000);
    // ABORT at T-5; the FC reports Launch, then the replay's Ascent at T0.
    state.set_preexisting_flight_state_for_test(FlightState::Aborted);
    arm_abort(&state);
    fc_reports(&state, FlightState::Launch);
    *state.launch_clock.lock().unwrap() = crate::state::launch_countdown_clock(base - 10_100);
    fc_reports(&state, FlightState::Ascent);
    watch(&state, &gs);
    assert!(!ended(), "the replayed Ascent is no evidence");
    assert_eq!(
        state.abort_resend.active_resends(),
        Some(0),
        "FC/RF/PB repeats go on"
    );
    assert!(crate::comms::abort_sticky_owed());
    // Not Aborted either: in the IGT the FC's flight is never evidence.
    let state = crate::state::tests::test_app_state().await;
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    fc_reports(&state, FlightState::Launch);
    fc_reports(&state, FlightState::Ascent);
    watch(&state, &gs);
    assert!(!ended(), "the replayed flight is no evidence in Launch");
    valve_reports_pilot_open(&state);
    watch(&state, &gs);
    assert!(ended(), "the VB's real PILOT report is");
}

/// HITL with the replay on: the FC's flight comes from the replay, so only
/// the VB's report counts, even after a phase transition.
#[tokio::test]
async fn in_hitl_with_the_replay_the_fc_flight_is_not_pilot() {
    const NAME: &str =
        "abort_after_pilot::tests::in_hitl_with_the_replay_the_fc_flight_is_not_pilot";
    if !in_child(NAME) {
        return;
    }
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    state.igt.set_hitl_replay_for_test(true);
    let (gs, _id, _pump) = pending_aborted_flight_state();
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    fc_reports(&state, FlightState::Launch);
    fc_reports(&state, FlightState::Ascent);
    watch(&state, &gs);
    assert!(!ended(), "replayed flight after a transition: no evidence");
    valve_reports_pilot_open(&state);
    watch(&state, &gs);
    assert!(ended(), "the VB's report counts");
}

/// Review round 2 (HITL): a bench FC already in Ascent when the Launch is
/// admitted is no evidence; an FC seen out of flight after the lock and then
/// in flight is, and so is the VB's report.
#[tokio::test]
async fn in_hitl_a_bench_fc_already_in_ascent_is_not_pilot() {
    const NAME: &str =
        "abort_after_pilot::tests::in_hitl_a_bench_fc_already_in_ascent_is_not_pilot";
    if !in_child(NAME) {
        return;
    }
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Hitl);
    assert!(crate::runtime_mode::is_hitl());
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, _id, _pump) = pending_aborted_flight_state();
    settled_watch(&state, &gs);
    fc_reports(&state, FlightState::Ascent);
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    fc_reports(&state, FlightState::Ascent);
    settled_watch(&state, &gs);
    assert!(
        !ended(),
        "the FC was in Ascent before the lock: no transition"
    );
    state.set_preexisting_flight_state_for_test(FlightState::Aborted);
    fc_reports(&state, FlightState::Coast);
    settled_watch(&state, &gs);
    assert!(!ended(), "still no transition");
    // Out of flight after the lock, then in flight: a transition (the
    // station not Aborted: an FC phase never counts then).
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    fc_reports(&state, FlightState::Launch);
    fc_reports(&state, FlightState::Ascent);
    settled_watch(&state, &gs);
    assert!(ended(), "a transition seen after the lock");
    // The VB's report counts in HITL without one.
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    settled_watch(&state, &gs);
    assert!(!ended());
    let state = crate::state::tests::test_app_state().await;
    settled_watch(&state, &gs);
    fc_reports(&state, FlightState::Ascent);
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    valve_reports_pilot_open(&state);
    settled_watch(&state, &gs);
    assert!(ended(), "the VB reported PILOT open");
}

/// Review BLOCKER 2: the station's own T0 comes from its admission, also when
/// the VB never got or refused Launch. No PILOT report: not open.
#[tokio::test]
async fn a_launch_the_valve_board_never_took_is_not_pilot() {
    const NAME: &str = "abort_after_pilot::tests::a_launch_the_valve_board_never_took_is_not_pilot";
    if !in_child(NAME) {
        return;
    }
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, _id, _pump) = pending_aborted_flight_state();
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    *state.launch_clock.lock().unwrap() = crate::state::launch_countdown_clock(now_ms() - 25_000);
    watch(&state, &gs);
    assert!(!ended(), "past the station's T0, no VB report: not open");
    state.set_preexisting_flight_state_for_test(FlightState::Aborted);
    arm_abort(&state);
    watch(&state, &gs);
    assert!(!ended());
    assert_eq!(
        state.abort_resend.active_resends(),
        Some(0),
        "the Abort repeats"
    );
    assert!(crate::comms::abort_sticky_owed());
}

/// Review BLOCKER 3: a launch clock (and launch lock) restored from the
/// journal after a restart is no evidence for this process: a fill-time or
/// safing ABORT, and one with the restored lock and an FC report, repeat.
#[tokio::test]
async fn a_stale_clock_after_a_restart_keeps_repeats() {
    const NAME: &str = "abort_after_pilot::tests::a_stale_clock_after_a_restart_keeps_repeats";
    if !in_child(NAME) {
        return;
    }
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, _id, _pump) = pending_aborted_flight_state();
    // Restored: the old attempt's lock and its T+ clock.
    state
        .launch_history
        .lock()
        .unwrap()
        .inhibit_automatic_actions()
        .unwrap();
    *state.launch_clock.lock().unwrap() = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(now_ms() - 3_600_000),
        duration_ms: None,
    };
    // A fill-time Abort.
    state.set_preexisting_flight_state_for_test(FlightState::NitrousFill);
    watch(&state, &gs);
    assert!(!ended(), "stale clock: not open");
    state.set_preexisting_flight_state_for_test(FlightState::Aborted);
    arm_abort(&state);
    watch(&state, &gs);
    assert_eq!(
        state.abort_resend.active_resends(),
        Some(0),
        "the Abort repeats"
    );
    // The restored lock with a flight state and an FC flight report: still
    // not this process's attempt.
    state.set_preexisting_flight_state_for_test(FlightState::InFlight);
    fc_reports(&state, FlightState::Ascent);
    watch(&state, &gs);
    assert!(!ended(), "a restored Launch lock is not this attempt");
}

/// The VB's PILOT-open report for an admitted Launch stops every repeat at
/// once, before the station's own T0, and drops the pending Aborted
/// FLIGHT_STATE. The attempt ending (the station back in Idle) allows
/// repeats again.
#[tokio::test]
async fn a_pilot_open_report_stops_the_repeats() {
    const NAME: &str = "abort_after_pilot::tests::a_pilot_open_report_stops_the_repeats";
    if !in_child(NAME) {
        return;
    }
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, id, _pump) = pending_aborted_flight_state();
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    *state.launch_clock.lock().unwrap() = crate::state::launch_countdown_clock(now_ms() - 1_000);
    arm_abort(&state);
    watch(&state, &gs);
    assert!(!ended(), "T-9, no report");
    assert!(crate::comms::abort_sticky_owed());
    valve_reports_pilot_open(&state);
    watch(&state, &gs);
    assert!(ended(), "the VB reported PILOT open");
    assert_eq!(
        state.abort_resend.active_resends(),
        Some(0),
        "repeats stopped; kept only for one further send per board"
    );
    assert!(!crate::comms::abort_sticky_owed(), "no sticky radio copies");
    assert!(!pending(&gs, id), "queued Aborted FLIGHT_STATE dropped");
    // An operator ABORT now: the station reads Aborted, PILOT stays open.
    state.set_preexisting_flight_state_for_test(FlightState::Aborted);
    watch(&state, &gs);
    assert!(ended(), "Aborted after PILOT keeps it");
    // The attempt ended (Recover to Idle / Reset all boards).
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    watch(&state, &gs);
    assert!(!ended(), "the attempt ended: repeats are allowed again");
}

/// The FC reporting a flight phase counts like the VB's report, for an
/// admitted Launch only: an FC on the bench or in HITL reporting Ascent with
/// no admitted Launch is not PILOT.
#[tokio::test]
async fn an_fc_in_flight_without_an_admitted_launch_is_not_pilot() {
    const NAME: &str =
        "abort_after_pilot::tests::an_fc_in_flight_without_an_admitted_launch_is_not_pilot";
    if !in_child(NAME) {
        return;
    }
    // Outside HITL (HITL needs a phase transition after the lock).
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Normal);
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, _id, _pump) = pending_aborted_flight_state();
    watch(&state, &gs);
    // The bench: the station in Idle, the FC reports Ascent.
    fc_reports(&state, FlightState::Ascent);
    watch(&state, &gs);
    assert!(!ended(), "Idle, no Launch");
    // The station follows the FC into flight (T+ clock), still no Launch.
    state.set_preexisting_flight_state_for_test(FlightState::InFlight);
    fc_reports(&state, FlightState::Coast);
    watch(&state, &gs);
    assert!(!ended(), "no admitted Launch: not PILOT");
    state.set_preexisting_flight_state_for_test(FlightState::Aborted);
    arm_abort(&state);
    watch(&state, &gs);
    assert_eq!(
        state.abort_resend.active_resends(),
        Some(0),
        "the Abort repeats"
    );
    // An admitted Launch, then the FC in flight: PILOT open.
    let state = crate::state::tests::test_app_state().await;
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    fc_reports(&state, FlightState::Ascent);
    watch(&state, &gs);
    assert!(ended(), "the FC in flight after an admitted Launch");
}

/// Review SHOULD 7: in a test fire PILOT evidence counts the same during the
/// burn; once the stand is back to safing the attempt has ended and a
/// safing ABORT repeats again, also while the launch clock still reads T+.
#[tokio::test]
async fn a_post_fire_safing_abort_gets_repeats() {
    const NAME: &str = "abort_after_pilot::tests::a_post_fire_safing_abort_gets_repeats";
    if !in_child(NAME) {
        return;
    }
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, _id, _pump) = pending_aborted_flight_state();
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    *state.launch_clock.lock().unwrap() = crate::state::launch_countdown_clock(now_ms() - 10_500);
    valve_reports_pilot_open(&state);
    watch(&state, &gs);
    assert!(ended(), "during the burn");
    // After the burn the stand is rewound to safing (Armed, then Idle).
    *state.launch_clock.lock().unwrap() = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(now_ms() - 60_000),
        duration_ms: None,
    };
    state.set_preexisting_flight_state_for_test(FlightState::Armed);
    watch(&state, &gs);
    assert!(!ended(), "back to safing: the attempt ended");
    state.set_preexisting_flight_state_for_test(FlightState::Aborted);
    arm_abort(&state);
    watch(&state, &gs);
    assert!(!ended());
    assert_eq!(
        state.abort_resend.active_resends(),
        Some(0),
        "the safing Abort repeats"
    );
    assert!(crate::comms::abort_sticky_owed());
}

/// A busy read (a lock held across a journal write) keeps the previous
/// answer: before PILOT that is "not open", so a busy disk never suppresses
/// a repeat, and once open a busy read does not bring the repeats back.
#[tokio::test]
async fn a_busy_read_keeps_the_previous_answer() {
    const NAME: &str = "abort_after_pilot::tests::a_busy_read_keeps_the_previous_answer";
    if !in_child(NAME) {
        return;
    }
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, _id, _pump) = pending_aborted_flight_state();
    {
        let _busy = state.launch_history.lock().unwrap();
        assert_eq!(
            watch(&state, &gs),
            Some(false),
            "before Launch: not open, without waiting for the journal"
        );
    }
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    *state.launch_clock.lock().unwrap() = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(now_ms() - 1_000),
        duration_ms: None,
    };
    {
        let _busy = state.launch_history.lock().unwrap();
        assert_eq!(watch(&state, &gs), None, "busy");
        assert!(!ended(), "before PILOT a busy read stays not open");
    }
    valve_reports_pilot_open(&state);
    assert_eq!(watch(&state, &gs), Some(true));
    assert!(ended());
    {
        let _busy = state.launch_clock.lock().unwrap();
        assert_eq!(watch(&state, &gs), None, "launch clock busy");
        assert!(ended(), "a busy read keeps open");
    }
    {
        let _busy = state.launch_history.lock().unwrap();
        assert_eq!(watch(&state, &gs), None, "launch journal busy");
        assert!(ended(), "a busy read keeps open");
    }
    assert_eq!(watch(&state, &gs), Some(true));
    // Reset T-clock ends the attempt's evidence.
    *state.launch_clock.lock().unwrap() = LaunchClockMsg::idle();
    watch(&state, &gs);
    assert!(!ended(), "T-clock reset");
}

/// A press made before PILOT is not stripped when PILOT opens (Rylan:
/// "manual abort should always get sent to all boards in any state"): its
/// repeats stop and it keeps its one further delivery per board. An
/// operator press's Aborted FLIGHT_STATE write is never completed when
/// PILOT opens: it is PB's only path to that Abort.
#[tokio::test]
async fn a_press_before_pilot_keeps_its_one_delivery_and_its_flight_state() {
    const NAME: &str = "abort_after_pilot::tests::a_press_before_pilot_keeps_its_one_delivery_and_its_flight_state";
    if !in_child(NAME) {
        return;
    }
    use crate::manual_abort_resend::{AbortResend, SendMark};
    let wire = crate::manual_abort_intent::WirePolicy::Untimed;
    let press = AbortResend::default();
    press.arm(1, wire, None, SendMark::default());
    assert!(
        crate::comms::abort_sticky_owed(),
        "before PILOT: sticky copies"
    );
    press.end_after_pilot();
    assert_eq!(
        press.active_resends(),
        Some(0),
        "kept for its one further delivery per board"
    );
    assert!(!crate::comms::abort_sticky_owed(), "with no sticky copies");
    // The kept write survives PILOT opening.
    use crate::types::FlightState;
    let state = crate::state::tests::test_app_state().await;
    let (gs, id, _pump) = pending_aborted_flight_state();
    state.abort_resend.keep_flight_state(Some(id));
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    admit_launch(&state, &gs);
    valve_reports_pilot_open(&state);
    watch(&state, &gs);
    assert!(ended());
    assert!(
        pending(&gs, id),
        "a post-PILOT press's FLIGHT_STATE is kept"
    );
}

/// In a test fire the evidence lasts the longest planned burn at most: the
/// stand is safed after it, and its Aborts repeat again even if nobody moved
/// the station's state yet. A repeated report neither moves the window nor
/// reopens a spent one. A flight keeps it until the attempt ends.
#[tokio::test]
async fn a_test_fire_burn_ends_pilot_after_the_burn_window() {
    use crate::types::FlightState;
    let after_burn = std::time::Instant::now()
        + std::time::Duration::from_millis(
            crate::daq_input_health::BURN_WINDOW_AFTER_T0_MS as u64 + 1_000,
        );
    let admitted = || async {
        let state = crate::state::tests::test_app_state().await;
        assert_eq!(
            state
                .abort_resend
                .pilot
                .open(&state, std::time::Instant::now()),
            Some(false)
        );
        state.set_preexisting_flight_state_for_test(FlightState::Launch);
        state
            .launch_history
            .lock()
            .unwrap()
            .inhibit_automatic_actions()
            .unwrap();
        *state.launch_clock.lock().unwrap() =
            crate::state::launch_countdown_clock(now_ms() - 10_500);
        state
    };
    let state = admitted().await;
    let watch = &state.abort_resend.pilot;
    {
        let _mode =
            crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::TestFire);
        watch.note(&state, Evidence::ValvePilotOpen);
        let first = watch.seen_at_for_test();
        assert_eq!(watch.open(&state, std::time::Instant::now()), Some(true));
        std::thread::sleep(std::time::Duration::from_millis(5));
        watch.note(&state, Evidence::ValvePilotOpen);
        assert_eq!(
            watch.seen_at_for_test(),
            first,
            "a repeat keeps the first time"
        );
        assert_eq!(
            watch.open(&state, after_burn),
            Some(false),
            "after the burn"
        );
        assert_eq!(watch.evidence(), None, "dropped, not held");
        watch.note(&state, Evidence::ValvePilotOpen);
        assert_eq!(
            watch.open(&state, std::time::Instant::now()),
            Some(false),
            "a repeated report does not reopen a spent burn"
        );
    }
    let state = admitted().await;
    let watch = &state.abort_resend.pilot;
    let _mode = crate::runtime_mode::test_support::thread_mode(crate::station_mode::Mode::Normal);
    watch.note(&state, Evidence::FcInFlight);
    assert_eq!(
        watch.open(&state, after_burn),
        Some(true),
        "a flight keeps it"
    );
}

/// `watch` until a read is not busy: the service reads every 100 ms, so a
/// single busy read there is followed by another; a test that steps the
/// state once per read must not lose that step to a busy lock.
fn settled_watch(state: &AppState, router: &Router) {
    for _ in 0..200 {
        if watch(state, router).is_some() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("every PILOT read stayed busy");
}

/// A listening RRLS admits no Launch of its own: its attempt starts when it
/// saw the station's state move from before Launch into Launch or flight.
/// One that started in flight (a restart) never counts the evidence.
#[tokio::test]
async fn an_rrls_counts_pilot_from_the_launch_it_saw() {
    const NAME: &str = "abort_after_pilot::tests::an_rrls_counts_pilot_from_the_launch_it_saw";
    if !in_child(NAME) {
        return;
    }
    // SAFETY: this child process runs this one test on one thread.
    unsafe { std::env::set_var("GS_RRLS_ROLE", "rrls") };
    assert!(crate::rrls::is_rrls());
    use crate::types::FlightState;
    let (gs, _id, _pump) = pending_aborted_flight_state();
    // Started in flight (a restart): the evidence does not count.
    let state = crate::state::tests::test_app_state().await;
    state.set_preexisting_flight_state_for_test(FlightState::InFlight);
    settled_watch(&state, &gs);
    fc_reports(&state, FlightState::Ascent);
    settled_watch(&state, &gs);
    assert!(!ended(), "no Launch seen by this process");
    // Armed, then the primary's Launch.
    let state = crate::state::tests::test_app_state().await;
    state.set_preexisting_flight_state_for_test(FlightState::Armed);
    settled_watch(&state, &gs);
    state.set_preexisting_flight_state_for_test(FlightState::Launch);
    settled_watch(&state, &gs);
    assert!(!ended());
    valve_reports_pilot_open(&state);
    settled_watch(&state, &gs);
    assert!(
        ended(),
        "the VB reported PILOT open after the Launch it saw"
    );
    state.set_preexisting_flight_state_for_test(FlightState::Idle);
    settled_watch(&state, &gs);
    assert!(!ended(), "the attempt ended");
}

/// The integrated ground test is a ground firing like Test Fire: its PILOT
/// evidence lasts the longest planned burn. Decided when the evidence
/// arrived, not by the mode now.
#[tokio::test]
async fn an_integrated_ground_test_burn_ends_pilot_after_the_burn_window() {
    use crate::station_mode::Mode;
    use crate::types::FlightState;
    let after_burn = std::time::Instant::now()
        + std::time::Duration::from_millis(
            crate::daq_input_health::BURN_WINDOW_AFTER_T0_MS as u64 + 1_000,
        );
    let admitted = || async {
        let state = crate::state::tests::test_app_state().await;
        let _ = state
            .abort_resend
            .pilot
            .open(&state, std::time::Instant::now());
        state.set_preexisting_flight_state_for_test(FlightState::Launch);
        state
            .launch_history
            .lock()
            .unwrap()
            .inhibit_automatic_actions()
            .unwrap();
        state
    };
    // Evidence in the IGT, read later in another mode: the window applies.
    let state = admitted().await;
    {
        let _mode = crate::runtime_mode::test_support::thread_mode(Mode::IntegratedGroundTest);
        state
            .abort_resend
            .pilot
            .note(&state, Evidence::ValvePilotOpen);
        assert_eq!(
            state
                .abort_resend
                .pilot
                .open(&state, std::time::Instant::now()),
            Some(true),
            "during the burn"
        );
    }
    {
        let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Normal);
        assert_eq!(
            state.abort_resend.pilot.open(&state, after_burn),
            Some(false),
            "after the burn window, though the mode is Normal now"
        );
    }
    // Evidence in Normal, read later in the IGT: no window.
    let state = admitted().await;
    {
        let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Normal);
        state
            .abort_resend
            .pilot
            .note(&state, Evidence::ValvePilotOpen);
    }
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::IntegratedGroundTest);
    assert_eq!(
        state.abort_resend.pilot.open(&state, after_burn),
        Some(true),
        "a flight's evidence has no burn window"
    );
}
