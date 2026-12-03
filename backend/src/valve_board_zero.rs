//! `POST /api/valve_board/current_zero`: asks the Valve Board to capture the
//! no-load zero of its U6 total-current monitor (ValveBoard26
//! `docs/hardware/total-current-sense.md`).
//!
//! The station only queues `VALVE_COMMAND` 17. The board decides: it accepts
//! the request only in Startup or Idle, not aborted, with the pilot solenoid
//! off, averages four 1 Hz conversions, stores the zero and answers with a
//! `WARNING` text (`Valve Board current zero captured: ...` or `... refused:
//! <reason>`). The stored zero and the raw differential arrive in
//! `VALVE_POWER_RAILS` [6..8]. The command moves no valve.
use crate::auth::Permission;
use crate::state::AppState;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use std::sync::Arc;

pub const PATH: &str = "/api/valve_board/current_zero";

/// `VALVE_COMMAND` byte of the capture (ValveBoard26 `CMD_CURRENT_ZERO`).
pub(crate) const CURRENT_ZERO_COMMAND: u8 = 17;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route(PATH, post(capture))
}

/// Who may ask: a signed-in account with command and calibration-edit
/// rights, on the primary station (an RRLS never drives the fill boards).
fn refusal(
    anonymous: bool,
    calibration_edit: bool,
    rrls: bool,
) -> Option<(StatusCode, &'static str)> {
    if anonymous {
        return Some((
            StatusCode::UNAUTHORIZED,
            "Sign in to capture the Valve Board current zero.",
        ));
    }
    if !calibration_edit {
        return Some((
            StatusCode::FORBIDDEN,
            "Calibration edit permission required",
        ));
    }
    if rrls {
        return Some((
            StatusCode::FORBIDDEN,
            "The RRLS does not command the Valve Board. Use the primary GroundStation.",
        ));
    }
    None
}

async fn capture(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    if let Some(refused) = refusal(
        principal.anonymous,
        principal.calibration_access.edit,
        crate::rrls::is_rrls(),
    ) {
        return refused.into_response();
    }
    let Some(_claim) = crate::gse::claim_operator_dispatch(&state, admission_generation) else {
        return crate::web::admission_refused(&state, "Capturing the Valve Board current zero");
    };
    let Some(router) = state.topology_router.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Valve Board current zero not sent: no hardware command router",
        )
            .into_response();
    };
    match crate::telemetry_task::queue_controller_command(
        router,
        crate::telemetry_schema::data_type("VALVE_COMMAND"),
        &[CURRENT_ZERO_COMMAND],
    ) {
        Ok(()) => {
            log::info!("Valve Board current zero capture requested");
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "queued": true,
                    "command": CURRENT_ZERO_COMMAND,
                    "message": "Sent. The Valve Board averages four readings (about 4 s) and reports the result as a warning.",
                })),
            )
                .into_response()
        }
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("Valve Board current zero not sent: {error:?}"),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_signed_in_calibration_editors_on_the_primary_station() {
        assert_eq!(
            refusal(true, true, false).unwrap().0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            refusal(false, false, false).unwrap().0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(refusal(false, true, true).unwrap().0, StatusCode::FORBIDDEN);
        assert!(refusal(false, true, false).is_none());
    }

    #[test]
    fn the_command_byte_is_the_boards_and_no_valve_command() {
        // ValveBoard26 board_commands.h: 0..7 move valves or abort, 16 is the
        // overpressure acknowledgement, 17 the current zero.
        assert_eq!(CURRENT_ZERO_COMMAND, 17);
        assert_ne!(
            CURRENT_ZERO_COMMAND,
            crate::gse::overpressure::BOARD_ACK_COMMAND
        );
        assert!(CURRENT_ZERO_COMMAND & 0x80 == 0, "never an automatic tag");
    }

    #[test]
    fn the_schema_carries_the_new_valve_board_types() {
        crate::telemetry_schema::initialize().unwrap();
        for (name, count) in [("VALVE_POWER_RAILS", 9usize), ("VALVE_SIGNALS", 5)] {
            let ty = crate::telemetry_schema::data_type(name);
            // ValveBoard26 sedsnet_config.h ids (name-derived).
            let expected = if name == "VALVE_POWER_RAILS" {
                216877946
            } else {
                194638320
            };
            assert_eq!(ty.as_u32(), expected, "{name}");
            let good = vec![0u8; count * 4];
            assert!(
                sedsnet::packet::Packet::new(
                    ty,
                    &[crate::telemetry_schema::endpoint("GROUND_STATION")],
                    "VB",
                    1,
                    good.into()
                )
                .is_ok(),
                "{name}"
            );
        }
    }
}
