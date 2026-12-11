//! Primary-owned, cancellation-independent verified recovery. An SDK delivery
//! receipt is never board completion. No recovery runs during status viewing.
use super::*;
use crate::{
    launch_history::{
        RecoveryFence, RecoveryIntent, RecoveryIntentKind, RecoveryPending, RecoveryTarget,
    },
    operator_queue::Token,
};
use std::{collections::VecDeque, sync::atomic::Ordering};
use tokio::task::JoinHandle;

mod confirm;
mod host_admission;
mod prepare;
mod query;
mod quiesce;
mod run;
mod types;
pub(crate) use types::*;
// Explicit: `super::*` also brings a `Runtime`; this one is the coordinator's.
pub(super) use confirm::*;
pub(crate) use host_admission::*;
pub(super) use prepare::*;
use query::*;
pub(crate) use quiesce::*;
pub(crate) use run::*;
pub(super) use types::Runtime;

const CONFIRM_TTL: Duration = Duration::from_secs(30);
const QUIESCE_TTL: Duration = Duration::from_secs(12);
const POLL: Duration = Duration::from_millis(500);
/// A prepare's fresh queries, first asks and re-asks of readbacks past half
/// their freshness together, end within this (wall-scaled in simulation).
const PREPARE_QUERY_BUDGET: Duration = Duration::from_secs(30);
const _: () =
    assert!(POLL.as_millis() * super::exchange::POLL_BUDGET as u128 > QUERY_TTL.as_millis());
/// Wall-clock waits on a board's network reply (fresh query, SDK delivery
/// drain, poll cadence). A firmware_sim bay runs many times slower than real
/// time, so these stretch with GS_SIM_WALL_FRESHNESS_SCALE in simulator
/// builds only; every other build keeps the operational value. Local host
/// waits (journal, proxy lease, receiver drain) are never stretched.
fn network_wait(base: Duration) -> Duration {
    crate::sim_freshness::wall(base)
}
#[cfg(test)]
#[path = "coordinator_c_board_tests.rs"]
mod c_board_ordering_tests;
#[cfg(test)]
#[path = "coordinator_control_drain_tests.rs"]
mod control_drain_tests;
#[cfg(test)]
#[path = "coordinator_prepare_admission_tests.rs"]
mod prepare_admission_tests;
#[cfg(test)]
#[path = "coordinator_query_reask_tests.rs"]
mod query_reask_tests;
#[path = "station_recover.rs"]
pub(crate) mod station_recover;

#[cfg(test)]
mod network_wait_tests {
    use super::*;
    /// Only a firmware_sim (non test-fire, non Pi) build may stretch the waits
    /// on a board's network reply; every other build keeps 15 s / 12 s / 500 ms.
    #[test]
    fn network_waits_keep_operational_values_outside_simulator_builds() {
        let scale = crate::sim_freshness::scale() as u32;
        if !crate::sim_freshness::scaling_build() {
            assert_eq!(scale, 1);
        }
        assert_eq!(network_wait(QUERY_TTL), QUERY_TTL * scale);
        assert_eq!(network_wait(QUIESCE_TTL), QUIESCE_TTL * scale);
        assert_eq!(network_wait(POLL), POLL * scale);
        assert_eq!(QUERY_TTL, Duration::from_secs(15));
        assert_eq!(QUIESCE_TTL, Duration::from_secs(12));
        assert_eq!(POLL, Duration::from_millis(500));
    }
}

#[cfg(test)]
mod explicit_launch_reset_tests;

#[cfg(test)]
mod shutdown_durability_tests;

#[cfg(test)]
mod tests;

// The safety catalog (safety_catalog_rules.rs `enforced_in`) cites the
// functions below by this file's path, so they stay here.
pub(super) fn quiesce_blockers(
    state: &AppState,
    router: &sedsnet::router::Router,
    scope: QuiesceScope,
) -> Vec<Blocker> {
    let ledger = |state: &AppState| {
        let mut out = Vec::new();
        if state.has_pending_umbilical_control_tx()
            && link_reaches_targets(state, router, scope, "umbilical_comms")
        {
            out.push(Blocker::Link("umbilical link to the fill boards"));
        }
        if state.has_pending_radio_control_tx()
            && link_reaches_targets(state, router, scope, "rocket_comms")
        {
            out.push(Blocker::Link("AV-bay radio link"));
        }
        out
    };
    let mut blockers = ledger(state);
    #[cfg(test)]
    if ABORT_DRAIN_HOLD.load(std::sync::atomic::Ordering::Acquire) {
        blockers.push(Blocker::Frame {
            name: "ABORT",
            boards: scope.targets,
            unnamed: false,
            retries: 0,
            supersedable: false,
        });
    }
    let mut rows = None;
    let affected = scope.with_relays();
    for name in crate::telemetry_task::RECOVERY_CONTROL_TYPES {
        if !scope.av_bay() && AV_BAY_ONLY_TYPES.contains(name) {
            continue;
        }
        let ty = crate::telemetry_schema::data_type(name);
        match crate::abort_retirement::try_has_pending_reliable_tx_type(router, ty) {
            Ok(false) => continue,
            Err(_) => {
                blockers.push(Blocker::RouterBusy);
                continue;
            }
            Ok(true) => {}
        }
        let rows = rows.get_or_insert_with(|| router.export_reliable_pending_stats());
        let mut boards = 0u8;
        let mut retries = 0u32;
        // A retired automatic ABORT is never sent again: it owes nothing.
        let typed = rows
            .iter()
            .filter(|row| {
                row.data_type == ty && !crate::abort_retirement::is_retired(router, row.packet_id)
            })
            .collect::<Vec<_>>();
        // Pending in the SDK but not yet a tracked end-to-end delivery: its
        // destinations are unknown.
        let mut unnamed = typed.is_empty();
        for row in typed {
            let mut owed = row.pending_destinations.is_empty();
            for owner in &row.pending_destinations {
                match pending_destination_board(router, *owner) {
                    Some(board) if affected.contains(board) => {
                        boards |= 1 << index(board).unwrap();
                        owed = true;
                    }
                    Some(_) => {}
                    None => unnamed = true,
                }
            }
            unnamed |= row.pending_destinations.is_empty();
            if owed {
                retries = retries.max(row.retries);
            }
        }
        if boards != 0 || unnamed {
            blockers.push(Blocker::Frame {
                name,
                boards,
                unnamed,
                retries,
                supersedable: SUPERSEDABLE_TYPES.contains(name),
            });
        }
    }
    if !blockers.is_empty() {
        return blockers;
    }
    // Close the SDK→physical ownership handoff window.
    ledger(state)
}

