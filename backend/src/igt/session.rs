//! Policy decoration, prepare/confirm tickets, persistence and routes.

use super::*;

/// Sets the Ground test controls' state, FcSdRetry, the Launch latch, the
/// IGT Launch refusal and the HITL replay's GroundStationLaunch and phase-step
/// refusals in the action policy.
pub(crate) fn decorate_policy(state: &AppState, policy: &mut crate::sequences::ActionPolicyMsg) {
    let now = Instant::now();
    let report = state.igt.fresh_report(now);
    let launch = launch_command_refusal(state, &TelemetryCommand::Launch);
    let ground_station_launch =
        launch_command_refusal(state, &TelemetryCommand::GroundStationLaunch);
    let phase_step = phase_step_refusal(state);
    let disable = |control: &mut crate::sequences::ActionControl, reason: &Option<String>| {
        if let Some(reason) = reason {
            control.enabled = false;
            control.disabled_reason = Some(reason.clone());
            control.blink = crate::sequences::BlinkMode::None;
        }
    };
    for control in &mut policy.controls {
        let cmd = match control.cmd.as_str() {
            "IgtEnter" => TelemetryCommand::IgtEnter,
            "IgtThrust" => TelemetryCommand::IgtThrust,
            "IgtLivePyro" => TelemetryCommand::IgtLivePyro,
            "IgtDryRun" => TelemetryCommand::IgtDryRun,
            "IgtExit" => TelemetryCommand::IgtExit,
            "FcSdRetry" => {
                let result = fc_sd::retry_gate(state, now);
                control.enabled = control.enabled && result.is_ok();
                if let Err(reason) = result {
                    control.disabled_reason = Some(reason);
                }
                control.blink = crate::sequences::BlinkMode::None;
                continue;
            }
            "Launch" => {
                disable(control, &launch);
                continue;
            }
            "GroundStationLaunch" => {
                disable(control, &ground_station_launch);
                continue;
            }
            "AdvanceFlightState" | "RewindFlightState" => {
                disable(control, &phase_step);
                continue;
            }
            _ => continue,
        };
        let result = gate(state, &cmd, now);
        control.enabled = result.is_ok();
        control.disabled_reason = result.err();
        control.blink = crate::sequences::BlinkMode::None;
        control.actuated = report.filter(|r| r.supported).map(|r| match cmd {
            TelemetryCommand::IgtEnter => r.mode != FcMode::Off,
            TelemetryCommand::IgtThrust => state
                .igt
                .thrust_stream
                .fc_selected(crate::telemetry_task::get_current_timestamp_ms() as i64),
            TelemetryCommand::IgtLivePyro => r.live_pyro,
            TelemetryCommand::IgtDryRun => !r.live_pyro,
            _ => false,
        });
    }
}
/// The FC command byte of a Ground test control.
pub(crate) fn fc_byte(cmd: &TelemetryCommand) -> Option<u8> {
    use crate::rocket_commands::FlightComputerCommands as Fc;
    Some(match cmd {
        TelemetryCommand::IgtEnter => Fc::IgtEnter as u8,
        TelemetryCommand::IgtThrust => Fc::IgtThrust as u8,
        TelemetryCommand::IgtLivePyro => Fc::IgtLivePyro as u8,
        TelemetryCommand::IgtDryRun => Fc::IgtDryRun as u8,
        TelemetryCommand::IgtExit => Fc::IgtExit as u8,
        _ => return None,
    })
}
/// Queue a Ground test command to the FC.
pub(crate) fn send(
    state: &AppState,
    router: &sedsnet::router::Router,
    cmd: &TelemetryCommand,
) -> Result<(), String> {
    let byte = fc_byte(cmd).ok_or("not a ground test command")?;
    let name = crate::sequences::command_name(cmd);
    crate::telemetry_task::queue_locally_routed_flight_command(
        state,
        router,
        &format!("{name} command"),
        &[byte],
    )
    .map_err(|error| format!("{name} was not queued: {error:?}"))?;
    crate::telemetry_task::flush_command_tx(router, "Ground test command tx");
    log::info!("{name} command sent to the flight computer ({byte})");
    Ok(())
}
// ---------------------------------------------------------------------------
// Ticketed prepare/confirm

