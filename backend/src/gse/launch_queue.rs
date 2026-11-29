//! Launch admission proofs and queueing the launch packets.

use super::*;

pub(super) const COLD_FLOW_LAUNCH_REFUSAL: &str =
    "Rocket Launch is inhibited while cold flow owns the valves";
pub(super) const OTHER_ROUTER_REFUSAL: &str =
    "Ignition route observation belongs to a different SDK router";
/// Boards whose fresh state Launch admission requires: the mode's boards and,
/// for a batch that ignites with the proof enforced, the ignition pair.
pub(super) fn launch_proof_boards(state: &AppState, pair: bool) -> u8 {
    crate::board_abort::required_mask(state)
        | if pair {
            crate::ignition_pair::REQUIRED_MASK
        } else {
            0
        }
}
/// The ignition pair's proof, still fresh `ahead` from now.
pub(super) fn launch_pair_proof(
    state: &AppState,
    ahead: std::time::Duration,
) -> Result<(), String> {
    if state
        .board_abort
        .launch_pair_current_ahead(crate::ignition_pair::REQUIRED_MASK, ahead)
    {
        return Ok(());
    }
    state
        .board_abort
        .request_queries(launch_proof_boards(state, true));
    Err(crate::ignition_pair::PAIR_PROOF_REFUSAL.into())
}
/// Up-front refusals for a Launch press: what `queue_admitted_launch_packets`
/// would refuse once the intent is saved and Launch locked. Checked before
/// anything is saved or prepared; every one is checked again at SDK admission.
pub(crate) fn launch_preflight(
    state: &AppState,
    router: &sedsnet::router::Router,
) -> Result<(), String> {
    simulated_launch_preflight(state)?;
    if !crate::ignition_pair::same_router(state, router) {
        return Err(OTHER_ROUTER_REFUSAL.into());
    }
    launch_network_time(router)
}
/// FLIGHT_STATE Launch needs network time; HITL sends none.
pub(super) fn launch_network_time(router: &sedsnet::router::Router) -> Result<(), String> {
    if crate::runtime_mode::is_hitl() {
        return Ok(());
    }
    crate::system_clock::required_control_network_stamp(router)
        .map(|_| ())
        .map_err(|error| format!("Launch was not dispatched: {error}"))
}
/// The part of `launch_preflight` a Testing model Launch has too.
pub(crate) fn simulated_launch_preflight(state: &AppState) -> Result<(), String> {
    crate::ignition_pair::launch_readiness(state)?;
    if cold_flow::active(state) {
        return Err(COLD_FLOW_LAUNCH_REFUSAL.into());
    }
    Ok(())
}
/// The board-state half of `with_launch_admission`, checked under the dispatch
/// gate immediately before a Launch intent is saved, for proofs that outlast
/// the save. A refusal here saves nothing and leaves Launch unlocked.
pub(super) fn admit_launch_intent(state: &AppState, ticket: LaunchAdmission) -> Result<(), String> {
    let pair = crate::ignition_pair::proof_enforced(state);
    let ahead = crate::ignition_pair::LAUNCH_COMMIT_ALLOWANCE;
    state.board_abort.admit_launch_ahead(
        state,
        launch_proof_boards(state, pair),
        ticket.board_abort_revision,
        ahead,
        || (),
    )?;
    if pair {
        launch_pair_proof(state, ahead)
    } else {
        Ok(())
    }
}
pub(super) fn with_launch_admission<T>(
    state: &AppState,
    ticket: LaunchAdmission,
    ignition_pair_required: bool,
    admit: impl FnOnce() -> T,
) -> Result<T, String> {
    // Observe routes before taking any application owner. Metadata-only state
    // publication retains its original mode policy; it is not an igniter command.
    let require_fresh_pair = ignition_pair_required && crate::ignition_pair::proof_enforced(state);
    let route_token = if require_fresh_pair {
        launch_pair_proof(state, std::time::Duration::ZERO)?;
        Some(crate::ignition_pair::capture_route_token(state).map_err(str::to_string)?)
    } else {
        None
    };
    let _dispatch = dispatch_gate();
    if cold_flow::active(state) {
        return Err(COLD_FLOW_LAUNCH_REFUSAL.into());
    }
    with_stop_admission(state, ticket, || ()).map_err(str::to_string)?;
    let required = launch_proof_boards(state, require_fresh_pair);
    state
        .board_abort
        .admit_launch(state, required, ticket.board_abort_revision, || {
            if let Some(token) = route_token {
                crate::ignition_pair::validate_route_token(state, token)?;
            }
            with_stop_admission(state, ticket, admit)
        })
        .and_then(|v| v.map_err(|error| error.to_string()))
}
/// `queue_admitted_launch_packets_counted` with its refusal as text.
#[cfg(test)]
pub(crate) fn queue_admitted_launch_packets(
    state: &AppState,
    router: &sedsnet::router::Router,
    ticket: LaunchAdmission,
    packets: Vec<sedsnet::packet::Packet>,
) -> Result<usize, String> {
    queue_admitted_launch_packets_counted(state, router, ticket, packets)
        .map_err(|error| error.message)
}
/// A Launch that did not go out whole: how many of its packets the SDK took
/// (the boards may act on those) and why the rest did not go.
#[derive(Debug)]
pub(crate) struct LaunchQueueError {
    pub(crate) admitted: usize,
    pub(crate) message: String,
}
impl LaunchQueueError {
    pub(super) fn none_taken(message: impl Into<String>) -> Self {
        Self {
            admitted: 0,
            message: message.into(),
        }
    }
}
/// Registry SDK438 try_tx_queue does not wait for the router-core mutex or
/// invoke local/side callbacks. Schema/configuration and allocation may still
/// contend; no universal wait-free bound is promised. Packets are prepared
/// before entering the short intent locks. A second admission can fail
/// after the first succeeds; that is not an atomic batch or an automatic retry.
/// A refusal says how many packets were taken (the FLIGHT_STATE Launch,
/// outside HITL, is the first of them).
pub(crate) fn queue_admitted_launch_packets_counted(
    state: &AppState,
    router: &sedsnet::router::Router,
    ticket: LaunchAdmission,
    packets: Vec<sedsnet::packet::Packet>,
) -> Result<usize, LaunchQueueError> {
    with_stop_admission(state, ticket, || ()).map_err(LaunchQueueError::none_taken)?;
    let prepared = if crate::runtime_mode::is_hitl() {
        None
    } else {
        Some(
            crate::network_variables::prepare_launch_state(router).map_err(|e| {
                LaunchQueueError::none_taken(format!(
                    "Launch preparation failed with no SDK launch admitted: {e}"
                ))
            })?,
        )
    };
    queue_prepared_launch_packets_counted(state, router, ticket, packets, prepared)
}
pub(crate) fn queue_state_launch(
    state: &AppState,
    router: &sedsnet::router::Router,
    launch_revision: Option<u64>,
) -> Result<usize, String> {
    let ticket = LaunchAdmission::capture_for_launch(state, launch_revision)?;
    let prepared =
        crate::network_variables::prepare_launch_state(router).map_err(|e| e.to_string())?;
    queue_prepared_launch_packets(state, router, ticket, Vec::new(), Some(prepared))
}
/// Elapsed time of a CoreBusy admission retry window, on the real monotonic
/// clock. A test that parks the SDK Core may stop this clock
/// (`nonwaiting_admission_tests::Pause::freeze_retry_window`) so host load
/// cannot expire the window before its release; production never does.
pub(super) fn admission_window_elapsed(state: &AppState, at: Instant) -> std::time::Duration {
    #[cfg(test)]
    if let Some(frozen) = nonwaiting_admission_tests::launch_window_elapsed(state) {
        return frozen;
    }
    let _ = state;
    at.elapsed()
}
/// How long a Launch whose packets the SDK has not all admitted waits out a
/// held SDK core (retrying, holding no guard in between), from its first
/// attempt: refused if none got in, aborted if only some did.
pub(crate) const LAUNCH_CORE_BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
pub(crate) fn queue_prepared_launch_packets(
    state: &AppState,
    router: &sedsnet::router::Router,
    ticket: LaunchAdmission,
    packets: Vec<sedsnet::packet::Packet>,
    prepared: Option<crate::network_variables::PreparedLaunchState>,
) -> Result<usize, String> {
    queue_prepared_launch_packets_counted(state, router, ticket, packets, prepared)
        .map_err(|error| error.message)
}
pub(crate) fn queue_prepared_launch_packets_counted(
    state: &AppState,
    router: &sedsnet::router::Router,
    ticket: LaunchAdmission,
    mut packets: Vec<sedsnet::packet::Packet>,
    prepared: Option<crate::network_variables::PreparedLaunchState>,
) -> Result<usize, LaunchQueueError> {
    if let Some(prepared) = &prepared {
        packets.insert(0, prepared.packet.clone());
    }
    let ignition_pair_required = packets.iter().any(|packet| {
        crate::ignition_pair::packet_requires_pair(packet.data_type(), packet.payload())
    });
    if ignition_pair_required && !crate::ignition_pair::same_router(state, router) {
        return Err(LaunchQueueError::none_taken(OTHER_ROUTER_REFUSAL));
    }
    let total = packets.len();
    #[cfg(test)]
    nonwaiting_admission_tests::record_launch_packets(state, &packets);
    #[cfg(test)]
    nonwaiting_admission_tests::after_prepared(state);
    // A NEW retry window for this one prepared Launch, not an ingress TTL.
    // Each original remains owned here. Packet::clone may allocate, so build
    // attempt slots before entering any dispatch/board/Stop admission guard.
    // Legacy try_tx_queue consumes its argument even on refusal; it retains
    // the existing schema/allocation/queue policy and is not a realtime API.
    enum QueueAttempt {
        WindowExpired,
        Completed(Result<usize, (usize, sedsnet::TelemetryError)>),
    }
    // While no packet is admitted, a core-busy refusal admitted nothing (the
    // SDK returns before queueing): no frame of this Launch can reach a board.
    // Waiting out the core for up to LAUNCH_CORE_BUSY_WAIT then costs nothing
    // but time, where giving up left the saved Fire intent and inhibition in
    // place with no Launch sent (manual recovery). No guard is held between
    // attempts, and every attempt re-runs the Stop/board/route admission, so
    // an Abort or Stop in the meantime refuses it at once. A partly admitted
    // Launch retries its unadmitted rest under the same bound from the first
    // attempt: once the rest is in, every board proceeds; if it never gets in,
    // the station aborts so every board agrees (below).
    let retry_window = |_admitted: usize| LAUNCH_CORE_BUSY_WAIT;
    let mut first_sdk_attempt: Option<Instant> = None;
    let mut last_zero_busy = None;
    let mut retry_controller_types = None;
    // Packets already owned by the SDK in an earlier attempt of this same
    // prepared Launch. A zero-owner CoreBusy refusal of a later packet admits
    // nothing, so (flight builds) only the unadmitted suffix of the SAME
    // vector is offered again inside the same window, after the same
    // admission checks; an accepted packet is never offered twice. Every
    // mode retries the rest (test fire too: a rest that never got in would
    // otherwise abort a Launch whose Valve Board Sequence only met a busy core).
    let mut admitted_prefix = 0usize;
    let suffix_retry = true;
    let result = loop {
        if first_sdk_attempt
            .is_some_and(|at| admission_window_elapsed(state, at) >= retry_window(admitted_prefix))
        {
            break Err((
                admitted_prefix,
                last_zero_busy
                    .take()
                    .expect("retry follows a real zero-owner CoreBusy"),
            ));
        }
        if last_zero_busy.is_some() && admitted_prefix == 0 {
            // A zero-owner refusal must not outlive a newly retained controller
            // command. These conservative snapshots run outside ALL app guards;
            // they are not an atomic multi-type check-and-queue operation.
            with_stop_admission(state, ticket, || ()).map_err(LaunchQueueError::none_taken)?;
            let mut inspection_busy = false;
            // The generator exports only a subset of types. Resolve these
            // existing configured names once, outside all application guards,
            // and only when a real zero-owner Busy made a retry necessary.
            let controller_types = retry_controller_types.get_or_insert_with(|| {
                [
                    "ABORT",
                    "VALVE_COMMAND",
                    "ACTUATOR_COMMAND",
                    "FLIGHT_COMMAND",
                ]
                .map(crate::telemetry_schema::data_type)
            });
            for kind in controller_types.iter().copied() {
                match crate::abort_retirement::try_has_pending_reliable_tx_type(router, kind) {
                    Ok(false) => {}
                    Ok(true) if crate::runtime_mode::is_hitl() => {}
                    Ok(true) => {
                        return Err(LaunchQueueError::none_taken(
                            "Controller command delivery is pending; launch was not dispatched",
                        ));
                    }
                    Err(sedsnet::router::TryPendingTypeError::CoreBusy) => {
                        inspection_busy = true;
                        break;
                    }
                }
            }
            if inspection_busy {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            }
        }
        let mut attempt_packets = packets[admitted_prefix..]
            .iter()
            .cloned()
            .map(Some)
            .collect::<Vec<_>>();
        let guarded = with_launch_admission(state, ticket, ignition_pair_required, || {
            let mut accepted = 0;
            for slot in &mut attempt_packets {
                // A guard may have waited. No retry call starts after this
                // window; after a non-busy refusal, preserve legacy behavior.
                if accepted == 0
                    && first_sdk_attempt.is_some_and(|at| {
                        admission_window_elapsed(state, at) >= retry_window(admitted_prefix)
                    })
                {
                    return QueueAttempt::WindowExpired;
                }
                let packet = slot.take().expect("each attempt packet is consumed once");
                first_sdk_attempt.get_or_insert_with(Instant::now);
                #[cfg(test)]
                nonwaiting_admission_tests::record_launch_sdk_call(state, first_sdk_attempt);
                if let Err(error) = router.try_tx_queue(packet) {
                    #[cfg(test)]
                    nonwaiting_admission_tests::record_launch_sdk_return(
                        state,
                        accepted,
                        Some(&error),
                    );
                    return QueueAttempt::Completed(Err((accepted, error)));
                }
                #[cfg(test)]
                nonwaiting_admission_tests::record_launch_sdk_return(state, accepted, None);
                accepted += 1;
            }
            QueueAttempt::Completed(Ok(accepted))
        });
        // In particular, drop all unattempted clones outside application
        // guards. SDK consumption of an attempted clone is unchanged legacy.
        drop(attempt_packets);
        let attempt = match guarded {
            Ok(QueueAttempt::WindowExpired) => {
                break Err((
                    admitted_prefix,
                    last_zero_busy
                        .take()
                        .expect("expired retry retains its actual refusal"),
                ));
            }
            Ok(QueueAttempt::Completed(attempt)) => attempt
                .map(|n| admitted_prefix + n)
                .map_err(|(n, error)| (admitted_prefix + n, error)),
            // A refused suffix re-admission (new Abort, Stop, stale proof)
            // still reports the packets the SDK already owns.
            Err(message) if admitted_prefix > 0 => {
                log::warn!(
                    "Launch suffix re-admission refused after {admitted_prefix}/{total} packets: {message}"
                );
                break Err((
                    admitted_prefix,
                    sedsnet::TelemetryError::Io("launch suffix re-admission refused"),
                ));
            }
            Err(message) => return Err(LaunchQueueError::none_taken(message)),
        };
        match attempt {
            Err((0, error @ sedsnet::TelemetryError::Io("router core busy"))) => {
                #[cfg(test)]
                nonwaiting_admission_tests::core_busy_refused(state);
                #[cfg(test)]
                nonwaiting_admission_tests::launch_retry_boundary(state);
                last_zero_busy = Some(error);
                // All admission guards have returned. Keep the same ticket,
                // vector, IDs, UTC and optional PreparedLaunchState; never
                // reprepare or rerun an accepted prefix as a new intention.
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err((owned, error @ sedsnet::TelemetryError::Io("router core busy")))
                if suffix_retry =>
            {
                #[cfg(test)]
                nonwaiting_admission_tests::core_busy_refused(state);
                admitted_prefix = owned;
                last_zero_busy = Some(error);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            terminal => break terminal,
        }
    };
    drop(packets);
    let accepted = match &result {
        Ok(n) => *n,
        Err((n, _)) => *n,
    };
    // Safety catalog (About safety): launch-partial-delivery-abort. Keep
    // backend/src/safety_catalog_rules.rs in step.
    if accepted > 0 && accepted < total {
        // Some boards have their Launch packet and the rest never got in (the
        // Valve Board's Sequence is always last, so it is among the missing).
        // Stopping the boards that accepted is the only way every board and
        // the station agree: the normal operator Abort dispatch (which waits
        // for no disk and no guard held here) sends ABORT and the Aborted
        // FLIGHT_STATE and latches the station Aborted. A newer Stop already
        // does that; it is not pressed a second time.
        let cause = match &result {
            Err((_, error)) => format!("{error:?}"),
            Ok(_) => unreachable!("a partial admission is an error"),
        };
        let reason = format!(
            "Launch only partly delivered ({accepted}/{total}): aborted so every board agrees"
        );
        if state.manual_abort_intent.epoch() == ticket.manual_epoch {
            state.manual_abort_intent.request();
        }
        log::error!("{reason} (the rest was refused: {cause})");
        return Err(LaunchQueueError {
            admitted: accepted,
            message: format!("{reason} (the rest was refused: {cause})"),
        });
    }
    #[cfg(test)]
    if accepted == total {
        nonwaiting_admission_tests::after_admission(state);
    }
    if let Some(prepared) = prepared.filter(|_| accepted == total) {
        // Every packet, the Valve Board's Sequence among them, is the SDK's
        // now: the boards will act on them. From here the station stands
        // behind the Launch; only a newer Stop or Abort (which the boards
        // also get, and which wins) keeps it from publishing Launch locally.
        crate::network_variables::note_admitted_launch();
        let admitted = |message: String| LaunchQueueError {
            admitted: accepted,
            message,
        };
        let mut late = Vec::new();
        // The local publication is decided and shown under the dispatch gate,
        // as before: a Stop or Abort pressed before this point refuses it;
        // one pressed after it is shown after it (the Abort's own record
        // re-shows the actual state under this gate), so the station ends
        // Aborted. Nothing under the gate waits for a disk: the writes of the
        // network-variable file (the DAQ launch clock, the FLIGHT_STATE save)
        // follow once it is released, so a slow disk holds back no other
        // operator command.
        let (claim, daq_clock_held) = {
            let _dispatch = dispatch_gate();
            with_stop_admission(state,ticket,||()) .map_err(|e|admitted(format!("SDK admitted {accepted}/{total} Launch packets, but {e}; explicit recovery required")))?;
            // Admission closed (a reset or mode change raised its barrier) after
            // the boards got every packet: this publication still runs, as work
            // already in flight that the barrier's owner waits out. The
            // generation is current (checked just above, under this gate).
            let claim =
                claim_operator_dispatch_under_gate(state, ticket.generation).or_else(|| {
                    late.push(
                        "recovery admission had closed before its local publication".to_string(),
                    );
                    claim_operator_inflight(state)
                });
            // Moved inside the Stop boundary: an Abort is published without the
            // dispatch gate, and one pressed after this check must end Aborted.
            let previous = with_stop_admission(state,ticket,||state.move_local_flight_state(FlightState::Launch)).map_err(|e|admitted(format!("SDK admitted {accepted}/{total} Launch packets, newer Stop prevents local Launch publication: {e}")))?;
            let ((), held) = AppState::deferring_daq_launch_clock(|| {
                if let Some(previous) = previous {
                    state.observe_local_flight_state_change(
                        previous,
                        FlightState::Launch,
                        claim.as_ref(),
                        false,
                    );
                }
            });
            (claim, held)
        };
        #[cfg(test)]
        nonwaiting_admission_tests::before_admitted_launch_save(state);
        // The durable FLIGHT_STATE save, with the dispatch gate released. It
        // is a compare-and-set against the value Launch was prepared over,
        // under the network-variable store lock that every FLIGHT_STATE write
        // takes: an Abort's Aborted (or any other write) saved first is never
        // overwritten, and one saved after it replaces it, on disk and on
        // restart. The in-flight claim is kept until the publication is done.
        let saved = crate::network_variables::commit_admitted_launch(&prepared);
        // The DAQ launch clock the publication started, also off the gate:
        // the clock in force now, never an older one over a newer.
        if daq_clock_held && let Some(claim) = &claim {
            state.publish_current_daq_launch_clock(claim);
        }
        drop(claim);
        match saved {
            Ok(()) => {}
            Err(crate::network_variables::AdmittedLaunchCommitError::Changed(e)) => {
                // A newer Stop or Abort saved its FLIGHT_STATE first: it wins
                // (the station is, or is about to be, Aborted).
                with_stop_admission(state,ticket,||()).map_err(|stop|admitted(format!("SDK admitted {accepted}/{total} Launch packets, newer Stop prevents the Launch FLIGHT_STATE save: {stop}")))?;
                late.push(format!(
                    "a newer FLIGHT_STATE was saved before its own and is kept ({e:#})"
                ));
            }
            Err(crate::network_variables::AdmittedLaunchCommitError::NotSaved(e)) => {
                late.push(format!("its FLIGHT_STATE could not be saved ({e:#})"));
            }
        }
        if !late.is_empty() {
            let warning = format!(
                "Launch sent to every board and published here, but {}",
                late.join("; and ")
            );
            log::error!("{warning}");
            crate::web::emit_notification_warning(state, warning);
        }
    }
    result.map_err(|(accepted,error)|LaunchQueueError { admitted: accepted, message: format!("Launch SDK admission accepted {accepted}/{total} packets: {error}{LAUNCH_STAYS_INHIBITED}") })
}
