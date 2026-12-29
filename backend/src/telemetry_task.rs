#[cfg(test)]
mod abort_disk_stall_tests;
#[cfg(test)]
mod abort_fence_refusal_tests;
#[cfg(test)]
mod abort_frame_size_tests;
#[cfg(test)]
mod abort_slot_budget_tests;
#[cfg(test)]
mod fc_seed_ingest_tests;
#[cfg(test)]
mod flight_command_order_tests;
#[cfg(test)]
mod held_launch_tests;
#[cfg(test)]
mod launch_commit_proof_tests;
#[cfg(test)]
mod launch_lock_tests;
#[cfg(test)]
mod launch_mode_gate_tests;
mod prelude;
#[cfg(test)]
mod side_starvation_tests;
#[cfg(test)]
mod umbilical_owner_tests;
use prelude::*;

mod commands;
use commands::log_command_dispatch;
use commands::queue_locally_routed_flight_command_with_launch_revision;
pub(crate) use commands::{
    controller_packet, dispatch_abort_tx, flush_command_tx, queue_abort_packet,
    queue_automatic_abort_packet, queue_automatic_controller_command,
    queue_locally_routed_flight_command, queue_manual_abort_wire_receipted,
};
// The Valve Board overpressure acknowledgement must still reach the board while
// an Abort is latched, so it uses the raw controller queue in every build.
pub(crate) use commands::queue_controller_command;
pub(crate) use commands::{ABORT_ENDPOINTS, manual_abort_packet};
#[cfg(test)]
pub(crate) use commands::{queue_manual_abort_wire, queue_priority_manual_abort_packet};
mod heartbeat;
#[cfg(test)]
pub(crate) use heartbeat::station_heartbeat;
#[cfg(test)]
pub(crate) use radio_io::radio_abort_frame_for_test;
mod periodic;
pub(crate) mod procedure_clock;
mod radio_io;
pub(crate) mod recording_diagnostics;
pub(crate) mod recording_owner;
mod rolling;
#[cfg(test)]
pub(crate) use radio_io::RouterServiceForTest;
pub(crate) use radio_io::actuator_commands_gave_up;
pub use radio_io::{
    CommsWorkerHandle, RecoveryFrameClassifier, TransportTxActivity, TxQueueBudget,
    radio_tx_budget_diagnostics, register_radio_tx_budget, set_radio_paced_bytes_per_s,
};
pub(crate) use radio_io::{RECOVERY_CONTROL_TYPES, is_recovery_control_frame};
#[cfg(test)]
use radio_io::{radio_command_log_line, spawn_dedicated_radio_io_threads};
use radio_io::{spawn_comms_worker_threads, spawn_router_worker_thread};

mod db_batch;
mod launch;
mod main_loop;
mod network_time;
mod outputs;
mod packet;
mod umbilical_status;
use db_batch::*;
use launch::*;
pub use main_loop::*;
pub use network_time::*;
pub(crate) use outputs::*;
use packet::*;
pub(crate) use umbilical_status::*;

