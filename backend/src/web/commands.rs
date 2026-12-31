//! Operator command entry, admission and dispatch.

use super::*;

/// RRLS forwards opaque operation names, so a normal RRLS build does not need
/// to compile primary HITL variants or execute them locally.
pub(crate) async fn send_command_entry(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(value): Json<serde_json::Value>,
) -> Response {
    // A command name, or `{"command": name, "confirm": id}` after the
    // operator confirmed the control's `confirm` dialog (action policy).
    let (value, confirmed) = match value {
        serde_json::Value::Object(mut object) => {
            let confirmed = object
                .remove("confirm")
                .and_then(|id| id.as_str().map(str::to_owned));
            (object.remove("command").unwrap_or_default(), confirmed)
        }
        other => (other, None),
    };
    let Some(name) = value.as_str() else {
        return (StatusCode::BAD_REQUEST, "Expected a command name.").into_response();
    };
    let plumbing_source_ms = if name == "RetractPlumbing" {
        state
            .topology_router
            .get()
            .and_then(|r| crate::system_clock::required_control_network_utc_ms(r).ok())
    } else {
        None
    };
    let remote_launch_origin = crate::command_proxy::capture_rrls_launch_origin(&state, name);
    if crate::rrls::is_rrls() && !crate::command_proxy::rrls_runs_locally(name) {
        let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(principal) => principal,
            Err(error) => return error,
        };
        return crate::command_proxy::submit_with_origins(
            &state,
            &principal,
            bearer_token_from_headers(&headers),
            crate::command_proxy::Operation::Command(name.into()),
            plumbing_source_ms,
            remote_launch_origin,
        )
        .await;
    }
    let command = match serde_json::from_value(value) {
        Ok(command) => command,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                "Unknown command for this station build.",
            )
                .into_response();
        }
    };
    send_confirmed_command(state, headers, command, confirmed)
        .await
        .into_response()
}
pub(super) fn command_disabled_message(state: &AppState, command: &TelemetryCommand) -> String {
    let name = command_name(command);
    let phase_step = match name {
        "AdvanceFlightState" => Some(true),
        "RewindFlightState" => Some(false),
        _ => match command {
            TelemetryCommand::OperatorPhase { intent } => {
                Some(intent.name() == "AdvanceFlightState")
            }
            _ => None,
        },
    };
    if let Some(forward) = phase_step
        && crate::operator_phase::local_mode(state)
    {
        return format!(
            "{name}: {}",
            crate::operator_phase::refusal_reason(state, forward)
        );
    }
    if let Some(reason) = crate::sequence_access::refusal(state, command) {
        return format!("{name}: {reason}");
    }
    let policy = state.action_policy_snapshot();
    let reason = policy
        .controls
        .iter()
        .find(|control| control.cmd == name)
        .and_then(|control| control.disabled_reason.clone())
        .or_else(|| crate::gse::command_refusal_reason(state, command))
        .or_else(|| {
            (crate::runtime_mode::is_hitl() && !state.hitl_button_interlock_satisfied())
                .then(|| "Enable the HITL button interlock.".to_string())
        });
    reason.map_or_else(||format!("{name} is unavailable under the current GroundStation policy. Check its control details."),|reason|format!("{name}: {reason}"))
}
/// Admits a Launch press against station mode changes: the returned hold
/// travels with the queued command, and a committed mode change refuses it.
pub(super) fn admit_launch_press(
    state: &AppState,
    cmd: &TelemetryCommand,
) -> Result<Option<crate::launch_mode_gate::LaunchHold>, String> {
    if !matches!(
        cmd,
        TelemetryCommand::Launch | TelemetryCommand::GroundStationLaunch
    ) {
        return Ok(None);
    }
    state
        .launch_mode_gate
        .admit()
        .map(Some)
        .map_err(|reason| format!("{}: {reason}", command_name(cmd)))
}
/// Why a Launch press must be refused at once, matching the action policy's
/// launch-journal and turbocharge reasons. The send path checks these again.
pub(super) fn launch_press_block(state: &AppState, cmd: &TelemetryCommand) -> Option<&'static str> {
    if crate::rrls::is_rrls() || !matches!(command_name(cmd), "Launch" | "GroundStationLaunch") {
        return None;
    }
    if crate::gse::turbocharge_active_now(state) {
        return Some(crate::gse::TURBOCHARGE_UNFINISHED_MESSAGE);
    }
    crate::gse::launch_journal_block(&state.launch_history.lock().unwrap())
}
/// While the operator Abort indicator is latched, gse::queue_controller drops
/// every controller packet except the abort-safe directions. Refuse such a HITL
/// flight command here with that reason instead of answering "ok" and
/// dropping it at send time. This reports the existing rule; it does not
/// decide whether the command should be allowed after an Abort.
pub(crate) fn abort_fence_reason(state: &AppState, cmd: &TelemetryCommand) -> Option<String> {
    abort_fence_block(state, cmd)
}
pub(super) fn abort_fence_block(state: &AppState, cmd: &TelemetryCommand) -> Option<String> {
    if !state.abort_indicator_latched() || crate::rrls::is_rrls() {
        return None;
    }
    // The explicit closes share their toggle's control name but always send
    // the safe direction.
    let output = match cmd {
        TelemetryCommand::NitrogenClose => "NitrogenClose",
        TelemetryCommand::NitrousClose => "NitrousClose",
        other => command_name(other),
    };
    if let Some(reason) = crate::gse::abort_latch_output_refusal(state, output) {
        return Some(format!("{}: {reason}", command_name(cmd)));
    }
    let byte = crate::telemetry_task::hitl_flight_command_id(cmd)?;
    let payload = [byte];
    if crate::gse::abort_safe_control(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        &payload,
    ) {
        return None;
    }
    Some(format!(
        "{} refused: the operator Abort is latched, and the station sends no flight-computer command until Reset all clears it",
        command_name(cmd)
    ))
}
/// Validates and forwards a frontend command into the backend command channel.
#[cfg(test)]
pub(super) async fn send_command(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(cmd): Json<TelemetryCommand>,
) -> (StatusCode, String) {
    send_confirmed_command(state, headers, cmd, None).await
}
/// `send_command` with the id of the confirmation the operator gave, if any.
pub(super) async fn send_confirmed_command(
    state: Arc<AppState>,
    headers: HeaderMap,
    cmd: TelemetryCommand,
    confirmed: Option<String>,
) -> (StatusCode, String) {
    let Some(lease) = state.control_ingress.handler() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Control ingress is closed".into(),
        );
    };
    lease
        .run(send_command_inner(
            State(state),
            headers,
            Json(cmd),
            confirmed,
        ))
        .await
}
pub(super) async fn send_command_inner(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(cmd): Json<TelemetryCommand>,
    confirmed: Option<String>,
) -> (StatusCode, String) {
    let cmd = crate::operator_phase::seal_waiting(&state, cmd).await;
    let safe_manual = crate::operator_queue::safe_manual::Intent::capture(&state, &cmd);
    let recovery_origin = crate::operator_queue::manual_origin::Origin::capture(&state, &cmd);
    let fill_origin = matches!(cmd, TelemetryCommand::StartFill)
        .then(|| crate::fill_recording::Captured::capture(&state));
    // Request origin must precede authentication/database waits across recovery.
    let admission_generation = if matches!(cmd, TelemetryCommand::Abort) {
        0
    } else {
        crate::gse::capture_operator_origin(&state)
            .or_else(|| recovery_origin.map(|origin| origin.generation()))
            .unwrap_or(0)
    };
    let plumbing_origin = crate::actuator_plumbing::capture_motion_origin(&state, &cmd);
    let launch_revision = crate::board_abort::capture_launch_revision(&state, &cmd);
    #[cfg(test)]
    if !crate::telemetry_task::recording_owner::test_hooks::before_http_auth(&state).await {
        return crate::fill_recording::http_result(Err(crate::fill_recording::Error::Stale));
    }
    let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
        Ok(principal) => principal,
        Err(response) => {
            let status = response.status();
            return if status == StatusCode::FORBIDDEN {
                (StatusCode::FORBIDDEN, "permission denied".into())
            } else {
                (StatusCode::UNAUTHORIZED, "authentication required".into())
            };
        }
    };
    if let Some(intent) = safe_manual {
        return crate::operator_queue::safe_manual::dispatch(state, &principal, intent, None).await;
    }
    let cmd = if let Some(captured) = fill_origin {
        let weak = Arc::downgrade(&state);
        let authority = crate::fill_recording::Authority::Session {
            token: bearer_token_from_headers(&headers).map(str::to_owned),
            actor: principal.username.clone(),
            admission_current: Arc::new(move || {
                weak.upgrade()
                    .map_or(crate::gse::CurrentState::Invalid, |state| {
                        fill_admission_state(&state)
                    })
            }),
        };
        TelemetryCommand::FillWithRecording {
            origin: captured.bind(authority, Some(&principal)),
        }
    } else {
        cmd
    };
    dispatch_command_inner(
        state,
        principal,
        cmd,
        false,
        admission_generation,
        CommandDispatchOrigins {
            plumbing_origin,
            launch_revision,
            recovery_origin,
            bearer_token: bearer_token_from_headers(&headers).map(str::to_owned),
            confirmed,
        },
    )
    .await
}
/// `is_command_allowed`, except that a refusal only because a StartFill
/// resume probe found the SDK core held is checked again, briefly.
pub(crate) async fn command_allowed_waiting_out_core(
    state: &AppState,
    cmd: &TelemetryCommand,
) -> bool {
    crate::core_busy::retry(
        || {
            if state.is_command_allowed(cmd) {
                Ok(())
            } else {
                Err(())
            }
        },
        |_| crate::gse::command_gate_core_busy(state, cmd),
    )
    .await
    .is_ok()
}
/// A recorded Fill's live admission. A held SDK core is busy, never stale, so
/// the Fill owner retries instead of dropping the operator's Fill.
pub(crate) fn fill_admission_state(state: &AppState) -> crate::gse::CurrentState {
    if state.is_command_allowed(&TelemetryCommand::StartFill) {
        crate::gse::CurrentState::Current
    } else if crate::gse::command_gate_core_busy(state, &TelemetryCommand::StartFill) {
        crate::gse::CurrentState::PendingBusy
    } else {
        crate::gse::CurrentState::Invalid
    }
}
/// Shared primary/local authorization and dispatch. A proxy must supply a
/// freshly resolved local principal; this never changes RRLS execution policy.
#[cfg(test)]
pub(crate) async fn dispatch_authorized_command(
    state: Arc<AppState>,
    principal: crate::auth::AuthPrincipal,
    cmd: TelemetryCommand,
    admission_generation: u64,
    plumbing_origin: Option<crate::actuator_plumbing::MotionOrigin>,
    launch_revision: Option<u64>,
) -> (StatusCode, String) {
    dispatch_command(
        state,
        principal,
        cmd,
        false,
        admission_generation,
        plumbing_origin,
        launch_revision,
    )
    .await
}
pub(crate) async fn dispatch_proxied_command(
    state: Arc<AppState>,
    principal: crate::auth::AuthPrincipal,
    cmd: TelemetryCommand,
    launch_revision: Option<u64>,
) -> (StatusCode, String) {
    let admission_generation = if matches!(cmd, TelemetryCommand::Abort) {
        0
    } else {
        crate::gse::capture_operator_origin(&state).unwrap_or(0)
    };
    dispatch_command(
        state,
        principal,
        cmd,
        true,
        admission_generation,
        None,
        launch_revision,
    )
    .await
}
pub(crate) async fn dispatch_proxied_command_with_origin(
    state: Arc<AppState>,
    principal: crate::auth::AuthPrincipal,
    cmd: TelemetryCommand,
    plumbing_origin: Option<crate::actuator_plumbing::MotionOrigin>,
    launch_revision: Option<u64>,
) -> (StatusCode, String) {
    let admission_generation = if matches!(cmd, TelemetryCommand::Abort) {
        0
    } else {
        crate::gse::capture_operator_origin(&state).unwrap_or(0)
    };
    dispatch_command(
        state,
        principal,
        cmd,
        true,
        admission_generation,
        plumbing_origin,
        launch_revision,
    )
    .await
}
pub(super) async fn dispatch_command(
    state: Arc<AppState>,
    principal: crate::auth::AuthPrincipal,
    cmd: TelemetryCommand,
    immediate_admission: bool,
    admission_generation: u64,
    plumbing_origin: Option<crate::actuator_plumbing::MotionOrigin>,
    launch_revision: Option<u64>,
) -> (StatusCode, String) {
    let Some(lease) = state.control_ingress.handler() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Control ingress is closed".into(),
        );
    };
    lease
        .run(dispatch_command_inner(
            state,
            principal,
            cmd,
            immediate_admission,
            admission_generation,
            CommandDispatchOrigins {
                plumbing_origin,
                launch_revision,
                recovery_origin: None,
                bearer_token: None,
                confirmed: None,
            },
        ))
        .await
}
/// The original command's provenance moves as one value across the handler
/// future; this groups existing fields without recapturing any authority.
pub(super) struct CommandDispatchOrigins {
    pub(super) plumbing_origin: Option<crate::actuator_plumbing::MotionOrigin>,
    pub(super) launch_revision: Option<u64>,
    pub(super) recovery_origin: Option<crate::operator_queue::manual_origin::Origin>,
    /// The request's own bearer token: a fill and dump test Start begins the
    /// existing fill with it.
    pub(super) bearer_token: Option<String>,
    /// The id of the control's confirmation the operator gave (`confirm` in
    /// the action policy), if any.
    pub(super) confirmed: Option<String>,
}
pub(super) async fn dispatch_command_inner(
    state: Arc<AppState>,
    principal: crate::auth::AuthPrincipal,
    cmd: TelemetryCommand,
    immediate_admission: bool,
    admission_generation: u64,
    origins: CommandDispatchOrigins,
) -> (StatusCode, String) {
    let CommandDispatchOrigins {
        plumbing_origin,
        launch_revision,
        mut recovery_origin,
        bearer_token,
        confirmed,
    } = origins;
    let cmd_name = command_name(&cmd);
    if !principal.allows_command_name(cmd_name) {
        emit_warning(
            &state,
            format!("Rejected software command {cmd:?}: session is not allowed to send {cmd_name}"),
        );
        return (StatusCode::FORBIDDEN, "command not allowed".into());
    }
    // The fill and dump test's Start begins the existing fill and its Open
    // Dump and Vent runs Cancel fill: each also needs that control's
    // permission (the same allow-list).
    if let Some(required) = crate::gse::fill_dump::required_permission(&cmd)
        && !principal.allows_command_name(required)
    {
        emit_warning(
            &state,
            format!(
                "Rejected software command {cmd_name}: session is not allowed to send {required}"
            ),
        );
        return (StatusCode::FORBIDDEN, "command not allowed".into());
    }
    // The test's fill re-authorizes the Start's own session token: a Start
    // without one (a proxied path) is refused here, before any valve moves.
    if let Some(reason) = crate::gse::fill_dump::token_refusal(&cmd, bearer_token.as_deref()) {
        emit_warning(
            &state,
            format!("Rejected software command {cmd_name}: {reason}"),
        );
        return (StatusCode::FORBIDDEN, reason.into());
    }
    // Entering a ground test (its pyros live) goes only through the ticketed
    // review (POST /api/igt/prepare, then /api/igt/confirm).
    if crate::igt::requires_ticket(&cmd) {
        let message = format!(
            "{cmd_name} needs the ground test review: use Ground test > Enter ground test (POST /api/igt/prepare, then /api/igt/confirm)."
        );
        emit_notification_warning(&state, &message);
        return (StatusCode::FORBIDDEN, message);
    }
    // Permission is resolved, but no ordinary-queue/GSE/disk wait may precede
    // retention of a new manual emergency stop. The primary owns execution.
    if matches!(cmd, TelemetryCommand::Abort) && !crate::rrls::is_rrls() {
        // Only the existing proxy wrappers select immediate_admission. Their
        // secondary Stop has no proven original UTC and must never be restamped.
        if immediate_admission {
            state.manual_abort_intent.request_untimed();
        } else {
            state.manual_abort_intent.request();
        }
        return (
            StatusCode::ACCEPTED,
            "manual Abort intent retained; board readback required".into(),
        );
    }
    if crate::runtime_mode::is_hitl()
        && matches!(
            cmd,
            TelemetryCommand::AdvanceFlightState | TelemetryCommand::RewindFlightState
        )
    {
        return (
            StatusCode::CONFLICT,
            "Phase steps require a fresh request on the primary GroundStation connection.".into(),
        );
    }
    if !crate::operator_phase::is_local(&cmd)
        && crate::board_abort::launch_command(command_name(&cmd))
    {
        if let Err(error) = crate::board_abort::validate_launch_revision(&state, launch_revision) {
            return (StatusCode::CONFLICT, error);
        }
        if let Some(message) = crate::board_abort::blocked_message(&state) {
            emit_notification_warning(&state, &message);
            return (StatusCode::CONFLICT, message);
        }
    }
    // The ground-test image Launch latch, the IGT Launch gate and the HITL
    // replay's GroundStationLaunch refusal (docs/integrated-ground-test.md 7.1, 7.3).
    if let Some(reason) = crate::igt::launch_command_refusal(&state, &cmd) {
        let message = format!("{cmd_name}: {reason}");
        emit_notification_warning(&state, &message);
        return (StatusCode::FORBIDDEN, message);
    }
    // HITL with the replay: the replayed flight drives the phase while the FC
    // reports Sim (docs/integrated-ground-test.md 7.3).
    if matches!(
        cmd,
        TelemetryCommand::AdvanceFlightState
            | TelemetryCommand::RewindFlightState
            | TelemetryCommand::OperatorPhase { .. }
    ) && let Some(reason) = crate::igt::phase_step_refusal(&state)
    {
        let message = format!("{cmd_name}: {reason}");
        emit_notification_warning(&state, &message);
        return (StatusCode::FORBIDDEN, message);
    }
    // The personnel proximity lock refuses new arming, pressurizing and
    // launch commands; safing commands are never classified (proximity_lock).
    if let Some(message) =
        crate::proximity_lock::admission_refusal(&state, &cmd, principal.username.as_deref())
    {
        return (StatusCode::CONFLICT, message);
    }
    // A supply open during a seeded FC hold needs the operator's confirmation
    // (Rylan via the Mac, 2026-12-27); closes are never gated.
    if let Some(reason) =
        crate::gse::overpressure::supply_open_refusal(&state, &cmd, confirmed.as_deref())
    {
        let message = format!("{cmd_name} not sent: {reason}");
        emit_notification_warning(&state, &message);
        return (StatusCode::CONFLICT, message);
    }
    // The zero warning before a fill: Start fill continues once the operator
    // answered it (Rylan, msg182: warn, and always allow to proceed).
    if let Some(reason) = crate::gse::fill_zero::start_refusal(&state, &cmd, confirmed.as_deref()) {
        let message = format!("{cmd_name} not sent: {reason}");
        emit_notification_warning(&state, &message);
        return (StatusCode::CONFLICT, message);
    }
    // Phase-step gates read shared state with try_lock; a lock that is merely
    // busy at this instant must not refuse a valid step. Re-check briefly.
    let mut allowed = command_allowed_waiting_out_core(&state, &cmd).await;
    if !allowed && crate::operator_phase::is_local(&cmd) {
        for _ in 0..5 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if state.is_command_allowed(&cmd) {
                allowed = true;
                break;
            }
        }
    }
    if !allowed {
        let message = command_disabled_message(&state, &cmd);
        emit_notification_warning(&state, &message);
        return (StatusCode::FORBIDDEN, message);
    }
    // The launch journal (a real earlier attempt, or an unfinished board
    // recovery) and an active turbocharge disable Launch in the action
    // policy. Refuse the press here with that reason instead of answering
    // "ok" and dropping it at send time.
    if let Some(reason) = launch_press_block(&state, &cmd) {
        let message = format!("{cmd_name}: {reason}");
        emit_notification_warning(&state, &message);
        return (StatusCode::FORBIDDEN, message);
    }
    if let Some(message) = abort_fence_block(&state, &cmd) {
        log::warn!("{message}");
        emit_notification_warning(&state, &message);
        return (StatusCode::CONFLICT, message);
    }
    // An OTA update of the addressed board (firmware_update::interlock). The
    // dispatch path enforces it again; this gives the reason at once.
    if let Some(message) = crate::firmware_update::command_refusal(&state, &cmd) {
        emit_notification_warning(&state, &message);
        return (StatusCode::CONFLICT, message);
    }
    if matches!(cmd, TelemetryCommand::RetractPlumbing)
        && let Err(message) =
            crate::actuator_plumbing::validate_motion_origin(&state, plumbing_origin)
    {
        emit_notification_warning(&state, message);
        return (
            StatusCode::CONFLICT,
            "plumbing motion context is stale or unavailable".into(),
        );
    }
    // A bounded proxy must not wait behind a full command channel after its
    // signed contract expires, or record an unadmitted intent as a duplicate.
    let permit = if immediate_admission && !matches!(cmd, TelemetryCommand::ResetTClock) {
        match state.cmd_tx.clone().try_reserve_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "primary command queue is busy".into(),
                );
            }
        }
    } else {
        None
    };
    // From here a Launch holds station mode changes, and a committed mode
    // change refuses it (one lock; see launch_mode_gate).
    let launch_hold = match admit_launch_press(&state, &cmd) {
        Ok(hold) => hold,
        Err(message) => {
            emit_notification_warning(&state, &message);
            return (StatusCode::CONFLICT, message);
        }
    };
    let now_ms = software_command_clock_ms();
    let mut admission_rejection = None;
    let duplicate = match crate::gse::record_operator_command_with_recovery_origin_diagnostic(
        &state,
        admission_generation,
        &cmd,
        now_ms,
        software_command_dedup_ms(),
        launch_revision,
        crate::gse::RecoveryAdmissionDiagnostic {
            origin: &mut recovery_origin,
            rejection: &mut admission_rejection,
        },
    ) {
        Err(message) => return (StatusCode::CONFLICT, message),
        Ok(crate::gse::OperatorCommandAdmission::Stale) => {
            let message = admission_rejection
                .unwrap_or(crate::operator_queue::manual_origin::Rejection::MissingOrigin)
                .message();
            log::warn!("Command {} was not admitted: {}", cmd_name, message);
            return (StatusCode::CONFLICT, message.into());
        }
        Ok(crate::gse::OperatorCommandAdmission::Duplicate) => true,
        Ok(crate::gse::OperatorCommandAdmission::Fresh) => false,
    };
    // A pending/failed recording preparation is not a completed Fill. Never
    // acknowledge that duplicate as recording-ready; a fresh explicit retry
    // may retry storage once the bounded preparation owner has finished.
    let fill_retry = matches!(cmd, TelemetryCommand::FillWithRecording { .. })
        && state.fill_recording.ready_instance() == 0;
    if duplicate && fill_retry && state.fill_recording.preparation.available_permits() == 0 {
        return crate::fill_recording::http_result(Err(crate::fill_recording::Error::Busy));
    }
    if duplicate && !fill_retry {
        gs_debug_println!("Ignored duplicate software command {cmd:?}");
        if matches!(cmd, TelemetryCommand::ResetTClock) {
            if crate::rrls::is_rrls() {
                return match crate::launch_clock_sync::await_existing_reset().await {
                    Ok(true) => (StatusCode::OK, "primary T clock reset saved".into()),
                    Ok(false) => (
                        StatusCode::ACCEPTED,
                        "primary reset pending; retained clock unchanged".into(),
                    ),
                    Err(_) => (
                        StatusCode::CONFLICT,
                        "primary reset was not confirmed".into(),
                    ),
                };
            }
            let waiter = state.launch_history.lock().unwrap().waiter();
            if crate::launch_history::flush(waiter).await.is_err() {
                return (
                    StatusCode::INSUFFICIENT_STORAGE,
                    "T clock reset was not saved".into(),
                );
            }
        }
        return (StatusCode::OK, "duplicate ignored".into());
    }
    if matches!(cmd, TelemetryCommand::ResetTClock) {
        if crate::rrls::is_rrls() {
            return match crate::launch_clock_sync::request_reset(&state).await {
                Ok(true) => (StatusCode::OK, "primary T clock reset saved".into()),
                Ok(false) => (
                    StatusCode::ACCEPTED,
                    "primary reset pending; retained clock unchanged".into(),
                ),
                Err(error) => {
                    emit_notification_warning(
                        &state,
                        format!("Primary T clock reset not confirmed: {error}"),
                    );
                    (
                        StatusCode::CONFLICT,
                        "primary reset was not confirmed".into(),
                    )
                }
            };
        }
        let work = state.clone();
        let result = tokio::task::spawn_blocking(move || {
            reset_primary_clock_for_origin(&work, admission_generation)
        })
        .await
        .unwrap_or_else(|error| Err((StatusCode::CONFLICT, error.into())));
        if let Err((status, error)) = result {
            if status == StatusCode::INSUFFICIENT_STORAGE {
                emit_notification_warning(&state, format!("T clock reset is not durable: {error}"));
                return (
                    StatusCode::INSUFFICIENT_STORAGE,
                    "T clock reset was not saved".into(),
                );
            }
            emit_notification_warning(&state, format!("T clock reset failed: {error}"));
            return (StatusCode::CONFLICT, "T clock reset failed".into());
        }
        return (StatusCode::OK, "ok".into());
    }
    if let TelemetryCommand::FillWithRecording { origin } = cmd {
        drop(permit);
        let result = crate::fill_recording::start(state.clone(), origin).await;
        if let Err(error) = &result {
            crate::fill_recording::notify_failure(&state, error);
        }
        return crate::fill_recording::http_result(result);
    }
    if matches!(cmd, TelemetryCommand::StartFill) {
        return crate::fill_recording::http_result(Err(crate::fill_recording::Error::Stale));
    }
    // Admitted: a fill and dump test Start or Open Dump and Vent carries this
    // request's own operator to the worker (nothing is staged beforehand).
    let cmd = crate::gse::fill_dump::bind_request(cmd, bearer_token, &principal);
    // Past every admission gate: a confirmed supply open may now be sent.
    crate::gse::overpressure::permit_confirmed_supply_open(&state, &cmd, confirmed.as_deref());
    if let Some(permit) = permit {
        permit.send(TelemetryCommand::QueuedOperator {
            launch_hold,
            recovery_origin,
            launch_revision,
            plumbing_origin,
            generation: admission_generation,
            command: Box::new(cmd),
        });
        return (StatusCode::OK, "ok".into());
    }
    if state
        .cmd_tx
        .send(TelemetryCommand::QueuedOperator {
            launch_hold,
            recovery_origin,
            launch_revision,
            plumbing_origin,
            generation: admission_generation,
            command: Box::new(cmd),
        })
        .await
        .is_err()
    {
        emit_notification_warning(&state, "Command worker unavailable; command was not queued");
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "command worker unavailable".into(),
        );
    }
    (StatusCode::OK, "ok".into())
}
/// Called inside the actual blocking worker, never around its async caller.
/// HTTP/WS cancellation must not release the worker's mutation or durability
/// wait. The claim is a lease; no dispatch/history mutex crosses writer.wait.
pub(super) fn reset_primary_clock_for_origin(
    state: &AppState,
    generation: u64,
) -> Result<(), (StatusCode, anyhow::Error)> {
    #[cfg(test)]
    let _completion = clock_worker_tests::completion(state);
    #[cfg(test)]
    clock_worker_tests::pause_worker(state, clock_worker_tests::Phase::BeforeClaim);
    let _claim = crate::gse::claim_operator_dispatch(state, generation).ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            anyhow::anyhow!("T clock reset cancelled by recovery"),
        )
    })?;
    #[cfg(test)]
    clock_worker_tests::pause_worker(state, clock_worker_tests::Phase::BeforeMutation);
    state
        .try_reset_launch_clock()
        .map_err(|error| (StatusCode::CONFLICT, error))?;
    #[cfg(test)]
    clock_worker_tests::pause_worker(state, clock_worker_tests::Phase::AfterMutation);
    let waiter = state.launch_history.lock().unwrap().waiter();
    if let Some((writer, ticket)) = waiter {
        // A timeout reports failure, not writer quiescence. Recovery must still
        // verify the actual journal prefix before publishing its completion.
        writer
            .wait(ticket)
            .map_err(|error| (StatusCode::INSUFFICIENT_STORAGE, error))?;
    }
    Ok(())
}
