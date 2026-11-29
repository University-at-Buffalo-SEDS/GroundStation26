//! Firmware target and update routes.

use super::*;

#[derive(Serialize)]
pub(super) struct FirmwareTarget {
    pub(super) board: String,
    pub(super) board_label: String,
    pub(super) hostname: String,
    pub(super) discovered: bool,
    pub(super) supported: bool,
    pub(super) ota_stream_port: u16,
    pub(super) artifact_kind: &'static str,
    pub(super) workflow: &'static str,
    pub(super) unavailable_reason: Option<&'static str>,
}
/// Lists every board that can be addressed by the common LaunchCore OTA stream protocol.
pub(super) async fn get_firmware_targets(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    let router = state.topology_router.get();
    let targets = Board::ALL
        .iter()
        .copied()
        .filter(|board| *board != Board::GroundStation)
        .map(|board| FirmwareTarget {
            board: board.sender_id().to_string(),
            board_label: board.as_str().to_string(),
            hostname: board.sender_id().to_string(),
            discovered: router
                .is_some_and(|router| router.resolve_hostname(board.sender_id()).is_some()),
            supported: firmware_update::supports_live_ota(board),
            ota_stream_port: firmware_update::OTA_STREAM_PORT,
            artifact_kind: "launchcore_delta",
            workflow: if firmware_update::supports_live_ota(board) {
                "sedsnet_delta"
            } else {
                "unavailable"
            },
            unavailable_reason: (!firmware_update::supports_live_ota(board)).then_some(
                "current board firmware does not implement the live SEDSnet OTA receiver",
            ),
        })
        .collect::<Vec<_>>();
    Json(targets).into_response()
}
/// Returns recent firmware jobs so clients can restore progress after reconnecting.
pub(super) async fn get_firmware_updates(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    Json(firmware_update::update_history()).into_response()
}
pub(super) async fn get_firmware_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> impl IntoResponse {
    if let Err(response) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return response;
    }
    match firmware_update::update_status(id) {
        Some(status) => Json(status).into_response(),
        None => (StatusCode::NOT_FOUND, "firmware update not found").into_response(),
    }
}
/// Accepts a `.seds` firmware artifact and starts an asynchronous SEDSnet stream transfer.
pub(super) async fn start_firmware_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(board): Path<String>,
    body: Body,
) -> impl IntoResponse {
    let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "ground station is shutting down",
        )
            .into_response();
    }
    if !principal.permissions.send_commands {
        return (StatusCode::FORBIDDEN, "permission denied").into_response();
    }
    if !principal.allows_command_name("FirmwareUpdate") {
        return (StatusCode::FORBIDDEN, "firmware update not allowed").into_response();
    }
    let Some(board) = firmware_update::parse_board_target(&board) else {
        return (StatusCode::BAD_REQUEST, "unknown firmware target board").into_response();
    };
    let Some(filename) = headers
        .get("x-firmware-filename")
        .and_then(|value| value.to_str().ok())
    else {
        return (
            StatusCode::BAD_REQUEST,
            "X-Firmware-Filename is required and must end in .seds",
        )
            .into_response();
    };
    let filename = match firmware_update::validate_firmware_filename(filename) {
        Ok(filename) => filename,
        Err(err) => return (StatusCode::BAD_REQUEST, err).into_response(),
    };
    let firmware = match to_bytes(body, firmware_update::MAX_UPLOAD_BYTES).await {
        Ok(bytes) => bytes.to_vec(),
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "firmware upload exceeds the server limit",
            )
                .into_response();
        }
    };
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "ground station is shutting down",
        )
            .into_response();
    }
    let Some(router) = state.topology_router.get() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "router unavailable").into_response();
    };
    match firmware_update::start_update(router.clone(), board, filename, firmware) {
        Ok(status) => (StatusCode::ACCEPTED, Json(status)).into_response(),
        Err(err) if err.contains("already active") => (StatusCode::CONFLICT, err).into_response(),
        Err(err) if err.contains("not present") => {
            (StatusCode::SERVICE_UNAVAILABLE, err).into_response()
        }
        Err(err) => (StatusCode::BAD_REQUEST, err).into_response(),
    }
}
pub(super) async fn cancel_firmware_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> impl IntoResponse {
    let principal = match authorize_headers(&state, &headers, Permission::SendCommands).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if !principal.permissions.send_commands {
        return (StatusCode::FORBIDDEN, "permission denied").into_response();
    }
    if !principal.allows_command_name("FirmwareUpdate") {
        return (StatusCode::FORBIDDEN, "firmware update not allowed").into_response();
    }
    match firmware_update::cancel_update(id) {
        Ok(status) => Json::<FirmwareUpdateStatus>(status).into_response(),
        Err(err) if err.contains("not found") => (StatusCode::NOT_FOUND, err).into_response(),
        Err(err) => (StatusCode::CONFLICT, err).into_response(),
    }
}
