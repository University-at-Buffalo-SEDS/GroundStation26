//! Executing proxied commands on the primary, pending results and status.

use super::*;

/// AV-bay commands an RRLS sends itself during a takeover (the primary is out
/// of range). Fill-system, launch and ignition controls need the primary's
/// umbilical and are never taken over; the station Abort is not yet included.
pub(crate) fn takeover_operation(name: &str) -> bool {
    matches!(
        name,
        "DeployParachute"
            | "ExpandParachute"
            | "ReinitSensors"
            | "ReinitBarometer"
            | "ReinitIMU"
            | "DisableIMU"
            | "ToggleAvBayUnderglow"
            | "ToggleFlightBuzzer"
    )
}
/// The RRLS runs `name` itself: always for local operations, and for AV-bay
/// commands while it holds a takeover.
pub(crate) fn rrls_runs_locally(name: &str) -> bool {
    local_operation(name) || (crate::rrls::takeover_active() && takeover_operation(name))
}
pub(crate) fn local_operation(name: &str) -> bool {
    matches!(name, "ResetTClock")
}
#[cfg(test)]
#[derive(Default)]
pub(super) struct AdmissionPause {
    pub(super) reached: tokio::sync::Notify,
    pub(super) resume: tokio::sync::Notify,
}
#[cfg(test)]
pub(super) static ADMISSION_PAUSE: std::sync::OnceLock<
    std::sync::Mutex<Option<std::sync::Arc<AdmissionPause>>>,
