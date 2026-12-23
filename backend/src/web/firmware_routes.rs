//! Firmware target and update routes.

use super::*;

mod picofi;
pub(super) use picofi::{post_abort, post_confirm, post_install};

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
    /// `firmware`, `bootloader` and `full`, each with its state and reason.
    pub(super) update_kinds: Vec<firmware_update::KindAvailability>,
    /// The board's last STATUS answer (null until probed or updated).
    pub(super) receiver: Option<firmware_update::Receiver>,
    pub(super) receiver_seen_at_ms: Option<u64>,
    /// Why the station refuses every OTA right now (sequence, launch, phase).
    pub(super) ota_refusal: Option<String>,
    /// The Pico-Fi entry only: its link and last answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) picofi: Option<picofi::PicoFiTarget>,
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
    let gate_state = state.clone();
    let ota_refusal =
        tokio::task::spawn_blocking(move || firmware_update::ota_refusal(&gate_state))
            .await
            .unwrap_or_else(|_| Some("the OTA safety check failed".into()));
    let targets = Board::ALL
        .iter()
        .copied()
        .filter(|board| *board != Board::GroundStation)
        .map(|board| {
            let receiver = firmware_update::last_receiver(board);
            FirmwareTarget {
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
                update_kinds: firmware_update::update_kinds(board, None),
                receiver_seen_at_ms: receiver.as_ref().map(|(_, at)| *at),
                receiver: receiver.map(|(receiver, _)| receiver),
                ota_refusal: ota_refusal.clone(),
                picofi: None,
            }
        })
        .chain(std::iter::once(picofi::target(&state, ota_refusal.clone())))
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
/// Session check shared by every route that talks to a board's receiver.
async fn authorize_firmware_write(
    state: &Arc<AppState>,
    headers: &HeaderMap,
) -> Result<(), axum::response::Response> {
    let principal = authorize_headers(state, headers, Permission::SendCommands).await?;
    if state
        .shutdown_requested
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "ground station is shutting down",
        )
            .into_response());
    }
    if !principal.permissions.send_commands {
        return Err((StatusCode::FORBIDDEN, "permission denied").into_response());
    }
    if !principal.allows_command_name("FirmwareUpdate") {
        return Err((StatusCode::FORBIDDEN, "firmware update not allowed").into_response());
    }
    Ok(())
}

fn refusal_status(err: &str) -> StatusCode {
    if err.contains("already active") || err.contains("refused:") || err.contains("stopped before")
    {
        StatusCode::CONFLICT
    } else if err.contains("not present") {
        StatusCode::SERVICE_UNAVAILABLE
    } else if err.contains("timed out") || err.contains("closed") || err.contains("rejected") {
        StatusCode::BAD_GATEWAY
    } else {
        StatusCode::BAD_REQUEST
    }
}

/// Accepts a `.seds` firmware artifact and starts an asynchronous SEDSnet stream transfer.
/// `X-Firmware-Update-Kind` picks `auto` (default), `firmware`, `bootloader` or `full`.
pub(super) async fn start_firmware_update(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(board): Path<String>,
    body: Body,
) -> impl IntoResponse {
    if let Err(response) = authorize_firmware_write(&state, &headers).await {
        return response;
    }
    if firmware_update::picofi::is_target(&board) {
        return picofi::upload(state, headers, body).await;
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
    let raw_kind = headers
        .get("x-firmware-update-kind")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("auto");
    let Some(kind) = firmware_update::UpdateKind::parse(raw_kind) else {
        return (
            StatusCode::BAD_REQUEST,
            "X-Firmware-Update-Kind must be auto, firmware, bootloader or full",
        )
            .into_response();
    };
    let accept_single_copy_risk = headers
        .get(firmware_update::RISK_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .trim()
                .eq_ignore_ascii_case(firmware_update::RISK_VALUE)
        });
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
    let request = firmware_update::UpdateRequest {
        board,
        filename,
        firmware,
        kind,
        accept_single_copy_risk,
    };
    let gate = firmware_update::gate_for_state(state.clone());
    let interlock = firmware_update::JobInterlock::for_state(&state);
    let router = router.clone();
    let started = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Handle::current();
        let _entered = runtime.enter();
        firmware_update::start_update(router, request, gate, interlock)
    })
    .await
    .unwrap_or_else(|_| Err("the firmware update could not be admitted".into()));
    match started {
        Ok(status) => (StatusCode::ACCEPTED, Json(status)).into_response(),
        Err(err) => (refusal_status(&err), err).into_response(),
    }
}

