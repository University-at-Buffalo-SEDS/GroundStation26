//! Launch gate (to-do 297): what the station does from a Launch press on,
//! written as `LAUNCH_GATE|...` lines. `scripts/launch_gate.py` copies this
//! same file into another version of the station (the old base cfc98f99,
//! current dev, a branch), runs it there and compares the traces. The file
//! uses only test seams that exist in every compared version; keep it so.
//!
//! Each case runs in its own process (as the other Launch tests do) with the
//! production Launch handlers, an actual SDK router with warm ignition-pair
//! peers, and the safety supervisor running as at the station. Recorded:
//!
//! - every packet the station writes on the umbilical side from the press on
//!   (time since the press, type, sender, endpoints, payload; the stamp is
//!   left out, being the clock);
//! - the station's notifications in order (acceptance and refusals);
//! - the station's state at fixed points: Launch and Abort indicators, flight
//!   state, T-clock, and which operator commands the action policy allows;
//! - after the press: the Valve Board's sequence status starts the T-clock,
//!   then the control boards go silent and a board reports GENERIC_ERROR every
//!   half second for longer than any lost-board limit. No automatic ABORT may
//!   follow (no automatic abort after Launch).
//! - a press while the Valve Board has been silent for 11.5 s and stays
//!   silent: the lost-board limit (12 s) passes while the press is admitted
//!   (recording start, preflight, the Fire record). No automatic ABORT may
//!   follow.
//!
//! The peers answer the readiness queries before the press. After it they take
//! no further part (their acknowledgements are not simulated), so the station
//! sees its Launch go out with no board answer; SEDSnet's own retransmissions
//! to them go to their sides, not to the traced one.
//!
//! No hardware, serial port or board is used.
use super::*;
use std::time::Instant;

const TAG: &str = "LAUNCH_GATE";

/// Operator commands whose availability is part of the trace.
const ALLOWED: [(&str, TelemetryCommand); 9] = [
    ("Launch", TelemetryCommand::Launch),
    ("Abort", TelemetryCommand::Abort),
    ("Igniter", TelemetryCommand::Igniter),
    ("Pilot", TelemetryCommand::Pilot),
    ("Dump", TelemetryCommand::Dump),
    ("Vent", TelemetryCommand::NormallyOpen),
    ("Nitrogen", TelemetryCommand::Nitrogen),
    ("Nitrous", TelemetryCommand::Nitrous),
    ("CancelFill", TelemetryCommand::CancelFill),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    /// Accepted Launch, a second press, the T-clock, then lost boards and
    /// board errors after the Launch.
    Accepted,
    /// The Vent valve is reported open: the press is refused.
    RefusedVentOpen,
    /// An automatic abort is latched: the press is refused.
    RefusedAfterAutomaticAbort,
    /// The Valve Board has been silent for 11.5 s at the press and stays
    /// silent: a lost-board watch crosses 12 s during the admission.
    ValveBoardNearLimit,
}

/// Valve Board silence at the press in [`Case::ValveBoardNearLimit`].
const NEAR_LIMIT_MS: u64 = 11_500;

/// `board` was last heard `silent_ms` ago.
fn silent_for(state: &AppState, board: Board, silent_ms: u64) {
    let mut boards = state.board_status.lock().unwrap();
    let status = boards.get_mut(&board).unwrap();
    status.last_seen_ms = Some(get_current_timestamp_ms() - silent_ms);
    status.last_seen_model_ms = None;
    status.last_seen_instant = Instant::now().checked_sub(Duration::from_millis(silent_ms));
}

struct Rig {
    state: Arc<AppState>,
    router: Arc<Router>,
    written: Arc<Mutex<Vec<(Instant, Vec<u8>)>>>,
    peers: crate::ignition_pair::fixture::Peers,
}

