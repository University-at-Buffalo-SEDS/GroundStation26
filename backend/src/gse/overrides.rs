//! Cold-flow and HITL nitrogen overrides, and controller delivery state.

use super::*;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ColdFlowOverrideRequest {
    pub(super) reason: String,
}
pub(super) async fn override_cold_flow(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<ColdFlowOverrideRequest>,
) -> Response {
    let admission_generation = capture_operator_origin(&state).unwrap_or(0);
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(principal) => principal,
            Err(error) => return error,
        };
    if let Err(error) = require_primary_operational_station() {
        return error.into_response();
    }
    if principal.anonymous || !principal.allows_command_name("NitrogenTest") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(_claim) = claim_operator_dispatch(&state, admission_generation) else {
        return crate::web::admission_refused(&state, "Overriding the cold-flow check");
    };
    if crate::runtime_mode::is_hitl() {
        match apply_hitl_nitrogen_override(
            &state,
            principal.username.as_deref().unwrap_or(""),
            &request.reason,
        ) {
            Ok(()) => {
                crate::sequences::refresh_action_policy_now(&state);
                Json(serde_json::json!({"overridden":true})).into_response()
            }
            Err(error) => (StatusCode::CONFLICT, error).into_response(),
        }
    } else {
        match apply_cold_flow_override(
            &state,
            principal.username.as_deref().unwrap_or(""),
            &request.reason,
        ) {
            Ok(()) => {
                crate::sequences::refresh_action_policy_now(&state);
                Json(serde_json::json!({"overridden":true})).into_response()
            }
            Err(error) => (StatusCode::CONFLICT, error).into_response(),
        }
    }
}
pub(super) fn apply_cold_flow_override(
    state: &Arc<AppState>,
    operator: &str,
    reason: &str,
) -> Result<(), String> {
    if !matches!(
        *state.state.lock().unwrap(),
        FlightState::Startup | FlightState::Idle
    ) {
        return Err("Return to Idle before overriding cold flow".into());
    }
    let mut rt = state.gse.lock().unwrap();
    let now = rt.now();
    if rt.operational.running
        || rt.engine.active()
        || !rt.operational.topology_stable
        || !rt.operational.startup_configured
        || rt.operational.persist_error.is_some()
        || !interlock(state, &state.action_policy_snapshot())
    {
        return Err(
            "Override requires stable connections, interlock and no active sequence".into(),
        );
    }
    let baseline = rt
        .operational
        .saved
        .baseline
        .clone()
        .ok_or("Run the valve self-test to record an empty-tank baseline first")?;
    if !rt
        .pressure
        .is_some_and(|p| p.at_ms <= now && now - p.at_ms <= 2000 && baseline.is_zero(p.value))
        || ![3, 4].into_iter().all(|i| {
            rt.valves[i].is_some_and(|v| {
                !v.open && v.at_ms <= now && now - v.at_ms <= gse_sequence::VALVE_REPORT_FRESH_MS
            })
        })
    {
        return Err(
            "Override requires fresh zero-band pressure and both supply valves confirmed closed"
                .into(),
        );
    }
    rt.operational
        .override_cold_flow(gse_sequence::qualification::ColdFlowOverride {
            operator: operator.into(),
            reason: reason.into(),
            at_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
        })?;
    rt.engine.status.nitrogen_overridden = true;
    rt.engine.status.nitrogen_passed = false;
    rt.engine.status.baseline = Some(baseline);
    rt.engine.status.phase = Phase::Passed;
    rt.engine.status.self_test_locked = true;
    rt.engine.claimed = true;
    rt.engine.status.message =
        "Cold-flow requirement overridden by operator; fresh fill interlocks still apply".into();
    Ok(())
}
/// HITL: an operator who knows the tank is good skips the nitrogen test and
/// goes straight to fill. The physical checks still apply: no running
/// sequence, interlock, fresh pressure and both supplies confirmed closed.
/// Without a self-test baseline the current pressure becomes the empty-tank
/// baseline, within the configured zero offset the self-test enforces.
pub(super) fn apply_hitl_nitrogen_override(
    state: &AppState,
    operator: &str,
    reason: &str,
) -> Result<(), String> {
    let interlocked = interlock(state, &state.action_policy_snapshot());
    let mut rt = state.gse.lock().unwrap();
    let now = rt.now();
    hitl_nitrogen_override_blocker(&rt, interlocked, now).map_or(Ok(()), Err)?;
    let pressure = rt.pressure.expect("checked fresh above").value;
    let baseline = match rt.engine.status.baseline.clone() {
        Some(baseline) => baseline,
        None => {
            let bound = rt
                .engine
                .config
                .maximum_zero_offset_psi
                .expect("checked above");
            gse_sequence::Baseline {
                average_psi: pressure,
                min_psi: pressure,
                max_psi: pressure,
                noise_psi: bound,
                samples: 1,
            }
        }
    };
    rt.engine.status.nitrogen_overridden = true;
    rt.engine.status.nitrogen_passed = false;
    rt.engine.status.baseline = Some(baseline);
    rt.engine.status.phase = Phase::Passed;
    rt.engine.status.self_test_locked = true;
    rt.engine.claimed = true;
    rt.engine.status.message = format!(
        "Nitrogen test overridden by {operator}: {reason}. Fresh fill interlocks still apply"
    );
    log::warn!("HITL nitrogen test overridden by {operator}: {reason}");
    Ok(())
}
/// Why the HITL nitrogen-test override is unavailable now, if it is.
pub(super) fn hitl_nitrogen_override_blocker(
    rt: &Runtime,
    interlocked: bool,
    now: u64,
) -> Option<String> {
    if rt.engine.active() {
        return Some("Stop the running GSE sequence first".into());
    }
    if !interlocked {
        return Some("Enable the key/software interlock first".into());
    }
    let Some(pressure) = rt
        .pressure
        .filter(|p| p.at_ms <= now && now - p.at_ms <= 2000)
    else {
        return Some("A fresh tank pressure reading is required".into());
    };
    if ![3, 4].into_iter().all(|i| {
        rt.valves[i].is_some_and(|v| {
            !v.open && v.at_ms <= now && now - v.at_ms <= gse_sequence::VALVE_REPORT_FRESH_MS
        })
    }) {
        return Some("Both supply valves must report closed".into());
    }
    match (
        &rt.engine.status.baseline,
        rt.engine.config.maximum_zero_offset_psi,
    ) {
        (Some(baseline), _) if !baseline.is_zero(pressure.value) => Some(format!(
            "Tank reads {:.1} psi, outside its empty-tank baseline; vent before filling",
            pressure.value
        )),
        (Some(_), _) => None,
        (None, None) => Some("Set the maximum zero offset in GSE settings first".into()),
        (None, Some(bound)) if pressure.value.abs() > bound => Some(format!(
            "Tank reads {:.1} psi, above the {bound:.1} psi empty-tank limit; vent before overriding",
            pressure.value
        )),
        (None, Some(_)) => None,
    }
}
/// Accepted controller owners must retire before an irreversible launch is saved.
/// This inspects SDK ownership, not modem airtime or physical output feedback.
#[cfg(test)]
pub(super) fn controller_delivery_pending(state: &AppState) -> bool {
    if manual_stop_pending(state) {
        return true;
    }
    state.topology_router.get().is_some_and(|router| {
        [
            "ABORT",
            "VALVE_COMMAND",
            "ACTUATOR_COMMAND",
            "FLIGHT_COMMAND",
        ]
        .iter()
        .any(|name| router.has_pending_reliable_tx_type(crate::telemetry_schema::data_type(name)))
    })
}
/// Inspect actual accepted controller ownership without waiting for SDK Core.
/// Providers are resolved before DISPATCH; Busy never means clear ownership.
pub(super) fn launch_controller_delivery_state(
    state: &AppState,
    kinds: &[sedsnet::config::DataType; 4],
) -> CurrentState {
    // HITL: an undeliverable command to an absent board, or a Stop that has not
    // been delivered, must not hold a fresh press. A Stop pressed after this
    // press still cancels it through the ticket's epochs, and a Stop that lands
    // makes the board report Abort, which blocks the next press.
    let hitl = crate::runtime_mode::is_hitl();
    if !hitl && manual_stop_ram_pending(state) {
        return CurrentState::Invalid;
    }
    let Some(router) = state.topology_router.get() else {
        return CurrentState::Current;
    };
    for kind in kinds {
        match router.try_has_pending_reliable_tx_type(*kind) {
            Ok(false) => {}
            Ok(true) if hitl => {}
            Ok(true) => return CurrentState::Invalid,
            Err(sedsnet::router::TryPendingTypeError::CoreBusy) => {
                return CurrentState::PendingBusy;
            }
        }
    }
    CurrentState::Current
}