> = std::sync::OnceLock::new();
#[cfg(test)]
pub(super) async fn pause_before_proxy_admission() {
    let pause = ADMISSION_PAUSE
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .clone();
    if let Some(pause) = pause {
        pause.reached.notify_one();
        pause.resume.notified().await;
    }
}
pub(super) async fn execute_primary(
    state: Arc<crate::state::AppState>,
    request: &VerifiedRequest,
) -> Outcome {
    let Some(lease) = state.control_ingress.handler() else {
        return Outcome::Unavailable;
    };
    lease.run(execute_primary_inner(state, request)).await
}
/// Authenticate and alarm: a refused anonymous Abort from the RRLS is logged
/// and reported to the operators with its reason (information only).
fn deny_anonymous_abort(state: &crate::state::AppState, reason: &str) -> Outcome {
    log::warn!("Primary refused an anonymous Abort from the RRLS: {reason}");
    crate::web::emit_warning(
        state,
        format!("Primary refused an Abort the RRLS sent for an anonymous session: {reason}."),
    );
    Outcome::Denied
}
pub(super) async fn execute_primary_inner(
    state: std::sync::Arc<crate::state::AppState>,
    request: &VerifiedRequest,
) -> Outcome {
    fn live(request: &VerifiedRequest) -> bool {
        let Some(mesh) = crate::rrls::settings_transport() else {
            return false;
        };
        let mesh = mesh.lock().unwrap();
        let manual_stop = matches!(&request.operation, Operation::Command(name) if name == "Abort");
        mesh.command_proxy_transport(mesh.now())
            .is_some_and(|view| view.accepts(&request.envelope, true))
            && (manual_stop
                || matches!(request.envelope.message,Message::Request{mode,..} if mode==crate::station_mode::local_mode()))
    }
    let fill_captured =
        matches!(&request.operation, Operation::Command(name) if name == "StartFill")
            .then(|| crate::fill_recording::Captured::capture(&state));
    // Same origin capture as the local clear-abort endpoint, before auth can wait.
    let clear_abort_origin =
        matches!(&request.operation, Operation::Command(name) if name == "ClearGseAbort")
            .then(|| crate::gse::capture_operator_origin(&state).unwrap_or(0));
    // Preserve the signed remote source time and snapshot the local mode revision
    // before actor/config authentication can wait across a drive change.
    let plumbing_origin = request
        .plumbing_origin_utc_ms
        .map(|stamp| crate::actuator_plumbing::capture_remote_motion_origin(&state, stamp));
    use crate::auth::Permission;
    if crate::rrls::is_rrls() {
        return Outcome::Denied;
    }
    let permission = match request.operation {
        Operation::Command(_) => Permission::SendCommands,
        Operation::NetworkUtc(_) => Permission::SetSystemTime,
    };
    let actor = request.actor.clone();
    let auth = state.auth.clone();
    let notice = state.clone();
    // An RRLS forwards an anonymous or unnamed operator's manual Abort under
    // ANONYMOUS_ACTOR: this station's own anonymous principal decides it, as
    // for a tokenless Abort here. No other operation takes that actor.
    let anonymous_abort = actor == wire::ANONYMOUS_ACTOR
        && matches!(&request.operation, Operation::Command(name) if name == "Abort");
    if actor == wire::ANONYMOUS_ACTOR && !anonymous_abort {
        return Outcome::Denied;
    }
    let principal = match tokio::task::spawn_blocking(move || {
        if anonymous_abort {
            auth.anonymous_principal(permission)
        } else {
            auth.paired_proxy_actor(&actor, permission)
        }
    })
    .await
    {
        Ok(Ok(principal)) => principal,
        Ok(Err(crate::auth::AuthFailure::Internal(error))) if anonymous_abort => {
            return deny_anonymous_abort(&notice, &error);
        }
        Ok(Err(_)) if anonymous_abort => {
            return deny_anonymous_abort(
                &notice,
                "anonymous access on this station has no command permission",
            );
        }
        Err(error) if anonymous_abort => {
            return deny_anonymous_abort(
                &notice,
                &format!("the account check did not complete ({error})"),
            );
        }
        _ => return Outcome::Denied,
    };
    // User/config I/O ran outside locks; recheck the live contract immediately
    // before the shared primary policy and nonblocking queue admission.
    if !live(request) {
        return Outcome::Stale;
    }
    // A request paused during authentication cannot acquire dispatch after
    // recovery revoked its capability. Already acquired dispatch keeps the
    // barrier non-quiescent until this async call returns; no mutex crosses it.
    #[cfg(test)]
    pause_before_proxy_admission().await;
    let manual_stop = matches!(&request.operation, Operation::Command(name) if name == "Abort");
    let Ok(_lease) = request.admission.admit(request.envelope.boot, manual_stop) else {
        return Outcome::Stale;
    };
    let status = match &request.operation {
        Operation::Command(name) => {
            if local_operation(name) || !principal.allows_command_name(permission_name(name)) {
                if anonymous_abort {
                    return deny_anonymous_abort(
                        &notice,
                        "this station's anonymous command access does not allow Abort",
                    );
                }
                return Outcome::Denied;
            }
            if let Some(origin) = clear_abort_origin {
                crate::gse::clear_abort_for_proxy(&state, &principal, origin).await
            } else {
                let Ok(command) = serde_json::from_value::<crate::types::TelemetryCommand>(
                    serde_json::Value::String(name.clone()),
                ) else {
                    return Outcome::Invalid;
                };
                let command = if let Some(captured) = fill_captured {
                    let initial = request.clone();
                    let accepted = request.clone();
                    let authority = crate::fill_recording::Authority::Proxy {
                        actor: request.actor.clone(),
                        admission_current: Arc::new(move || {
                            live(&initial)
                                && initial
                                    .admission
                                    .request_allowed(initial.envelope.boot, false)
                        }),
                        session_current: Arc::new(move || {
                            if !accepted
                                .admission
                                .request_allowed(accepted.envelope.boot, false)
                            {
                                return false;
                            }
                            let Some(mesh) = crate::rrls::settings_transport() else {
                                return false;
                            };
                            let mesh = mesh.lock().unwrap();
                            mesh.command_proxy_transport(mesh.now())
                                .is_some_and(|view| view.session == accepted.envelope.session)
                                && matches!(accepted.envelope.message, Message::Request { mode, .. } if mode == crate::station_mode::local_mode())
                        }),
                    };
                    crate::types::TelemetryCommand::FillWithRecording {
                        origin: captured.bind(authority, Some(&principal)),
                    }
                } else {
                    command
                };
                if name == "RetractPlumbing" {
                    crate::web::dispatch_proxied_command_with_origin(
                        state,
                        principal,
                        command,
                        plumbing_origin,
                        request.launch_revision,
                    )
                    .await
                    .0
                } else {
                    crate::web::dispatch_proxied_command(
                        state,
                        principal,
                        command,
                        request.launch_revision,
                    )
                    .await
                    .0
                }
            }
        }
        Operation::NetworkUtc(utc) => {
            crate::system_clock::apply_authorized_network_utc(state, principal, *utc)
                .await
                .status()
        }
    };
    match status.as_u16() {
        200..=299 => Outcome::Queued,
        400 => Outcome::Invalid,
        401 | 403 if anonymous_abort => deny_anonymous_abort(
            &notice,
            &format!("its dispatch refused it (HTTP {})", status.as_u16()),
        ),
        401 | 403 => Outcome::Denied,
        409 => Outcome::Stale,
        _ => Outcome::Unavailable,
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct RequestStatus {
    pub request_id: String,
    pub operation: String,
    pub phase: &'static str,
    pub primary_accepted: bool,
    pub device_confirmed: bool,
    pub error: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub supported: bool,
    pub paired: bool,
    pub connected: bool,
    pub available: bool,
    pub primary_mode: Option<Mode>,
    pub supported_commands: Vec<String>,
    pub pending: Option<RequestStatus>,
    pub last: Option<RequestStatus>,
    pub reason: String,
    /// RRLS takeover: the primary is out of range and this RRLS sends these
    /// AV-bay commands itself (its own command endpoint, not the proxy).
    #[serde(default)]
    pub takeover: bool,
    #[serde(default)]
    pub takeover_commands: Vec<String>,
    /// An anonymous Abort held behind a named operator's Abort (phase
    /// `held_behind_named_abort`), or the last one discarded unsent because
    /// the named Abort ended without the primary refusing it (`discarded`).
    /// Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<RequestStatus>,
}
impl Default for Status {
    fn default() -> Self {
        Self{supported:true,paired:false,connected:false,available:false,primary_mode:None,supported_commands:Vec::new(),pending:None,last:None,reason:"Paired primary control has not initialized; standalone hardware authority is unavailable.".into(),takeover:false,takeover_commands:Vec::new(),held:None}
    }
}
// This includes the original local credential only in process memory. It is
// never serialized, signed into radio bytes, debug-formatted, or logged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RemoteLaunchOrigin {
    pub(super) primary: crate::primary_mirror::LaunchOrigin,
    pub(super) local_revision: u64,
}
#[derive(Clone)]
pub(super) struct Pending {
    pub(super) id: [u8; 16],
    pub(super) actor: String,
    pub(super) token: String,
    pub(super) operation: Operation,
    pub(super) plumbing_origin_utc_ms: Option<u64>,
    pub(super) launch_origin: Option<RemoteLaunchOrigin>,
    pub(super) session: u32,
    pub(super) sequence: u32,
    pub(super) wire: Option<Vec<u8>>,
    /// Contract digests of every copy sent (each copy is sealed afresh).
    pub(super) copy_digests: Vec<[u8; 16]>,
    pub(super) last_sent: Option<u64>,
    pub(super) attempts: u8,
    pub(super) created_at: u64,
}
/// Whether a signed primary result answers this pending request: its ID, and
/// the digest of any copy this RRLS sent. Every copy is sealed afresh
/// (`request_copy_sequence`), so each has its own digest; the primary runs the
/// first copy it hears and answers every later copy with that cached result,
/// whose digest is the executed copy's. Matching only the latest copy dropped
/// the result whenever a resend went out before it arrived (a relayed round
/// trip is about the resend delay), and the request ended "outcome unknown"
/// although the primary had queued it.
pub(super) fn result_answers(pending: &Pending, request: [u8; 16], digest: &[u8; 16]) -> bool {
    pending.id == request
        && (pending.copy_digests.contains(digest)
            || pending
                .wire
                .as_ref()
                .is_some_and(|wire| wire::contract_digest(wire) == *digest))
}
#[derive(Default)]
pub(super) struct Broker {
    pub(super) status: Status,
    pub(super) pending: Option<Pending>,
    /// An anonymous manual Abort held while a named operator's Abort is the
    /// pending request (pressed before or after it). It resumes only if the
    /// primary refuses the named Abort (`finish_result`, Denied); any other
    /// end of the named request discards it. A named Abort's copies are never
    /// re-checked here (`copy_authorized`), so `finish_revoked_at` does not
    /// end one. Never sent while held, so the two are never sent at once.
    pub(super) abort_fallback: Option<Pending>,
    pub(super) readiness_request:
        Option<tokio::sync::oneshot::Sender<std::result::Result<(), String>>>,
    pub(super) readiness_last: Option<std::time::Instant>,
}
pub(super) static BROKER: OnceLock<Mutex<Broker>> = OnceLock::new();
pub(super) fn broker() -> &'static Mutex<Broker> {
    BROKER.get_or_init(Default::default)
}
pub(crate) async fn request_readiness_check() -> std::result::Result<(), String> {
    let (send, receive) = tokio::sync::oneshot::channel();
    {
        let mut broker = broker().lock().unwrap();
        if !broker.status.paired || !broker.status.connected {
            return Err("Connect the paired primary before checking launch readiness.".into());
        }
        if broker.readiness_request.is_some()
            || broker
                .readiness_last
                .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(5))
        {
            return Err(
                "A readiness check is pending or cooling down. Retry after five seconds.".into(),
            );
        }
        broker.readiness_last = Some(std::time::Instant::now());
        broker.readiness_request = Some(send);
    }
    tokio::time::timeout(std::time::Duration::from_secs(5),receive).await
        .map_err(|_|"Primary readiness check timed out. Update both stations if the primary does not support this check; no Launch was sent.".to_string())?
        .map_err(|_|"Primary readiness service stopped; no Launch was sent.".to_string())?
}
pub(crate) fn status() -> Status {
    let mut status = broker().lock().unwrap().status.clone();
    if crate::rrls::is_rrls() && crate::rrls::takeover_active() {
        status.takeover = true;
        status.takeover_commands = crate::sequences::all_command_names()
            .into_iter()
            .filter(|name| takeover_operation(name))
            .map(String::from)
            .collect();
        status.reason = if crate::rrls::handback_waiting() {
            "RRLS takeover: GS heard, but it has no route to the AV bay yet, so this RRLS keeps commanding the AV bay directly. Authority returns to the primary once it reaches the AV bay.".into()
        } else {
            "RRLS takeover: the primary GroundStation is out of range, so this RRLS commands the AV bay directly. Authority returns to the primary automatically once it is heard again and reaches the AV bay.".into()
        };
    }
    status
}
pub(super) fn elapsed_upper_bound(now: u64, created: u64) -> u64 {
    // A simulator clock reset or any unknown epoch must expire observations.
    now.checked_sub(created).unwrap_or(u64::MAX)
}
pub(super) fn hex(id: &[u8; 16]) -> String {
    id.iter().map(|byte| format!("{byte:02x}")).collect()
}
pub(super) fn operation_name(operation: &Operation) -> String {
    match operation {
        Operation::Command(name) => name.clone(),
        Operation::NetworkUtc(_) => "NetworkUtc".into(),
    }
}
pub(super) fn finish_pending(
    id: [u8; 16],
    phase: &'static str,
    accepted: bool,
    error: Option<String>,
) {
    let mut broker = broker().lock().unwrap();
    end_pending(&mut broker, id, phase, accepted, error, false);
}
/// The status of an anonymous Abort held behind a named one.
pub(super) fn held_status(held: &Pending) -> RequestStatus {
    RequestStatus {
        request_id: hex(&held.id),
        operation: operation_name(&held.operation),
        phase: "held_behind_named_abort",
        primary_accepted: false,
        device_confirmed: false,
        error: Some("Held behind a named operator's Abort and not sent; it resumes if the primary refuses the named one.".into()),
    }
}
/// Ends the pending request `id` (if it is the pending one) and returns the
/// anonymous Abort held behind it, if any; `None` when `id` is not pending.
/// Unless the caller resumes it, a held Abort is discarded here: after an
/// accepted named Abort silently, otherwise visibly (`status.held` and the
/// named request's own text say the anonymous press was not sent).
fn end_pending(
    broker: &mut Broker,
    id: [u8; 16],
    phase: &'static str,
    accepted: bool,
    mut error: Option<String>,
    resuming: bool,
) -> Option<Option<Pending>> {
    if broker
        .pending
        .as_ref()
        .is_none_or(|pending| pending.id != id)
    {
        return None;
    }
    let pending = broker.pending.take().unwrap();
    let held = broker.abort_fallback.take();
    broker.status.held = None;
    if let Some(held) = held.as_ref().filter(|_| !resuming && !accepted) {
        let why = if phase == "unknown" {
            "the named operator's Abort ended with an unknown outcome".to_string()
        } else {
            format!("the named operator's Abort ended ({phase})")
        };
        log::warn!("Discarded the anonymous Abort held behind a named one: {why}");
        broker.status.held = Some(RequestStatus {
            phase: "discarded",
            error: Some(format!(
                "Discarded: {why}, so this anonymous ABORT press was not sent. Check the primary's state and press ABORT again if needed."
            )),
            ..held_status(held)
        });
        error = Some(
            format!(
                "{} An anonymous ABORT press held behind it was discarded and not sent; check the primary's state and press ABORT again if needed.",
                error.unwrap_or_default()
            )
            .trim_start()
            .to_string(),
        );
    }
    broker.status.pending = None;
    broker.status.last = Some(RequestStatus {
        request_id: hex(&id),
        operation: operation_name(&pending.operation),
        phase,
        primary_accepted: accepted,
        device_confirmed: false,
        error,
    });
    Some(held)
}
/// Where a resumed held Abort is sealed: the primary link's transport and
/// clock, so it gets the full reply window from the moment it resumes.
#[derive(Clone, Copy, Debug)]
pub(super) struct ResumeAt {
    pub(super) session: u32,
    pub(super) sequence: u32,
    pub(super) created_at: u64,
}
impl ResumeAt {
    pub(super) fn current(view: Transport, now: u64) -> Self {
        Self {
            session: view.session,
            sequence: view.sequence,
            created_at: now,
        }
    }
    #[cfg(test)]
    fn of(pending: &Pending) -> Self {
        Self {
            session: pending.session,
            sequence: pending.sequence,
            created_at: pending.created_at,
        }
    }
}
/// Ends `id` like `finish_pending`, and in the same broker lock lets the
/// anonymous Abort held behind it take over (a new request at `at`).
fn finish_pending_resuming(
    id: [u8; 16],
    phase: &'static str,
    accepted: bool,
    error: Option<String>,
    at: ResumeAt,
) {
    let mut broker = broker().lock().unwrap();
    if let Some(Some(held)) = end_pending(&mut broker, id, phase, accepted, error, true) {
        resume_held_abort(&mut broker, held, at);
    }
}
/// Installs a held anonymous Abort as the pending request. An Abort always
/// wins: a non-Abort request found pending is superseded, never the Abort.
pub(super) fn resume_held_abort(broker: &mut Broker, held: Pending, at: ResumeAt) {
    if let Some(other) = broker.pending.take() {
        if other.operation == held.operation {
            // An Abort is already pending: keep it, holding this one again
            // behind a named one (a second anonymous one adds nothing).
            if other.actor != wire::ANONYMOUS_ACTOR {
                broker.status.held = Some(held_status(&held));
                broker.abort_fallback = Some(held);
            }
            broker.pending = Some(other);
            return;
        }
        broker.status.last = Some(RequestStatus {
            request_id: hex(&other.id),
            operation: operation_name(&other.operation),
            phase: "superseded_by_abort",
            primary_accepted: false,
            device_confirmed: false,
            error: Some("An operator Abort replaced this request before the primary answered; it may still have run.".into()),
        });
    }
    let id = nonce();
    log::warn!("Named operator Abort forward ended; the held anonymous Abort resumes");
    broker.pending = Some(Pending {
        id,
        session: at.session,
        sequence: at.sequence,
        created_at: at.created_at,
        wire: None,
        copy_digests: Vec::new(),
        last_sent: None,
        attempts: 0,
        ..held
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
/// The primary's signed result for the pending request `request`. A refused
/// named Abort lets a held anonymous one take over: the primary applies its
/// own anonymous rule to it.
pub(super) fn finish_result(request: [u8; 16], outcome: &Outcome, at: ResumeAt) {
    match outcome {
        Outcome::Queued => finish_pending(request, "accepted_by_primary", true, None),
        Outcome::Denied => finish_pending_resuming(
            request,
            "rejected_by_primary",
            false,
            Some(format!("Primary refused request: {outcome:?}")),
            at,
        ),
        _ => finish_pending(
            request,
            "rejected_by_primary",
            false,
            Some(format!("Primary refused request: {outcome:?}")),
        ),
    }
}
/// The primary's signed result for a request this RRLS already reported as
/// unconfirmed arrived late (its id and contract digest matched): report the
/// primary's actual outcome instead of "unknown".
pub(super) fn note_late_result(id: [u8; 16], outcome: &Outcome) {
    upgrade_late_result(&mut broker().lock().unwrap().status.last, id, outcome);
}
pub(super) fn upgrade_late_result(
    last: &mut Option<RequestStatus>,
    id: [u8; 16],
    outcome: &Outcome,
) {
    let Some(last) = last
        .as_mut()
        .filter(|last| last.request_id == hex(&id) && last.phase == "unknown")
    else {
        return;
    };
    if matches!(outcome, Outcome::Queued) {
        last.phase = "accepted_by_primary";
        last.primary_accepted = true;
        last.error = None;
    } else {
        last.phase = "rejected_by_primary";
        last.error = Some(format!("Primary refused request: {outcome:?}"));
    }
}
#[cfg(test)]
pub(super) fn finish_revoked(pending: &Pending) {
    finish_revoked_at(pending, ResumeAt::of(pending));
}
/// A request whose operator authorization ended before the next copy (never
/// a manual Abort: those are not re-checked). Should a held anonymous Abort
/// be behind it, it takes over in the same broker lock, sealed at `at`.
pub(super) fn finish_revoked_at(pending: &Pending, at: ResumeAt) {
    let sent = pending.attempts != 0;
    finish_pending_resuming(
        pending.id,
        if sent { "unknown" } else { "denied" },
        false,
        Some(if sent {
            "Operator authorization ended after a request was sent; inspect actual state before retrying."
        } else {
            "Operator session permission expired or was revoked before any request was sent."
        }.into()),
        at,
    );
}
pub(crate) async fn submit(
    state: &Arc<crate::state::AppState>,
    principal: &crate::auth::AuthPrincipal,
    token: Option<&str>,
    operation: Operation,
) -> Response {
    submit_with_plumbing_origin(state, principal, token, operation, None).await
}
pub(crate) async fn submit_with_plumbing_origin(
    state: &Arc<crate::state::AppState>,
    principal: &crate::auth::AuthPrincipal,
    token: Option<&str>,
    operation: Operation,
    plumbing_origin_utc_ms: Option<u64>,
) -> Response {
    let launch_origin = match &operation {
        Operation::Command(name) => capture_rrls_launch_origin(state, name),
        _ => None,
    };
    submit_with_origins(
        state,
        principal,
        token,
        operation,
        plumbing_origin_utc_ms,
        launch_origin,
    )
    .await
}
pub(crate) fn capture_rrls_launch_origin(
    state: &crate::state::AppState,
    name: &str,
) -> Option<RemoteLaunchOrigin> {
    if !crate::rrls::is_rrls() || !wire::launch_command(name) {
        return None;
    }
    let local_revision = crate::board_abort::capture_launch_revision_named(state, name)?;
    let primary = crate::primary_mirror::capture_launch_origin(state)?;
    Some(RemoteLaunchOrigin {
        primary,
        local_revision,
    })
}
pub(crate) async fn submit_with_origins(
    state: &Arc<crate::state::AppState>,
    principal: &crate::auth::AuthPrincipal,
    token: Option<&str>,
    operation: Operation,
    plumbing_origin_utc_ms: Option<u64>,
    launch_origin: Option<RemoteLaunchOrigin>,
) -> Response {
    // The proximity lock of the devices reporting to this RRLS. The primary
    // applies its own devices' lock when it admits the forwarded command.
    if crate::rrls::is_rrls()
        && let Operation::Command(name) = &operation
        && let Some(message) =
            crate::proximity_lock::rrls_forward_refusal(state, name, principal.username.as_deref())
    {
        return (StatusCode::CONFLICT, message).into_response();
    }
    let Some(lease) = state.control_ingress.handler() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Control ingress is closed").into_response();
    };
    lease
        .run(submit_with_origins_inner(
            state,
            principal,
            token,
            operation,
            plumbing_origin_utc_ms,
            launch_origin,
        ))
        .await
}
