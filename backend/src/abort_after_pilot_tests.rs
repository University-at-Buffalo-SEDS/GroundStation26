//! No ABORT repeats once PILOT is due (to-do 774/358).
use super::*;
use crate::telemetry_db::LaunchClockKind;
use sedsnet::router::{EndpointHandler, NetworkVariablePermissions, RouterConfig};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

/// ENDED is one flag per process: a test that sets it runs again in a child
/// process of its own, so no other test sees it. True in the child.
fn in_child(name: &str) -> bool {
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

fn t_minus(anchor_ms: i64) -> LaunchClockMsg {
    crate::state::launch_countdown_clock(anchor_ms)
}

/// PILOT is due at T0: the Valve Board's sequence report starts the 10 s
/// countdown, and its PILOT open report (or the FC in flight) moves the clock
/// to T+. Idle (no Launch, a cold flow, a reset clock) is never due.
#[test]
fn pilot_is_due_from_t0_on_the_launch_clock() {
    assert!(!pilot_due(&LaunchClockMsg::idle(), i64::MAX));
    let clock = t_minus(1_000);
    assert!(!pilot_due(&clock, 1_000), "countdown start");
    assert!(!pilot_due(&clock, 10_999), "1 ms before T0");
    assert!(pilot_due(&clock, 11_000), "T0");
    let t_plus = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(5_000),
        duration_ms: None,
    };
    assert!(pilot_due(&t_plus, 5_000), "PILOT reported open");
}

/// A station whose own Aborted FLIGHT_STATE write is pending: RF owns
/// FLIGHT_STATE but hears nothing, so the write is never acknowledged.
fn pending_aborted_flight_state() -> (Arc<Router>, u64, impl Fn(usize)) {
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
    assert_eq!(drop_queued_aborted_flight_state(&gs), 1);
    assert!(!pending(&gs, id), "completed: SEDSnet sends it no more");
    pump(200);
    assert!(!pending(&gs, id));
}

/// The launch clock decides, read every pass: before T0 nothing changes (the
/// re-send stays armed, the write stays pending); at T0 every repeat stops
/// and the pending Aborted FLIGHT_STATE is dropped; a T-clock reset allows
/// repeats again.
#[tokio::test]
async fn the_station_stops_repeating_when_its_launch_clock_reaches_t0() {
    const NAME: &str =
        "abort_after_pilot::tests::the_station_stops_repeating_when_its_launch_clock_reaches_t0";
    if !in_child(NAME) {
        return;
    }
    let state = crate::state::tests::test_app_state().await;
    let (gs, id, _pump) = pending_aborted_flight_state();
    let now = crate::telemetry_task::procedure_clock::timestamp_ms();
    state.abort_resend.arm(
        1,
        crate::manual_abort_intent::WirePolicy::Untimed,
        None,
        crate::manual_abort_resend::send_mark_routed_for_test(),
    );
    // Before T0 (the countdown has 5 s to go): nothing changes.
    *state.launch_clock.lock().unwrap() = t_minus(now - 5_000);
    watch(&state, &gs);
    assert!(!ended());
    assert_eq!(state.abort_resend.active_resends(), Some(0));
    assert!(crate::comms::abort_sticky_owed());
    assert!(pending(&gs, id));
    // T0 passed.
    *state.launch_clock.lock().unwrap() = t_minus(now - 10_001);
    watch(&state, &gs);
    assert!(ended());
    assert_eq!(state.abort_resend.active_resends(), None, "re-send stopped");
    assert!(!crate::comms::abort_sticky_owed(), "no sticky radio copies");
    assert!(!pending(&gs, id), "queued Aborted FLIGHT_STATE dropped");
    // A T-clock reset (Reset all boards): repeats are allowed again.
    *state.launch_clock.lock().unwrap() = LaunchClockMsg::idle();
    watch(&state, &gs);
    assert!(!ended());
}

/// A press after PILOT is due is sent (the caller queues it) and is never
/// armed for re-sending: no re-send, no sticky radio copies.
#[test]
fn a_press_after_pilot_is_not_armed_for_repeats() {
    const NAME: &str = "abort_after_pilot::tests::a_press_after_pilot_is_not_armed_for_repeats";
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
    let resend = crate::manual_abort_resend::AbortResend::default();
    crate::comms::set_abort_sticky_owed(false);
    set_ended_for_test(true);
    resend.arm(
        2,
        crate::manual_abort_intent::WirePolicy::Untimed,
        None,
        crate::manual_abort_resend::send_mark_routed_for_test(),
    );
    assert_eq!(resend.active_resends(), None, "after PILOT: not armed");
    assert!(!crate::comms::abort_sticky_owed());
}

/// Rows 9 and 10 (and 5): once PILOT is due an Aborted FLIGHT_STATE is not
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
/// flight, recovery and Aborted, and once PILOT is due (sent once there: no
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
        // The FC in flight moves the launch clock to T+: PILOT is due from
        // there on, and a press is sent once, with no re-send armed.
        if ended() {
            assert_eq!(
                state.abort_resend.active_resends(),
                None,
                "{phase:?}: after PILOT the press is sent once"
            );
        }
    }
    assert!(ended(), "the flight states put the launch clock past T0");
    // PILOT reported open on a fresh clock: the press still reaches every board.
    *state.launch_clock.lock().unwrap() = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(crate::telemetry_task::procedure_clock::timestamp_ms() - 1_000),
        duration_ms: None,
    };
    let missing = press_reaches_every_board(&state, &bay);
    assert!(missing.is_empty(), "after PILOT: no ABORT at {missing:?}");
    assert_eq!(state.abort_resend.active_resends(), None);
}
