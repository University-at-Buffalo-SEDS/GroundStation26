//! Targeted recovery status, resync admission and the recovery diagnostic.

use super::*;

/// Application target only; this never requests a reboot or a new flight.
pub(super) fn targeted_recovery_state(board: Board) -> Option<u8> {
    match board {
        Board::ActuatorBoard | Board::ValveBoard => Some(1),
        Board::FlightComputer
        | Board::RFBoard
        | Board::PowerBoard
        | Board::GatewayBoard
        | Board::DaqBoard => Some(0),
        Board::GroundStation => None,
    }
}
/// Boards whose firmware owns a RESYNC path. The Flight Computer owns its own
/// flight states, and the metadata boards already follow the published phase.
pub(super) fn resync_board(board: Board) -> bool {
    matches!(board, Board::ActuatorBoard | Board::ValveBoard)
}
/// The Actuator and Valve Boards whose latest readback reports Launch or a
/// later flight state. After an accepted Launch they hold a persisted launch
/// latch and refuse a lower FLIGHT_STATE (a late or replayed Idle must never
/// undo Launch), so the station's managed Idle alone never moves them: only a
/// verified board reset (Reset all boards, or Resync) clears the latch. The
/// latest readback counts whatever its age; a board that powered off since
/// reads back again before this changes.
pub(crate) fn latched_launch_boards(state: &AppState) -> Vec<&'static str> {
    use crate::types::NetworkFlightState as N;
    let inner = state.board_recovery.inner.lock().unwrap();
    BOARDS
        .iter()
        .zip(inner.values.iter())
        .filter(|(board, _)| resync_board(**board))
        .filter_map(|(board, value)| {
            let row = &value.as_ref()?.value;
            (row.flags & STATE_VALID != 0
                && matches!(
                    network_state(row.state).and_then(N::from_u8),
                    Some(N::Launch | N::InFlight | N::Landed)
                ))
            .then(|| board.sender_id())
        })
        .collect()
}
/// A current verified readback of `board` reporting `network_state`.
#[cfg(test)]
pub(crate) fn observe_board_state_for_test(state: &AppState, board: Board, network_state: u8) {
    let now = Stamp::now();
    state.board_recovery.inner.lock().unwrap().values[index(board).unwrap()] = Some(Observation {
        received: now,
        observed_after: now,
        value: Readback {
            result: 0,
            state: Some(network_state),
            flags: STATE_VALID,
            nonce: 1,
            boot: 1,
            epoch: 1,
            uptime: 1,
            outputs: 0,
            issuer: 1,
        },
    });
}
/// Station phases a board may be resynced to: Startup, Idle, the fill phases
/// and Armed. Resync to Startup or Idle brings a board back from any state,
/// including Launch, without an Abort first: the board stops its own launch
/// owner and drives its outputs safe (AB/VB firmware that accepts RESYNC to
/// Startup/Idle). Test fire keeps Startup/Idle on Recover/Reset. From Launch
/// until Landed the station never resyncs: the Flight Computer owns flight.
/// After landing it does again: a board is matched to Landed, which moves no
/// output (they must already read safe), like the fill phases and Armed.
// Safety catalog (About safety): board-resync. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn resync_target(state: crate::types::FlightState) -> Option<u8> {
    use crate::types::FlightState as F;
    // The network value: every fill sub-phase resyncs a board to Fill.
    (matches!(
        state,
        F::PreFill | F::FillTest | F::NitrogenFill | F::NitrousFill | F::Armed | F::Landed
    ) || matches!(state, F::Startup | F::Idle) && !crate::runtime_mode::is_test_fire())
    .then_some(state.network() as u8)
}
pub(super) fn phase_label(state: u8) -> String {
    crate::types::NetworkFlightState::from_u8(state)
        .map_or_else(|| "Unknown".into(), |value| value.label().into())
}
/// A board readback state as the network value (old AB/VB firmware still
/// reports its fill sub-phase).
pub(super) fn network_state(state: Option<u8>) -> Option<u8> {
    state
        .and_then(crate::types::u8_to_flight_state)
        .map(|value| value.network() as u8)
}
/// Why the FC readback rules out the reset to Startup from any state, or None.
pub(super) fn fc_reset_board_block_reason(row: Option<&Readback>) -> Option<String> {
    let Some(row) = row else {
        return Some("Query the flight computer first.".into());
    };
    if row.flags & FC_RESET_ANY_STATE == 0 {
        return Some("This flight computer firmware does not support reset from any state.".into());
    }
    if row.flags & OUTPUTS_VALID != 0 && row.flags & 2 == 0 {
        return Some("A deploy is in progress; wait for it to finish.".into());
    }
    if row.flags & 0x04 == 0 || matches!(row.boot, 0 | u64::MAX) || row.result != 0 {
        return Some("The flight computer needs commissioning recovery first.".into());
    }
    None
}
/// The FC reports its detailed phase; every other board the network value.
pub(super) fn board_state_label(board: Board, state: Option<u8>) -> String {
    match state.and_then(crate::types::u8_to_flight_state) {
        None => "Unknown".into(),
        Some(value) if board == Board::FlightComputer => {
            crate::mission_phase::detailed_label(value).into()
        }
        Some(value) => value.network().label().into(),
    }
}
/// Plain-language reason the station cannot resync any board right now,
/// including commands still waiting on the network. Used at PREPARE.
pub(crate) fn resync_host_block_reason(state: &AppState) -> Option<String> {
    resync_work_block_reason(state).or_else(|| crate::gse::operator_reset_block_reason(state))
}
/// The same window from RAM owners only. A confirmed resync rechecks this while
/// its own recovery packets keep the router busy.
pub(crate) fn resync_work_block_reason(state: &AppState) -> Option<String> {
    use crate::types::FlightState as F;
    let phase = state.local_flight_state_snapshot();
    match phase {
        F::Startup if crate::runtime_mode::is_test_fire() => return Some("The station is in Startup and moves to Idle on its own. In test fire, Resync matches a board to a fill phase or Armed; use Review recovery or Reset all boards to return a board to Startup or Idle.".into()),
        F::Idle if crate::runtime_mode::is_test_fire() => return Some("The station is Idle. In test fire, use Review recovery (Recover to Idle) to return a board to Idle; Resync is for the fill phases and Armed.".into()),
        F::Aborted => return Some("The station is Aborted, so Resync cannot clear a board's Abort. Use Review recovery or Reset all boards.".into()),
        _ if resync_target(phase).is_none() => return Some("Resync is not available in flight (Launch until Landed): nothing aborts or acts automatically then, and the Flight Computer owns the flight states. It is available again once the station is Landed.".into()),
        _ => {}
    }
    if crate::gse::overpressure_holds_abort(state) {
        return Some("A tank overpressure is latched, so a board Abort may still be protecting the tank. Acknowledge the overpressure once pressure is below relief, then use Review recovery or Reset all boards.".into());
    }
    crate::gse::operator_work_block_reason(state)
}
/// Plain-language reason this board cannot be resynced, from its last readback.
/// PREPARE repeats every check against a fresh dedicated query.
pub(super) fn resync_board_block_reason(
    board: Board,
    row: Option<&Readback>,
    target: Option<u8>,
) -> Option<String> {
    let Some(row) = row else {
        return Some("No board readback yet. Query the board first.".into());
    };
    if row.flags & RESYNC_IMPLEMENTATION == 0 {
        return Some("This board's firmware does not support Resync.".into());
    }
    if matches!(row.boot, 0 | u64::MAX) || row.result == 7 {
        return Some("The board needs commissioning first. Use Review recovery.".into());
    }
    if !resync_outputs_ready(board, row, target) && target.is_some_and(|phase| phase <= 1) {
        return Some("This board's outputs do not read back consistently, so Resync cannot verify them. Query the board again, or use Reset all boards.".into());
    }
    if !resync_outputs_ready(board, row, target) {
        return Some("Resync never moves outputs, and this board's outputs do not read safe. Use Review recovery or Reset all boards.".into());
    }
    if let Some(phase) = target
        && network_state(row.state) == Some(phase)
        && row.flags & 1 == 0
    {
        return Some(format!(
            "The board already matches the station ({}).",
            phase_label(phase)
        ));
    }
    None
}
/// The board refuses RESYNC unless its commanded outputs already read safe;
/// it never drives them. Mirror that here so the operator sees why.
/// Resync to a fill phase or Armed never moves an output, so they must
/// already read safe. Resync to Startup or Idle drives every output of the
/// board to its safe state itself (igniter, supplies, valves, stepper asleep)
/// before it changes state, so its outputs need only be readable and
/// consistent; a board left in Launch with its stepper holding is the case
/// this exists for.
pub(super) fn resync_outputs_ready(board: Board, row: &Readback, target: Option<u8>) -> bool {
    if target.is_some_and(|phase| phase <= 1) {
        return row.flags & (STATE_VALID | OUTPUTS_VALID) == STATE_VALID | OUTPUTS_VALID
            && query_domain_consistent(board, row);
    }
    resync_outputs_safe(board, row)
}
pub(super) fn resync_outputs_safe(board: Board, row: &Readback) -> bool {
    row.flags & (STATE_VALID | OUTPUTS_VALID | 2) == STATE_VALID | OUTPUTS_VALID | 2
        && safe_output_mask(board) == Some(row.outputs)
}
/// Commanded-register safe domains from the actual board owners. VB's safe
/// state opens both servos (bits1/2) and switches its pilot solenoid off.
/// These are commanded registers, never mechanical position verification.
// Safety catalog (About safety): reset-all-boards. Keep backend/src/safety_catalog_rules.rs in step.
pub(super) fn safe_output_mask(board: Board) -> Option<u32> {
    match board {
        Board::ActuatorBoard | Board::FlightComputer => Some(0),
        Board::ValveBoard => Some(6),
        _ => None,
    }
}
pub(super) fn query_domain_consistent(board: Board, row: &Readback) -> bool {
    match safe_output_mask(board) {
        Some(mask) => row.flags & 2 == 0 || row.flags & OUTPUTS_VALID != 0 && row.outputs == mask,
        None => row.flags & (2 | OUTPUTS_VALID) == 0,
    }
}
/// Explanatory status only. It never grants a recovery ticket or changes the
/// nonce/boot/epoch freshness and source-time checks at PREPARE/CONFIRM.
pub(super) fn recovery_diagnostic(
    primary: bool,
    verified: bool,
    network_utc_available: bool,
    observation: Option<&Observation>,
    query: Option<&Query>,
    now: Stamp,
    reconcilable: bool,
) -> (&'static str, &'static str) {
    if !primary {
        return (
            "not_primary",
            "Recovery authority belongs to the current primary.",
        );
    }
    if !verified {
        return (
            "endpoint_unverified",
            "Dedicated recovery endpoint is not verified. Query and recovery are unavailable.",
        );
    }
    if !network_utc_available {
        return (
            "network_utc_unavailable",
            "Network UTC is unavailable. Query remains read-only; establish network time before preparing recovery.",
        );
    }
    let Some(observation) = observation else {
        return if query.is_some_and(|q| {
            !q.received
                && now
                    .checked_duration_since(q.sent)
                    .is_some_and(|age| age <= QUERY_TTL)
        }) {
            (
                "query_pending",
                "Query is awaiting board readback. No recovery has been sent.",
            )
        } else {
            (
                "query_required",
                "Waiting for automatic board status. Recovery needs an identified board and explicit confirmation.",
            )
        };
    };
    if !observation.fresh(now) {
        return if observation.value.boot == u64::MAX {
            (
                "commissioning_readback_expired",
                "This board needs explicit commissioning. Status refreshes automatically; Recover checks a fresh readback before confirmation.",
            )
        } else {
            (
                "readback_expired",
                "The board readback is older than fifteen seconds. Status refreshes automatically; preparing Recover requests a fresh readback.",
            )
        };
    }
    let row = &observation.value;
    if row.boot == u64::MAX && row.result == 7 {
        return (
            "commissioning_required",
            "Not yet commissioned. The first confirmed Recover provisions identity and keeps outputs inhibited. A fresh status check and separate second confirmation apply the requested state.",
        );
    }
    if row.boot == 0 && !reconcilable {
        return (
            "identity_unavailable",
            "The board has no usable recovery identity. A zero boot generation does not authorize commissioning; inspect its query result.",
        );
    }
    if row.result == 4 {
        return (
            "stale_recovery_context",
            "The board rejected a stale recovery context. Check network time; status refreshes automatically before another attempt.",
        );
    }
    if row.result == 7 {
        return (
            "board_io",
            "The board reports a storage or identity recovery error. Recovery requires a new explicit confirmation; this is not a completed reset.",
        );
    }
    (
        "readback_current",
        "Current board readback. Recovery still requires explicit confirmation and fresh server checks.",
    )
}
