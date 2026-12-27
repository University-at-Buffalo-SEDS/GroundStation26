//! Confirming a prepared recovery: authorization, marker verification and send.

use super::*;

pub(in crate::board_recovery) async fn confirm(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let origin = Token::capture(&state, 0);
    // Immutable UTC and monotonic deadline are captured BEFORE auth can wait.
    let boundary = retained_boundary(&state).ok().and_then(|floor| {
        state
            .topology_router
            .get()
            .and_then(|router| super::super::exchange::ConfirmBoundary::capture(router).ok())
            .filter(|boundary| floor.is_none_or(|floor| boundary.stamp() > floor))
    });
    #[cfg(test)]
    tests::notify_confirm_received(&state);
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(value) => value,
            Err(response) => return response,
        };
    if let Err(response) = primary_only() {
        return response;
    }
    let request: Confirm = match serde_json::from_value(body) {
        Ok(value) => value,
        Err(_) => {
            return error(
                StatusCode::CONFLICT,
                "invalid_confirmation",
                "Complete frozen ticket and typed confirmation required.",
            );
        }
    };
    // A held SDK core decided nothing: run the same admission again, briefly,
    // with the coordinator released between attempts.
    let response = crate::core_busy::retry(
        || {
            let response = admit_confirmation(
                state.clone(),
                headers.clone(),
                principal.clone(),
                request.clone(),
                origin,
                boundary,
            );
            if response.extensions().get::<ConfirmCoreBusy>().is_some() {
                Err(response)
            } else {
                Ok(response)
            }
        },
        |_| true,
    )
    .await
    .unwrap_or_else(|response| response);
    #[cfg(test)]
    if response.status() == StatusCode::OK {
        tests::pause_response(&state).await;
    }
    response
}
/// Marks a Confirm refused only because the SDK core was held.
#[derive(Clone, Copy)]
pub(super) struct ConfirmCoreBusy;
pub(super) fn admit_confirmation(
    state: Arc<AppState>,
    headers: HeaderMap,
    principal: crate::auth::AuthPrincipal,
    request: Confirm,
    origin: Token,
    boundary: Option<super::super::exchange::ConfirmBoundary>,
) -> Response {
    let Some(identity) = state.board_recovery.identity else {
        return error(
            StatusCode::CONFLICT,
            "identity_unavailable",
            "Backend identity unavailable",
        );
    };
    let mut control = state.board_recovery.coordinator.0.lock().unwrap();
    if control.shutdown_closed || state.shutdown_requested.load(Ordering::Acquire) {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "shutdown_closed",
            "Ground station is shutting down",
        );
    }
    let Some(ticket) = control.ticket.as_ref() else {
        return error(
            StatusCode::CONFLICT,
            "ticket_unavailable",
            "Prepare a fresh explicit intent.",
        );
    };
    let host = ticket_host_admission(&state, ticket);
    if ticket.created.elapsed() > CONFIRM_TTL
        || !crate::secret_compare::ticket_id_matches(&ticket.id, &request.ticket)
        || ticket.backend != request.backend_instance
        || ticket.principal != request.principal_context
        || ticket.principal != principal_context(&identity, &headers, &principal)
        || ticket.token.generation != origin.generation
        || !origin_current(&state, ticket.token)
        || request.reset_epoch != format!("{:016x}", ticket.token.generation)
        || ticket.phrase != request.confirmation
        || ticket
            .reset_selection
            .is_some_and(|selection| selection.current(&state).is_err())
        || ticket.mode != crate::station_mode::local_mode()
        || host == HostAdmission::Refused
        || state.launch_history.lock().unwrap().snapshot() != ticket.clock
        || control
            .operation
            .as_ref()
            .is_some_and(|v| v["completed"] == false)
    {
        return error(
            StatusCode::CONFLICT,
            "stale_confirmation",
            "Ticket expired or immutable intent/session/Stop context changed.",
        );
    }
    if host == HostAdmission::RouterBusy {
        // Every other check held; only the drained-router read was busy.
        let mut response = error(
            StatusCode::SERVICE_UNAVAILABLE,
            "router_busy",
            crate::gse::ROUTER_CORE_BUSY,
        );
        response.extensions_mut().insert(ConfirmCoreBusy);
        return response;
    }
    if ticket.targets.iter().any(|target| {
        target.first_binding.is_none()
            && target.context.boot != u64::MAX
            && !target.prepared_query.fresh(Stamp::now())
    }) {
        return error(
            StatusCode::CONFLICT,
            "preparation_query_expired",
            "Original preparation query expired; prepare and confirm a fresh recovery intent.",
        );
    }
    let boundary = match boundary.filter(|boundary| {
        state
            .topology_router
            .get()
            .is_some_and(|router| boundary.current(router, Stamp::now()))
    }) {
        Some(boundary) => boundary,
        None => {
            return error(
                StatusCode::CONFLICT,
                "boundary_expired",
                "Original CONFIRM source-time boundary is unavailable or exceeded its five-second deadline. Prepare a new explicit intent; no restamping.",
            );
        }
    };
    let manual_floor = match crate::manual_abort_utc::retained_bound(&state) {
        Ok(bound) => bound,
        Err(_) => {
            return error(
                StatusCode::CONFLICT,
                "manual_utc_unavailable",
                "Manual UTC history/owner busy; prepare a new intent",
            );
        }
    };
    let durable_floor = state
        .launch_history
        .lock()
        .unwrap()
        .recovery_pending()
        .map(|marker| marker.origin());
    if control
        .boundary
        .into_iter()
        .chain(durable_floor)
        .chain([manual_floor])
        .any(|floor| boundary.stamp() <= floor)
    {
        return error(
            StatusCode::CONFLICT,
            "boundary_not_newer",
            "A new canonical boundary strictly newer than retained recovery is required; no timestamp is fabricated.",
        );
    }
    let mut ticket = control.ticket.take().unwrap(); // One-use before any spawned work.
    let owner = match random() {
        Ok(value) => value,
        Err(message) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "entropy_unavailable",
                message,
            );
        }
    };
    ticket.token.owner = owner;
    ticket.boundary = Some(boundary);
    control.boundary = Some(boundary.stamp());
    for target in &mut ticket.targets {
        if let Some(binding) = &target.first_binding
            && (boundary.stamp() <= binding.prior_boundary
                || boundary.stamp() <= binding.uncertain.source())
        {
            return error(
                StatusCode::CONFLICT,
                "boundary_not_newer",
                "A new canonical source boundary newer than the retained FIRST attempt is required.",
            );
        }
        let nonce = match random() {
            Ok(nonce)
                if nonce != target.context.nonce
                    && target
                        .original_first
                        .as_ref()
                        .is_none_or(|first| first.nonce() != nonce)
                    && target
                        .uncertain_first
                        .as_ref()
                        .is_none_or(|first| first.nonce() != nonce) =>
            {
                nonce
            }
            _ => {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "intent_nonce_unavailable",
                    "Distinct application nonce unavailable",
                );
            }
        };
        let mut wire = [0u8; 32];
        wire[0] = 1;
        wire[1] = target.operation;
        wire[2] = target.desired;
        wire[4..12].copy_from_slice(&nonce.to_le_bytes());
        wire[12..20].copy_from_slice(
            &if target.first_binding.is_some() {
                u64::MAX
            } else {
                target.context.boot
            }
            .to_le_bytes(),
        );
        wire[20..24].copy_from_slice(&target.context.epoch.to_le_bytes());
        wire[24..32].copy_from_slice(&target.context.issuer.to_le_bytes());
        let intent = RecoveryIntent {
            body: wire,
            source_utc_ms: boundary.utc(),
            backend: ticket.backend.clone(),
            principal_context: ticket.principal.clone(),
            source_epoch: boundary.stamp().epoch,
        };
        if target.context.boot == u64::MAX && target.original_first.is_none() {
            target.original_first = Some(intent.clone());
        }
        target.intent = Some(intent);
    }
    let operation = json!({"id":ticket.id,"action":ticket.action,"phase":"quiescing","targets":ticket.targets.iter().map(|t|t.board.sender_id()).collect::<Vec<_>>(),"global_startup_best_effort":matches!(ticket.action.as_str(),"reset_startup"|"reset_startup_all7"),"selected_proof_count":ticket.targets.len(),"unselected_board_verification":if matches!(ticket.action.as_str(),"reset_startup"|"reset_startup_all7"){"unverified_best_effort"}else{"not_requested"},"completed":false,"success":null,"age_ms":0,"reset_applied_state":null,"message":"Owned coordinator admitted; actual board completion pending."});
    let old_task = control.task.take();
    control.operation = Some(operation.clone());
    let owned = state.clone();
    control.task = Some(tokio::spawn(async move {
        // A terminal prior worker has no remaining board/journal operation.
        // Join it before transferring its closed owner or replacing its proxy.
        if let Some(old) = old_task
            && old.await.is_err()
        {
            owned
                .board_recovery
                .coordinator
                .0
                .lock()
                .unwrap()
                .shutdown_failure = true;
        }
        let result = run(&owned, &headers, &ticket).await;
        let mut control = owned.board_recovery.coordinator.0.lock().unwrap();
        control.expected = Default::default();
        control.requested = Default::default();
        control.inbox.iter_mut().for_each(VecDeque::clear);
        if let Some(operation) = control.operation.as_mut() {
            operation["phase"] = json!(match result {
                Ok(RunOutcome::Published) => "completed",
                Ok(RunOutcome::StillPending(_)) => "completed_still_pending",
                Err(_) => "failed",
            });
            operation["still_pending"] = json!(matches!(result, Ok(RunOutcome::StillPending(_))));
            operation["completed"] = json!(true);
            operation["success"] = json!(result.is_ok());
            operation["reset_applied_state"] = json!(if result == Ok(RunOutcome::Published)
                && matches!(
                    ticket.action.as_str(),
                    "reset_startup" | "reset_startup_all7"
                ) {
                Some(0u8)
            } else {
                None
            });
            operation["current_host_state"] = json!(owned.local_flight_state_snapshot() as u8);
            operation["age_ms"] = json!(ticket.created.elapsed().as_millis() as u64);
            let partial = match result {
                Err(message) => partial_reset_message(operation, message),
                Ok(_) => None,
            };
            operation["message"] = json!(match result {
                _ if partial.is_some() => partial.as_deref().unwrap_or_default(),
                Ok(RunOutcome::StillPending(message)) => message,
                Ok(_)
                    if matches!(
                        ticket.action.as_str(),
                        "reset_startup" | "reset_startup_all7"
                    ) && ticket.targets.is_empty() =>
                    "Host Startup reset completed. Global Startup broadcast was best effort; no board terminal completion or fresh board proof is claimed.",
                Ok(_)
                    if matches!(
                        ticket.action.as_str(),
                        "reset_startup" | "reset_startup_all7"
                    ) =>
                    "Host Startup reset completed after terminal completion and fresh final readbacks from the listed proof targets. Global Startup broadcast was best effort; unlisted boards remain unverified. Physical position is not certified.",
                Ok(_) if ticket.action == "resync" =>
                    "Board resynced to the station phase and verified by a fresh final readback. No output was commanded; command outputs explicitly. Physical position is not certified.",
                Ok(_) =>
                    "Selected board application terminal completion and fresh final readback verified. Unselected boards were not reset by this targeted recovery. Physical position is not certified.",
                Err(message) => message,
            });
        }
        let nothing_reset = operation_reset_nothing(control.operation.as_ref());
        drop(control);
        if result.is_err() && nothing_reset {
            // A recovery that reset no board leaves an owed AV-bay Abort to
            // the re-send again.
            owned.abort_resend.resume();
        }
        if result == Ok(RunOutcome::Published) {
            owned.board_recovery.manual_utc.after_completed();
        }
    }));
    Json(json!({"accepted":true,"operation":operation,"message":"Owned operation retained independently of this HTTP request."})).into_response()
}
pub(super) async fn authorize(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    ticket: &Ticket,
) -> Result<(), &'static str> {
    let principal = crate::web::authorize_headers(state, headers, Permission::SendCommands)
        .await
        .map_err(|_| "Command permission/session expired or was revoked")?;
    primary_only().map_err(|_| "Primary authority changed")?;
    let identity = state
        .board_recovery
        .identity
        .ok_or("Backend identity unavailable")?;
    if principal.anonymous
        || ticket.principal != principal_context(&identity, headers, &principal)
        || ticket.mode != crate::station_mode::local_mode()
    {
        return Err(
            "Recovery principal or station mode changed; sign in again and prepare a new recovery.",
        );
    }
    if !(host_action_allowed_with(state, &ticket.action, false)
        && (ticket.action != "resync"
            || ticket.targets.iter().all(|target| {
                resync_target(state.local_flight_state_snapshot()) == Some(target.desired)
            })))
    {
        return Err(intern(owned_host_block_reason(state, &ticket.action)));
    }
    if let Some(selection) = ticket.reset_selection {
        selection.current_waiting(state).await?;
    }
    if let Some(boundary) = ticket.boundary {
        boundary
            .clock_failure()
            .current()
            .map_err(|error| error.message())?;
    }
    Ok(())
}
pub(super) async fn wait_prefix(
    state: &Arc<AppState>,
    fence: &RecoveryFence,
) -> Result<(), &'static str> {
    let start = WallInstant::now();
    loop {
        let ready = state
            .launch_history
            .lock()
            .unwrap()
            .recovery_quiescent(fence)
            .map_err(|_| "Journal writer failed; admission remains closed")?;
        if ready {
            return Ok(());
        }
        if start.elapsed() > QUIESCE_TTL {
            return Err("Journal timeout is not writer quiescence; admission remains closed");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
pub(super) async fn verify_marker(
    state: &Arc<AppState>,
    fence: &RecoveryFence,
) -> Result<(), &'static str> {
    wait_prefix(state, fence).await?;
    let (path, expected) = state
        .launch_history
        .lock()
        .unwrap()
        .recovery_durable_snapshot(fence)
        .map_err(|_| "Durable recovery prefix unavailable")?;
    tokio::task::spawn_blocking(move || {
        crate::launch_history::Store::verify_recovery_file(&path, &expected)
    })
    .await
    .map_err(|_| "Recovery readback worker failed")?
    .map_err(|_| "Recovery marker disk readback failed")
}
pub(super) async fn send(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    ticket: &Ticket,
    router: &sedsnet::router::Router,
    token: Token,
    packet: Packet,
    valid: impl Fn() -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let started = WallInstant::now();
    loop {
        // The same immutable SDK envelope has no owner on core-busy. Its
        // original operation deadline and current authority are checked again
        // before each bounded retry, outside every Stop/dispatch gate.
        authorize(state, headers, ticket).await?;
        valid()?;
        if started.elapsed() > QUERY_TTL {
            return Err("SDK core remained busy through recovery admission deadline");
        }
        let attempt_packet = packet.clone();
        let result = crate::gse::with_closed_operator_queue(state, token, || {
            router.try_tx_queue(attempt_packet)
        })
        .ok_or("Stop/owner changed before SDK admission")?;
        match result {
            Ok(()) => return Ok(()),
            Err(sedsnet::TelemetryError::Io("router core busy")) => {
                tokio::time::sleep(Duration::from_millis(10)).await
            }
            Err(_) => return Err("SDK refused recovery ownership"),
        }
    }
}
