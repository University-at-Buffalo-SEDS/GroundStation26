//! Restoring the selection, applying a switch and HTTP routes.

use super::*;

pub(super) fn restore_selection(path: &Path, previous: Option<Vec<u8>>) -> std::io::Result<()> {
    match previous {
        Some(bytes) => write_durable(path, &bytes),
        None => std::fs::remove_file(path).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e)
            }
        }),
    }
}
/// Puts the mode-dependent state back to what a fresh start in the new mode
/// has. Runs inside `runtime_mode::switch_to` after the new mode is in force
/// and before any mode-dependent admission reopens; the station was found
/// idle under the same gate. Tasks that exist for one mode (sequence, safety,
/// paired settings, shared checklists) follow the mode epoch on their own.
pub(super) fn apply_switch(
    state: &Arc<AppState>,
    from: Mode,
    token: crate::runtime_mode::ModeToken,
    station_resets: bool,
    hold: crate::gse::ModeSwitchHold,
) {
    // A seeded FC hold does not count in a layout without the FC: noted with
    // the new mode's layout at once, not at the next carry tick. A kept hold
    // that counts now raises its notice (`fc_phase::seed::note_mode_switch`).
    let counted = from != Mode::TestFire
        && state
            .fc_phase
            .seeded_hold(crate::gse::automatic_generation(state));
    state.fc_phase.note_layout(&state.layout_expected_boards());
    crate::fc_phase::seed::note_mode_switch(state, counted);
    // HITL operator interlocks start released, as at start.
    state
        .hitl_button_interlock_enabled
        .store(false, Ordering::SeqCst);
    state
        .hitl_launch_interlock_enabled
        .store(false, Ordering::SeqCst);
    for interlock in state.hitl_safety_interlocks.iter() {
        interlock.store(false, Ordering::SeqCst);
    }
    state
        .hitl_physical_launch_uses_ground_station
        .store(false, Ordering::SeqCst);
    state
        .launch_sequence_command_pending
        .store(false, Ordering::SeqCst);
    // A testing-mode modeled retraction never survives into another session.
    crate::actuator_plumbing::clear_modeled_retraction_for_mode_switch(state);
    {
        // The sequence step starts over as at start; the generation binding
        // stays with the current recovery generation.
        let mut policy = state.sequence_policy_state.lock().unwrap();
        *policy = crate::sequences::SequencePolicyState {
            generation: policy.generation,
            ..Default::default()
        };
    }
    if station_resets {
        // Qualification state (outside HITL), HITL phase control and
        // turbocharge evidence, rebuilt as at start.
        crate::gse::mode_switch::reset_for_mode_switch(state, hold);
        if calibration_file_changes(from, token.mode) {
            // Testing, and test fire with the integrated ground test, keep
            // their own calibration files.
            *state.loadcell_calibration.lock().unwrap() = crate::loadcell::load_or_default();
        }
    } else {
        drop(hold);
        crate::gse::mode_switch::reset_phase_control(state);
    }
    LAYOUT_REVISION.fetch_add(1, Ordering::AcqRel);
    // The recording keeps going across an in-process switch: mark the new mode
    // in it, so a replay of this segment presents each part in its own mode.
    for row in crate::igt::recording_start_rows(state) {
        let _ = state
            .db_queue_tx
            .try_send(crate::telemetry_db::DbQueueItem::Write(row));
    }
    // The policy the UI shows and the server enforces, for the new mode.
    crate::sequences::refresh_action_policy_projection(state);
}
pub(super) fn principal_context(principal: &AuthPrincipal) -> String {
    match (&principal.username, principal.anonymous) {
        (Some(name), false) => format!("user:{name}"),
        _ => "anonymous".into(),
    }
}
pub(super) struct Refusal(pub(super) StatusCode, pub(super) String);
impl Refusal {
    pub(super) fn forbidden(text: impl Into<String>) -> Self {
        Self(StatusCode::FORBIDDEN, text.into())
    }
    pub(super) fn conflict(text: impl Into<String>) -> Self {
        Self(StatusCode::CONFLICT, text.into())
    }
    pub(super) fn bad_request(text: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, text.into())
    }
    pub(super) fn internal(text: impl Into<String>) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, text.into())
    }
}
impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}
pub(super) async fn status(
    switch: Arc<Switch>,
    state: Arc<AppState>,
    headers: HeaderMap,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(error) => return error,
        };
    let busy = station_busy(&state, switch.config.rrls);
    Json(switch.snapshot(&principal, busy)).into_response()
}
pub(super) async fn prepare(
    switch: Arc<Switch>,
    state: Arc<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(error) => return error,
        };
    match switch.prepare(&principal, &state, &body) {
        Ok(value) => Json(value).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}
pub(super) async fn confirm(
    switch: Arc<Switch>,
    state: Arc<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(error) => return error,
        };
    match switch.confirm(&principal, &state, &body) {
        Ok(value) => Json(value).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}
/// The process-wide switch is created on first use, never by building routes.
pub(crate) fn routes() -> Router<Arc<AppState>> {
    routes_with(None)
}
pub(crate) fn routes_with(fixed: Option<Arc<Switch>>) -> Router<Arc<AppState>> {
    let resolve = move || fixed.clone().unwrap_or_else(global);
    let (a, b, c) = (resolve.clone(), resolve.clone(), resolve);
    Router::new()
        .route(
            "/api/station-modes",
            get(
                move |State(state): State<Arc<AppState>>, headers: HeaderMap| {
                    status(a(), state, headers)
                },
            ),
        )
        .route(
            "/api/station-modes/prepare",
            post(
                move |State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes| {
                    prepare(b(), state, headers, body)
                },
            ),
        )
        .route(
            "/api/station-modes/confirm",
            post(
                move |State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes| {
                    confirm(c(), state, headers, body)
                },
            ),
        )
}
