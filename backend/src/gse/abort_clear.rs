//! Clearing a ground Abort and resetting qualification.

use super::*;

/// Operator recovery only: never dispatch a valve, ignition or launch command.
pub(super) fn clear_ground_abort(state: &Arc<AppState>) -> Result<(), (StatusCode, String)> {
    require_primary_operational_station()?;
    let hitl = crate::runtime_mode::is_hitl();
    // Declared before the runtime guard so it is released after it.
    let mut _clear_reservation: Option<automatic_abort::AutomaticAbortClaim> = None;
    let rt = state.gse.lock().unwrap();
    let aborted = *state.state.lock().unwrap() == FlightState::Aborted;
    let aborted = aborted
        || (!hitl
            && rt.operational.saved.automatic_abort_claimed
            && matches!(
                state.local_flight_state_snapshot(),
                FlightState::Startup | FlightState::Idle | FlightState::Armed
            ));
    if !aborted {
        return Err((StatusCode::CONFLICT, "GroundStation is not aborted".into()));
    }
    if !hitl {
        // Also until the claim's record is on disk (or its save failed): the
        // clear is always written after it.
        _clear_reservation = Some(automatic_abort::reserve_abort_clear(state).ok_or((
            StatusCode::CONFLICT,
            "Automatic abort dispatch is still in progress".into(),
        ))?);
    }
    // Preserve the existing validation priority even before a router exists.
    if rt.engine.active() {
        return Err((
            StatusCode::CONFLICT,
            "Stop the active sequence first".into(),
        ));
    }
    if !hitl && rt.operational.running {
        return Err((
            StatusCode::CONFLICT,
            "Stop the active sequence first".into(),
        ));
    }
    // Reservation excludes new automatic producers and Fire while ownership is
    // inspected. Do not hold GSE across router/transport locks or callbacks.
    drop(rt);
    let router = state.topology_router.get().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "Network is not initialized".into(),
    ))?;
    let busy = || {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            ROUTER_CORE_BUSY.to_string(),
        )
    };
    if clear_blocked_by_abort_delivery(state, router).map_err(|_| busy())? {
        return Err((
            StatusCode::CONFLICT,
            "Abort delivery is still pending; retry in a few seconds (an Abort that cannot be delivered stops holding this after 5 s)".into(),
        ));
    }
    // Clearing past an Abort the network could not deliver: that board may
    // still receive it later and abort again. Say so, naming where it is owed.
    let undelivered_abort = !hitl
        && router
            .try_has_pending_reliable_tx_type(crate::telemetry_schema::data_type("ABORT"))
            .map_err(|_| busy())?;
    crate::system_clock::required_control_network_utc_ms(router).map_err(|error| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("Recovery requires synchronized network time: {error}"),
        )
    })?;
    let mut rt = state.gse.lock().unwrap();
    if rt.engine.active() {
        return Err((
            StatusCode::CONFLICT,
            "Stop the active sequence first".into(),
        ));
    }
    if !hitl {
        if rt.operational.running {
            return Err((
                StatusCode::CONFLICT,
                "Stop the active sequence first".into(),
            ));
        }
        // Invalidate delayed completions and require explicit requalification.
        rt.operational
            .saved
            .qualification
            .reset()
            .map_err(|e| (StatusCode::CONFLICT, e.into()))?;
        rt.operational.saved.baseline = None;
        rt.operational.saved.fill_target_kg = None;
        rt.operational.saved.pending_checklists.clear();
        rt.operational.saved.checklist_digest = None;
        rt.operational.queue_checklist_reset();
        rt.operational
            .persist()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        crate::checklists::reset_sequence_completions()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        rt.operational.persist_error = None;
        rt.operational.qd = QdWait::default();
        rt.operational.qd_launch_admission = None;
        rt.operational.qd_dispatch_stamp = None;
        // Do not restart automatic boot valve setup during abort recovery.
        // The next explicit self-test establishes and checks its own baseline.
        rt.operational.startup_configured = true;
    }
    // After a station Abort (local state Aborted) the AV bay stays Aborted
    // until an operator Reset: this clears the ground side only and writes no
    // FLIGHT_STATE. A board that applies a newer station write (PB, RF) would
    // otherwise leave Aborted on this Idle. Reset writes Startup and the
    // readiness transition Idle. A ground-only abort (automatic claim, station
    // not Aborted) returns the managed value to Idle as before.
    let keep_aborted = *state.state.lock().unwrap() == FlightState::Aborted;
    drop(rt);
    if !keep_aborted {
        crate::network_variables::set_flight_state(router, FlightState::Idle as u8)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    }
    let mut rt = state.gse.lock().unwrap();
    if !hitl {
        rt.operational
            .clear_automatic_abort_claim()
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?;
    }
    let config = rt.engine.config.clone();
    rt.progress.complete(
        crate::sequence_progress_projection::TerminalProof::Interrupted,
        crate::sequence_progress_service::now_ms(),
    );
    rt.progress_admission = None;
    rt.engine = station_engine();
    rt.manual_control = false;
    rt.fill_trim = None;
    rt.engine.config = config;
    rt.engine.config.dry_self_test_confirmed = false;
    drop(rt);
    if !keep_aborted {
        state.set_local_flight_state(FlightState::Idle);
    }
    // Cleared: an automatic ABORT still owed to a board must not land later.
    // Manual Aborts are not registered there and keep their delivery.
    let retired = crate::abort_retirement::retire_on_operator_clear(state, router);
    if undelivered_abort
        && (retired == 0
            || crate::abort_retirement::try_has_pending_reliable_tx_type(
                router,
                crate::telemetry_schema::data_type("ABORT"),
            )
            .unwrap_or(true))
    {
        state.add_notification(UNDELIVERED_ABORT_AFTER_CLEAR);
    }
    crate::sequences::refresh_action_policy_now(state);
    state.broadcast_action_policy_snapshot();
    progress::flush(state);
    Ok(())
}
pub(crate) const UNDELIVERED_ABORT_AFTER_CLEAR: &str = "GSE abort cleared while an Abort was still undelivered (most likely to the AV bay over the radio). If that board receives it later, it will abort again and Launch will show it: check that board's link and recover it if it does.";
/// Signed RRLS request at the primary: exactly the local endpoint's checks.
pub(crate) async fn clear_abort_for_proxy(
    state: &Arc<AppState>,
    principal: &crate::auth::AuthPrincipal,
    admission_generation: u64,
) -> StatusCode {
    if !principal.allows_command_name("ValveSelfTest") {
        return StatusCode::FORBIDDEN;
    }
    let Some(_claim) = claim_operator_dispatch(state, admission_generation) else {
        return StatusCode::CONFLICT;
    };
    match clear_ground_abort_waiting_out_core(state).await {
        Ok(()) => StatusCode::OK,
        Err((status, _)) => status,
    }
}
/// The router check found the SDK core held before anything was cleared.
pub(super) fn clear_refused_busy(error: &(StatusCode, String)) -> bool {
    error.0 == StatusCode::SERVICE_UNAVAILABLE && error.1 == ROUTER_CORE_BUSY
}
/// Clear GSE abort for an operator: a held SDK core decided nothing, so the
/// whole check-and-clear runs again, briefly, with no guard held between.
pub(super) async fn clear_ground_abort_waiting_out_core(
    state: &Arc<AppState>,
) -> Result<(), (StatusCode, String)> {
    crate::core_busy::retry(|| clear_ground_abort(state), clear_refused_busy).await
}
pub(super) async fn clear_abort(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let admission_generation = capture_operator_origin(&state).unwrap_or(0);
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(error) => return error,
        };
    if crate::rrls::is_rrls() {
        // RRLS has no authority of its own: ask the primary over the signed proxy.
        return crate::command_proxy::submit(
            &state,
            &principal,
            crate::web::bearer_token_from_headers(&headers),
            crate::command_proxy::Operation::Command("ClearGseAbort".into()),
        )
        .await;
    }
    if !principal.allows_command_name("ValveSelfTest") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(_claim) = claim_operator_dispatch(&state, admission_generation) else {
        return (
            StatusCode::CONFLICT,
            crate::board_recovery::coordinator::admission_closed_message(&state, "Clear GSE abort"),
        )
            .into_response();
    };
    // A held SDK core decided nothing: check and clear again, briefly.
    match clear_ground_abort_waiting_out_core(&state).await {
        Ok(()) => Json(serde_json::json!({"cleared": true})).into_response(),
        Err(error) => error.into_response(),
    }
}
pub(super) async fn reset_qualification(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let admission_generation = capture_operator_origin(&state).unwrap_or(0);
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(error) => return error,
        };
    if let Err(error) = require_primary_operational_station() {
        return error.into_response();
    }
    if !principal.allows_command_name("ValveSelfTest") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(_claim) = claim_operator_dispatch(&state, admission_generation) else {
        return crate::web::admission_refused(&state, "Resetting the qualification");
    };
    if crate::runtime_mode::is_hitl() {
        (
            StatusCode::CONFLICT,
            "Operational qualification is not used in HITL",
        )
            .into_response()
    } else {
        if !matches!(
            *state.state.lock().unwrap(),
            FlightState::Startup | FlightState::Idle
        ) {
            return (
                StatusCode::CONFLICT,
                "Return to Idle before resetting qualification",
            )
                .into_response();
        }
        let mut rt = state.gse.lock().unwrap();
        if rt.operational.running || cold_flow::runtime_active(&rt) {
            return (StatusCode::CONFLICT, "Stop the active sequence first").into_response();
        }
        if let Err(error) = rt.operational.saved.qualification.reset() {
            return (StatusCode::CONFLICT, error).into_response();
        }
        rt.operational.saved.pending_checklists.clear();
        rt.operational.saved.checklist_digest = None;
        rt.operational.queue_checklist_reset();
        rt.operational.saved.baseline = None;
        rt.operational.saved.fill_target_kg = None;
        rt.operational.persist_error = None;
        rt.operational.qd = QdWait::default();
        rt.operational.qd_launch_admission = None;
        let config = rt.engine.config.clone();
        rt.progress.complete(
            crate::sequence_progress_projection::TerminalProof::Interrupted,
            crate::sequence_progress_service::now_ms(),
        );
        rt.progress_admission = None;
        rt.engine = station_engine();
        rt.engine.config = config;
        rt.engine.config.dry_self_test_confirmed = false;
        rt.operational.startup_configured = false;
        rt.manual_control = false;
        rt.fill_trim = None;
        if let Err(error) = rt.operational.persist() {
            return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response();
        }
        if let Err(error) = crate::checklists::reset_sequence_completions() {
            rt.operational.persist_error = Some(error.clone());
            return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response();
        }
        drop(rt);
        crate::sequences::refresh_action_policy_now(&state);
        progress::flush(&state);
        Json(serde_json::json!({"reset":true})).into_response()
    }
}
#[cfg(test)]
pub(crate) fn set_operational_prerequisites_for_test(state: &AppState) {
    let mut rt = state.gse.lock().unwrap();
    rt.operational.topology_stable = true;
    rt.operational.startup_configured = true;
    rt.operational
        .saved
        .qualification
        .complete(Milestone::SelfTest, 0)
        .unwrap();
}
/// All GroundStation automatic abort producers share this stage boundary.
/// Manual Abort remains a separate operator command. Waits for no disk and no
/// lock held across one; while a Launch is being saved the answer is no.
pub fn automatic_abort_allowed(state: &AppState) -> bool {
    !automatic_abort_superseded(state) && automatic_abort::abort_boundary(state) == Some(true)
}
/// As `automatic_abort_allowed`, except that "not decided yet" (a Launch being
/// saved, a mode change) passes: for an intent decided again later.
pub(crate) fn automatic_abort_undecided_or_allowed(state: &AppState) -> bool {
    !automatic_abort_superseded(state) && automatic_abort::abort_boundary(state) != Some(false)
}
