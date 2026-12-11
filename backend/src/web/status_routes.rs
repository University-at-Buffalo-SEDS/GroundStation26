//! Flight state, mission phase, time, flight setup, fill targets, radio and network status routes.

use super::*;

/// Serves the app icon and caches it after the first disk read.
pub(super) async fn get_favicon() -> impl IntoResponse {
    let bytes = FAVICON_DATA
        .get_or_init(|| async {
            let candidates: [PathBuf; 3] = [
                "./frontend/dist/public/icon.png".into(),
                "./frontend/dist/public/assets/icon.png".into(),
                "./frontend/dist/public/favicon.png".into(),
            ];
            for path in candidates {
                match tokio::fs::read(&path).await {
                    Ok(bytes) => return Some(bytes),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        eprintln!("failed to read favicon at {:?}: {err}", path);
                        return None;
                    }
                }
            }
            None
        })
        .await
        .clone();

    match bytes {
        Some(bytes) => {
            (StatusCode::OK, [(header::CONTENT_TYPE, "image/png")], bytes).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
/// Returns the same live flight state used by command gates and WebSocket snapshots.
pub(super) async fn get_flight_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    // Recording history may be empty or from a previous run. It must never
    // overwrite the authoritative runtime state with an invented Startup.
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(FlightStateWire::new(
            state.local_flight_state_snapshot(),
            &state,
        )),
    )
        .into_response()
}
/// Operator phase (Startup/Idle/Fill/Launch/In flight/Landed) with the
/// detailed shared FlightState kept alongside for the details view.
pub(super) async fn get_mission_phase(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(crate::mission_phase::refresh(&state)),
    )
        .into_response()
}
/// The FC's Kalman filter status (fc_estimator::Status).
pub(super) async fn get_fc_estimator(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(state.fc_estimator.status(std::time::Instant::now())),
    )
        .into_response()
}
/// Current-flight maxima (GS-computed per source, plus FC-reported values).
pub(super) async fn get_flight_maxima(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    (
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(crate::flight_maxima::snapshot()),
    )
        .into_response()
}
/// Returns the backend's current network-synchronized timestamp.
pub(super) async fn get_network_time(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(NetworkTimeMsg {
        timestamp_ms: crate::telemetry_task::displayed_network_utc_ms(),
    })
    .into_response()
}
pub(super) async fn get_launch_clock(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(state.launch_clock_presentation_snapshot()).into_response()
}
pub(super) async fn get_recording_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(state.recording_status_snapshot()).into_response()
}
/// Returns the current list of operator notifications.
pub(super) async fn get_notifications(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(state.notifications_snapshot()).into_response()
}
/// Returns the current list of telemetry/backend messages.
pub(super) async fn get_messages(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(state.messages_snapshot()).into_response()
}
/// Dismisses a persistent notification by id.
pub(super) async fn dismiss_notification(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::SendCommands).await {
        return response;
    }
    let _ = id;
    StatusCode::NO_CONTENT.into_response()
}
/// Returns the current command gating policy for the actions UI.
pub(super) async fn get_action_policy(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    crate::sequences::refresh_action_policy_now(&state);
    Json(state.action_policy_snapshot()).into_response()
}
/// Returns the persisted flight setup profiles and current selection.
pub(super) async fn get_flight_setup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(flight_setup::load_or_default()).into_response()
}
/// Persists the current flight setup profile selection and constants.
pub(super) async fn set_flight_setup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(cfg): Json<FlightSetupConfig>,
) -> impl IntoResponse {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if !principal.permissions.send_commands {
        return (StatusCode::FORBIDDEN, "permission denied").into_response();
    }
    let Some(_claim) = crate::gse::claim_operator_dispatch(&state, admission_generation) else {
        return admission_refused(&state, "Saving the flight setup");
    };
    match flight_setup::save(&cfg) {
        Ok(()) => Json(flight_setup::load_or_default()).into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err).into_response(),
    }
}
pub(super) async fn get_auto_zero(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(state.auto_zero.lock().unwrap().settings()).into_response()
}
pub(super) async fn set_auto_zero(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(update): Json<crate::auto_zero::SettingsUpdate>,
) -> impl IntoResponse {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    if !principal_can_edit_calibration(&principal) {
        return calibration_edit_forbidden_response();
    }
    let Some(_claim) = crate::gse::claim_operator_dispatch(&state, admission_generation) else {
        return admission_refused(&state, "Changing auto zero");
    };
    if crate::gse::active(&state)
        || matches!(
            state.launch_clock_snapshot().kind,
            crate::telemetry_db::LaunchClockKind::TMinus
                | crate::telemetry_db::LaunchClockKind::TPlus
        )
    {
        return (
            StatusCode::CONFLICT,
            "Automatic zero settings cannot change during fill or launch",
        )
            .into_response();
    }
    let mut zero = state.auto_zero.lock().unwrap();
    let settings = zero.settings().updated(update);
    match zero.configure(settings) {
        Ok(()) => Json(settings).into_response(),
        Err(e) => (StatusCode::CONFLICT, e).into_response(),
    }
}
/// Cancels a Launch press held behind the loadcell zero. Launch is not sent.
pub(super) async fn cancel_launch_zero(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::SendCommands).await {
        return response;
    }
    match crate::auto_zero::before_launch::cancel(&state) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(message) => (StatusCode::CONFLICT, message).into_response(),
    }
}
/// Returns the persisted nitrogen/nitrous fill targets used by the local sequence logic.
pub(super) async fn get_fill_targets(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(state.fill_targets_snapshot()).into_response()
}
/// Persists the local fill targets used by the Ground Station fill sequence.
pub(super) async fn set_fill_targets(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(cfg): Json<FillTargetsConfig>,
) -> impl IntoResponse {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if !principal.permissions.send_commands {
        return (StatusCode::FORBIDDEN, "permission denied").into_response();
    }
    let Some(_claim) = crate::gse::claim_operator_dispatch(&state, admission_generation) else {
        return admission_refused(&state, "Saving the fill targets");
    };
    match save_fill_targets(&state, cfg) {
        Ok(saved) => Json(saved).into_response(),
        Err((status, err)) => (status, err).into_response(),
    }
}
#[derive(Serialize)]
pub(super) struct FlightSetupApplyResponse {
    pub(super) selected_profile_id: String,
    pub(super) wind_level: u8,
    pub(super) payload_bytes: usize,
}
/// Encodes the current flight setup selection and queues it for the flight side.
pub(super) async fn apply_flight_setup(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if !principal.permissions.send_commands {
        return (StatusCode::FORBIDDEN, "permission denied").into_response();
    }
    let Some(_claim) = crate::gse::claim_operator_dispatch(&state, admission_generation) else {
        return admission_refused(&state, "Applying the flight setup");
    };

    let cfg = flight_setup::load_or_default();
    let now_ms = crate::telemetry_task::get_current_timestamp_ms();
    let profile = match flight_setup::selected_profile(&cfg) {
        Some(profile) => profile,
        None => {
            return (StatusCode::BAD_REQUEST, "selected flight profile missing").into_response();
        }
    };
    let payload = match flight_setup::build_apply_payload(&cfg, now_ms) {
        Ok(payload) => payload,
        Err(err) => return (StatusCode::BAD_REQUEST, err).into_response(),
    };
    let Some(router) = state.topology_router.get() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "router unavailable").into_response();
    };
    // Stamped like every control: an RRLS host clock can be hours off.
    match router.log_queue_ts(
        crate::telemetry_schema::data_type("FLIGHT_COMMAND"),
        crate::system_clock::control_packet_timestamp_ms(router),
        &payload,
    ) {
        Ok(()) => Json(FlightSetupApplyResponse {
            selected_profile_id: profile.id.clone(),
            wind_level: profile.wind_level,
            payload_bytes: payload.len(),
        })
        .into_response(),
        Err(err) => {
            emit_warning(
                &state,
                format!("Failed to queue flight setup for transmission: {err}"),
            );
            (
                StatusCode::BAD_GATEWAY,
                "failed to queue flight setup for transmission",
            )
                .into_response()
        }
    }
}
/// Returns the synthesized network topology graph shown in the dashboard.
pub(super) async fn get_network_topology(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(state.network_topology_snapshot(crate::telemetry_task::get_current_timestamp_ms()))
        .into_response()
}
/// Read-only detail beyond the dashboard's summarized topology.
pub(super) async fn get_radio_modem(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(crate::comms::rfd_modem::status()).into_response()
}
#[derive(Deserialize)]
pub(super) struct RadioModemCheckRequest {
    pub(super) mode: String,
}
/// Explicit operator request to verify (read only) or fix the local RFD modem.
/// Refused in a flight state, during a launch or sequence, or while a check runs.
pub(super) async fn post_radio_modem_check(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<RadioModemCheckRequest>,
) -> Response {
    let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if principal.anonymous {
        return (
            StatusCode::UNAUTHORIZED,
            "Sign in to check the radio modem.",
        )
            .into_response();
    }
    if !principal.allows_command_name("RadioModemCheck") {
        return (
            StatusCode::FORBIDDEN,
            "RadioModemCheck command permission is required.",
        )
            .into_response();
    }
    let mode = if request.mode.trim().eq_ignore_ascii_case("reset") {
        crate::comms::rfd_modem::Mode::Reset
    } else {
        match crate::comms::rfd_modem::Mode::parse(&request.mode) {
            Some(mode) => mode,
            None => {
                return (StatusCode::BAD_REQUEST, "mode must be verify, fix or reset")
                    .into_response();
            }
        }
    };
    // Re-evaluate now rather than trusting the 250 ms refresh.
    crate::comms::rfd_modem::set_gate(crate::comms::rfd_modem::station_block_reason(&state));
    match crate::comms::rfd_modem::request_operator_check(mode) {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"accepted": true})),
        )
            .into_response(),
        Err(reason) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"accepted": false, "reason": reason})),
        )
            .into_response(),
    }
}
/// Link statistics: the station's host counters and the modem's own
/// (`ATI7`) reads. See docs/backend/radio-link-stats.md.
pub(super) async fn get_radio_link_stats(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(crate::comms::radio_link_stats::status()).into_response()
}
/// Explicit operator request to read the modem's link statistics. Holds the
/// radio about 3 s; refused unless the station is in Startup or Idle with
/// nothing running, no Abort pending and no RRLS relay; cancelled by an Abort.
pub(super) async fn post_radio_link_stats_read(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if principal.anonymous {
        return (
            StatusCode::UNAUTHORIZED,
            "Sign in to read the radio link statistics.",
        )
            .into_response();
    }
    if !principal.allows_command_name("RadioModemCheck") {
        return (
            StatusCode::FORBIDDEN,
            "RadioModemCheck command permission is required.",
        )
            .into_response();
    }
    // Re-evaluate now rather than trusting the 250 ms refresh.
    crate::comms::rfd_modem::set_gate(crate::comms::rfd_modem::station_block_reason(&state));
    crate::comms::radio_link_stats::set_gate(crate::comms::radio_link_stats::block_reason(&state));
    match crate::comms::rfd_modem::request_link_stats_read(
        crate::comms::radio_link_stats::ReadTrigger::Operator,
    ) {
        Ok(()) => (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"accepted": true})),
        )
            .into_response(),
        Err(reason) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"accepted": false, "reason": reason})),
        )
            .into_response(),
    }
}
pub(super) async fn get_network_diagnostics(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    let Some(router) = state.topology_router.get() else {
        return Json(serde_json::json!({"ready": false})).into_response();
    };
    let stats = router.export_runtime_stats();
    let topology = router.export_topology();
    let sides: Vec<_> = stats
        .sides
        .iter()
        .map(|side| {
            let types: Vec<_> = side
                .data_types
                .iter()
                .map(|ty| {
                    serde_json::json!({
                        "data_type": ty.data_type.as_u32(), "rx_packets": ty.rx_packets,
                        "tx_packets": ty.tx_packets, "tx_retries": ty.tx_retries,
                        "handler_failures": ty.handler_failures,
                    })
                })
                .collect();
            serde_json::json!({"name": side.side_name, "rx_packets": side.rx_packets,
            "tx_packets": side.tx_packets, "tx_retries": side.tx_retries,
            "handler_failures": side.tx_handler_failures,
            "template_evictions": side.side_transport_template_evictions,
            "rx_templates": side.side_transport_rx_template_count, "data_types": types})
        })
        .collect();
    let routes: Vec<_> = topology.routes.iter().map(|route| {
        let announcers: Vec<_> = route.announcers.iter().map(|peer| serde_json::json!({
            "sender": peer.sender_id, "age_ms": peer.age_ms,
            "endpoints": peer.reachable_endpoints.iter().map(|ep| format!("{ep:?}")).collect::<Vec<_>>(),
            "variables": peer.reachable_network_variables.iter().map(|ty| ty.as_u32()).collect::<Vec<_>>(),
        })).collect();
        serde_json::json!({"side": route.side_name, "age_ms": route.age_ms, "announcers": announcers})
    }).collect();
    Json(serde_json::json!({"ready": true, "sides": sides, "routes": routes,
        "queues": {"rx_len": stats.queues.rx_len, "tx_len": stats.queues.tx_len,
            "shared_bytes": stats.queues.shared_queue_bytes_used, "replay_len": stats.queues.replay_len},
        "reliable": {"pending": stats.reliable.end_to_end_pending_count,
            "pending_destinations": stats.reliable.end_to_end_pending_destination_count},
        "handler_failures": stats.total_handler_failures,
        "handler_retries": stats.total_handler_retries,
        "discovery": {"interval_ms": stats.discovery.current_announce_interval_ms,
            "next_announce_ms": stats.discovery.next_announce_ms},
        "radio_tx_budget": crate::telemetry_task::radio_tx_budget_diagnostics(),
        "ingress_ring": state.ring_buffer.lock().unwrap().stats(),
    })).into_response()
}
