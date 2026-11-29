//! Operator, Abort and manual dispatch claims, and station recovery commits.

use super::*;

/// A generation-checked ordinary command owns its dispatch until this lease
/// drops; reset must quiesce these owners before publishing any board floor.
pub(crate) struct OperatorDispatchClaim(pub(super) std::sync::Arc<std::sync::atomic::AtomicUsize>);
impl Drop for OperatorDispatchClaim {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}
/// Capture before authentication/IO awaits; closed admission has no origin.
pub(crate) fn capture_operator_origin(state: &AppState) -> Option<u64> {
    let _dispatch = dispatch_gate();
    (!state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
        && state
            .operator_admission_barrier
            .load(std::sync::atomic::Ordering::Acquire)
            == 0)
        .then(|| automatic_generation(state))
}
pub(crate) fn claim_operator_dispatch(
    state: &AppState,
    generation: u64,
) -> Option<OperatorDispatchClaim> {
    let _dispatch = dispatch_gate();
    claim_operator_dispatch_under_gate(state, generation)
}
/// The same lease without the dispatch gate, which is held across disk writes
/// an automatic abort must not wait for. The gate orders a claim against the
/// barrier; here the count is raised first and the barrier read after it, and
/// `close_operator_admission` closes the barrier before anyone reads the count,
/// so one of the two always sees the other.
pub(crate) fn claim_abort_dispatch(
    state: &AppState,
    generation: u64,
) -> Option<OperatorDispatchClaim> {
    use std::sync::atomic::Ordering;
    let open = || {
        generation == automatic_generation(state)
            && state.operator_admission_barrier.load(Ordering::SeqCst) == 0
    };
    if !open() {
        return None;
    }
    let claim = claim_operator_inflight(state)?;
    std::sync::atomic::fence(Ordering::SeqCst);
    open().then_some(claim)
}
/// Only this RAM flag is published under the dispatch gate; file IO remains
/// entirely in the settings worker after this helper returns.
pub(crate) fn claim_plumbing_settings_dispatch(
    state: &AppState,
    generation: u64,
) -> Option<OperatorDispatchClaim> {
    let _dispatch = dispatch_gate();
    let claim = claim_operator_dispatch_under_gate(state, generation)?;
    if state.plumbing_drive.motion_worker_pending() {
        return None;
    }
    state.board_abort.change_launch_context_if(|| {
        state.plumbing_drive.begin_settings();
        true
    });
    Some(claim)
}
pub(super) fn claim_operator_dispatch_under_gate(
    state: &AppState,
    generation: u64,
) -> Option<OperatorDispatchClaim> {
    if generation != automatic_generation(state)
        || state
            .operator_admission_barrier
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
    {
        #[cfg(all(test, not(feature = "firmware_sim")))]
        if !crate::runtime_mode::is_hitl_or_test_fire() {
            crate::normal_publication_probe::claim_refused(state, generation);
        }
        return None;
    }
    claim_operator_inflight(state)
}
pub(super) fn claim_operator_inflight(state: &AppState) -> Option<OperatorDispatchClaim> {
    let count = &state.operator_dispatch_inflight;
    let mut current = count.load(std::sync::atomic::Ordering::Acquire);
    loop {
        let next = current.checked_add(1)?;
        match count.compare_exchange_weak(
            current,
            next,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) => {
                let claim = OperatorDispatchClaim(count.clone());
                if state
                    .shutdown_requested
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    drop(claim);
                    return None;
                }
                return Some(claim);
            }
            Err(observed) => current = observed,
        }
    }
}
/// A sealed safe direction may cross a retained recovery barrier without
/// reopening it. Retire the coordinator's original quiescence proof first.
#[cfg(test)]
pub(crate) fn admit_safe_manual<T>(
    state: &AppState,
    intent: &crate::operator_queue::safe_manual::Intent,
    offer: impl FnOnce() -> T,
) -> Option<(T, OperatorDispatchClaim)> {
    admit_safe_manual_unless_unadmitted(state, intent, offer, |_| false)
}
/// `unadmitted` marks a result the SDK never took ownership of (its core was
/// held). That offer leaves the relief epoch where it was, so the caller may
/// offer the same intent again.
pub(crate) fn admit_safe_manual_unless_unadmitted<T>(
    state: &AppState,
    intent: &crate::operator_queue::safe_manual::Intent,
    offer: impl FnOnce() -> T,
    unadmitted: impl Fn(&T) -> bool,
) -> Option<(T, OperatorDispatchClaim)> {
    use std::sync::atomic::Ordering;
    let _dispatch = dispatch_gate();
    if !intent.current(state)
        || state.operator_queue.fill_launch_active()
        || !state.action_policy.lock().unwrap().software_buttons_enabled
    {
        return None;
    }
    let token = intent.token();
    state
        .manual_abort_intent
        .admit_safe_if_epoch_unchanged(token.manual_epoch, || {
            state
                .deferred_abort
                .admit_safe_if_epoch_unchanged(token.observed_manual_epoch, || {
                    let count = &state.operator_dispatch_inflight;
                    let mut current = count.load(Ordering::Acquire);
                    loop {
                        match count.compare_exchange_weak(
                            current,
                            current.checked_add(1)?,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        ) {
                            Ok(_) => break,
                            Err(observed) => current = observed,
                        }
                    }
                    let claim = OperatorDispatchClaim(count.clone());
                    if !state
                        .operator_queue
                        .advance_relief_epoch(token.relief_epoch)
                    {
                        return None;
                    }
                    let result = offer();
                    if unadmitted(&result) {
                        state
                            .operator_queue
                            .restore_relief_epoch(token.relief_epoch);
                    }
                    Some((result, claim))
                })
                .flatten()
        })
        .flatten()
}
pub(crate) fn claim_manual_dispatch(
    state: &AppState,
    generation: u64,
    origin: Option<crate::operator_queue::manual_origin::Origin>,
) -> Option<OperatorDispatchClaim> {
    let _dispatch = dispatch_gate();
    if let Some(origin) = origin {
        if origin.generation() != generation || !origin.dispatched(state) {
            return None;
        }
        claim_operator_inflight(state)
    } else {
        claim_operator_dispatch_under_gate(state, generation)
    }
}
/// The SDK callback never takes these locks. Marked automatic observations must
/// pass the same current launch/reset boundary as automatic command producers.
/// Explicit local human Stop, ALREADY owned by SDK. No generic received Abort
/// can manufacture this receipt. Only bounded RAM changes occur under guards.
pub(crate) fn commit_local_manual_stop(
    state: &AppState,
    claim: &crate::manual_abort_intent::Claim,
    receipt: &crate::manual_abort_utc::LocalStopAdmission,
) -> bool {
    if matches!(receipt.generation(), 0 | u64::MAX)
        || receipt.epoch() != claim.epoch()
        || state
            .shutdown_requested
            .load(std::sync::atomic::Ordering::Acquire)
    {
        return false;
    }
    // Never the dispatch gate: it is held across disk writes. The Stop owner's
    // own lock orders this instead. Every admission that moves the flight
    // state, clears the latch or advances the generation does so inside
    // `admit_if_unchanged`, which refuses while this Abort is published.
    loop {
        let committed =
            claim.with_current_publication(&state.manual_abort_intent, receipt.wire(), || {
                if receipt.generation() != automatic_generation(state) {
                    return Some(false);
                }
                // Phase admission holds the flight state and then takes the Stop
                // owner's lock, so it is only tried here.
                let mut current = match state.state.try_lock() {
                    Ok(current) => current,
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => return None,
                };
                *current = FlightState::Aborted;
                state.clear_launch_sequence_command_pending();
                state.launch_mode_gate.clear_sent();
                state.set_abort_indicator_latched(true);
                Some(true)
            });
        match committed {
            None => return false,
            Some(Some(committed)) => return committed,
            Some(None) => std::thread::sleep(std::time::Duration::from_micros(200)),
        }
    }
}
/// Never the dispatch gate or the GSE lock: both are held across disk writes.
/// A manual observation stands whatever is being dispatched; Launch and
/// recovery admission are ordered against it by the observation inbox
/// (`admit_if_no_manual_since`). An automatic one passes the abort boundary;
/// None while a Launch is being saved, which decides whether it counts.
pub(crate) fn accept_observed_abort(
    state: &AppState,
    automatic: bool,
    generation: u64,
) -> Option<bool> {
    let latch = || {
        state.clear_launch_sequence_command_pending();
        state.launch_mode_gate.clear_sent();
        state.set_abort_indicator_latched(true);
    };
    if !automatic {
        latch();
        return Some(true);
    }
    if generation != automatic_generation(state) || automatic_abort_superseded(state) {
        return Some(false);
    }
    automatic_abort::within_abort_boundary(state, latch).map(|within| within.is_some())
}
/// A retained manual Stop supersedes new automatic intent. Not the shared
/// indicator: a claimed automatic abort sets it before its own SDK admission.
/// Unsafe output admission has its own fence.
pub(super) fn automatic_abort_superseded(state: &AppState) -> bool {
    state.manual_abort_intent.pending_epoch().is_some() || state.deferred_abort.manual_pending()
}
/// Host work that keeps Recover station refused, from RAM only and without
/// waiting on the GSE owner (the action policy asks this too). The GSE's own
/// automatic-abort claim must be cleared first: outside HITL it restores the
/// station Aborted on restart.
pub(crate) fn station_recovery_work_block_reason(state: &AppState) -> Option<String> {
    {
        let Ok(rt) = state.gse.try_lock() else {
            return Some("The GSE runtime is busy; try again in a moment.".into());
        };
        if engine_blocks_operator_reset(&rt) {
            return Some("A GSE sequence is running; pause or cancel it first.".into());
        }
        if cold_flow::runtime_active(&rt) {
            return Some("Cold flow is running; stop it first.".into());
        }
        if !crate::runtime_mode::is_hitl() {
            if state.gse.abort.in_flight() || rt.operational.running {
                return Some("An operation or automatic abort is still running.".into());
            }
            if rt.operational.saved.automatic_abort_claimed {
                return Some(
                    "The GSE automatic abort is still latched; use Clear GSE abort first.".into(),
                );
            }
        }
    }
    if state.manual_abort_intent.pending_epoch().is_some() || state.deferred_abort.manual_pending()
    {
        return Some("A manual Abort is still being delivered.".into());
    }
    None
}
/// What an admitted Recover station saw before it was checked, so the RAM
/// commit can refuse if an Abort or a reset arrived in between.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StationRecoveryBasis {
    pub(crate) generation: u64,
    pub(crate) manual_epoch: u64,
    pub(crate) observed_manual_epoch: u64,
    pub(crate) abort_revision: u64,
}
impl StationRecoveryBasis {
    pub(crate) fn capture(state: &AppState) -> Self {
        Self {
            generation: automatic_generation(state),
            manual_epoch: state.manual_abort_intent.epoch(),
            observed_manual_epoch: state.deferred_abort.manual_epoch(),
            abort_revision: state.board_abort.abort_revision(),
        }
    }
}
/// Recover station's RAM commit: clear the station's own Abort latch and, when
/// the station is Aborted, move it to `next` (Startup, or Idle in HITL). Only
/// bounded RAM changes under the dispatch gate and the Stop owners, the same
/// order as a local Stop's commit, so a Stop or a board Abort either lands
/// before this (and it refuses) or after it (and latches again). Nothing is
/// sent to any board here. Returns the state it left (None: only the latch
/// was cleared, the station was already in Startup or Idle).
// Safety catalog (About safety): recover-station. Keep backend/src/safety_catalog_rules.rs in step.
pub(crate) fn commit_station_recovery(
    state: &AppState,
    basis: StationRecoveryBasis,
    next: FlightState,
) -> Result<Option<FlightState>, &'static str> {
    let _dispatch = dispatch_gate();
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Err("The ground station is shutting down.");
    }
    if state
        .operator_admission_barrier
        .load(std::sync::atomic::Ordering::Acquire)
        != 0
        || basis.generation != automatic_generation(state)
    {
        return Err("A board recovery or reset started; check the station and try again.");
    }
    if state.board_abort.abort_revision() != basis.abort_revision {
        return Err("A board reported Abort while this was being checked; recover it first.");
    }
    state
        .manual_abort_intent
        .admit_if_unchanged(basis.manual_epoch, || {
            state.deferred_abort.admit_if_no_manual_since(basis.observed_manual_epoch, || {
                let mut current = state.state.lock().unwrap();
                let previous = *current;
                let moved = match previous {
                    FlightState::Aborted => {
                        *current = next;
                        Some(previous)
                    }
                    FlightState::Startup | FlightState::Idle => None,
                    _ => return Err("The station left Aborted, Startup or Idle; check it and try again."),
                };
                state.set_abort_indicator_latched(false);
                Ok(moved)
            })
        })
        .flatten()
        .ok_or("A Stop or Abort arrived while this was being checked; the station stays aborted.")?
}
