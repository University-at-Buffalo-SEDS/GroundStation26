//! HTTP routes: panel commands, self-test confirmation, configuration and status.

use super::*;

/// The existing five-valve hardware cluster can be switched as one group.
/// The command a physical panel button sends: its valve, or its sequence when
/// the panel is in sequence control (GSE `grouped_panel`, or the
/// administrator's choice in `panel_control`).
pub fn panel_name(state: &AppState, name: &str) -> String {
    let grouped = state.gse.lock().unwrap().engine.config.grouped_panel;
    crate::panel_control::translate(crate::panel_control::effective(state, grouped), name).into()
}
pub fn panel_command(state: &AppState, cmd: TelemetryCommand) -> TelemetryCommand {
    let name = panel_name(state, crate::sequences::command_name(&cmd));
    serde_json::from_value(serde_json::Value::String(name)).unwrap_or(cmd)
}
/// The GSE configuration and safety rules alone, as a replay bundle snapshots them.
pub(crate) fn bundle_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/gse/config", get(get_config))
        .route("/api/safety/about", get(crate::safety_catalog::about_route))
}
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .merge(progress::routes())
        .merge(cold_flow::routes())
        .merge(fill_dump::routes())
        .route(
            "/api/gse/config",
            get(get_config).put(save_config).post(save_config),
        )
        .route("/api/gse/status", get(status))
        .route(
            "/api/gse/cold-flow/override",
            axum::routing::post(override_cold_flow),
        )
        .route("/api/gse/abort/clear", axum::routing::post(clear_abort))
        .route(
            "/api/gse/fill-mass-limit/ignore",
            axum::routing::post(mass_lock::ignore_route),
        )
        .route(
            "/api/gse/fill-mass-limit/reopen",
            axum::routing::post(mass_lock::reopen_route),
        )
        .route("/api/safety/about", get(crate::safety_catalog::about_route))
        .route(
            "/api/gse/overpressure/acknowledge",
            axum::routing::post(overpressure::acknowledge_route),
        )
        .route(
            "/api/gse/qualification/reset",
            axum::routing::post(reset_qualification),
        )
        .route(
            "/api/gse/self-test-confirmation",
            axum::routing::post(self_test_confirmation),
        )
}
#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct SelfTestConfirmation {
    pub(super) confirmed: bool,
}
pub(super) async fn self_test_confirmation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<SelfTestConfirmation>,
) -> Response {
    let admission_generation = capture_operator_origin(&state).unwrap_or(0);
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(e) => return e,
        };
    if let Err(error) = require_primary_operational_station() {
        return error.into_response();
    }
    if !principal.allows_command_name("ValveSelfTest") {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(_claim) = claim_operator_dispatch(&state, admission_generation) else {
        return crate::web::admission_refused(&state, "Confirming the self-test");
    };
    {
        let mut rt = state.gse.lock().unwrap();
        if rt.engine.active() || (request.confirmed && rt.engine.status.self_test_locked) {
            return (StatusCode::CONFLICT,"Self-test confirmation is locked during a sequence or after nitrogen testing starts").into_response();
        }
        rt.engine.config.dry_self_test_confirmed = request.confirmed;
    }
    crate::sequences::refresh_action_policy_now(&state);
    Json(request).into_response()
}
pub(super) async fn get_config(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(e) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return e;
    }
    if crate::rrls::is_rrls() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Primary GSE configuration is not mirrored; use the primary ground station.",
        )
            .into_response();
    }
    Json(state.gse.lock().unwrap().engine.config.clone()).into_response()
}
pub(super) fn nitrogen_configuration_changed(before: &Config, after: &Config) -> bool {
    before.nitrogen_plan() != after.nitrogen_plan()
        || before.pressure_ceiling_psi != after.pressure_ceiling_psi
        || before.maximum_zero_offset_psi != after.maximum_zero_offset_psi
}
pub(super) fn fill_configuration_changed(before: &Config, after: &Config) -> bool {
    before.turbocharge_pressure_deadband_psi != after.turbocharge_pressure_deadband_psi
        || before.turbocharge_max_added_mass_kg != after.turbocharge_max_added_mass_kg
        || before.fill_overfill_kg != after.fill_overfill_kg
        || before.fill_tolerance_kg != after.fill_tolerance_kg
        || before.fill_settle_ms != after.fill_settle_ms
    // The Launch mass window is not here: it changes no fill, and the Launch
    // gate reads it when it is checked, so a completed fill stays qualified.
}
pub(super) fn invalidate_changed_configuration(
    rt: &mut Runtime,
    config: &Config,
) -> Result<(), String> {
    rt.turbo_evidence = None;
    let nitrogen = nitrogen_configuration_changed(&rt.engine.config, config);
    let fill = fill_configuration_changed(&rt.engine.config, config);
    if !nitrogen && !fill {
        return Ok(());
    }
    if !crate::runtime_mode::is_hitl() {
        if !rt.operational.saved.pending_checklists.is_empty() {
            return Err(
                "Save pending checklist progress before changing procedure settings".into(),
            );
        }
        let affected = if nitrogen {
            rt.operational.saved.qualification.nitrogen_satisfied()
                || rt
                    .operational
                    .saved
                    .qualification
                    .completed(Milestone::FillTarget)
        } else {
            rt.operational
                .saved
                .qualification
                .completed(Milestone::FillTarget)
        };
        if affected {
            if nitrogen {
                rt.operational.saved.qualification.invalidate_nitrogen()
            } else {
                rt.operational.saved.qualification.invalidate_fill()
            }
            .map_err(str::to_owned)?;
            rt.operational.saved.fill_target_kg = None;
            rt.operational.target_reached = None;
            let sequences: &[crate::checklists::Sequence] = if nitrogen {
                &[
                    crate::checklists::Sequence::NitrogenTest,
                    crate::checklists::Sequence::FillTarget,
                ]
            } else {
                &[crate::checklists::Sequence::FillTarget]
            };
            for sequence in sequences {
                rt.operational
                    .saved
                    .pending_checklists
                    .push(crate::checklists::CompletionEvent {
                        id: crate::checklists::paired::completion_event_id(),
                        sequence: *sequence,
                        at_ms: crate::telemetry_task::get_current_timestamp_ms() as i64,
                        action: crate::checklists::CompletionAction::Clear,
                    });
            }
            // Evidence is revoked durably before edited settings can be saved.
            // Any failure remains fail-closed and never dispatches outputs.
            rt.operational.persist()?;
            rt.operational.flush_checklists()?;
        }
    }
    if nitrogen {
        rt.engine.status.nitrogen_passed = false;
        rt.engine.status.nitrogen_overridden = false;
    }
    Ok(())
}
/// Settings an older client does not know are kept, never reset.
pub(crate) const KEPT_CONFIG_KEYS: [&str; 6] = [
    "overpressure_relief_psi",
    "overpressure_abort_psi",
    "overpressure_pilot_ms",
    "tank_rating_psi",
    "launch_mass_min_kg",
    "launch_mass_max_kg",
];
pub(crate) fn config_from_request(
    current: &Config,
    mut body: serde_json::Value,
) -> Result<Config, String> {
    let object = body
        .as_object_mut()
        .ok_or("GSE configuration must be an object")?;
    let saved = serde_json::to_value(current).map_err(|e| e.to_string())?;
    for key in KEPT_CONFIG_KEYS {
        if !object.contains_key(key) {
            object.insert(key.into(), saved[key].clone());
        }
    }
    serde_json::from_value(body).map_err(|e| e.to_string())
}
pub(super) async fn save_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut body): Json<serde_json::Value>,
) -> Response {
    let admission_generation = capture_operator_origin(&state).unwrap_or(0);
    if let Err(e) = crate::web::authorize_headers(&state, &headers, Permission::SendCommands).await
    {
        return e;
    }
    // `actions_unlocked: true` only while the app's Actions toggle is
    // unlocked; without it a save needs a quiet ground phase.
    let actions_unlocked = take_actions_unlocked(&mut body);
    let current = state.gse.lock().unwrap().engine.config.clone();
    let config = match config_from_request(&current, body) {
        Ok(config) => config,
        Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, error).into_response(),
    };
    let Some(_claim) = claim_operator_dispatch(&state, admission_generation) else {
        return crate::web::admission_refused(&state, "Saving the settings");
    };
    if let Err(err) = config.validate_settings() {
        return (StatusCode::BAD_REQUEST, err).into_response();
    }
    let flight = state.local_flight_state_snapshot();
    let result = (|| -> Result<(), (StatusCode, String)> {
        let mut rt = state.gse.lock().unwrap();
        if rt.engine.active() || cold_flow::runtime_active(&rt) {
            return Err((
                StatusCode::CONFLICT,
                "Stop the active sequence before editing GSE configuration".into(),
            ));
        }
        if !actions_unlocked {
            if let Some(reason) = quiet_ground_refusal(flight, &rt) {
                return Err((StatusCode::CONFLICT, reason.into()));
            }
        }
        // Bulk settings may preserve or revoke consent, but never grant it.
        // Compare and assign under this same lock so an intervening nitrogen
        // test cannot have its invalidated confirmation revived by stale UI.
        if config.dry_self_test_confirmed && !rt.engine.config.dry_self_test_confirmed {
            return Err((
                StatusCode::FORBIDDEN,
                "Grant dry self-test confirmation through its dedicated control".into(),
            ));
        }
        // Only an inert target-only edit with the COMPLETE original evidence
        // context still current bypasses the old invalidation behavior. This is
        // inactive settings work, never a sequence/report/control callback.
        let inert_cold = turbocharge::only_cold_target_changed(&rt.engine.config, &config)
            && turbocharge::evidence_context_current(&state, &rt);
        if !inert_cold {
            invalidate_changed_configuration(&mut rt, &config)
                .map_err(|error| (StatusCode::CONFLICT, error))?;
        }
        persist_settings(&config).map_err(|error| (StatusCode::CONFLICT, error))?;
        rt.engine.config = config;
        Ok(())
    })();
    match result {
        Ok(()) => {
            crate::sequences::refresh_action_policy_now(&state);
            Json(state.gse.lock().unwrap().engine.config.clone()).into_response()
        }
        Err(error) => error.into_response(),
    }
}
pub(super) async fn status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(e) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return e;
    }
    match status_value(&state) {
        Some(response) => Json(response).into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Fresh primary GSE observations are unavailable; valve states are unknown.",
        )
            .into_response(),
    }
}
/// The `/api/gse/status` body. Every reply carries the sequence-progress
/// envelope: the UI treats a status without one as unavailable, so an RRLS
/// that left it out showed none of the primary's mirrored GSE state.
pub(crate) fn status_value(state: &Arc<AppState>) -> Option<serde_json::Value> {
    if crate::rrls::is_rrls() {
        return crate::primary_mirror::gse_status(state).map(|mut observation| {
            observation["sequence_progress"] = progress::envelope(state);
            observation
        });
    }
    let state = state.clone();
    let flight_state = *state.state.lock().unwrap();
    let prelaunch = prelaunch_flight_state(flight_state);
    let interlock = interlock(&state, &state.action_policy_snapshot());
    let status = {
        let rt = state.gse.lock().unwrap();
        let sampled_now = rt.now();
        rt.presentation_status_at(sampled_now, prelaunch, interlock)
    };
    let mut response = serde_json::to_value(status).expect("GSE status is serializable");
    let mode = crate::station_mode::snapshot();
    response["operating_mode"] = serde_json::to_value(&mode).expect("mode serializable");
    response["request_gate"] = serde_json::json!({
        "hitl_mode": crate::runtime_mode::is_hitl(),
        "flight_state": flight_state,
        "prelaunch": prelaunch,
        "button_interlock_satisfied": interlock,
    });
    response["dry_self_test_confirmed"] = serde_json::json!(
        state
            .gse
            .lock()
            .unwrap()
            .engine
            .config
            .dry_self_test_confirmed
    );
    response["configuration_error"] =
        serde_json::json!(state.gse.lock().unwrap().engine.config.validate().err());
    response["physical_panel"] = crate::gpio_panel::panel_indicators(&state);
    if !crate::runtime_mode::is_hitl() {
        let rt = state.gse.lock().unwrap();
        response["qualification"] =
            serde_json::to_value(&rt.operational.saved.qualification).unwrap();
        response["mission_stage"] =
            serde_json::to_value(rt.operational.saved.qualification.stage()).unwrap();
        response["topology_stable"] = serde_json::json!(rt.operational.topology_stable);
        response["storage_error"] = serde_json::json!(rt.operational.persist_error);
        response["automatic_abort_claimed"] =
            serde_json::json!(rt.operational.saved.automatic_abort_claimed);
        response["launch_queued"] = serde_json::json!(rt.operational.qd.queued());
        response["qd"] = serde_json::json!(format!("{:?}", rt.operational.qd.status(rt.now())));
    }
    if crate::runtime_mode::is_hitl() {
        let interlocked = self::interlock(&state, &state.action_policy_snapshot());
        let rt = state.gse.lock().unwrap();
        let blocker = hitl_nitrogen_override_blocker(&rt, interlocked, rt.now());
        response["nitrogen_override"] = serde_json::json!({
            "active": rt.engine.status.nitrogen_overridden,
            "available": blocker.is_none() && !rt.engine.status.nitrogen_overridden,
            "blocked_reason": blocker,
        });
    }
    turbocharge::decorate_status(&state, &mut response);
    let vb_connected = state
        .network_health
        .lock()
        .unwrap()
        .connected_for(
            crate::types::Board::ValveBoard.sender_id(),
            std::time::Instant::now(),
        )
        .is_some();
    overpressure::decorate_status(&state.gse.lock().unwrap(), vb_connected, &mut response);
    auto_vent::decorate_status(&state.gse.lock().unwrap(), &mut response);
    response["fill_mass_limit"] = mass_lock::status(&state.gse.lock().unwrap());
    response["valve_reports"] = serde_json::to_value(crate::valve_report_health::status(&state))
        .expect("valve report health serializable");
    response["sequence_progress"] = progress::envelope(&state);
    response["cold_flow"] =
        serde_json::to_value(cold_flow::status(&state)).expect("Cold-flow status serializable");
    response["fill_dump_test"] = fill_dump::status(&state);
    Some(response)
}