#[derive(Deserialize)]
pub(super) struct PrepareRequest {
    pub(super) action: String,
}
#[derive(Deserialize)]
pub(super) struct ConfirmRequest {
    pub(super) ticket: String,
    #[serde(default)]
    pub(super) confirmation: Option<String>,
}
pub(super) fn principal_context(principal: &AuthPrincipal) -> String {
    match (&principal.username, principal.anonymous) {
        (Some(name), false) => format!("user:{name}"),
        _ => "anonymous".into(),
    }
}
pub(super) fn session_binding(headers: &HeaderMap) -> Option<String> {
    crate::web::bearer_token_from_headers(headers).map(|token| {
        let digest = ring::digest::digest(&ring::digest::SHA256, token.as_bytes());
        digest.as_ref()[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    })
}
pub(super) fn refusal(status: StatusCode, text: impl Into<String>) -> (StatusCode, String) {
    (status, text.into())
}
pub(super) fn admit(state: &AppState, action: &Action) -> Result<(), (StatusCode, String)> {
    let cmd = action.command();
    gate(state, &cmd, Instant::now()).map_err(|reason| refusal(StatusCode::CONFLICT, reason))?;
    if let Some(reason) = crate::web::abort_fence_reason(state, &cmd) {
        return Err(refusal(StatusCode::CONFLICT, reason));
    }
    if crate::gse::manual_stop_pending(state) {
        return Err(refusal(StatusCode::CONFLICT, "Manual Stop is pending."));
    }
    Ok(())
}
pub(crate) fn prepare(
    state: &AppState,
    principal: &AuthPrincipal,
    session: Option<String>,
    body: &[u8],
) -> Result<serde_json::Value, (StatusCode, String)> {
    let request: PrepareRequest = serde_json::from_slice(body).map_err(|_| {
        refusal(
            StatusCode::BAD_REQUEST,
            "Invalid ground test review request.",
        )
    })?;
    let action = match request.action.as_str() {
        "enter" => Action::Enter,
        "live_pyro" => Action::LivePyro,
        "enter_thrust" => Action::EnterThrust,
        _ => {
            return Err(refusal(
                StatusCode::BAD_REQUEST,
                "Unknown ground test action.",
            ));
        }
    };
    principal_allowed(principal, &action)?;
    admit(state, &action)?;
    let id = format!("{:032x}", rand::random::<u128>());
    let now_ms = crate::telemetry_task::get_current_timestamp_ms();
    let (required, summary) = match action {
        Action::Enter => (
            None,
            "The FC validates the SD-card replay files and enters ground test mode with its pyro outputs DRY-RUN. After Launch it flies the replayed flight.",
        ),
        Action::EnterThrust => (
            None,
            "The station uploads the vehicle and the predicted thrust curve, and the FC enters ground test mode with its pyro outputs DRY-RUN. After Launch it flies a simulated flight driven by the stand's measured thrust, streamed over the radio (the predicted curve if the stream falls behind).",
        ),
        Action::LivePyro => (
            Some(LIVE_PYRO_PHRASE),
            "The FC's drogue and main outputs will FIRE when the replayed flight reaches them. Type LIVE PYRO to confirm.",
        ),
    };
    let mut inner = state.igt.inner.lock().unwrap();
    inner.tickets.retain(|t| t.created.elapsed() <= TICKET_TTL);
    inner.tickets.push(Ticket {
        id: id.clone(),
        action: action.clone(),
        principal: principal_context(principal),
        session,
        created: Instant::now(),
    });
    Ok(json!({
        "ticket": id,
        "action": action.id(),
        "command": crate::sequences::command_name(&action.command()),
        "expires_ms": now_ms + TICKET_TTL.as_millis() as u64,
        "expires_in_ms": TICKET_TTL.as_millis() as u64,
        "required_confirmation": required,
        "summary": summary,
    }))
}
/// The persisted settings and the latch are read from the GS data directory
/// (beside the station database). Called once at start.
pub(crate) fn load_persisted(state: &AppState) {
    let dir = std::path::Path::new(&state.placeholder_db_path)
        .parent()
        .map(|dir| dir.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    settings::load(state, dir.clone());
    crate::launch_site::load(state, dir.clone());
    crate::apogee_planner::load(state, dir.clone());
    crate::los_predict::load(dir.clone());
    crate::live_prediction::load(dir.clone());
    crate::sim_weather::load(state, dir.clone());
    crate::proximity_lock::load(state, dir.clone());
    crate::station_parameters::load(state, &dir);
    crate::recovery_search::load(state, dir);
}
pub(super) async fn get_status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) =
        crate::web::authorize_headers(&state, &headers, Permission::ViewData).await
    {
        return response;
    }
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(state.igt.status()),
    )
        .into_response()
}
pub(super) fn error_response((status, text): (StatusCode, String)) -> Response {
    (status, Json(json!({"error": text}))).into_response()
}
pub(super) async fn post_prepare(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    match prepare(&state, &principal, session_binding(&headers), &body) {
        Ok(value) => Json(value).into_response(),
        Err(error) => error_response(error),
    }
}
pub(super) async fn post_confirm(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    let cmd = match confirm(&state, &principal, session_binding(&headers), &body) {
        Ok(cmd) => cmd,
        Err(error) => return error_response(error),
    };
    // LIVE PYRO arms the FC's pyro channels: the proximity lock's arming class.
    if let Some(message) =
        crate::proximity_lock::admission_refusal(&state, &cmd, principal.username.as_deref())
    {
        return error_response(refusal(StatusCode::CONFLICT, message));
    }
    let Some(router) = state.topology_router.get() else {
        return error_response(refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "The station network is not running.",
        ));
    };
    let name = crate::sequences::command_name(&cmd);
    // The thrust source: the upload is fixed before the FC is asked.
    if matches!(cmd, TelemetryCommand::IgtThrust) {
        let site =
            crate::launch_site::configured(&state).unwrap_or(crate::launch_site::COMPILED_DEFAULT);
        let session = state.igt.thrust_stream.next_session();
        match thrust_stream::upload_from_prediction(session, site.alt_msl_m) {
            Ok(upload) => {
                state.igt.thrust_stream.begin(upload);
            }
            Err(error) => return error_response(refusal(StatusCode::CONFLICT, error)),
        }
    }
    match send(&state, router, &cmd) {
        Ok(()) => {
            let actor = principal.username.clone().unwrap_or_default();
            let text = match cmd {
                TelemetryCommand::IgtLivePyro => {
                    format!("LIVE PYRO requested by {actor}: IgtLivePyro sent to the FC.")
                }
                TelemetryCommand::IgtThrust => format!(
                    "Enter ground test (thrust) requested by {actor}: IgtThrust sent to the FC; the vehicle and predicted curve follow."
                ),
                _ => format!("Enter ground test requested by {actor}: IgtEnter sent to the FC."),
            };
            log::warn!("{text}");
            crate::web::emit_notification_warning(&state, text.clone());
            crate::web::persist_message_db_only(&state, text);
            Json(json!({"accepted": true, "command": name})).into_response()
        }
        Err(error) => error_response(refusal(StatusCode::SERVICE_UNAVAILABLE, error)),
    }
}
pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/igt", get(get_status))
        .route("/api/igt/prepare", post(post_prepare))
        .route("/api/igt/confirm", post(post_confirm))
        .route(
            "/api/igt/settings",
            get(settings::get_settings).put(settings::put_settings),
        )
}
// ---------------------------------------------------------------------------
// SIM_SAMPLE (doc section 6.2)