const PACKET_WORK_QUEUE_SIZE: usize = 8_192;
const PACKET_ENQUEUE_BURST: usize = 256;
const BACKPRESSURE_LOG_INTERVAL_MS: u64 = 10_000;
const DB_BATCH_MAX_DEFAULT: usize = 256;
const DB_BATCH_WAIT_MS_DEFAULT: u64 = 8;
const ROUTER_QUEUE_BUDGET_MS: u32 = 6;
const ROUTER_TX_BUDGET_MS: u32 = 3;
const ROUTER_RX_BUDGET_MS: u32 = ROUTER_QUEUE_BUDGET_MS - ROUTER_TX_BUDGET_MS;
const COMMS_ERROR_LOG_INTERVAL_MS: u64 = 30_000;
const ROUTER_DECODE_ERROR_LOG_INTERVAL_MS: u64 = 30_000;
static ROUTER_DECODE_ERROR_LAST_LOG_MS: AtomicU64 = AtomicU64::new(0);
static ROUTER_DECODE_ERROR_SUPPRESSED: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(crate) fn command_at_dispatch(
    state: &AppState,
    command: TelemetryCommand,
) -> Option<TelemetryCommand> {
    command_at_dispatch_with_manual_origin(state, command, None)
}
fn command_at_dispatch_with_manual_origin(
    state: &AppState,
    command: TelemetryCommand,
    origin: Option<crate::operator_queue::manual_origin::Origin>,
) -> Option<TelemetryCommand> {
    // Recovery closes ordinary dispatch independently of the manual Stop path.
    if state.operator_admission_barrier.load(Ordering::Acquire) != 0
        && !matches!(command, TelemetryCommand::Abort)
        && !origin.is_some_and(|origin| origin.dispatched(state))
    {
        return None;
    }
    // Only the worker's generation-checked admission may unwrap operator intent.
    if matches!(command, TelemetryCommand::QueuedOperator { .. }) {
        return None;
    }
    if command
        .automatic_generation()
        .is_some_and(|generation| generation != crate::gse::automatic_generation(state))
    {
        return None;
    }
    // A Launch being saved or a mode change decides whether these still may
    // go: they pass here undecided, and the claim (an Abort) or the dispatch
    // gate (a supply close) decides once the outcome is known. Never dropped
    // for not knowing yet.
    let open = || crate::gse::automatic_abort_undecided_or_allowed(state);
    if matches!(
        command,
        TelemetryCommand::AutomaticNitrogenClose { .. }
            | TelemetryCommand::AutomaticNitrousClose { .. }
    ) {
        return open().then_some(match command {
            TelemetryCommand::AutomaticNitrogenClose { .. } => TelemetryCommand::NitrogenClose,
            _ => TelemetryCommand::NitrousClose,
        });
    }
    if matches!(command, TelemetryCommand::AutomaticAbort { .. }) {
        // A failed tare can enqueue before Fire commits and be consumed after
        // it. Preserve its automatic origin until this final policy check.
        open().then_some(TelemetryCommand::Abort)
    } else {
        Some(command)
    }
}

/// Launch sends FC Launch and the Valve Board Sequence
/// (`send_flight_computer_launch`) in every mode with an AV bay, including the
/// integrated ground test; only a test fire launches the Valve Board alone.
pub(crate) fn launch_goes_to_flight_computer() -> bool {
    !crate::runtime_mode::is_test_fire()
}

/// One operator FC command (Deploy/Expand, sensor re-inits, Kalman). An
/// operator press is held, not queued, while an earlier FC command could drop
/// it (Deploy/Expand).
fn send_operator_flight_command(
    state: &Arc<AppState>,
    router: &Arc<Router>,
    cmd: &TelemetryCommand,
    operator_claim: bool,
) {
    let Some(cmd_id) = hitl_flight_command_id(cmd) else {
        return;
    };
    let result = if operator_claim {
        crate::operator_command_resend::submit_operator_flight_command(state, router, cmd_id)
    } else {
        queue_locally_routed_flight_command(state, router, "FC operator command", &[cmd_id])
            .map(|()| flush_command_tx(router, "FC operator command tx"))
    };
    if let Err(e) = result {
        log_telemetry_error("failed to log FC operator command", e);
    }
    gs_debug_println!("FC operator command sent: {:?} ({cmd_id})", cmd);
}

