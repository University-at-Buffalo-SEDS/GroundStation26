//! Submitting a proxied command and accepting its presentation.

use super::*;

pub(super) async fn submit_with_origins_inner(
    state: &Arc<crate::state::AppState>,
    principal: &crate::auth::AuthPrincipal,
    token: Option<&str>,
    operation: Operation,
    plumbing_origin_utc_ms: Option<u64>,
    launch_origin: Option<RemoteLaunchOrigin>,
) -> Response {
    use crate::auth::Permission;
    if plumbing_origin_utc_ms.is_some()
        && !matches!(&operation,Operation::Command(name) if name=="RetractPlumbing")
    {
        return (
            StatusCode::BAD_REQUEST,
            "Motion origin is only valid for plumbing retract.",
        )
            .into_response();
    }
    let permission = match operation {
        Operation::Command(_) => Permission::SendCommands,
        Operation::NetworkUtc(_) => Permission::SetSystemTime,
    };
    let manual_abort = matches!(&operation, Operation::Command(name) if name == "Abort");
    // An anonymous or unnamed session's manual Abort is admitted exactly when
    // this station's anonymous command access allows Abort (the primary's own
    // tokenless rule). Every other command still needs a named operator.
    let unnamed = principal.anonymous
        || principal
            .username
            .as_deref()
            .is_none_or(|name| name.is_empty());
    if crate::rrls::is_rrls() && manual_abort && unnamed {
        let auth = state.auth.clone();
        let refusal = tokio::task::spawn_blocking(move || auth.anonymous_abort_refusal())
            .await
            .unwrap_or_else(|error| Some(format!("the account check did not complete ({error})")));
        if let Some(reason) = refusal {
            log::warn!("RRLS refused a manual Abort from an anonymous session: {reason}");
            if let Some(count) = refusal_notice_due() {
                crate::web::emit_warning(
                    state,
                    format!(
                        "RRLS refused {count} from an anonymous session: {reason}. Sign in as a named operator.",
                        count = if count == 1 {
                            "an Abort".to_string()
                        } else {
                            format!("{count} Aborts")
                        }
                    ),
                );
            }
            return (
                StatusCode::FORBIDDEN,
                "Anonymous Abort is not allowed on this station; sign in as a named operator.",
            )
                .into_response();
        }
        log::warn!(
            "RRLS admitted a manual Abort from an anonymous session (anonymous command access allows Abort)"
        );
        crate::web::emit_warning(
            state,
            "RRLS admitted an Abort from an anonymous session (anonymous command access allows Abort).",
        );
        return admit_manual_abort(state, wire::ANONYMOUS_ACTOR, "", operation);
    }
    // An account under the reserved anonymous name cannot exist (refused at
    // create and skipped at load); should one reach here, its Abort is still
    // admitted, forwarded as the anonymous actor.
    if crate::rrls::is_rrls()
        && manual_abort
        && !principal.anonymous
        && principal
            .username
            .as_deref()
            .is_some_and(crate::auth::reserved_username)
        && principal.allows_command_name("Abort")
    {
        return admit_reserved_name_abort(state, operation);
    }
    if !crate::rrls::is_rrls() || principal.anonymous || !principal.permissions.allows(permission) {
        return (
            StatusCode::FORBIDDEN,
            "Authenticated recovery operator required.",
        )
            .into_response();
    }
    if let Operation::Command(name) = &operation
        && (!wire::valid_command(name)
            || local_operation(name)
            || !principal.allows_command_name(permission_name(name)))
    {
        return (
            StatusCode::FORBIDDEN,
            "Command is not available through the primary proxy.",
        )
            .into_response();
    }
    let Some(token) = token.filter(|value| !value.is_empty() && value.len() <= 8192) else {
        return (StatusCode::UNAUTHORIZED, "Authenticated session required.").into_response();
    };
    // Revalidate revocation/current grants at admission, not just WS connection.
    let fresh = match state
        .auth
        .authorize_token(&state.auth_db, Some(token), permission)
        .await
    {
        Ok(principal) if !principal.anonymous => principal,
        _ => {
            return (
                StatusCode::FORBIDDEN,
                "Operator session is no longer authorized.",
            )
                .into_response();
        }
    };
    if manual_abort
        && fresh
            .username
            .as_deref()
            .is_some_and(crate::auth::reserved_username)
    {
        return admit_reserved_name_abort(state, operation);
    }
    // The anonymous Abort marker is never a named operator's actor.
    let Some(actor) = fresh.username.as_deref().filter(|name| {
        !name.is_empty() && name.len() <= wire::MAX_ACTOR && !crate::auth::reserved_username(name)
    }) else {
        return (StatusCode::FORBIDDEN, "A named operator is required.").into_response();
    };
    if let Operation::Command(name) = &operation
        && !fresh.allows_command_name(permission_name(name))
    {
        return (StatusCode::FORBIDDEN, "Command permission was revoked.").into_response();
    }
    if manual_abort {
        return admit_manual_abort(state, actor, token, operation);
    }
    if matches!(&operation, Operation::Command(name) if crate::board_abort::launch_command(name)) {
        if let Some(message) = crate::board_abort::blocked_message(state) {
            return (StatusCode::CONFLICT, message).into_response();
        }
        if launch_origin.is_none()
            || capture_rrls_launch_origin(
                state,
                match &operation {
                    Operation::Command(name) => name,
                    _ => "",
                },
            ) != launch_origin
        {
            return (
                StatusCode::CONFLICT,
                "Fresh authenticated primary board-state proof is required before Launch.",
            )
                .into_response();
        }
    }
    let Some(mesh) = crate::rrls::settings_transport() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Primary radio transport unavailable; standalone control is not authorized.",
        )
            .into_response();
    };
    let (created_at, view) = {
        let mesh = mesh.lock().unwrap();
        let now = mesh.now();
        (now, mesh.command_proxy_transport(now))
    };
    let Some(view) = view else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Primary is disconnected; standalone control is not authorized.",
        )
            .into_response();
    };
    if launch_origin.is_some_and(|origin| origin.primary.session != view.session) {
        return (
            StatusCode::CONFLICT,
            "Primary connection changed; check readiness and make a new explicit Launch request.",
        )
            .into_response();
    }
    let mut broker = broker().lock().unwrap();
    if !broker.status.available {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            broker.status.reason.clone(),
        )
            .into_response();
    }
    if let Operation::Command(name) = &operation
        && !broker
            .status
            .supported_commands
            .iter()
            .any(|supported| supported == name)
    {
        return (
            StatusCode::BAD_REQUEST,
            "Command is unsupported by the connected primary build.",
        )
            .into_response();
    }
    if let Some(pending) = &broker.pending {
        if pending.actor.eq_ignore_ascii_case(actor) && pending.operation == operation {
            return (StatusCode::ACCEPTED, Json(broker.status.clone())).into_response();
        }
        return (
            StatusCode::CONFLICT,
            "Another primary request is pending; no command was queued.",
        )
            .into_response();
    }
    let id = nonce();
    // A new request clears a notice about an earlier discarded held Abort.
    broker.status.held = None;
    broker.pending = Some(Pending {
        id,
        actor: actor.into(),
        token: token.into(),
        operation: operation.clone(),
        plumbing_origin_utc_ms,
        launch_origin,
        session: view.session,
        sequence: view.sequence,
        wire: None,
        copy_digests: Vec::new(),
        last_sent: None,
        attempts: 0,
        created_at,
    });
    broker.status.pending = Some(RequestStatus {
        request_id: hex(&id),
        operation: operation_name(&operation),
        phase: "pending_primary",
        primary_accepted: false,
        device_confirmed: false,
        error: None,
    });
    // Accepted here means only LOCAL bounded request admission. A signed result
    // and actual board telemetry remain separate, explicitly visible states.
    (StatusCode::ACCEPTED, Json(broker.status.clone())).into_response()
}
/// The refused-anonymous-Abort operator warning goes out at most once every
/// 10 s, so anonymous clients cannot flood the feed; it counts the refusals
/// since the last one (the log has each). `Some(count)` when one is due.
fn refusal_notice_due() -> Option<u32> {
    static NOTICE: Mutex<(Option<std::time::Instant>, u32)> = Mutex::new((None, 0));
    let mut notice = NOTICE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    notice.1 = notice.1.saturating_add(1);
    if notice
        .0
        .is_some_and(|last| last.elapsed() < std::time::Duration::from_secs(10))
    {
        return None;
    }
    let count = notice.1;
    *notice = (Some(std::time::Instant::now()), 0);
    Some(count)
}
/// The belt-and-braces path for a session under the reserved anonymous name:
/// its manual Abort is admitted and forwarded as the anonymous actor.
fn admit_reserved_name_abort(
    state: &Arc<crate::state::AppState>,
    operation: Operation,
) -> Response {
    log::warn!("RRLS admitted a manual Abort from an account under the reserved anonymous name");
    crate::web::emit_warning(
        state,
        "RRLS admitted an Abort from an account named (anonymous); that name is reserved, rename the account.",
    );
    admit_manual_abort(state, wire::ANONYMOUS_ACTOR, "", operation)
}
/// Admits an operator's manual Abort on the RRLS: the local stop and radio
/// egress at once, then the request to the primary under `actor` (a named
/// operator, or `wire::ANONYMOUS_ACTOR` with no token).
fn admit_manual_abort(
    state: &Arc<crate::state::AppState>,
    actor: &str,
    token: &str,
    operation: Operation,
) -> Response {
    // Direct path first: a listening RRLS may put this Abort on the radio itself.
    if let Some(mesh) = crate::rrls::settings_transport() {
        let mut mesh = mesh.lock().unwrap();
        let now = mesh.now();
        mesh.open_abort_egress(now);
    }
    state.manual_abort_intent.request();
    // The local stop alone never reaches the AV bay from a listening RRLS:
    // send the Abort to the primary at once as well. The primary admits it
    // through its manual-stop path (never refused for recovery or build
    // support), and it replaces any ordinary request still waiting.
    let view = crate::rrls::settings_transport().and_then(|mesh| {
        let mesh = mesh.lock().unwrap();
        let now = mesh.now();
        mesh.command_proxy_transport(now).map(|view| (now, view))
    });
    let mut broker = broker().lock().unwrap();
    let forwarded = match view {
        Some((created_at, view)) if broker.status.available => {
            // A named operator's Abort replaces a pending anonymous one, so
            // the primary decides it under the named account; any other
            // second press keeps the pending request.
            let already = broker.pending.as_ref().is_some_and(|pending| {
                pending.operation == operation
                    && !(pending.actor == wire::ANONYMOUS_ACTOR && actor != wire::ANONYMOUS_ACTOR)
            });
            let fresh = |actor: &str, token: &str| Pending {
                id: nonce(),
                actor: actor.into(),
                token: token.into(),
                operation: operation.clone(),
                plumbing_origin_utc_ms: None,
                launch_origin: None,
                session: view.session,
                sequence: view.sequence,
                wire: None,
                copy_digests: Vec::new(),
                last_sent: None,
                attempts: 0,
                created_at,
            };
            if already {
                // An anonymous press while a named Abort is pending is held:
                // it takes over if the primary refuses the named one.
                if actor == wire::ANONYMOUS_ACTOR
                    && broker.abort_fallback.is_none()
                    && broker
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.actor != wire::ANONYMOUS_ACTOR)
                {
                    let held = fresh(actor, token);
                    broker.status.held = Some(held_status(&held));
                    broker.abort_fallback = Some(held);
                }
            } else {
                let previous = broker.pending.take();
                // A replaced anonymous Abort is held the same way.
                broker.abort_fallback = previous
                    .as_ref()
                    .filter(|previous| {
                        previous.actor == wire::ANONYMOUS_ACTOR && previous.operation == operation
                    })
                    .cloned();
                broker.status.held = broker.abort_fallback.as_ref().map(held_status);
                if let Some(previous) = previous {
                    broker.status.last = Some(RequestStatus {
                        request_id: hex(&previous.id),
                        operation: operation_name(&previous.operation),
                        phase: "superseded_by_abort",
                        primary_accepted: false,
                        device_confirmed: false,
                        error: Some(if broker.abort_fallback.is_some() {
                            "A named operator's Abort replaced this anonymous Abort; it is held and resumes if the primary refuses the named one.".into()
                        } else {
                            "An operator Abort replaced this request before the primary answered; it may still have run.".into()
                        }),
                    });
                }
                let request = fresh(actor, token);
                let id = request.id;
                broker.pending = Some(request);
                broker.status.pending = Some(RequestStatus {
                    request_id: hex(&id),
                    operation: "Abort".into(),
                    phase: "pending_primary",
                    primary_accepted: false,
                    device_confirmed: false,
                    error: None,
                });
            }
            true
        }
        _ => false,
    };
    if !forwarded {
        broker.status.last = Some(RequestStatus {
            request_id: hex(&nonce()),
            operation: "Abort".into(),
            phase: "local_stop_retained",
            primary_accepted: false,
            device_confirmed: false,
            error: Some("Primary observation and actual board readback are pending.".into()),
        });
    }
    (StatusCode::ACCEPTED, Json(broker.status.clone())).into_response()
}
pub(crate) async fn get_status(
    axum::extract::State(state): axum::extract::State<Arc<crate::state::AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if let Err(error) =
        crate::web::authorize_headers(&state, &headers, crate::auth::Permission::ViewData).await
    {
        return error;
    }
    Json(status()).into_response()
}
// Call only after a current signed nonce or exact pending request matched.
// The cache lock is released before the local WebSocket snapshot is built.
pub(super) fn accept_presentation(
    state: &crate::state::AppState,
    bytes: &[u8],
    age_ms: u64,
    boot: [u8; 16],
    session: u32,
) -> bool {
    let accepted = crate::primary_mirror::accept_control_observation_with_context(
        state, bytes, age_ms, boot, session,
    );
    if accepted {
        state.broadcast_action_policy_snapshot();
    }
    accepted
}
pub(super) fn invalidate_presentation(state: &crate::state::AppState) {
    retained_config::disconnected();
    crate::primary_mirror::invalidate_control_observation(state);
    if crate::rrls::is_rrls() {
        state.broadcast_action_policy_snapshot();
    }
}
