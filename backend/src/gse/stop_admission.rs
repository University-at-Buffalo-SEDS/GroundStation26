//! Manual stop state, Abort-safe control and plumbing/controller admission under the stop fence.

use super::*;

/// Ownership snapshot taken before launch journal work. No intent lock is
/// held across durable I/O; a changed Stop epoch invalidates final admission.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LaunchAdmission {
    pub(super) board_abort_revision: u64,
    pub(super) generation: u64,
    pub(super) manual_epoch: u64,
    pub(super) observed_manual_epoch: u64,
}
impl LaunchAdmission {
    pub(super) fn trackable(&self) -> bool {
        self.manual_epoch != u64::MAX && self.observed_manual_epoch != u64::MAX
    }
    pub(super) fn capture_for_launch(
        state: &AppState,
        revision: Option<u64>,
    ) -> Result<Self, String> {
        Self::capture_for_launch_from(state, revision, None)
    }
    /// A held Launch (zero before Launch) keeps the Stop/reset ownership it
    /// had when pressed: any Stop or reset since then refuses admission.
    pub(super) fn capture_for_launch_from(
        state: &AppState,
        revision: Option<u64>,
        pressed: Option<Self>,
    ) -> Result<Self, String> {
        // Capture Stop first: a concurrent Stop cannot become a fresh epoch
        // between validating an older launch revision and taking its ticket.
        let mut ticket = pressed.unwrap_or_else(|| Self::capture(state));
        if !ticket.trackable() {
            return Err("Stop epoch exhausted; unsafe launch admission refused".into());
        }
        let revision = crate::board_abort::validate_launch_revision(state, revision)?;
        ticket.board_abort_revision = revision;
        Ok(ticket)
    }
    pub(super) fn remains_current(self, state: &AppState) -> bool {
        self.trackable()
            && self.generation == automatic_generation(state)
            && self.board_abort_revision == state.board_abort.abort_revision()
            && self.manual_epoch == state.manual_abort_intent.epoch()
            && self.observed_manual_epoch == state.deferred_abort.manual_epoch()
            && !manual_stop_pending(state)
    }
    pub(crate) fn automatic_board_context_current(self, state: &AppState) -> bool {
        state
            .board_abort
            .automatic_revision_current(self.board_abort_revision)
    }
    pub(crate) fn original_ownership(self) -> (u64, u64, u64) {
        (
            self.generation,
            self.manual_epoch,
            self.observed_manual_epoch,
        )
    }
    pub(crate) fn capture(state: &AppState) -> Self {
        Self {
            board_abort_revision: state.board_abort.abort_revision(),
            generation: automatic_generation(state),
            manual_epoch: state.manual_abort_intent.epoch(),
            observed_manual_epoch: state.deferred_abort.manual_epoch(),
        }
    }
}
/// Retention is not physical confirmation. Keep unsafe new controls fenced
/// until the pending Stop owner and its local observation have been handled.
/// A busy SDK owner is temporary uncertainty, never an observed Stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CurrentState {
    Current,
    PendingBusy,
    Invalid,
}
pub(super) fn manual_stop_ram_pending(state: &AppState) -> bool {
    state.manual_abort_intent.epoch() == u64::MAX
        || state.deferred_abort.manual_epoch() == u64::MAX
        || state.manual_abort_intent.pending_epoch().is_some()
        || state.deferred_abort.manual_pending()
        || state.abort_indicator_latched()
}
/// Nonwaiting inspection for pure RAM publication. Packet admission must use
/// the SDK's atomic pending-type queue operation, not this momentary sample.
pub(crate) fn manual_stop_state(state: &AppState) -> CurrentState {
    if manual_stop_ram_pending(state) {
        return CurrentState::Invalid;
    }
    let Some(router) = state.topology_router.get() else {
        return CurrentState::Current;
    };
    // Generated identity only: no schema lookup/init under application guards.
    match crate::abort_retirement::try_has_pending_reliable_tx_type(
        router,
        crate::telemetry_schema::types::ABORT,
    ) {
        Ok(false) => CurrentState::Current,
        Ok(true) => CurrentState::Invalid,
        Err(sedsnet::router::TryPendingTypeError::CoreBusy) => CurrentState::PendingBusy,
    }
}
pub(crate) fn manual_stop_pending(state: &AppState) -> bool {
    manual_stop_ram_pending(state)
        || state.topology_router.get().is_some_and(|router| {
            crate::abort_retirement::has_pending_reliable_tx_type(
                router,
                crate::telemetry_schema::data_type("ABORT"),
            )
        })
}
// Safety catalog (About safety): manual-stop. Keep backend/src/safety_catalog_rules.rs in step.
/// While the operator Abort is latched, `queue_controller_*` sends only the
/// abort-safe directions and drops every other fill-side output. Reset all
/// boards clears the latch, and so does Recover station once every board has
/// been recovered; recovering boards one at a time alone does not.
pub(crate) const ABORT_LATCH_OUTPUT_REFUSAL: &str = "The station Abort is still latched. \
Recovering boards does not clear it: use Recover station once every board is recovered, or \
Reset all boards. Until then the station sends only the safe direction (open Vent or Dump; \
close Pilot, Nitrogen or Nitrous; Igniter off).";
/// Why an operator fill-side output press would be dropped by the latched
/// station Abort, so the policy and /api/command refuse it with the reason
/// instead of answering "ok" and dropping it at send time. This reports the
/// existing rule; it does not change which directions the latch allows.
pub(crate) fn abort_latch_output_refusal(state: &AppState, name: &str) -> Option<&'static str> {
    if !state.abort_indicator_latched() || crate::rrls::is_rrls() {
        return None;
    }
    let (kind, byte) = crate::telemetry_task::fill_output_packet(state, name)?;
    (!abort_safe_control(kind, &[byte])).then_some(ABORT_LATCH_OUTPUT_REFUSAL)
}
/// A manual Abort's GSE outputs while the GSE lock or the dispatch gate is
/// held, as by a qualification record waiting on its disk: the supply closes
/// and the dump and vent opens that `handle_command` sends for that Abort
/// (`Engine::fault`), sent now instead of once the holder lets go. Nothing
/// when no engine sequence owned the valves at the last release of the lock,
/// or when both are free (the ordinary path then reacts at once). Waits for
/// no lock held across a disk write; the ordinary handling still follows and
/// repeats the same safe directions. Returns how many outputs were queued.
pub(crate) fn manual_stop_safing(state: &AppState) -> Result<usize, String> {
    if !state.gse.sequence_owned_valves() {
        return Ok(0);
    }
    let free = try_dispatch_gate().is_some_and(|_gate| match state.gse.try_lock() {
        Ok(_) | Err(std::sync::TryLockError::Poisoned(_)) => true,
        Err(std::sync::TryLockError::WouldBlock) => false,
    });
    if free {
        return Ok(0);
    }
    let Some(router) = state.topology_router.get() else {
        return Err("no hardware command router is available".into());
    };
    let mut queued = 0;
    for (index, open) in gse_sequence::RELIEVED.into_iter().enumerate() {
        let kind = crate::telemetry_schema::data_type(if index < 3 {
            "VALVE_COMMAND"
        } else {
            "ACTUATOR_COMMAND"
        });
        let payload = [if open { OPEN[index] } else { CLOSE[index] } | 0x80];
        // Only the hardware abort-safe directions: these pass every fence.
        if !abort_safe_control(kind, &payload) {
            continue;
        }
        match queue_controller_with_stop_fence(state, router, kind, &payload) {
            Ok(true) => {
                state.set_pending_umbilical_valve_state(KEYS[index], open);
                queued += 1;
            }
            Ok(false) => {}
            Err(error) => {
                let _ = crate::telemetry_task::dispatch_abort_tx(router);
                return Err(format!(
                    "{} not queued: {error:?}",
                    ["Pilot", "Vent", "Dump", "Nitrogen", "Nitrous"][index]
                ));
            }
        }
    }
    // Transmit only: received packets' handlers wait on the GSE lock.
    if let Err(error) = crate::telemetry_task::dispatch_abort_tx(router) {
        log::error!("Manual Abort GSE safing tx: {error:?}");
    }
    Ok(queued)
}
pub(crate) fn abort_safe_control(kind: sedsnet::config::DataType, payload: &[u8]) -> bool {
    if payload.len() != 1 {
        return false;
    }
    if kind == crate::telemetry_schema::data_type("FLIGHT_COMMAND") {
        // No flight-computer command passes a latched Abort. (The operator
        // Evaluation Abort that did is retired: Reset all boards cancels the
        // FC's evaluation as part of its reset to Startup.)
        return false;
    }
    let command = payload[0] & 0x7f;
    if kind == crate::telemetry_schema::data_type("VALVE_COMMAND") {
        command == ValveBoardCommands::PilotClose as u8
            || command == ValveBoardCommands::NormallyOpenOpen as u8
            || command == ValveBoardCommands::DumpOpen as u8
    } else if kind == crate::telemetry_schema::data_type("ACTUATOR_COMMAND") {
        command == ActuatorBoardCommands::IgniterOff as u8
            || command == ActuatorBoardCommands::NitrogenClose as u8
            || command == ActuatorBoardCommands::NitrousClose as u8
            // Tank overpressure: the AB enters its Abort safe state (all
            // outputs off). Automatic origin only; never a manual control.
            || payload[0] == overpressure::AB_ABORT_PAYLOAD
    } else {
        false
    }
}
/// Recording publication shares original Stop ordering. The same fixed
/// one-shot plan survives Busy; only its RAM store runs inside the final gate.
/// No pool/GSE/SDK/filesystem operation may run inside that plan.
pub(crate) fn with_fill_recording_publication(
    state: &AppState,
    origin: &crate::fill_recording::Origin,
    publication: &mut crate::fill_recording::Publication,
) -> Result<(), crate::fill_recording::Error> {
    use crate::fill_recording::Error;
    let _dispatch = dispatch_gate();
    origin.remaining()?;
    if state
        .operator_admission_barrier
        .load(std::sync::atomic::Ordering::Acquire)
        != 0
    {
        return Err(Error::Stale);
    }
    match manual_stop_state(state) {
        CurrentState::Current => {}
        CurrentState::PendingBusy => return Err(Error::PendingBusy),
        CurrentState::Invalid => return Err(Error::Stale),
    }
    with_stop_admission(state, origin.ticket(), || publication.apply(state))
        .map_err(|_| Error::Stale)?
}
pub(crate) fn fill_origin_current(state: &AppState, ticket: LaunchAdmission) -> CurrentState {
    let _dispatch = dispatch_gate();
    if state
        .operator_admission_barrier
        .load(std::sync::atomic::Ordering::Acquire)
        != 0
        || with_stop_admission(state, ticket, || ()).is_err()
    {
        return CurrentState::Invalid;
    }
    manual_stop_state(state)
}
pub(crate) fn recording_publication_gate() -> std::sync::MutexGuard<'static, ()> {
    dispatch_gate()
}
pub(crate) fn revoke_fill_recording(state: &AppState) {
    let _dispatch = dispatch_gate();
    state.fill_recording.revoke_under_dispatch();
}
/// Ordinary operators retain OperatorDispatchClaim through queue/flush; a
/// verified Reset must quiesce those leases before advancing generation.
/// Automatic apply already owns DISPATCH_GATE. Re-entering it here would
/// deadlock; this unit exposes no reset API without that quiescence contract.
pub(crate) fn plumbing_admission_ticket(state: &AppState) -> LaunchAdmission {
    LaunchAdmission::capture(state)
}
pub(crate) fn with_plumbing_admission<T>(
    state: &AppState,
    ticket: LaunchAdmission,
    admit: impl FnOnce() -> T,
) -> Result<T, &'static str> {
    with_plumbing_admission_inner(state, ticket, admit, false)
}
pub(super) fn with_plumbing_admission_inner<T>(
    state: &AppState,
    ticket: LaunchAdmission,
    admit: impl FnOnce() -> T,
    prepared: bool,
) -> Result<T, &'static str> {
    let _dispatch = dispatch_gate();
    if manual_stop_pending(state) {
        return Err("Manual Stop is pending; plumbing admission refused");
    }
    if prepared {
        #[cfg(test)]
        nonwaiting_admission_tests::after_prepared(state);
    }
    with_stop_admission(state, ticket, admit)
}
/// RAM-only original context. The motion callback MUST use atomic SDK
/// pending-ABORT admission; no blocking SDK inspector may run under this gate.
pub(crate) fn with_motion_context<T>(
    state: &AppState,
    ticket: LaunchAdmission,
    admit: impl FnOnce() -> T,
) -> Result<T, &'static str> {
    let _dispatch = dispatch_gate();
    if manual_stop_ram_pending(state) {
        return Err("Manual Stop is pending; plumbing admission refused");
    }
    with_stop_admission(state, ticket, admit)
}
pub(crate) fn with_prepared_motion_admission<T>(
    state: &AppState,
    ticket: LaunchAdmission,
    first_attempt: bool,
    admit: impl FnOnce() -> T,
) -> Result<T, &'static str> {
    #[cfg(not(test))]
    let _ = first_attempt;
    let _dispatch = dispatch_gate();
    if manual_stop_ram_pending(state) {
        return Err("Manual Stop is pending; plumbing admission refused");
    }
    #[cfg(test)]
    if first_attempt {
        nonwaiting_admission_tests::after_prepared(state);
    }
    with_stop_admission(state, ticket, admit)
}
#[cfg(test)]
pub(crate) fn motion_core_busy_refused_for_test(state: &AppState) {
    nonwaiting_admission_tests::core_busy_refused(state);
}
pub(crate) fn queue_plumbing_under_dispatch_with_stop_fence(
    state: &Arc<AppState>,
    router: &sedsnet::router::Router,
    origin: Option<crate::actuator_plumbing::MotionOrigin>,
    logged: bool,
) -> Result<(), String> {
    if manual_stop_pending(state) {
        return Err("Manual Stop is pending; plumbing motion was not queued".into());
    }
    let ticket = LaunchAdmission::capture(state);
    crate::actuator_plumbing::schedule_motion_under_dispatch(state, router, origin, logged, ticket)
}
pub(crate) fn queue_plumbing_with_stop_fence(
    state: &Arc<AppState>,
    router: &sedsnet::router::Router,
    origin: Option<crate::actuator_plumbing::MotionOrigin>,
) -> Result<(), String> {
    let _dispatch = dispatch_gate();
    queue_plumbing_under_dispatch_with_stop_fence(state, router, origin, false)
}
/// Caller already owns DISPATCH; reserve a RAM-only owned worker with the
/// same board→Stop order as final Launch admission. No IO/SDK in reserve.
pub(crate) fn reserve_plumbing_worker(
    state: &AppState,
    ticket: LaunchAdmission,
    reserve: impl FnOnce() -> bool,
) -> bool {
    let _dispatch = dispatch_gate();
    reserve_plumbing_worker_under_dispatch(state, ticket, reserve)
}
pub(crate) fn reserve_plumbing_worker_under_dispatch(
    state: &AppState,
    ticket: LaunchAdmission,
    reserve: impl FnOnce() -> bool,
) -> bool {
    state
        .board_abort
        .change_launch_context_if(|| with_stop_admission(state, ticket, reserve).unwrap_or(false))
}
pub(crate) fn queue_controller_with_stop_fence(
    state: &AppState,
    router: &sedsnet::router::Router,
    kind: sedsnet::config::DataType,
    payload: &[u8],
) -> sedsnet::TelemetryResult<bool> {
    let revision = crate::board_abort::controller_can_launch(kind, payload)
        .then(|| state.board_abort.abort_revision());
    queue_controller_with_launch_revision(state, router, kind, payload, revision)
}
pub(crate) fn queue_controller_with_launch_revision(
    state: &AppState,
    router: &sedsnet::router::Router,
    kind: sedsnet::config::DataType,
    payload: &[u8],
    launch_revision: Option<u64>,
) -> sedsnet::TelemetryResult<bool> {
    let ticket = if crate::board_abort::controller_can_launch(kind, payload) {
        let Ok(ticket) = LaunchAdmission::capture_for_launch(state, launch_revision) else {
            return Ok(false);
        };
        ticket
    } else {
        LaunchAdmission::capture(state)
    };
    let pair_command = crate::ignition_pair::packet_requires_pair(kind, payload);
    let pair_required = pair_command && crate::ignition_pair::proof_enforced(state);
    if pair_command && !crate::ignition_pair::same_router(state, router) {
        return Ok(false);
    }
    let packet = crate::telemetry_task::controller_packet(router, kind, payload)?;
    // Only the explicit hardware abort-safe directions bypass the fence.
    if abort_safe_control(kind, payload) {
        router.tx_queue(packet)?;
        return Ok(true);
    }
    if manual_stop_pending(state) {
        return Ok(false);
    }
    #[cfg(test)]
    nonwaiting_admission_tests::after_prepared_packet(state, &packet);
    let started = Instant::now();
    loop {
        if state.abort_indicator_latched() {
            return Ok(false);
        }
        let route_token = if pair_required {
            if !state.board_abort.ignition_pair_current() {
                state.board_abort.request_queries(
                    crate::board_abort::required_mask(state) | crate::ignition_pair::REQUIRED_MASK,
                );
                return Ok(false);
            }
            Some(
                crate::ignition_pair::capture_route_token(state)
                    .map_err(sedsnet::TelemetryError::Io)?,
            )
        } else {
            None
        };
        let attempt_packet = packet.clone();
        let offer = || {
            if let Some(token) = route_token {
                crate::ignition_pair::validate_route_token(state, token)
                    .map_err(sedsnet::TelemetryError::Io)?;
            }
            router.try_tx_queue(attempt_packet)
        };
        let result = if crate::board_abort::controller_can_launch(kind, payload) {
            state
                .board_abort
                .admit_launch(
                    state,
                    crate::board_abort::required_mask(state)
                        | if pair_required {
                            crate::ignition_pair::REQUIRED_MASK
                        } else {
                            0
                        },
                    ticket.board_abort_revision,
                    || with_stop_admission(state, ticket, offer),
                )
                .and_then(|v| v.map_err(|error| error.to_string()))
        } else if pair_command {
            with_stop_admission(state, ticket, || {
                state
                    .board_abort
                    .admit_ignition(ticket.board_abort_revision, pair_required, offer)
            })
            .and_then(|result| result)
            .map_err(str::to_string)
        } else {
            with_stop_admission(state, ticket, offer).map_err(|error| error.to_string())
        };
        match result {
            Ok(Err(sedsnet::TelemetryError::Io("router core busy")))
                if admission_window_elapsed(state, started)
                    < std::time::Duration::from_millis(100) =>
            {
                #[cfg(test)]
                nonwaiting_admission_tests::core_busy_refused(state);
                #[cfg(test)]
                nonwaiting_admission_tests::launch_retry_boundary(state);
                // No SDK owner exists. Sleep outside board/Stop locks and
                // retry this exact original packet/ticket, never a new intent.
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(result) => {
                return result.map(|()| {
                    if kind == crate::telemetry_schema::data_type("FLIGHT_COMMAND") {
                        crate::operator_command_resend::note_queued(router, packet.packet_id());
                    }
                    true
                });
            }
            Err(_) => return Ok(false),
        }
    }
}
/// Both physical SDK admission and the pure Testing model share this short
/// Stop boundary. The callback must not flush, await, log, or lock GSE/journal/DB.
pub(super) fn with_stop_admission<T>(
    state: &AppState,
    ticket: LaunchAdmission,
    admit: impl FnOnce() -> T,
) -> Result<T, &'static str> {
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Err("Ground station is shutting down");
    }
    if !ticket.trackable() {
        return Err("Stop epoch exhausted; unsafe control/launch admission refused");
    }
    if ticket.generation != automatic_generation(state) {
        return Err("Reset invalidated launch admission; no launch effect was admitted");
    }
    state
        .manual_abort_intent
        .admit_if_unchanged(ticket.manual_epoch, || {
            state
                .deferred_abort
                .admit_if_no_manual_since(ticket.observed_manual_epoch, || {
                    if state
                        .shutdown_requested
                        .load(std::sync::atomic::Ordering::Acquire)
                    {
                        None
                    } else {
                        Some(admit())
                    }
                })
                .flatten()
        })
        .flatten()
        .ok_or("Manual Abort invalidated launch admission; no launch effect was admitted")
}