/// The armed fixtures the other Launch suites use, plus one side that keeps
/// what the station writes. It takes no part in reliable delivery, so each
/// station send shows once and SDK retransmissions do not.
async fn rig() -> Rig {
    let state = crate::state::tests::test_app_state().await;
    let written = Arc::new(Mutex::new(Vec::new()));
    let keep = written.clone();
    let router = if crate::runtime_mode::is_test_fire() {
        Router::new(
            sedsnet::router::RouterConfig::new([crate::ignition_pair::fixture::handler(
                &state,
                |_| Ok(()),
            )])
            .with_sender("GS"),
        )
    } else {
        Router::new(sedsnet::router::RouterConfig::new([
            crate::ignition_pair::fixture::handler(&state, |_| Ok(())),
        ]))
    };
    let router = Arc::new(router);
    let side = router.add_side_packed_with_options(
        "umbilical_comms",
        move |wire| {
            keep.lock().unwrap().push((Instant::now(), wire.to_vec()));
            Ok(())
        },
        sedsnet::router::RouterSideOptions {
            reliable_enabled: false,
            link_local_enabled: true,
            ..Default::default()
        },
    );
    // Every board-side endpoint a Launch, an ABORT, a valve command or a
    // network variable is addressed to.
    let mut endpoints = vec![
        crate::telemetry_schema::endpoint("VALVE_BOARD"),
        crate::telemetry_schema::endpoint("ACTUATOR_BOARD"),
        crate::telemetry_schema::endpoint("FLIGHT_STATE"),
    ];
    if !crate::runtime_mode::is_test_fire() {
        endpoints.push(crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"));
    }
    let discovery = sedsnet::discovery::build_discovery_announce(
        Board::ValveBoard.sender_id(),
        123,
        &endpoints,
    )
    .unwrap();
    router
        .rx_packed_from_side(&serialize::pack_packet(&discovery), side)
        .unwrap();
    router.process_all_queues_with_timeout(0).unwrap();
    let peers = if crate::runtime_mode::is_test_fire() {
        let _qualification = crate::gse::armed_fixture_with_real_pair_for_test(&state, &router);
        crate::ignition_pair::fixture::Peers::warm_pair_only(&state, router.clone()).await
    } else {
        let _qualification = crate::gse::armed_fixture_for_test(&state, &router);
        if state.topology_router.get().is_none() {
            state.topology_router.set(router.clone()).unwrap();
        }
        crate::ignition_pair::fixture::Peers::warm(&state, router.clone()).await
    };
    // Only what follows the press is traced.
    written.lock().unwrap().clear();
    Rig {
        state,
        router,
        written,
        peers,
    }
}

/// The worker's dispatch of a queued Launch press (zero before Launch off).
async fn press(rig: &Rig) {
    let revision = crate::board_abort::capture_launch_revision_named(&rig.state, "Launch");
    if !launch_goes_to_flight_computer() {
        handle_local_ground_station_launch_command(rig.state.clone(), rig.router.clone(), revision)
            .await;
    } else {
        handle_flight_computer_launch_command(rig.state.clone(), rig.router.clone(), revision)
            .await;
    }
}

/// The router worker's next pass after the first press. The Launch handlers
/// end with one pass of a 3 ms wall-clock budget; whatever did not fit (on a
/// loaded host, the FLIGHT_STATE write after the Launch commands) the worker
/// writes a moment later. This rig has no worker, so the trace showed such a
/// write or not depending on CPU load. Only then, when nothing is due for
/// retransmission yet: a later pass writes the SDK's retransmissions due by
/// then, whose order among themselves is not fixed (one after the second
/// press swapped FLIGHT_STATE and VALVE_COMMAND between two runs). No
/// discovery or time sync is polled.
fn flush(rig: &Rig) {
    let _ = rig.router.process_tx_queue_with_timeout(0);
}

fn mark_seen(state: &AppState, boards: &[Board]) {
    let now = get_current_timestamp_ms();
    for board in boards {
        state.mark_board_seen(board.sender_id(), now);
    }
}

fn board_error(state: &AppState) {
    let packet = sedsnet::packet::Packet::new(
        crate::telemetry_schema::data_type("GENERIC_ERROR"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        Board::DaqBoard.sender_id(),
        get_current_timestamp_ms(),
        Arc::<[u8]>::from([1u8]),
    )
    .unwrap();
    state
        .ring_buffer
        .lock()
        .unwrap()
        .push(crate::ring_buffer::ReceivedPacket::Telemetry {
            packet,
            ingress_generation: crate::gse::automatic_generation(state),
        });
}

struct Trace {
    case: Case,
    mode: String,
    pressed: Instant,
    /// The press on the station's wall clock, which stamps notifications.
    pressed_ms: u64,
    notes_seen: usize,
}
impl Trace {
    fn line(&self, kind: &str, rest: String) {
        println!("{TAG}|{:?}|{}|{kind}|{rest}", self.case, self.mode);
    }
    fn at(&self) -> u128 {
        self.pressed.elapsed().as_millis()
    }
    fn state(&self, label: &str, state: &AppState) {
        let allowed = ALLOWED
            .iter()
            .filter(|(_, command)| state.is_command_allowed(command))
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(",");
        self.line(
            "STATE",
            format!(
                "{label}|launch={}|abort={}|flight={:?}|clock={:?}|allowed={allowed}",
                state.launch_indicator_latched(),
                state.abort_indicator_latched(),
                state.local_flight_state_snapshot(),
                state.launch_clock_snapshot().kind,
            ),
        );
    }
    fn notes(&mut self, state: &AppState) {
        let notes = state.notifications_snapshot();
        // A note's time is when it was made, not when this loop (one pass
        // per 50 ms, longer on a loaded host) next looked: the 50 ms
        // tolerance was smaller than that lag.
        for note in notes.iter().skip(self.notes_seen) {
            let at = (note.timestamp_ms.max(0) as u64).saturating_sub(self.pressed_ms);
            self.line("NOTE", format!("{at}|{}", note.message));
        }
        self.notes_seen = self.notes_seen.max(notes.len());
    }
    fn packets(&self, rig: &Rig) {
        for (at, wire) in rig.written.lock().unwrap().iter() {
            let Ok(packet) = serialize::unpack_packet(wire) else {
                self.line(
                    "RAW",
                    format!(
                        "{}|{}",
                        at.duration_since(self.pressed).as_millis(),
                        hex(wire)
                    ),
                );
                continue;
            };
            let endpoints = packet
                .endpoints()
                .iter()
                .map(|endpoint| endpoint.as_str().to_string())
                .collect::<Vec<_>>()
                .join("+");
            self.line(
                "PKT",
                format!(
                    "{}|{}|{}|{}|{}",
                    at.duration_since(self.pressed).as_millis(),
                    packet.data_type().as_str(),
                    packet.sender(),
                    endpoints,
                    hex(packet.payload()),
                ),
            );
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn trace(case: Case) {
    let mut rig = rig().await;
    let state = rig.state.clone();
    let everyone: Vec<Board> = Board::ALL.to_vec();
    mark_seen(&state, &everyone);
    let (shutdown, receiver) = tokio::sync::broadcast::channel(1);
    let watch = tokio::spawn(crate::safety_task::safety_supervisor(
        state.clone(),
        rig.router.clone(),
        receiver,
    ));
    // The watch has run a few of its checks with every board present.
    for _ in 0..30 {
        mark_seen(&state, &everyone);
        rig.peers.pump();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rig.written.lock().unwrap().clear();
    match case {
        Case::Accepted => {}
        Case::RefusedVentOpen => {
            state.set_umbilical_valve_state(ValveBoardCommands::NormallyOpenOpen as u8, true);
        }
        Case::RefusedAfterAutomaticAbort => {
            let claim = crate::gse::claim_automatic_abort(&state).expect("abort admitted");
            drop(claim);
            state.gse.abort.settle();
        }
        Case::ValveBoardNearLimit => silent_for(&state, Board::ValveBoard, NEAR_LIMIT_MS),
    }
    let others: Vec<Board> = everyone
        .iter()
        .copied()
        .filter(|board| case != Case::ValveBoardNearLimit || *board != Board::ValveBoard)
        .collect();
    let mut trace = Trace {
        case,
        mode: format!("{:?}", crate::runtime_mode::current()),
        pressed: Instant::now(),
        pressed_ms: get_current_timestamp_ms(),
        notes_seen: state.notifications_snapshot().len(),
    };
    trace.state("before", &state);
    trace.pressed = Instant::now();
    trace.pressed_ms = get_current_timestamp_ms();
    press(&rig).await;
    trace.line("PRESS", format!("first|{}", trace.at()));
    flush(&rig);
    trace.notes(&state);
    trace.state("after_press", &state);
    let run_ms: u128 = match case {
        Case::Accepted => 19_000,
        Case::ValveBoardNearLimit => 4_000,
        _ => 2_000,
    };
    let (mut second, mut clock, mut lost) = (false, false, false);
    let mut last_error = 0;
    while trace.at() < run_ms {
        let at = trace.at();
        if case == Case::Accepted && !second && at >= 1_000 {
            second = true;
            press(&rig).await;
            trace.line("PRESS", format!("second|{}", trace.at()));
        }
        if case == Case::Accepted && !clock && at >= 2_000 {
            clock = true;
            // The Valve Board's sequence status starts the T-clock.
            state.confirm_new_launch_cycle();
            start_launch_clock_from_valve_sequence_status(&state);
            trace.state("vb_sequence", &state);
        }
        if case == Case::Accepted && !lost && at >= 4_000 {
            lost = true;
            trace.state("boards_lost", &state);
        }
        if lost {
            // Only the AV bay boards are still heard.
            mark_seen(
                &state,
                &[Board::FlightComputer, Board::RFBoard, Board::PowerBoard],
            );
            if at >= last_error + 500 {
                last_error = at;
                board_error(&state);
            }
        } else {
            mark_seen(&state, &others);
        }
        crate::gse::tick(&state, true);
        trace.notes(&state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    trace.notes(&state);
    trace.state("end", &state);
    trace.packets(&rig);
    let _ = shutdown.send(());
    let _ = tokio::time::timeout(Duration::from_secs(3), watch).await;
    if matches!(case, Case::Accepted | Case::ValveBoardNearLimit) {
        let abort = crate::telemetry_schema::data_type("ABORT");
        assert!(
            rig.written.lock().unwrap().iter().all(|(_, wire)| {
                serialize::unpack_packet(wire).map_or(true, |p| p.data_type() != abort)
            }),
            "no automatic ABORT after the Launch press"
        );
    }
}

macro_rules! gate {
    ($name:ident, $case:ident) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn $name() {
            crate::mode_suite!(Normal, TestFire);
            if launch_core_fixture_in_fresh_process(concat!(
                "telemetry_task::tests::launch_gate::",
                stringify!($name)
            )) {
                return;
            }
            trace(Case::$case).await;
        }
    };
}
gate!(accepted, Accepted);
gate!(refused_vent_open, RefusedVentOpen);
gate!(refused_after_automatic_abort, RefusedAfterAutomaticAbort);
gate!(valve_board_near_limit, ValveBoardNearLimit);