/// The live series a SIM_SAMPLE kind feeds, never the real one.
pub fn sim_series(kind: u8) -> Option<(&'static str, usize)> {
    Some(match kind {
        1 => ("SIM_IMU_DATA", 6),
        2 => ("SIM_BAROMETER_DATA", 3),
        3 => ("SIM_GPS_DATA", 3),
        4 => ("SIM_ASCENT_STATE", 6),
        5 => ("SIM_DESCENT_STATE", 4),
        _ => return None,
    })
}
/// One decoded sample: its series, seconds since T0 and the values in the
/// real type's order.
#[derive(Clone, Debug, PartialEq)]
pub struct SimSample {
    pub kind: u8,
    pub series: &'static str,
    pub t_s: f32,
    pub values: Vec<f32>,
}
pub fn decode_sim_sample(values: &[Option<f32>]) -> Option<SimSample> {
    if values.len() != 8 {
        return None;
    }
    let kind = values[0]?;
    if !kind.is_finite() || kind.fract() != 0.0 || !(1.0..=5.0).contains(&kind) {
        return None;
    }
    let kind = kind as u8;
    let (series, count) = sim_series(kind)?;
    Some(SimSample {
        kind,
        series,
        t_s: values[1].unwrap_or(f32::NAN),
        values: values[2..2 + count]
            .iter()
            .map(|v| v.unwrap_or(f32::NAN))
            .collect(),
    })
}
/// The live UI rows of an FC SIM_SAMPLE (the raw sample is recorded as is).
pub(crate) fn sim_rows(
    state: &AppState,
    sender_id: &str,
    ts_ms: i64,
    values: &[Option<f32>],
) -> Vec<TelemetryRow> {
    if crate::types::canonical_sender_id(sender_id.trim()) != "FC" {
        return Vec::new();
    }
    let Some(sample) = decode_sim_sample(values) else {
        return Vec::new();
    };
    match sample.kind {
        2 => state.igt.note_sim_altitude(sample.values[0]),
        4 => state.igt.note_sim_altitude(sample.values[4]),
        _ => {}
    }
    vec![TelemetryRow {
        timestamp_ms: ts_ms,
        data_type: sample.series.into(),
        sender_id: sender_id.to_string(),
        values: sample.values.into_iter().map(Some).collect(),
        over_range: 0,
        over_range_low: 0,
    }]
}
