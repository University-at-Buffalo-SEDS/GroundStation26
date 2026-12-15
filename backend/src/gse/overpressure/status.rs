//! The operator's view of the protection: the degraded status row, sensor
//! fault text, the GSE status fields and the acknowledge route.
use super::*;

/// Raise or clear the persistent "protection degraded" status row. Called on
/// every GSE tick, after the monitor has judged the latest readings.
pub(crate) fn publish_degraded(state: &AppState) {
    let reason = {
        let rt = state.gse.lock().unwrap();
        let now = rt.now();
        rt.overpressure.lock().degraded_readout(now)
    };
    publish_readout(state, reason);
}

pub(super) struct DegradedReadout {
    pub(super) message: String,
    pub(super) missing_fresh_reading: bool,
}
#[cfg(test)]
#[path = "status_review_tests.rs"]
mod review_tests;

fn publish_readout(state: &AppState, reason: Option<DegradedReadout>) {
    use crate::alert_conditions::{BoardKey, ConditionState, Key};
    let key = Key::TankOverpressureProtectionDegraded;
    let active = state.alert_conditions.current_state(key) == Some(ConditionState::Active);
    let at_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
    match reason {
        Some(readout) => {
            if !active {
                log::warn!("{}", readout.message);
            }
            crate::alert_condition_runtime::observe_status_readout(
                state,
                key,
                ConditionState::Active,
                readout.message,
                at_ms,
                readout.missing_fresh_reading.then_some(BoardKey::Vb),
            );
        }
        None if active => {
            let _ = crate::alert_condition_runtime::observe(
                state,
                key,
                ConditionState::Resolved,
                "Tank overpressure protection restored: the tank pressure is trusted again".into(),
                at_ms,
            );
        }
        _ => {}
    }
}
pub(crate) fn sensor_fault_message(fault: &SensorFault) -> String {
    format!(
        "Tank pressure sensor implausible or not connected: valve-board reading jumped {:.0} -> {:.0} psi in {} ms. Overpressure protection ignores readings until they settle; this is not an overpressure.",
        fault.from_psi, fault.to_psi, fault.step_ms
    )
}
/// `vb_connected`: the Valve Board is on the network now. Its stale-sensor
/// report is hidden while it is offline; the board-offline alert covers that.
pub(in crate::gse) fn decorate_status(
    rt: &Runtime,
    vb_connected: bool,
    response: &mut serde_json::Value,
) {
    let monitor = rt.overpressure.lock().clone();
    response["overpressure_latched"] = serde_json::json!(monitor.latched());
    // Whether automatic protection may act on the Valve Board tank PT, and
    // why not: for the operator and the tank-source selection.
    response["ox_tank_pt_trusted"] = serde_json::json!(monitor.trusted);
    response["ox_tank_pt_untrusted_reason"] =
        serde_json::json!(monitor.untrusted_reason().map(UntrustCause::as_str));
    response["overpressure"] =
        monitor
            .latch
            .as_ref()
            .map_or(serde_json::json!({"latched": false}), |l| {
                serde_json::json!({
                    "latched": true,
                    "message": l.message,
                    "peak_psi": l.peak_psi,
                    "threshold_psi": l.threshold_psi,
                    "relief_commanded": l.relief_commanded,
                    "abort": format!("{:?}", l.abort),
                    "at_ms": l.at_ms,
                })
            });
    response["overpressure"]["valve_board"] =
        monitor.board.as_ref().map_or(serde_json::Value::Null, |b| {
            serde_json::json!({
                "stage": b.code.to_string(),
                "psi": b.psi,
                "trip": b.trip,
                "holds_relief": monitor.board_owns(rt.now()),
            })
        });
    response["overpressure"]["sensor"] = sensor_status(&monitor, rt.now(), vb_connected);
}

/// Tank pressure sensor health for the operator: an implausible step on the
/// station's own check, or a Valve Board sensor fault report. Never a trip.
fn sensor_status(monitor: &Monitor, now: u64, vb_connected: bool) -> serde_json::Value {
    let station = monitor.sensor_fault_recent(now);
    let board = monitor
        .board_sensor
        .as_ref()
        .filter(|b| now.saturating_sub(b.at_ms) <= SENSOR_FAULT_SHOW_MS)
        .filter(|b| vb_connected || b.code != 'S');
    let message = match (station, board) {
        (Some(fault), _) => Some(sensor_fault_message(fault)),
        (None, Some(b)) => Some(match b.code {
            'I' => format!(
                "Valve Board: tank pressure sensor implausible or not connected (reading {} psi); not an overpressure.",
                b.psi
            ),
            'F' => format!(
                "Valve Board: tank pressure sensor invalid (raw ADC {}); not an overpressure.",
                b.psi
            ),
            'U' => format!(
                "Valve Board: tank pressure reading {} psi untrusted, not acted on (Nitrogen and Nitrous closed only).",
                b.psi
            ),
            _ => "Valve Board: tank pressure sensor stale; overpressure protection has no reading."
                .to_string(),
        }),
        (None, None) => None,
    };
    serde_json::json!({
        "fault": message.is_some(),
        "implausible": station.is_some() || board.is_some_and(|b| b.code == 'I'),
        "settling": monitor.settling(),
        "trusted": monitor.trusted,
        "message": message,
        "station": station.map(|f| serde_json::json!({
            "from_psi": f.from_psi,
            "to_psi": f.to_psi,
            "step_ms": f.step_ms,
            "at_ms": f.at_ms,
            "count": f.count,
            "first_at_ms": f.first_at_ms,
        })),
        "valve_board": board.map(|b| serde_json::json!({
            "code": b.code.to_string(),
            "value": b.psi,
            "at_ms": b.at_ms,
        })),
    })
}

pub(in crate::gse) async fn acknowledge_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(error) => return error,
        };
    if !principal.allows_command_name("CancelFill") {
        return StatusCode::FORBIDDEN.into_response();
    }
    match acknowledge(&state) {
        Ok(()) => {
            crate::sequences::refresh_action_policy_now(&state);
            Json(serde_json::json!({"acknowledged": true})).into_response()
        }
        Err(error) => (StatusCode::CONFLICT, error).into_response(),
    }
}
