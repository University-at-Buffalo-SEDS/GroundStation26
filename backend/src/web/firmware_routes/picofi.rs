//! Pico-Fi bridge firmware routes: the Pico-Fi is one more target of the
//! firmware routes (`PICOFI`), with an explicit Install
//! (`firmware_update/picofi.rs`, `docs/backend/firmware-update.md`).

use super::*;
use firmware_update::picofi;

/// The Pico-Fi's part of a targets entry.
#[derive(Serialize)]
pub(in crate::web) struct PicoFiTarget {
    /// The configured link (`server 0.0.0.0:0`, `client 192.168.1.50:9000`).
    link: String,
    connected: bool,
    /// The Pico's last answer (null until probed or updated).
    status: Option<picofi::PicoFiStatus>,
    status_seen_at_ms: Option<u64>,
    /// The boards' last link-hold reports (`crate::link_hold`): what Install
    /// asked them to hold, and until when at the latest.
    link_hold: Vec<crate::link_hold::BoardHold>,
}

fn kind(
    kind: firmware_update::UpdateKind,
    state: &'static str,
    reason: Option<&str>,
) -> firmware_update::KindAvailability {
    firmware_update::KindAvailability {
        kind,
        state,
        reason: reason.map(str::to_string),
    }
}

/// The Pico-Fi entry of `GET /api/firmware/targets`: none on a station
/// without a Pico-Fi link; listed but unavailable, with the reason, when
/// more than one is open.
pub(super) fn target(state: &AppState, ota_refusal: Option<String>) -> Option<FirmwareTarget> {
    let port = crate::comms::picofi_ota_port();
    if matches!(&port, Err(reason) if reason == crate::comms::PICOFI_NO_LINK) {
        return None;
    }
    let (connected, link, reason) = match &port {
        Ok(port) => (port.connected(), Some(port.label().to_string()), None),
        Err(reason) => (false, None, Some(reason.clone())),
    };
    let status = picofi::last_status();
    let no_boot = "the Pico-Fi bootloader is flashed over USB or SWD only";
    Some(FirmwareTarget {
        board: picofi::TARGET.into(),
        board_label: picofi::LABEL.into(),
        hostname: link.clone().unwrap_or_default(),
        discovered: connected,
        supported: port.is_ok(),
        ota_stream_port: 0,
        artifact_kind: picofi::ARTIFACT,
        workflow: if port.is_ok() {
            "picofi_bridge"
        } else {
            "unavailable"
        },
        unavailable_reason: port
            .is_err()
            .then_some("Pico-Fi updates need exactly one Pico-Fi TCP link on this station"),
        update_kinds: vec![
            match &reason {
                None => kind(firmware_update::UpdateKind::Firmware, "available", None),
                Some(reason) => kind(
                    firmware_update::UpdateKind::Firmware,
                    "unavailable",
                    Some(reason),
                ),
            },
            kind(
                firmware_update::UpdateKind::Bootloader,
                "unavailable",
                Some(no_boot),
            ),
            kind(
                firmware_update::UpdateKind::Full,
                "unavailable",
                Some(no_boot),
            ),
        ],
        receiver: None,
        receiver_seen_at_ms: None,
        ota_refusal,
        picofi: link.map(|link| PicoFiTarget {
            link,
            connected,
            link_hold: crate::link_hold::snapshot(state),
            status_seen_at_ms: status.as_ref().map(|(_, at)| *at),
            status: status.map(|(status, _)| status),
        }),
    })
}

fn port() -> Result<Arc<crate::comms::PicoFiOtaPort>, axum::response::Response> {
    crate::comms::picofi_ota_port()
        .map_err(|err| (StatusCode::SERVICE_UNAVAILABLE, err).into_response())
}

fn error_status(err: &str) -> StatusCode {
    if err.contains("not present") || err.contains("no Pico-Fi TCP link") {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        refusal_status(err)
    }
}

/// `POST /api/firmware/flash/PICOFI`: upload a signed `.pfw` bundle. The job
/// ends `staged`; nothing restarts until Install.
pub(super) async fn upload(state: Arc<AppState>, headers: HeaderMap, body: Body) -> Response {
    let Some(filename) = headers
        .get("x-firmware-filename")
        .and_then(|value| value.to_str().ok())
    else {
        return (
            StatusCode::BAD_REQUEST,
            "X-Firmware-Filename is required and must end in .pfw",
        )
            .into_response();
    };
    let filename = filename.to_string();
    let Ok(bytes) = to_bytes(body, firmware_update::MAX_UPLOAD_BYTES).await else {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "firmware upload exceeds the server limit",
        )
            .into_response();
    };
    let port = match port() {
        Ok(port) => port,
        Err(response) => return response,
    };
    let gate = firmware_update::gate_for_state(state);
    match picofi::start_upload(port, &filename, bytes.to_vec(), gate).await {
        Ok(status) => (StatusCode::ACCEPTED, Json(status)).into_response(),
        Err(err) => (error_status(&err), err).into_response(),
    }
}