/// Finish an unpublished pending recovery once every one of its boards has a
/// fresh verified readback that is healthy, not aborted, in Startup or Idle,
/// with the same boot and the same or a newer recovery epoch than its target
/// (`pending_target_satisfied`). This is how the station leaves a failed Reset
/// all whose boards nevertheless read back healthy, and the last step after
/// the operator recovered the remaining boards one at a time. It runs only
/// while no recovery is running or being confirmed, sends nothing to any
/// board and claims no reset: a real Launch attempt keeps Launch locked
/// (in HITL `try_release_launch_lock` then releases it once the station is
/// ready). Returns true when it finished the recovery.
// Safety catalog (About safety): reset-all-boards. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn complete_satisfied_pending(state: &Arc<AppState>) -> bool {
    let Ok(names) = finish_pending(state, 0) else {
        return false;
    };
    log::info!("Unfinished board recovery finished: {names} read back healthy");
    state.add_notification(format!(
        "Board recovery finished: {names} now read back healthy, not aborted, in Startup or Idle. Commands are available again."));
    true
}

/// Explicit administrator waiver: finish an unfinished recovery whose every
/// present target reads back healthy, leaving out boards that have not been
/// on the network for `BOARD_SEEN_TIMEOUT_MS`. Nothing is sent to any board.
/// The request must name exactly the absent boards, and the waiver is
/// recorded in the launch journal. A board left out that comes back aborted
/// still blocks Launch through the Abort roster.
// Safety catalog (About safety): reset-all-boards. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) async fn finish_without_absent(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<FinishWithoutAbsentRequest>,
) -> Response {
    let refuse = |status: StatusCode, message: &str| {
        (
            status,
            Json(json!({"error":"finish_without_absent_refused","message":message})),
        )
            .into_response()
    };
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    if principal.anonymous || !principal.is_admin() {
        return refuse(
            StatusCode::FORBIDDEN,
            "Only an administrator can finish a recovery without absent boards.",
        );
    }
    if !request.confirm {
        return refuse(
            StatusCode::BAD_REQUEST,
            "Confirm leaving out the absent boards.",
        );
    }
    let blockers = super::pending_blockers(&state);
    let absent = blockers.unsatisfied & blockers.absent;
    let present_blocking = blockers.unsatisfied & !blockers.absent;
    if present_blocking != 0 {
        return refuse(
            StatusCode::CONFLICT,
            &format!(
                "{} on the network still need recovery. Recover them first.",
                super::board_names(present_blocking).join(", ")
            ),
        );
    }
    if absent == 0 {
        return refuse(
            StatusCode::CONFLICT,
            "No absent board holds the unfinished recovery.",
        );
    }
    let mut named = request.boards.clone();
    named.sort();
    named.dedup();
    let mut expected = super::board_names(absent)
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    expected.sort();
    if named != expected {
        return refuse(
            StatusCode::CONFLICT,
            &format!(
                "The absent boards are now {}. Review and confirm again.",
                expected.join(", ")
            ),
        );
    }
    let actor = principal.username.clone().unwrap_or_default();
    let names = match finish_pending(&state, absent) {
        Ok(names) => names,
        Err(message) => return refuse(StatusCode::CONFLICT, message),
    };
    let waived = expected.join(", ");
    if let Err(error) = state.launch_history.lock().unwrap().record_recovery_waiver(
        crate::telemetry_task::get_current_timestamp_ms() as u64,
        &actor,
        expected.clone(),
    ) {
        log::error!("Recording the recovery waiver for {waived} failed: {error:#}");
    }
    log::warn!("Board recovery ({names}) finished by {actor} without absent boards: {waived}");
    state.add_notification(format!(
        "Board recovery finished by {actor} without {waived} (not on the network). Commands are available again. Recover {waived} when they return."));
    Json(json!({"finished":true,"waived":expected,"targets":names})).into_response()
}
