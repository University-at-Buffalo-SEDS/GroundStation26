//! Board status, prepared requests, queries and settings application.

use super::*;

pub(crate) fn receive_status(state: &AppState, packet: &Packet) {
    if packet.data_type() != crate::telemetry_schema::data_type(STATUS_TYPE)
        || state.board_from_network_sender(packet.sender()) != Some(Board::ActuatorBoard)
        || packet.endpoints() != [crate::telemetry_schema::endpoint("GROUND_STATION")]
    {
        return;
    }
    let Some(value) = Status::decode(packet.payload()) else {
        return;
    };
    if value.issuer != state.plumbing_drive.issuer {
        return;
    }
    let mut inner = state.plumbing_drive.inner.lock().unwrap();
    let Some(context) = inner
        .requests
        .iter_mut()
        .find(|c| c.request.nonce == value.nonce)
    else {
        return;
    };
    if context.complete
        || context.recovery_generation != crate::gse::automatic_generation(state)
        || context.sent.age().is_none_or(|age| age > REQUEST_TTL)
    {
        return;
    }
    if value.result == 1 {
        return;
    } // Pending is not a completed, fresh proof.
    let after = context.sent;
    let recovery_generation = context.recovery_generation;
    let desired_revision = context.desired_revision;
    context.complete = true;
    let setting = context.request.mode;
    let expected = (context.request.generation, context.request.epoch);
    if setting.is_some()
        && value.result == 0
        && (setting != value.mode || expected != (value.generation, value.epoch))
    {
        return;
    }
    if setting.is_some() && set_resend::superseded_send(&inner, &value) {
        return;
    }
    let refusal = (value.result != 0)
        .then(|| crate::ab_command_gate::recent_drive_refusal(state, Instant::now()))
        .flatten();
    let tracked = inner.set_track.as_ref().is_some_and(|track| track.active());
    if !tracked {
        if setting.is_some() && inner.pending_setting == Some(value.nonce) {
            inner.pending_setting = None;
        }
        // A fresh QUERY challenge can reconcile a lost SET reply or a GS restart.
        // Matching persisted board value is still distinct from delivery ACK.
        if setting.is_none()
            && desired_revision == inner.desired.revision
            && value.ready()
            && value.mode.map(|mode| mode as u8) == Some(inner.desired.mode)
        {
            inner.pending_setting = None;
        }
    }
    inner.message = if value.result == 0 {
        "Actual actuator readback received; physical position is not verified.".into()
    } else if let Some(reason) = refusal.as_ref() {
        format!(
            "Actuator drive operation returned {}: refused by AB because {reason}.",
            value.result_name()
        )
    } else {
        format!("Actuator drive operation returned {}.", value.result_name())
    };
    inner.observed = Some(Observation {
        value,
        after,
        recovery_generation,
    });
    // A tracked drive change is confirmed only by readback of its own
    // request identity; until then the panel keeps showing its progress.
    let notice = if tracked {
        let notice = set_resend::on_reply(&mut inner, setting.is_some(), &value, refusal);
        if let Some(track) = inner.set_track.as_ref().filter(|track| track.active()) {
            inner.message = set_resend::applying_message(track);
        }
        notice
    } else {
        None
    };
    drop(inner);
    set_resend::raise(state, notice);
}
/// The AB reported why it refused a drive change (ab_command_gate); the
/// drive panel shows it as the latest result.
pub(crate) fn note_board_refusal(state: &AppState, message: String) {
    state.plumbing_drive.inner.lock().unwrap().message = message;
}
#[cfg(test)]
pub(crate) fn view_for_test(state: &AppState) -> Value {
    view(state, true)
}
#[derive(Clone)]
pub(super) struct PreparedRequest {
    pub(super) request: Request,
    pub(super) packet: Packet,
    pub(super) sent: Moment,
}
pub(super) fn prepare_request(
    state: &AppState,
    request: Request,
    stamp: crate::network_stamp::Stamp,
) -> Result<PreparedRequest, String> {
    let router = state
        .topology_router
        .get()
        .ok_or("Telemetry router unavailable")?;
    let bytes = request.encode().ok_or("Invalid drive request identity")?;
    let packet = Packet::new(
        crate::telemetry_schema::data_type(REQUEST_TYPE),
        &[crate::telemetry_schema::endpoint("ACTUATOR_BOARD")],
        &router.sender(),
        stamp.ms.max(0) as u64,
        Arc::from(bytes),
    )
    .map_err(|_| "Cannot prepare drive request")?
    .with_time_epoch(stamp.epoch);
    Ok(PreparedRequest {
        request,
        packet,
        sent: Moment::now(),
    })
}
pub(super) fn queue(
    state: &AppState,
    request: Request,
    stamp: crate::network_stamp::Stamp,
) -> Result<(), String> {
    let prepared = prepare_request(state, request, stamp)?;
    queue_prepared_request(state, prepared, false)
}
pub(super) fn queue_prepared_request(
    state: &AppState,
    prepared: PreparedRequest,
    nonwaiting: bool,
) -> Result<(), String> {
    queue_prepared(state, prepared, nonwaiting, false)
}
/// `check`: a tracked drive change's own check query, outside the
/// background query budget.
pub(super) fn queue_prepared(
    state: &AppState,
    prepared: PreparedRequest,
    nonwaiting: bool,
    check: bool,
) -> Result<(), String> {
    let PreparedRequest {
        request,
        packet,
        sent,
    } = prepared;
    let router = state
        .topology_router
        .get()
        .ok_or("Telemetry router unavailable")?;
    let previous_pending;
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        // Serialize the shared UI/background read-only budget with insertion.
        // SET admission is unchanged; only an answered query permits the next
        // one-second refresh before its original five-second timeout.
        if request.mode.is_none()
            && !check
            && (inner.settings_busy
                || inner
                    .set_track
                    .as_ref()
                    .is_some_and(|track| track.in_flight())
                || inner.requests.back().is_some_and(|context| {
                    context
                        .sent
                        .age()
                        .is_some_and(|age| age < 1_000 || (!context.complete && age <= REQUEST_TTL))
                }))
        {
            return Ok(());
        }
        if inner
            .requests
            .iter()
            .any(|context| context.request.nonce == request.nonce)
        {
            return Err("Repeated request nonce".into());
        }
        if inner.requests.len() == 4 {
            inner.requests.pop_front();
        }
        let desired_revision = inner.desired.revision;
        inner.requests.push_back(Context {
            request,
            sent,
            complete: false,
            recovery_generation: crate::gse::automatic_generation(state),
            desired_revision,
        });
        previous_pending = inner.pending_setting;
        if request.mode.is_some() {
            inner.pending_setting = Some(request.nonce);
        }
    }
    // SDK ingress can take inner; never call into the router while holding it.
    #[cfg(test)]
    if nonwaiting {
        http_tests::before_drive_set_offer(state);
    }
    let source_ms = packet.timestamp();
    let admission = if nonwaiting {
        router.try_tx_queue(packet)
    } else {
        router.tx_queue(packet)
    };
    if admission.is_ok() && request.mode.is_some() {
        // The actuator saves this request time as its selection's identity.
        crate::board_config_sync::note_ab_drive_source(source_ms);
    }
    if let Err(error) = admission {
        {
            let mut inner = state.plumbing_drive.inner.lock().unwrap();
            inner.requests.retain(|c| c.request.nonce != request.nonce);
            // A SET that never left is not pending.
            if inner.pending_setting == Some(request.nonce) {
                inner.pending_setting = previous_pending;
            }
        }
        if crate::core_busy::is_core_busy(&error) {
            return Err(DRIVE_CORE_BUSY.into());
        }
        // Desired remains pending; only a new correlated query can reconcile it.
        return Err(format!("Drive request was not admitted: {error}"));
    }
    Ok(())
}
/// A drive SET the SDK refused only because its core was held: not admitted.
pub(super) const DRIVE_CORE_BUSY: &str = "Drive request was not admitted: router core busy";
pub(crate) fn routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/api/actuator/plumbing/status", get(status))
        .route("/api/actuator/plumbing/query", post(query))
        .route("/api/actuator/plumbing/settings", post(settings))
        .route(
            "/api/actuator/plumbing/retraction-history/inspect",
            post(inspect_history_fault),
        )
        .route(
            "/api/actuator/plumbing/retraction-history/reset",
            post(reset_history_fault),
        )
}
pub(super) async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    Json(view(
        &state,
        principal.permissions.send_commands && principal.allows_command_name("RetractPlumbing"),
    ))
    .into_response()
}
pub(super) async fn query(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    if !primary(&state) {
        return error(
            StatusCode::CONFLICT,
            "Drive queries require the current primary GS.",
        );
    }
    if let Err(message) = request_drive_query(&state) {
        return error(StatusCode::SERVICE_UNAVAILABLE, message);
    }
    Json(view(
        &state,
        principal.permissions.send_commands && principal.allows_command_name("RetractPlumbing"),
    ))
    .into_response()
}
#[derive(Deserialize)]
pub(super) struct SettingsRequest {
    pub(super) mode: String,
    pub(super) expected_generation: String,
    pub(super) expected_epoch: u32,
    pub(super) backend_instance: String,
    pub(super) expected_revision: u64,
    pub(super) expected_reset_epoch: String,
    #[serde(default)]
    pub(super) release_stepper: bool,
}
pub(super) async fn settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SettingsRequest>,
) -> Response {
    let generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let admission = crate::gse::plumbing_admission_ticket(&state);
    let origin = state
        .topology_router
        .get()
        .and_then(|router| crate::system_clock::required_control_network_stamp(router).ok());
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(r) => return r,
        };
    if !principal.permissions.send_commands || !principal.allows_command_name("RetractPlumbing") {
        return error(
            StatusCode::FORBIDDEN,
            "Fill-line command permission required.",
        );
    }
    let Some(origin) = origin else {
        return error(
            StatusCode::CONFLICT,
            "Network UTC is required before changing drives.",
        );
    };
    let worker = state.clone();
    match tokio::task::spawn_blocking(move || {
        apply_settings(&worker, body, generation, origin, admission)
    })
    .await
    {
        Ok(Ok(changed)) => (
            if changed {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            },
            Json(view(&state, true)),
        )
            .into_response(),
        Ok(Err((status, message))) => error(status, message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Drive settings worker failed; query actual state before retrying.",
        ),
    }
}
pub(super) fn apply_settings(
    state: &AppState,
    body: SettingsRequest,
    generation: u64,
    origin: crate::network_stamp::Stamp,
    admission: crate::gse::LaunchAdmission,
) -> Result<bool, (StatusCode, String)> {
    let fail = |message: &str| (StatusCode::CONFLICT, message.to_string());
    let mode = Mode::from_name(&body.mode).ok_or_else(|| fail("Invalid drive selection."))?;
    let expected = u64::from_str_radix(&body.expected_generation, 16)
        .map_err(|_| fail("Invalid board generation."))?;
    let _settings = state.plumbing_drive.settings_gate.lock().unwrap();
    if body.expected_reset_epoch != format!("{generation:016x}") {
        return Err(fail("Recovery context changed; query again."));
    }
    let _owner = crate::gse::claim_plumbing_settings_dispatch(state, generation)
        .ok_or_else(|| fail("Drive change cancelled by recovery."))?;
    let _busy = SettingsBusy(&state.plumbing_drive);
    crate::gse::with_plumbing_admission(state, admission, || ()).map_err(fail)?;
    if !primary(state) || !configuration_state(state) {
        return Err(fail("Drive changes require primary GS in Startup or Idle."));
    }
    let router = state
        .topology_router
        .get()
        .ok_or_else(|| fail("Network UTC is unavailable."))?;
    if !crate::network_stamp::is_fresh_on(router, origin, 5_000, 1_000) {
        return Err(fail(
            "Drive request expired during authorization; submit a new request.",
        ));
    }
    if body.backend_instance != format!("{:016x}", state.plumbing_drive.issuer) {
        return Err(fail("Backend changed; query again."));
    }
    let board_proof = crate::board_recovery::actuator_configuration_proof(state)
        .ok_or_else(|| fail("Fresh actuator Startup/Idle and output readback is required."))?;
    let desired = {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        if inner.storage_error.is_some() {
            return Err(fail(
                "Saved configuration requires repair before changing drives.",
            ));
        }
        if inner.desired.revision != body.expected_revision {
            return Err(fail("Saved drive changed; query again."));
        }
        // The same change asked again while it is being applied: the
        // tracked one is re-sent as needed under the same revision.
        if let Some(message) = set_resend::already_applying(&inner, mode) {
            inner.message = message;
            return Ok(false);
        }
        let observed = inner
            .observed
            .as_ref()
            .filter(|row| fresh(state, row))
            .ok_or_else(|| fail("Fresh actuator query is required."))?;
        let current = observed.value;
        if !matches!(current.result, 0 | 6)
            || current.busy
            || current.generation != expected
            || current.epoch != body.expected_epoch
        {
            return Err(fail("Actuator changed or is moving; query again."));
        }
        if board_proof.boot != current.generation || board_proof.epoch != current.epoch {
            return Err(fail(
                "Actuator board and drive readbacks disagree; query both again.",
            ));
        }
        if current.mode == Some(Mode::HBridge) || (current.mode.is_none() && current.result != 6) {
            return Err(fail(
                "Drive metadata is unsupported; query actual state before changing drives.",
            ));
        }
        if body.release_stepper && current.mode == Some(Mode::Auxiliary) {
            return Err(fail(
                "Holding torque release is only valid when explicitly switching from legacy or unknown metadata to auxiliary.",
            ));
        }
        if mode == Mode::Auxiliary
            && current.ready()
            && current.mode == Some(mode)
            && inner.desired.mode == mode as u8
            && inner.pending_setting.is_none()
            && board_proof.outputs == 0
            && !body.release_stepper
        {
            inner.message =
                "Auxiliary drive is already confirmed; no new setting was saved.".into();
            return Ok(false);
        }
        if mode == Mode::Stepper
            && inner.pending_setting.is_none()
            && current.ready()
            && current.mode == Some(Mode::Stepper)
            && board_proof.outputs & !16 == 0
        {
            if inner.desired.mode == 0 && !body.release_stepper {
                inner.message="Legacy stepper is already selected and holding torque is unchanged; no new setting was saved.".into();
                return Ok(false);
            }
            return Err(fail(
                "Stepper holding torque is active; no changed desired setting was saved.",
            ));
        }
        let release = mode == Mode::Auxiliary
            && current.mode != Some(Mode::Auxiliary)
            && body.release_stepper;
        if board_proof.outputs & !16 != 0 || (board_proof.outputs & 16 != 0 && !release) {
            return Err(fail(
                "All actuator outputs must be off; only explicit legacy-to-aux release may release idle stepper holding torque.",
            ));
        }
        if body.release_stepper && mode != Mode::Auxiliary {
            return Err(fail(
                "Holding torque release is only valid for an explicit switch to auxiliary.",
            ));
        }
        if !mode.supported(current.capabilities) {
            return Err(fail(
                "Selected drive is unavailable on this board revision.",
            ));
        }
        if current.mode != Some(Mode::Auxiliary) && mode == Mode::Auxiliary && !body.release_stepper
        {
            return Err(fail(
                "Explicit release of idle stepper holding torque is required.",
            ));
        }
        if origin <= inner.desired.source() || origin <= inner.last_motion() {
            return Err(fail("Drive request predates the saved selection."));
        }
        Desired {
            version: 1,
            mode: mode as u8,
            revision: inner
                .desired
                .revision
                .checked_add(1)
                .ok_or_else(|| fail("Drive revision exhausted."))?,
            source_ms: origin.ms as u64,
            source_epoch: origin.epoch,
        }
    };
    let nonce = rand::random::<u64>().max(1);
    let saved = desired.save(&state.plumbing_drive.path, nonce);
    // The reload may also perform IO; keep it outside every SDK-ingress lock.
    let reloaded = if saved.is_err() {
        Desired::load(&state.plumbing_drive.path).ok().flatten()
    } else {
        None
    };
    {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        if let Err(message) = saved {
            // Rename may have succeeded before a directory flush failed. Keep
            // the visible value honest, inhibit apply, and never queue SET.
            if let Some(actual) = reloaded {
                inner.desired = actual;
            }
            inner.durable = false;
            inner.storage_error = Some(message.clone());
            return Err((StatusCode::INSUFFICIENT_STORAGE, message));
        }
        inner.desired = desired;
        inner.durable = true;
        inner.pending_setting = Some(nonce);
        inner.message = "Desired drive saved; actual actuator confirmation is pending.".into();
        if inner.observed.as_ref().is_none_or(|row| {
            !fresh(state, row)
                || row.value.busy
                || row.value.generation != expected
                || row.value.epoch != body.expected_epoch
        }) {
            return Err(fail(
                "Desired drive saved, but actuator changed; no SET was queued. Query again.",
            ));
        }
    }
    let final_proof = crate::board_recovery::actuator_configuration_proof(state);
    if !configuration_state(state)
        || final_proof.is_none_or(|p| {
            p.boot != expected
                || p.epoch != body.expected_epoch
                || p.outputs & !16 != 0
                || (p.outputs & 16 != 0 && !(mode == Mode::Auxiliary && body.release_stepper))
        })
    {
        return Err(fail(
            "Desired drive saved, but actuator configuration proof changed; no SET was queued. Query again.",
        ));
    }
    if !crate::network_stamp::is_fresh_on(router, origin, REQUEST_TTL, 1_000) {
        return Err(fail(
            "Desired drive saved, but its original request expired before admission. Query and explicitly retry.",
        ));
    }
    let request = Request {
        mode: Some(mode),
        nonce,
        generation: expected,
        epoch: body.expected_epoch,
        issuer: state.plumbing_drive.issuer,
    };
    let prepared = prepare_request(state, request, origin)
        .map_err(|message| (StatusCode::SERVICE_UNAVAILABLE, message))?;
    let retired = set_resend::retired_count(state);
    // A held SDK core admitted nothing: the same prepared SET (same nonce
    // and timestamp) is offered again, briefly, with admission re-run.
    crate::core_busy::retry_blocking(
        || {
            crate::gse::with_plumbing_admission(state, admission, || {
                queue_prepared_request(state, prepared.clone(), true).map(|()| {
                    // A fresh selected-mode intent must not inherit the old mode's
                    // software dedup. Keep accepted history and all unrelated entries.
                    state
                        .last_command_ms
                        .lock()
                        .unwrap()
                        .remove("dedup:RetractPlumbing");
                })
            })
            .map_err(fail)?
            .map(|()| true)
            .map_err(|message| (StatusCode::SERVICE_UNAVAILABLE, message))
        },
        |error| error.0 == StatusCode::SERVICE_UNAVAILABLE && error.1 == DRIVE_CORE_BUSY,
    )
    .inspect(|_| {
        let mut inner = state.plumbing_drive.inner.lock().unwrap();
        let notice = set_resend::begin(
            state,
            &mut inner,
            set_resend::SetOrigin::Operator,
            &request,
            body.release_stepper,
            origin.ms.max(0) as u64,
            retired,
            Instant::now(),
        );
        drop(inner);
        set_resend::raise(state, notice);
    })
}
/// Legacy firmware retains its existing behavior until an explicit selection.
/// A selected auxiliary/bridge drive needs fresh matching actual readback.
pub(crate) fn motion_ready(state: &AppState) -> Result<(), String> {
    let inner = state.plumbing_drive.inner.lock().unwrap();
    motion_ready_inner(state, &inner)
}