pub(crate) fn hitl_flight_command_id(cmd: &TelemetryCommand) -> Option<u8> {
    Some(match cmd {
        TelemetryCommand::DeployParachute => FlightComputerCommands::DeployParachute as u8,
        TelemetryCommand::ExpandParachute => FlightComputerCommands::ExpandParachute as u8,
        TelemetryCommand::ReinitSensors => FlightComputerCommands::ReinitSensors as u8,
        TelemetryCommand::ReinitBarometer => FlightComputerCommands::ReinitBarometer as u8,
        TelemetryCommand::ReinitIMU => FlightComputerCommands::ReinitIMU as u8,
        TelemetryCommand::KalmanStop => FlightComputerCommands::KalmanStop as u8,
        TelemetryCommand::KalmanReset => FlightComputerCommands::KalmanReset as u8,
        TelemetryCommand::KalmanStart => FlightComputerCommands::KalmanStart as u8,
        TelemetryCommand::DisableIMU => FlightComputerCommands::DisableIMU as u8,
        TelemetryCommand::Postinit => FlightComputerCommands::Postinit as u8,
        TelemetryCommand::AdvanceFlightState => FlightComputerCommands::AdvanceFlightState as u8,
        TelemetryCommand::RewindFlightState => FlightComputerCommands::RewindFlightState as u8,
        TelemetryCommand::IgtEnter | TelemetryCommand::IgtExit | TelemetryCommand::IgtThrust => {
            return crate::igt::fc_byte(cmd);
        }
        _ => return None,
    })
}

const OPERATOR_MODE_FLIGHT_STATE_ORDER: [FlightState; 17] = [
    FlightState::Startup,
    FlightState::Idle,
    FlightState::PreFill,
    FlightState::FillTest,
    FlightState::NitrogenFill,
    FlightState::NitrousFill,
    FlightState::Armed,
    FlightState::Launch,
    FlightState::Ascent,
    FlightState::Coast,
    FlightState::Apogee,
    FlightState::Descent,
    FlightState::Reefing,
    FlightState::InFlight,
    FlightState::Landed,
    FlightState::Recovery,
    FlightState::Aborted,
];

/// The FC's report moved the station into Landed (or Recovery) from a flight
/// phase: the station publishes Landed for the ground boards.
pub(crate) fn relay_fc_landed(fc: bool, previous: FlightState, next: FlightState) -> bool {
    use crate::types::NetworkFlightState as N;
    fc && next.network() == N::Landed && matches!(previous.network(), N::Launch | N::InFlight)
}

fn operator_mode_adjacent_flight_state(current: FlightState, delta: i32) -> FlightState {
    let idx = OPERATOR_MODE_FLIGHT_STATE_ORDER
        .iter()
        .position(|s| *s == current)
        .unwrap_or(0) as i32;
    let next_idx =
        (idx + delta).clamp(0, (OPERATOR_MODE_FLIGHT_STATE_ORDER.len() - 1) as i32) as usize;
    OPERATOR_MODE_FLIGHT_STATE_ORDER[next_idx]
}

async fn set_local_flight_state_for_operator_mode(
    state: &Arc<AppState>,
    next_state: FlightState,
    launch_revision: Option<u64>,
) {
    #[cfg(test)]
    if crate::runtime_mode::is_test_fire() {
        if let Some(router) = state.topology_router.get() {
            flight_state_timeline::event(router, "processed", next_state as u8, None, None, None);
        }
    }
    if next_state == FlightState::Launch {
        state.request_local_launch_state(launch_revision);
    } else {
        state.set_local_flight_state(next_state);
    }
}

#[cfg(test)]
pub(crate) mod flight_state_timeline;

mod derived;
use derived::*;

#[cfg(test)]
pub(crate) fn reset_operator_flight_state_for_test(state: &Arc<AppState>) {
    reset_operator_flight_state(state);
}