/// Asks the board's OTA receiver what it takes (STATUS only; nothing is written).
pub(super) async fn probe_firmware_target(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(board): Path<String>,
) -> impl IntoResponse {
    if let Err(response) = authorize_firmware_write(&state, &headers).await {
        return response;
    }
    if firmware_update::picofi::is_target(&board) {
        return picofi::probe(state).await;
    }
    let Some(board) = firmware_update::parse_board_target(&board) else {
        return (StatusCode::BAD_REQUEST, "unknown firmware target board").into_response();
    };
    let Some(router) = state.topology_router.get() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "router unavailable").into_response();
    };
    let gate = firmware_update::gate_for_state(state.clone());
    match firmware_update::probe_receiver(router.clone(), board, gate).await {
        Ok((receiver, seen_at_ms)) => Json(serde_json::json!({
            "board": board.sender_id(),
            "receiver": receiver,
            "receiver_seen_at_ms": seen_at_ms,
            "update_kinds": firmware_update::update_kinds(board, None),
        }))
        .into_response(),
        Err(err) => (refusal_status(&err), err).into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct InspectQuery {
    board: Option<String>,
}

/// Reads an uploaded `.seds` file and says what it holds; with `?board=`, also
/// what each update kind would do on that board (from its last STATUS answer).
/// Nothing is sent to any board.
pub(super) async fn inspect_firmware(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<InspectQuery>,
    body: Body,
) -> impl IntoResponse {
    if let Err(response) = authorize_firmware_write(&state, &headers).await {
        return response;
    }
    if query
        .board
        .as_deref()
        .is_some_and(firmware_update::picofi::is_target)
    {
        let Ok(bytes) = to_bytes(body, firmware_update::MAX_UPLOAD_BYTES).await else {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "firmware upload exceeds the server limit",
            )
                .into_response();
        };
        return picofi::inspect(&bytes);
    }
    let board = match query
        .board
        .as_deref()
        .map(firmware_update::parse_board_target)
    {
        None => None,
        Some(Some(board)) => Some(board),
        Some(None) => {
            return (StatusCode::BAD_REQUEST, "unknown firmware target board").into_response();
        }
    };
    let Ok(bytes) = to_bytes(body, firmware_update::MAX_UPLOAD_BYTES).await else {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "firmware upload exceeds the server limit",
        )
            .into_response();
    };
    let parsed = tokio::task::spawn_blocking(move || {
        let source = firmware_update::Source::parse(bytes.to_vec())?;
        let summary = source.summary();
        let kinds = board.map(|board| {
            let refusal = |kind| firmware_update::file_refusal(board, &source, kind);
            (
                firmware_update::update_kinds(board, Some(&source)),
                refusal(firmware_update::UpdateKind::Auto),
            )
        });
        Ok::<_, String>((summary, kinds))
    })
    .await
    .unwrap_or_else(|_| Err("the file could not be read".into()));
    match parsed {
        Ok((summary, kinds)) => {
            let mut body = serde_json::to_value(&summary).unwrap_or_default();
            if let (Some(board), Some((kinds, refusal))) = (board, kinds) {
                body["target"] = serde_json::json!(board.sender_id());
                body["update_kinds"] = serde_json::to_value(kinds).unwrap_or_default();
                body["file_refusal"] = serde_json::json!(refusal);
            }
            Json(body).into_response()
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
    // Cancel is never gated: stopping a transfer is always allowed.
    match firmware_update::cancel_update(id) {
        Ok(status) => Json::<FirmwareUpdateStatus>(status).into_response(),
        Err(err) if err.contains("not found") => (StatusCode::NOT_FOUND, err).into_response(),
        Err(err) => (StatusCode::CONFLICT, err).into_response(),
    }
}

#[cfg(test)]
mod firmware_route_status_tests {
    use super::*;

    #[test]
    fn probe_and_update_refusals_map_to_their_status_codes() {
        for (err, code) in [
            (
                "probe refused: a GSE sequence is running",
                StatusCode::CONFLICT,
            ),
            (
                "probe failed: a board receiver probe is already active",
                StatusCode::CONFLICT,
            ),
            (
                "probe failed: firmware update 3 for VB is already active",
                StatusCode::CONFLICT,
            ),
            (
                "probe failed: timed out waiting for OTA response from VB",
                StatusCode::BAD_GATEWAY,
            ),
            (
                "Valve Board (VB) is not present in the SEDSnet address book",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                "firmware update refused: the launch clock is running",
                StatusCode::CONFLICT,
            ),
            (
                "the package is for H7-Prototype, not Valve Board",
                StatusCode::BAD_REQUEST,
            ),
        ] {
            assert_eq!(refusal_status(err), code, "{err}");
        }
    }
}