/// `POST /api/firmware/targets/PICOFI/probe`: STATUS only.
pub(super) async fn probe(state: Arc<AppState>) -> Response {
    let port = match port() {
        Ok(port) => port,
        Err(response) => return response,
    };
    let gate = firmware_update::gate_for_state(state);
    match picofi::probe(port, gate).await {
        Ok(status) => Json(serde_json::json!({
            "board": picofi::TARGET,
            "picofi": status,
            "status_seen_at_ms": picofi::last_status().map(|(_, at)| at),
        }))
        .into_response(),
        Err(err) => (error_status(&err), err).into_response(),
    }
}

fn only_picofi(board: &str) -> Result<(), Response> {
    if picofi::is_target(board) {
        Ok(())
    } else {
        Err((
            StatusCode::BAD_REQUEST,
            "install, abort and confirm are Pico-Fi requests; a board installs its update at FINISH",
        )
            .into_response())
    }
}

/// `POST /api/firmware/targets/PICOFI/install`: restarts the Pico into the
/// staged update. Refused (409) whenever the OTA gate refuses board updates.
pub(in crate::web) async fn post_install(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(board): Path<String>,
) -> impl IntoResponse {
    if let Err(response) = authorize_firmware_write(&state, &headers).await {
        return response;
    }
    if let Err(response) = only_picofi(&board) {
        return response;
    }
    let port = match port() {
        Ok(port) => port,
        Err(response) => return response,
    };
    let gate = firmware_update::gate_for_state(state.clone());
    let holds = picofi::LinkHold::for_state(state);
    match picofi::install_holding(port, gate, holds).await {
        Ok(status) => {
            let code = match status.phase {
                firmware_update::FirmwareUpdatePhase::PreparedRebootUnverified => StatusCode::OK,
                firmware_update::FirmwareUpdatePhase::Refused => StatusCode::CONFLICT,
                _ => StatusCode::BAD_GATEWAY,
            };
            (code, Json(status)).into_response()
        }
        Err(err) => (error_status(&err), err).into_response(),
    }
}

async fn simple(state: Arc<AppState>, headers: HeaderMap, board: String, op: u8) -> Response {
    if let Err(response) = authorize_firmware_write(&state, &headers).await {
        return response;
    }
    if let Err(response) = only_picofi(&board) {
        return response;
    }
    let port = match port() {
        Ok(port) => port,
        Err(response) => return response,
    };
    // Never gated: neither restarts the Pico.
    match picofi::simple(port, op).await {
        Ok(status) => Json(serde_json::json!({
            "board": picofi::TARGET,
            "picofi": status,
        }))
        .into_response(),
        Err(err) => (error_status(&err), err).into_response(),
    }
}

/// `POST /api/firmware/targets/PICOFI/abort`: discard the upload or the
/// staged update (cancels a running Pico-Fi upload).
pub(in crate::web) async fn post_abort(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(board): Path<String>,
) -> impl IntoResponse {
    simple(state, headers, board, picofi::OP_ABORT).await
}

/// `POST /api/firmware/targets/PICOFI/confirm`: confirm a firmware on trial.
pub(in crate::web) async fn post_confirm(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(board): Path<String>,
) -> impl IntoResponse {
    simple(state, headers, board, picofi::OP_CONFIRM).await
}

/// `POST /api/firmware/inspect?board=PICOFI`: what a `.pfw` bundle holds.
pub(super) fn inspect(bytes: &[u8]) -> Response {
    match picofi::parse_bundle(bytes) {
        Ok(bundle) => Json(serde_json::json!({
            "artifact": picofi::ARTIFACT,
            "target": picofi::TARGET,
            "app_version": bundle.version,
            "role": bundle.role,
            "image_bytes": bundle.image.len(),
            "bytes": bytes.len(),
            "signed": true,
        }))
        .into_response(),
        Err(err) => (StatusCode::BAD_REQUEST, err).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_picofi_takes_install_abort_and_confirm() {
        assert!(only_picofi("picofi").is_ok());
        assert!(only_picofi("Pico-Fi").is_ok());
        assert!(only_picofi("PICOFI").is_ok());
        assert!(only_picofi("VB").is_err());
    }

    #[test]
    fn picofi_errors_map_to_status_codes() {
        for (err, code) in [
            (
                "install refused: the launch clock is running",
                StatusCode::CONFLICT,
            ),
            (
                "the Pico-Fi is not present on the bridge link (server 0.0.0.0:0)",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                "no Pico-Fi TCP link is configured on this station",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                "firmware update 4 for VB is already active",
                StatusCode::CONFLICT,
            ),
            (
                "Pico-Fi firmware must be a signed .pfw bundle",
                StatusCode::BAD_REQUEST,
            ),
        ] {
            assert_eq!(error_status(err), code, "{err}");
        }
    }
}