fn reset_operator_flight_state(state: &Arc<AppState>) {
    // Never reset the station alone while the FC reports past Startup.
    if let Some(reason) = crate::operator_phase::reset_flight_state_block_reason(state) {
        crate::web::emit_notification_warning(state, reason);
        return;
    }
    // Use the managed network variable and existing persistence path, not a
    // frontend-only display override. Do not operate physical outputs here.
    state.set_local_flight_state(FlightState::Idle);
    sequences::refresh_action_policy_now(state);
    state.broadcast_action_policy_snapshot();
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn an_fc_landing_is_relayed_to_the_ground_boards_once() {
        assert!(relay_fc_landed(
            true,
            FlightState::Reefing,
            FlightState::Landed
        ));
        assert!(relay_fc_landed(
            true,
            FlightState::Launch,
            FlightState::Recovery
        ));
        assert!(
            !relay_fc_landed(true, FlightState::Landed, FlightState::Recovery),
            "already Landed on the wire"
        );
        assert!(
            !relay_fc_landed(false, FlightState::Descent, FlightState::Landed),
            "only the FC's report"
        );
        assert!(
            !relay_fc_landed(true, FlightState::Idle, FlightState::Landed),
            "not from a prelaunch state"
        );
    }

    #[tokio::test]
    async fn reset_state_preserves_clock_and_confirmed_valve_state() {
        crate::mode_suite!(Hitl);
        let state = crate::state::tests::test_app_state().await;
        state.set_local_flight_state(FlightState::Recovery);
        let clock = state.launch_clock_snapshot();
        state.set_umbilical_valve_state(ActuatorBoardCommands::NitrousOpen as u8, true);
        let mut updates = state.state_tx.subscribe();
        reset_operator_flight_state(&state);
        assert_eq!(state.local_flight_state_snapshot(), FlightState::Idle);
        assert_eq!(updates.try_recv().unwrap().state, FlightState::Idle);
        assert_eq!(state.launch_clock_snapshot(), clock);
        assert_eq!(
            state.get_umbilical_valve_state(ActuatorBoardCommands::NitrousOpen as u8),
            Some(true)
        );
    }

    #[tokio::test]
    async fn reset_clock_preserves_flight_state_and_broadcasts_idle_clock() {
        crate::mode_suite!(Hitl);
        let state = crate::state::tests::test_app_state().await;
        state.set_local_flight_state(FlightState::Ascent);
        let mut updates = state.launch_clock_tx.subscribe();
        state.reset_launch_clock();
        assert_eq!(state.local_flight_state_snapshot(), FlightState::Ascent);
        assert_eq!(
            updates.try_recv().unwrap(),
            crate::telemetry_db::LaunchClockMsg::idle()
        );
    }
}

#[cfg(test)]
mod local_stop_phase_tests;
#[cfg(test)]
pub(crate) mod queued_phase_probe;

/// Board network time against the station's network time at receipt, for the
/// clock-offset column of network health. On hardware that is the host wall
/// clock; a simulator station runs on its model clock, which is also the time
/// the boards are synced to, so the offset is taken against that instead.
/// A board's clock against the station's network clock (for the sync
/// display): the packet's receipt reading in its own time base, so a step of
/// the network clock does not read as a board clock offset.
fn observe_board_clock(state: &AppState, pkt: &Packet) {
    let station_ms =
        crate::network_stamp::receipt_ms_for_packet_with_lag(pkt, procedure_clock::timestamp_ms())
            .max(0) as u64;
    observe_board_clock_at(state, pkt.sender(), pkt.timestamp(), station_ms);
}

fn observe_board_clock_at(state: &AppState, sender: &str, source_ms: u64, station_ms: u64) {
    let sender = state.health_sender_id(sender);
    state.network_health.lock().unwrap().observe_clock(
        &sender,
        source_ms,
        station_ms,
        std::time::Instant::now(),
    );
}

pub fn get_current_timestamp_ms() -> u64 {
    // Frontend live telemetry freshness is validated against the client's wall clock.
    // Using router/network time here can make every websocket row look stale if the
    // synchronized network epoch drifts from host wall time. Keep UI-facing timestamps
    // on host wall clock.
    get_system_timestamp_ms()
}

fn get_system_timestamp_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now();
    let duration_since_epoch = now.duration_since(UNIX_EPOCH).unwrap();
    duration_since_epoch.as_millis() as u64
}

fn log_telemetry_error(context: &str, err: sedsnet::TelemetryError) {
    eprintln!("{context}: {:?}", err);
}

fn log_router_rx_error(err: sedsnet::TelemetryError) {
    if matches!(
        err,
        sedsnet::TelemetryError::Unpack(_) | sedsnet::TelemetryError::InvalidType
    ) {
        log_router_decode_error(err);
    } else {
        log_telemetry_error("router rx queue processing failed", err);
    }
}

