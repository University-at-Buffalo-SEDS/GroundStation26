//! FC reset policy and host-action admission.

use super::*;

/// The GS-authorised FC reset to Startup from any FC state (CONTRACT.md
/// "Reset protocol"). Wire operation 3, FC only, no Abort first.
pub(crate) const FC_RESET_ACTION: &str = "reset_fc_startup";
pub(crate) const FC_RESET_PHRASE: &str = "RESET FC TO STARTUP";
/// Pending Rylan's decision. false follows the contract: every FC phase is
/// allowed, with a warning. true refuses Ascent, Coast and Apogee while no
/// drogue deployment has been seen.
pub(super) const FC_RESET_REFUSE_BEFORE_AUTOMATIC_DEPLOY: bool = false;
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FcResetPolicy {
    Allowed { warning: Option<String> },
    Refused(String),
}
/// The one place that decides which FC phases the reset may run from.
pub(crate) fn fc_reset_any_state_policy(
    fc_phase: Option<crate::types::FlightState>,
    drogue_seen: bool,
) -> FcResetPolicy {
    use crate::types::FlightState as F;
    let Some(phase) = fc_phase else {
        return FcResetPolicy::Allowed { warning: None };
    };
    let label = crate::mission_phase::detailed_label(phase);
    if FC_RESET_REFUSE_BEFORE_AUTOMATIC_DEPLOY
        && matches!(phase, F::Ascent | F::Coast | F::Apogee)
        && !drogue_seen
    {
        return FcResetPolicy::Refused(format!(
            "FC in {label}: the reset waits for the automatic deploy."
        ));
    }
    let warning = matches!(phase, F::Launch | F::Ascent | F::Coast | F::Apogee | F::Descent | F::Reefing | F::InFlight)
        .then(|| format!("FC in {label}: after reset the FC will NOT deploy automatically; only manual Deploy/Expand."));
    FcResetPolicy::Allowed { warning }
}
/// HITL Reset all boards sends the FC operation 3 when its readback is past
/// Startup and it advertises it; otherwise the FC gets the ordinary RECOVER.
pub(super) fn hitl_reset_all_fc(action: &str, board: Board, row: &Readback) -> bool {
    crate::runtime_mode::is_hitl()
        && matches!(action, "reset_startup" | "reset_startup_all7")
        && board == Board::FlightComputer
        && row.state.is_some_and(|state| state != 0)
        && row.flags & super::super::FC_RESET_ANY_STATE != 0
}
/// Why the station cannot start the FC reset now, from host owners only.
/// `admission` also refuses while a command to the FC is still owed; an
/// admitted reset's own scoped quiesce decides that afterwards.
pub(crate) fn fc_reset_host_block_reason(state: &AppState, admission: bool) -> Option<String> {
    let router = state.topology_router.get()?;
    if crate::operator_command_resend::deploy_in_progress(router) {
        return Some("A deploy is in progress; wait for it to finish.".into());
    }
    if admission {
        let owed = [
            crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
            crate::telemetry_schema::data_type("ABORT"),
            crate::telemetry_schema::data_type("FLIGHT_STATE"),
        ];
        if state.manual_abort_intent.pending_epoch().is_some()
            || state.deferred_abort.manual_pending()
            || router
                .export_reliable_pending_stats()
                .iter()
                .any(|row| owed.contains(&row.data_type))
        {
            return Some("A command to the flight computer is still being delivered.".into());
        }
    }
    None
}
pub(in crate::board_recovery) fn host_safe(state: &AppState) -> bool {
    matches!(
        state.local_flight_state_snapshot(),
        crate::types::FlightState::Startup
            | crate::types::FlightState::Idle
            | crate::types::FlightState::Aborted
    ) && crate::gse::verified_recovery_host_idle(state)
}
/// Operators may reset without a reboot from any point up to and including
/// Launch, and after landing, once host work has drained. Never during powered or
/// descending flight. This grants only a fresh board transaction, never completion
/// inferred from host time.
pub(in crate::board_recovery) fn host_action_allowed(state: &AppState, action: &str) -> bool {
    host_action_allowed_with(state, action, true)
}
/// Admission's host check. `RouterBusy` only when the drained-router check
/// found the SDK core held: nothing was decided and the check may run again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::board_recovery) enum HostAdmission {
    Allowed,
    Refused,
    RouterBusy,
}
pub(in crate::board_recovery) fn host_admission(state: &AppState, action: &str) -> HostAdmission {
    host_admission_with(state, action, true)
}
/// `router_drained` also requires that no ABORT or output command is still
/// owed to any board. Admission (PREPARE/CONFIRM) asks for that; an admitted
/// recovery does not, because its own scoped quiesce (`wait_sdk`) decides
/// which in-flight frames matter to its boards, and an unrelated command
/// still retrying to another board must not abort it midway.
pub(super) fn host_action_allowed_with(
    state: &AppState,
    action: &str,
    router_drained: bool,
) -> bool {
    host_admission_with(state, action, router_drained) == HostAdmission::Allowed
}
pub(super) fn host_admission_with(
    state: &AppState,
    action: &str,
    router_drained: bool,
) -> HostAdmission {
    let allowed = |yes: bool| {
        if yes {
            HostAdmission::Allowed
        } else {
            HostAdmission::Refused
        }
    };
    // Resync has its own phase window (resync_target), with no
    // sequence moving valves and no active overpressure latch.
    if action == "resync" {
        return allowed(resync_work_block_reason(state).is_none());
    }
    // The FC reset to Startup runs from any station phase; it refuses only
    // while a deploy or a command to the FC is still in progress.
    if action == FC_RESET_ACTION {
        return allowed(fc_reset_host_block_reason(state, router_drained).is_none());
    }
    if host_safe(state) {
        return HostAdmission::Allowed;
    }
    // HITL bench: Reset all boards also un-sticks an FC left in flight (for
    // example Descent after an operator deploy) through its op-3 reset,
    // under the same refusals as the explicit FC reset.
    if action == "reset_startup"
        && crate::runtime_mode::is_hitl()
        && state.local_flight_state_snapshot().is_in_flight()
        && fc_reset_host_block_reason(state, router_drained).is_some()
    {
        return HostAdmission::Refused;
    }
    if action == "reset_startup" && {
        use crate::types::FlightState as F;
        let flight_state = state.local_flight_state_snapshot();
        matches!(flight_state, F::Launch | F::Landed | F::Recovery)
            || crate::gse::prelaunch_flight_state(flight_state)
            || crate::runtime_mode::is_hitl() && flight_state.is_in_flight()
    } {
        return if router_drained {
            match crate::gse::try_operator_reset_host_idle(state) {
                Ok(idle) => allowed(idle),
                Err(_) => HostAdmission::RouterBusy,
            }
        } else {
            allowed(crate::gse::operator_reset_host_idle_ram(state))
        };
    }
    HostAdmission::Refused
}
/// Why PREPARE's host check failed, naming what to do next.
pub(super) fn prepare_host_block_reason(state: &AppState, action: &str) -> String {
    if action == FC_RESET_ACTION {
        return fc_reset_host_block_reason(state, true)
            .unwrap_or_else(|| "The flight computer reset is not available right now.".into());
    }
    if action == "resync" {
        return resync_work_block_reason(state)
            .unwrap_or_else(|| "Resync is not allowed in the station's current phase.".into());
    }
    if let Some(reason) = crate::gse::operator_reset_block_reason(state) {
        return reason;
    }
    if action == "reset_startup" {
        if crate::runtime_mode::is_hitl()
            && let Some(reason) = fc_reset_host_block_reason(state, true)
        {
            return reason;
        }
        return format!(
            "Reset all boards is not allowed while the station is in {:?}; wait for the flight to end.",
            state.local_flight_state_snapshot()
        );
    }
    format!(
        "Review recovery needs the station in Startup, Idle or Aborted (now {:?}). Use Reset all boards instead.",
        state.local_flight_state_snapshot()
    )
}
/// Why an admitted recovery's host check failed, for the operation message.
pub(super) fn owned_host_block_reason(state: &AppState, action: &str) -> String {
    if action == FC_RESET_ACTION {
        return fc_reset_host_block_reason(state, false).map_or_else(
            || "Flight computer reset stopped.".into(),
            |reason| format!("Flight computer reset stopped: {reason}"),
        );
    }
    if action == "resync" {
        return resync_work_block_reason(state).map_or_else(
            || "Resync stopped: the station's phase changed.".into(),
            |reason| format!("Resync stopped: {reason}"),
        );
    }
    if let Some(reason) = crate::gse::operator_work_block_reason(state) {
        return format!("Recovery stopped: {reason}");
    }
    format!(
        "Recovery stopped: the station moved to {:?}, where this recovery is not allowed.",
        state.local_flight_state_snapshot()
    )
}
/// The reset itself already cleared retained Launch inhibition. Finish what the
/// operator asked for: a stopped T-clock, cleared Launch and Stop latches and, in
/// HITL where nothing publishes it automatically, the Idle phase. Other builds
/// reach Idle through their Startup transition. Boards the reset could not reach
/// keep Launch locked if they return. The boards are already verified, so a clock
/// failure is reported rather than failing the reset.
/// A ticket stays usable only while the host action is allowed and, for
/// Resync, the station is still in the exact phase frozen at PREPARE.
pub(super) fn ticket_host_admission(state: &AppState, ticket: &Ticket) -> HostAdmission {
    match host_admission(state, &ticket.action) {
        HostAdmission::Allowed
            if ticket.action == "resync"
                && !ticket.targets.iter().all(|target| {
                    resync_target(state.local_flight_state_snapshot()) == Some(target.desired)
                }) =>
        {
            HostAdmission::Refused
        }
        admission => admission,
    }
}
pub(super) fn finish_operator_reset(state: &AppState, reset: u8) {
    state.board_abort.note_reset_completed(reset);
    crate::hitl_launch_watch::reset_all_completed(state);
    if let Err(error) = state.try_reset_launch_clock() {
        state.add_notification(format!(
            "Boards reset, but the T-clock did not reset: {error}"
        ));
    }
    state.set_launch_indicator_latched(false);
    state.set_abort_indicator_latched(false);
    if crate::runtime_mode::is_hitl()
        && state.local_flight_state_snapshot() == crate::types::FlightState::Startup
    {
        state.set_local_flight_state(crate::types::FlightState::Idle);
    }
}
pub(super) fn context_same(a: &Readback, b: &Readback) -> bool {
    // A dedicated fresh QUERY necessarily has a different nonce and uptime.
    a.boot == b.boot
        && a.epoch == b.epoch
        && a.state == b.state
        && a.result == b.result
        && a.flags == b.flags
        && a.outputs == b.outputs
}
pub(super) fn original_query_remaining(targets: &[Target], now: Stamp) -> Duration {
    targets
        .iter()
        .filter(|target| target.first_binding.is_none() && target.context.boot != u64::MAX)
        .map(|target| READBACK_TTL.saturating_sub(target.prepared_query.age(now)))
        .min()
        .unwrap_or(CONFIRM_TTL)
}
pub(super) fn normal_pre_exchange_query(
    target: &Target,
    now: Stamp,
) -> Result<Option<Observation>, &'static str> {
    if target.first_binding.is_some() || target.context.boot == u64::MAX {
        return Ok(None);
    }
    if !target.prepared_query.fresh(now) {
        return Err(
            "Original preparation query expired; prepare and confirm a fresh recovery intent",
        );
    }
    Ok(Some(target.prepared_query.clone()))
}
