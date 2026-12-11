// TEST ONLY. Native encoded board models are not MCU storage/floor proofs.
use super::*;
use crate::recovery_pending_probe::{ClockSource, Probe};
use std::time::Instant;

const FILL: [Board; 4] = [
    Board::ActuatorBoard,
    Board::ValveBoard,
    Board::GatewayBoard,
    Board::DaqBoard,
];
fn separate(name: &str) -> bool {
    crate::operator_queue::isolated_case(module_path!(), name)
}
async fn until(limit: Duration, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(limit, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("bounded native prerequisite not reached");
}
async fn native(divisor: Option<u64>, reject: bool) -> (Fixture, Arc<Probe>) {
    // Match actual main1344: desired cache is loaded before packet workers.
    let _ = crate::network_variables::flight_state();
    sedsnet::config::set_runtime_tuning_config(crate::network_delivery_tuning()).unwrap();
    let tuning = sedsnet::config::runtime_tuning_config();
    assert_eq!(tuning.reliable_retransmit_ms, 400);
    assert_eq!(tuning.reliable_max_retries, 11);
    let probe = Probe::new(divisor);
    probe.reject_gb.store(reject, Ordering::Release);
    probe.install();
    let clock = probe
        .clock
        .clone()
        .map(|clock| Box::new(ClockSource(clock)) as Box<dyn sedsnet::router::Clock + Send + Sync>);
    let fixture = Fixture::from_saved_with_clock_and_services(None, None, clock, true).await;
    assert_eq!(
        fixture.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
    // Explicit native QUERY model setup. No SDK ACK/floor flags are supplied.
    for (board, m) in &fixture.models {
        let mut m = m.lock().unwrap();
        m.state = 0;
        if *board == Board::GatewayBoard && reject {
            m.boot = u64::MAX;
            m.result = 7;
        }
    }
    (fixture, probe)
}
async fn heartbeat(f: &Fixture, board: Board) -> u64 {
    let router = &f.native_peers.iter().find(|(b, _)| *b == board).unwrap().1;
    assert_eq!(
        router.sender().as_ref(),
        board.sender_id(),
        "actual heartbeat producer identity"
    );
    let timestamp = f
        .state()
        .topology_router
        .get()
        .unwrap()
        .network_time_ms()
        .unwrap();
    let packet = Packet::new(
        crate::telemetry_schema::data_type("HEARTBEAT"),
        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
        board.sender_id(),
        timestamp,
        Arc::<[u8]>::from([]),
    )
    .unwrap();
    let id = packet.packet_id();
    router.tx_queue(packet).unwrap();
    id
}
fn pending(f: &Fixture) -> Vec<sedsnet::diagnostics::ReliablePendingStats> {
    f.state()
        .topology_router
        .get()
        .unwrap()
        .export_reliable_pending_stats()
        .into_iter()
        .filter(|r| r.data_type == crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .collect()
}
async fn automatic_idle(f: &Fixture, p: &Probe) {
    let initial_ready =
        native_contact_prelude(f, p, PreludeGoal::ReceivedAndIntentionalRefusal).await;
    if initial_ready.is_err() {
        // Observation ONLY after the original prerequisite has expired. No
        // additional producer, resend, clock adjustment or new intent.
        let state = f.state();
        let (received_count, received_first64) = {
            let rows = p.received.lock().unwrap();
            (
                rows.len(),
                rows.iter()
                    .take(64)
                    .map(|row| {
                        json!({
                            "id":row.id,"utc":row.utc,"value":row.value,"manual":row.manual
                        })
                    })
                    .collect::<Vec<_>>(),
            )
        };
        let owners = pending(f);
        let pending_first32 = owners
            .iter()
            .take(32)
            .map(|owner| format!("{owner:?}"))
            .collect::<Vec<_>>();
        let peer_memory = f
            .native_peers
            .iter()
            .map(|(board, router)| {
                json!({
                    "board":board.sender_id(),"memory":router.export_memory_layout_json()
                })
            })
            .collect::<Vec<_>>();
        let packet_worker_finished = p
            .packet_worker_abort
            .lock()
            .unwrap()
            .as_ref()
            .map(tokio::task::AbortHandle::is_finished);
        let diagnostic = json!({
            "state":format!("{:?}",state.local_flight_state_snapshot()),
            "all_required_seen":state.all_required_boards_seen(),
            "generation":crate::gse::automatic_generation(&state),
            "manual_epoch":state.manual_abort_intent.epoch(),
            "received_count":received_count,"received_first64":received_first64,
            "refusal_errors":p.refusal_errors.load(Ordering::Acquire),
            "automatic_completed":p.automatic_completed.load(Ordering::Acquire),
            "observations_dropped":p.observations_dropped.load(Ordering::Acquire),
            "entries_dropped":p.entries_dropped.load(Ordering::Acquire),
            "wire_dropped":p.wire_dropped.load(Ordering::Acquire),
            "pump_finished":f.pump.is_finished(),"receiver_finished":f.receiver.is_finished(),
            "packet_worker_finished":packet_worker_finished,
            "pending_count":owners.len(),"pending_first32":pending_first32,
            "host_memory":state.topology_router.get().unwrap().export_memory_layout_json(),
            "peer_memory":peer_memory
        });
        eprintln!("R2_INITIAL_PREREQUISITE_DIAGNOSTIC {diagnostic}");
    }
    initial_ready.expect("bounded native prerequisite not reached");
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Idle
    );
    let rows = p.received.lock().unwrap();
    let first = &rows[0];
    assert!(first.utc > 0);
    assert_eq!(first.value, Some(1));
    assert!(rows.iter().all(|r| r.id == first.id && r.utc == first.utc));
    eprintln!(
        "NATIVE_ACTUAL_AUTO_PUBLISH id={:#x} originalUTC={} observations={} generation={}",
        first.id,
        first.utc,
        rows.len(),
        crate::gse::automatic_generation(&f.state())
    );
}
async fn r2_automatic_idle_with_finite_modeled_inputs(f: &Fixture, p: &Probe) {
    // Native modeled stimulus only, not a hardware HEARTBEAT-rate claim.
    // No task is spawned. Drop/cancellation stops future production; already
    // accepted original frames remain owned and are explicitly NOT drained.
    let state = f.state();
    let began = Instant::now();
    let mut next_send = began;
    let mut windows = 0usize;
    let mut minted = Vec::<(String, u64, u64)>::with_capacity(48);
    let mut producer_stopped = false;
    let mut stop_observation = None;
    let initial_ready = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let actual = state.local_flight_state_snapshot();
            if !producer_stopped && actual != crate::types::FlightState::Startup {
                producer_stopped = true;
                stop_observation = Some((format!("{actual:?}"), began.elapsed()));
            }
            if !p.received.lock().unwrap().is_empty()
                && p.refusal_errors.load(Ordering::Acquire) > 0
            {
                break;
            }
            if !producer_stopped && windows < 12 && Instant::now() >= next_send {
                windows += 1;
                for board in FILL {
                    // No owner lock is held over SDK. A concurrent admission
                    // after this observation can leave an original queued tail.
                    let actual = state.local_flight_state_snapshot();
                    if actual != crate::types::FlightState::Startup {
                        producer_stopped = true;
                        stop_observation = Some((format!("{actual:?}"), began.elapsed()));
                        break;
                    }
                    let peer = &f.native_peers.iter().find(|(b, _)| *b == board).unwrap().1;
                    assert_eq!(peer.sender().as_ref(), board.sender_id());
                    let utc = state
                        .topology_router
                        .get()
                        .unwrap()
                        .network_time_ms()
                        .unwrap();
                    let packet = Packet::new(
                        crate::telemetry_schema::data_type("HEARTBEAT"),
                        &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                        board.sender_id(),
                        utc,
                        Arc::<[u8]>::from([]),
                    )
                    .unwrap();
                    assert!(minted.len() < 48);
                    assert!(
                        !minted.iter().any(|(_, id, _)| *id == packet.packet_id()),
                        "each modeled input must be a distinct original"
                    );
                    minted.push((
                        board.sender_id().to_owned(),
                        packet.packet_id(),
                        packet.timestamp(),
                    ));
                    peer.tx_queue(packet).unwrap();
                }
                // Schedule from NOW, not the prior due time: no catch-up burst.
                next_send = Instant::now() + Duration::from_millis(250);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    eprintln!(
        "R2_FINITE_MODELED_PRELUDE elapsed={:?} windows={} fresh_inputs={} stop={:?} already_queued_residuals=NOT_DRAINED inputs={minted:?}",
        began.elapsed(),
        windows,
        minted.len(),
        stop_observation
    );
    assert!(windows <= 12 && minted.len() <= 48);
    if initial_ready.is_err() {
        // Observation ONLY after the original prerequisite has expired. No
        // additional producer, resend, clock adjustment or new intent.
        let state = f.state();
        let (received_count, received_first64) = {
            let rows = p.received.lock().unwrap();
            (
                rows.len(),
                rows.iter()
                    .take(64)
                    .map(|row| {
                        json!({
                            "id":row.id,"utc":row.utc,"value":row.value,"manual":row.manual
                        })
                    })
                    .collect::<Vec<_>>(),
            )
        };
        let owners = pending(f);
        let pending_first32 = owners
            .iter()
            .take(32)
            .map(|owner| format!("{owner:?}"))
            .collect::<Vec<_>>();
        let peer_memory = f
            .native_peers
            .iter()
            .map(|(board, router)| {
                json!({
                    "board":board.sender_id(),"memory":router.export_memory_layout_json()
                })
            })
            .collect::<Vec<_>>();
        let packet_worker_finished = p
            .packet_worker_abort
            .lock()
            .unwrap()
            .as_ref()
            .map(tokio::task::AbortHandle::is_finished);
        let diagnostic = json!({
            "state":format!("{:?}",state.local_flight_state_snapshot()),
            "all_required_seen":state.all_required_boards_seen(),
            "generation":crate::gse::automatic_generation(&state),
            "manual_epoch":state.manual_abort_intent.epoch(),
            "received_count":received_count,"received_first64":received_first64,
            "refusal_errors":p.refusal_errors.load(Ordering::Acquire),
            "automatic_completed":p.automatic_completed.load(Ordering::Acquire),
            "observations_dropped":p.observations_dropped.load(Ordering::Acquire),
            "entries_dropped":p.entries_dropped.load(Ordering::Acquire),
            "wire_dropped":p.wire_dropped.load(Ordering::Acquire),
            "pump_finished":f.pump.is_finished(),"receiver_finished":f.receiver.is_finished(),
            "packet_worker_finished":packet_worker_finished,
            "pending_count":owners.len(),"pending_first32":pending_first32,
            "host_memory":state.topology_router.get().unwrap().export_memory_layout_json(),
            "peer_memory":peer_memory
        });
        eprintln!("R2_INITIAL_PREREQUISITE_DIAGNOSTIC {diagnostic}");
    }
    initial_ready.expect("bounded native prerequisite not reached");
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Idle
    );
    let rows = p.received.lock().unwrap();
    let first = &rows[0];
    assert!(first.utc > 0);
    assert_eq!(first.value, Some(1));
    assert!(rows.iter().all(|r| r.id == first.id && r.utc == first.utc));
    eprintln!(
        "NATIVE_ACTUAL_AUTO_PUBLISH id={:#x} originalUTC={} observations={} generation={}",
        first.id,
        first.utc,
        rows.len(),
        crate::gse::automatic_generation(&f.state())
    );
}
async fn prepare_reset_response(f: &Fixture) -> Response {
    let s = f.state();
    // Explicit optional participation never removes the mode's required base.
    crate::board_recovery::tests::http(s.clone(), "POST", "/api/board-recovery/prepare", Some("operator"), json!({
        "action":"reset_startup", "boards":FILL.iter().map(|board| board.sender_id()).collect::<Vec<_>>(),
        "board":null, "mode":null, "backend_instance":hex(&s.board_recovery.identity.unwrap()),
        "reset_epoch":format!("{:016x}",crate::gse::automatic_generation(&s))
    })).await
}
async fn prepare_selected_reset(f: &Fixture) -> Value {
    let response = prepare_reset_response(f).await;
    let code = response.status();
    let value = body(response).await;
    assert_eq!(code, StatusCode::OK, "{value}");
    let required: Vec<Board> = match crate::station_mode::local_mode() {
        crate::station_mode::Mode::Hitl => Vec::new(),
        crate::station_mode::Mode::TestFire => FILL.to_vec(),
        crate::station_mode::Mode::Testing
        | crate::station_mode::Mode::Normal
        | crate::station_mode::Mode::IntegratedGroundTest => BOARDS.to_vec(),
    };
    let expected: Vec<_> = BOARDS
        .iter()
        .filter(|board| required.contains(board) || FILL.contains(board))
        .map(|board| board.sender_id())
        .collect();
    assert_eq!(value["targets"], json!(expected));
    // No board is required: the reset covers whichever are available.
    assert_eq!(value["required_proof_boards"], json!(Vec::<&str>::new()));
    value
}
async fn operation(f: &Fixture, limit: Duration) -> Value {
    tokio::time::timeout(limit, async {
        loop {
            assert!(
                !f.pump.is_finished() && !f.receiver.is_finished(),
                "native actual wire owners died"
            );
            if let Some(o) = f.state().board_recovery.coordinator.operation()
                && o["completed"] == true
            {
                return o;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("native operation completion bound")
}
fn applies(f: &Fixture) -> usize {
    f.models
        .iter()
        .map(|(_, m)| m.lock().unwrap().applied)
        .sum()
}
async fn hold_last_required(f: &Fixture, p: &Probe) {
    p.capture_entries.store(true, Ordering::Release);
    let mut originals = Vec::new();
    // DAQ may be optional in HITL+TestFire; Gateway never is. Keep the
    // original receiver ownership pause on a genuinely last-required input.
    for board in [Board::ActuatorBoard, Board::ValveBoard, Board::DaqBoard] {
        originals.push(heartbeat(f, board).await);
    }
    until(Duration::from_secs(2), || {
        let entries = p.entries.lock().unwrap();
        originals
            .iter()
            .all(|id| entries.iter().any(|r| r.0 == *id))
    })
    .await;
    assert!(
        !f.state().all_required_boards_seen(),
        "last required GB receipt must still be absent"
    );
    assert!(
        f.state()
            .board_required_for_progression(Board::GatewayBoard)
    );
    p.before_auto.store(true, Ordering::Release);
    let expected = (
        crate::gse::automatic_generation(&f.state()),
        f.state().manual_abort_intent.epoch(),
    );
    let original_last = heartbeat(f, Board::GatewayBoard).await;
    tokio::time::timeout(Duration::from_secs(2), p.auto_entered.notified())
        .await
        .unwrap();
    p.capture_entries.store(false, Ordering::Release);
    assert_eq!(
        p.entries_dropped.load(Ordering::Acquire),
        0,
        "required entry evidence lost"
    );
    let entry = p
        .entries
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.0 == original_last)
        .copied()
        .expect("exact original Gateway entry");
    assert_eq!((entry.1, entry.2), expected);
    eprintln!(
        "NATIVE_ORIGINAL_ENTRY id={:#x} generation={} manual={} dropped=0",
        entry.0, entry.1, entry.2
    );
    assert_eq!(
        f.state().local_flight_state_snapshot(),
        crate::types::FlightState::Startup
    );
}
fn cached_fstate(f: &Fixture) -> Option<Packet> {
    f.state()
        .topology_router
        .get()
        .unwrap()
        .get_cached_network_variable(crate::telemetry_schema::data_type("FLIGHT_STATE"))
        .unwrap()
}
struct Release(Arc<Probe>);
impl Drop for Release {
    fn drop(&mut self) {
        self.0.release();
    }
}

include!("pending_native/publication.rs");

include!("pending_native/contact_policy.rs");
