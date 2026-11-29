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
    let Some(actor) = fresh
        .username
        .as_deref()
        .filter(|name| !name.is_empty() && name.len() <= wire::MAX_ACTOR)
    else {
        return (StatusCode::FORBIDDEN, "A named operator is required.").into_response();
    };
    if let Operation::Command(name) = &operation
        && !fresh.allows_command_name(permission_name(name))
    {
        return (StatusCode::FORBIDDEN, "Command permission was revoked.").into_response();
    }
    if matches!(&operation, Operation::Command(name) if name == "Abort") {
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
                let already = broker
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.operation == operation);
                if !already {
                    if let Some(previous) = broker.pending.take() {
                        broker.status.last = Some(RequestStatus {
                            request_id: hex(&previous.id),
                            operation: operation_name(&previous.operation),
                            phase: "superseded_by_abort",
                            primary_accepted: false,
                            device_confirmed: false,
                            error: Some("An operator Abort replaced this request before the primary answered; it may still have run.".into()),
                        });
                    }
                    let id = nonce();
                    broker.pending = Some(Pending {
                        id,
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
                    });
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
        return (StatusCode::ACCEPTED, Json(broker.status.clone())).into_response();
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