fn log_router_decode_error(err: sedsnet::TelemetryError) {
    let now_ms = get_current_timestamp_ms();
    let last_log_ms = ROUTER_DECODE_ERROR_LAST_LOG_MS.load(Ordering::Relaxed);
    if last_log_ms == 0 || now_ms.saturating_sub(last_log_ms) >= ROUTER_DECODE_ERROR_LOG_INTERVAL_MS
    {
        ROUTER_DECODE_ERROR_LAST_LOG_MS.store(now_ms, Ordering::Relaxed);
        let suppressed = ROUTER_DECODE_ERROR_SUPPRESSED.swap(0, Ordering::Relaxed);
        if suppressed > 0 {
            eprintln!(
                "router rx queue decode failed: {:?} (suppressed {suppressed} repeated decode errors)",
                err
            );
        } else {
            eprintln!("router rx queue decode failed: {:?}", err);
        }
    } else {
        ROUTER_DECODE_ERROR_SUPPRESSED.fetch_add(1, Ordering::Relaxed);
    }
}

/// One unconditional TX + RX queue pass (tests); the router worker uses
/// `radio_io::process_router_queues_with_backoff`.
#[cfg(test)]
fn process_router_queues(router: &Router) -> Result<(), sedsnet::TelemetryError> {
    radio_io::process_router_queues_with_backoff(router, None, &mut Default::default());
    Ok(())
}

async fn reset_testing_simulation(state: &Arc<AppState>) {
    if !flight_sim::sim_mode_enabled() {
        emit_warning(
            state,
            "Reset Sim ignored: simulator mode is not enabled for this backend",
        );
        return;
    }

    if crate::runtime_mode::is_testing() {
        crate::actuator_plumbing::invalidate_modeled_retraction(state);
    }
    flight_sim::reset_simulation();
    // The next run starts at the site configured now.
    flight_sim::refresh_origin(state);
    state.clear_runtime_data_for_sim_reset();
    {
        let mut flight_state = state.state.lock().unwrap();
        *flight_state = FlightState::Idle;
    }
    // Simulation data/state reset is separate from the explicit ResetTClock utility.
    state.broadcast_fill_targets_snapshot();

    let now_ms = get_current_timestamp_ms() as i64;
    if let Err(err) = state
        .db_queue_tx
        .send(DbQueueItem::Control(RecordingCommand::ResetAll))
        .await
    {
        eprintln!("Reset Sim failed to enqueue DB reset: {err}");
    }
    state.set_messages_snapshot(Vec::new());
    if let Err(err) = state
        .db_queue_tx
        .send(DbQueueItem::Write(DbWrite::FlightState {
            timestamp_ms: now_ms,
            state_code: FlightState::Idle as i64,
        }))
        .await
    {
        eprintln!("Reset Sim failed to enqueue idle flight state write: {err}");
    }

    let _ = state.state_tx.send(FlightStateMsg {
        state: FlightState::Idle,
    });
    let now_ms = get_current_timestamp_ms();
    let _ = state
        .board_status_tx
        .send(state.board_status_snapshot(now_ms));
    state.broadcast_dashboard_reset();
}

/// T0 on the station's launch clock (None while idle).
pub(crate) fn launch_clock_t0_ms(clock: &crate::telemetry_db::LaunchClockMsg) -> Option<i64> {
    use crate::telemetry_db::LaunchClockKind;
    match clock.kind {
        LaunchClockKind::Idle => None,
        LaunchClockKind::TPlus => clock.anchor_timestamp_ms,
        LaunchClockKind::TMinus => clock
            .anchor_timestamp_ms
            .map(|at| at.saturating_add(clock.duration_ms.unwrap_or(0))),
    }
}

fn payload_json_from_pkt(pkt: &Packet) -> String {
    let bytes = pkt.payload();
    serde_json::to_string(&bytes).unwrap_or_else(|_| "[]".to_string())
}

pub fn timesync_enabled() -> bool {
    if crate::runtime_mode::is_testing() {
        return std::env::var("GROUNDSTATION_TIMESYNC").ok().as_deref() == Some("1");
    }
    true
}

#[cfg(test)]
mod tests;
