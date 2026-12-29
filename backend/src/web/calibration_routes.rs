//! Load-cell, chamber PT, MCP reference and zero-capture calibration routes.

use super::*;

#[derive(Deserialize)]
pub(super) struct CaptureLoadcellPointReq {
    pub(super) sensor_id: String,
    /// KG1000/KG50: ADC-pin volts (the `raw` name is kept for the wire API).
    #[serde(alias = "volts")]
    pub(super) raw: f32,
    /// When the client started averaging (station ms); default: the last
    /// over_range::CAPTURE_LOOKBACK_MS.
    #[serde(default)]
    pub(super) capture_started_ms: Option<i64>,
    /// Calibration revision the client loaded (`check_base`).
    #[serde(default)]
    pub(super) revision: Option<u64>,
    /// MCP3564R reference (V) of the calibration the client loaded: the
    /// reference its reading is in. Required for KG1000/KG50.
    #[serde(default)]
    pub(super) mcp_vref_v: Option<f32>,
}
/// Refuses a zero/span capture when its sensor was over range while the
/// client averaged it: the client sees those samples as null and would
/// average only the rest, so the station checks its own recent rows.
pub(super) fn capture_over_range_refusal(
    state: &AppState,
    sensor: &str,
    started_ms: Option<i64>,
) -> Option<Response> {
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let since = started_ms
        .filter(|start| *start <= now)
        .unwrap_or(now - crate::over_range::CAPTURE_LOOKBACK_MS);
    let n = crate::over_range::count_in(
        state.recent_telemetry_cache.lock().unwrap().iter(),
        sensor,
        since,
    );
    (n > 0).then(|| {
        (
            StatusCode::CONFLICT,
            crate::over_range::capture_refusal(sensor, n),
        )
            .into_response()
    })
}
/// HTTP status for a refused calibration write.
pub(crate) fn calibration_refusal_response(refusal: loadcell::UpdateRefusal) -> Response {
    let status = match &refusal {
        loadcell::UpdateRefusal::RevisionRequired(_) => StatusCode::PRECONDITION_REQUIRED,
        loadcell::UpdateRefusal::ReferenceRequired(_) => StatusCode::UNPROCESSABLE_ENTITY,
        loadcell::UpdateRefusal::Stale(_) | loadcell::UpdateRefusal::Rejected(_) => {
            StatusCode::CONFLICT
        }
    };
    (status, refusal.message().to_string()).into_response()
}
/// Refuses a capture whose samples (from `since_ms`, station ms) include any
/// taken before the station's MCP3564R reference last changed: those volts are
/// in the previous reference.
pub(super) fn capture_reference_refusal(
    cfg: &loadcell::LoadcellCalibrationFile,
    since_ms: i64,
) -> Option<Response> {
    let changed = i64::try_from(cfg.mcp_vref_changed_ms).unwrap_or(i64::MAX);
    (changed > since_ms).then(|| {
        (
            StatusCode::CONFLICT,
            format!(
                "The DAQ MCP3564R reference changed to {} V while these samples were taken. Nothing was saved: capture again.",
                cfg.mcp_vref_v
            ),
        )
            .into_response()
    })
}
/// Start of a client capture's samples, as `capture_over_range_refusal` reads it.
pub(super) fn capture_since_ms(started_ms: Option<i64>) -> i64 {
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    started_ms
        .filter(|start| *start <= now)
        .unwrap_or(now - crate::over_range::CAPTURE_LOOKBACK_MS)
}
#[derive(Deserialize)]
pub(super) struct CaptureLoadcellSpanReq {
    pub(super) sensor_id: String,
    /// KG1000/KG50: ADC-pin volts (the `raw` name is kept for the wire API).
    #[serde(alias = "volts")]
    pub(super) raw: f32,
    pub(super) known_kg: f32,
    #[serde(default)]
    pub(super) capture_started_ms: Option<i64>,
    #[serde(default)]
    pub(super) revision: Option<u64>,
    #[serde(default)]
    pub(super) mcp_vref_v: Option<f32>,
}
#[derive(Deserialize)]
pub(super) struct RefitLoadcellReq {}
#[derive(Serialize)]
struct CalibrationReadback {
    #[serde(flatten)]
    calibration: loadcell::LoadcellCalibrationFile,
    kg1000_profile_status: StoredInputStatus,
}

#[derive(Serialize)]
struct StoredInputStatus {
    legacy_channel: &'static str,
    legacy_input: &'static str,
    selector_supported: bool,
    /// The input the DAQ's current reports prove it scans, when they agree
    /// with the selection (`kg1000_input`); null otherwise.
    confirmed_input: Option<loadcell::Kg1000Input>,
    /// The selected input has no calibration yet (after a switch).
    needs_calibration: bool,
    has_local_archive: bool,
}

/// Returns the saved calibration and the source identity this station can attest to.
pub(super) async fn get_loadcell_calibration(
    State(state): State<Arc<AppState>>,
    _headers: HeaderMap,
) -> impl IntoResponse {
    let calibration = state.loadcell_calibration.lock().unwrap().clone();
    Json(CalibrationReadback {
        kg1000_profile_status: StoredInputStatus {
            legacy_channel: "ch1",
            legacy_input: "amp1",
            selector_supported: true,
            confirmed_input: {
                let status = state.kg1000_input_sync.status(calibration.kg1000_input);
                (status.state == crate::kg50_input_sync::SyncState::Synced)
                    .then_some(calibration.kg1000_input)
            },
            needs_calibration: loadcell::kg1000_needs_calibration(&calibration),
            has_local_archive: calibration.has_local_kg1000_archive(),
        },
        calibration,
    })
    .into_response()
}
pub(crate) fn publish_daq_calibration(
    state: &AppState,
    calibration: &loadcell::LoadcellCalibrationFile,
) -> Result<(), String> {
    let router = state
        .topology_router
        .get()
        .ok_or_else(|| "SEDSNet router is not ready".to_string())?;
    crate::network_variables::set_daq_calibration(router, calibration)
        .map_err(|error| format!("publish DAQ calibration: {error}"))
}
/// 409 for an operator request refused because recovery admission is
/// closed or moved on, naming why and what the operator can do about it.
pub(crate) fn admission_refused(state: &AppState, action: &str) -> axum::response::Response {
    (
        StatusCode::CONFLICT,
        crate::board_recovery::coordinator::admission_closed_message(state, action),
    )
        .into_response()
}
/// Saves only the explicitly selected channel; unscoped snapshot replacement
/// is rejected by deserialization, including requests from older frontends.
pub(super) async fn set_loadcell_calibration(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(update): Json<loadcell::CalibrationUpdate>,
) -> axum::response::Response {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if !principal_can_edit_calibration(&principal) {
        return calibration_edit_forbidden_response();
    }
    // A station setting, as the input selections: no Actions admission, but
    // refused during a fill/launch sequence or outside the ground states.
    if let Some(refusal) = input_change_refusal(&state, "Saving the calibration") {
        return refusal;
    }
    let cfg = {
        let fill_mass_hold = crate::gse::kg50_guard::tank_may_hold_now(&state);
        let mut current = state.loadcell_calibration.lock().unwrap();
        let mut cfg = match loadcell::merge_channel_update(&current, &update) {
            Ok(cfg) => cfg,
            Err(refusal) => return calibration_refusal_response(refusal),
        };
        // The fill mass limit reads the 50 kg cell: never re-zero or
        // re-calibrate it while the tank may hold nitrous.
        if let Some(reason) = crate::gse::kg50_guard::refusal(fill_mass_hold, &current, &cfg) {
            return (StatusCode::CONFLICT, reason).into_response();
        }
        if let Err(err) = loadcell::save(&mut cfg) {
            return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response();
        }
        *current = cfg.clone();
        cfg
    };
    if let Err(err) = publish_daq_calibration(&state, &cfg) {
        return (StatusCode::SERVICE_UNAVAILABLE, err).into_response();
    }
    state.broadcast_fill_targets_snapshot();
    Json(cfg).into_response()
}
/// The safety refusal for a station input setting (load-cell inputs, chamber
/// PT). Fails closed: refused while a fill/launch sequence is active, while the
/// last Valve Board report named an active sequence but has gone stale (its
/// state is unknown), and outside Startup, Idle, Landed and Recovery (fill
/// phases, armed, flight, abort). Recording and zero capture refusals stay
/// with each handler. Operator admission (the Actions lock of an unfinished
/// board recovery) does not apply.
pub(super) fn input_change_refusal(
    state: &AppState,
    action: &str,
) -> Option<axum::response::Response> {
    use crate::types::FlightState;
    let refuse = |reason: String| {
        Some(
            (
                StatusCode::CONFLICT,
                format!("{action} is refused: {reason}"),
            )
                .into_response(),
        )
    };
    let flight = state.local_flight_state_snapshot();
    if !matches!(
        flight,
        FlightState::Startup | FlightState::Idle | FlightState::Landed | FlightState::Recovery
    ) {
        return refuse(format!(
            "the station is in {flight:?}; input settings change only in Startup, Idle, Landed or Recovery."
        ));
    }
    match state.operator_queue.fill_launch_activity() {
        Some(true) => refuse("a fill/launch sequence is active.".into()),
        None if state.operator_queue.fill_launch_last_reported_active() => refuse(
            "the fill/launch sequence state is unknown (the last Valve Board report said a sequence was active and is no longer current)."
                .into(),
        ),
        _ => None,
    }
}
#[derive(serde::Deserialize)]
pub(super) struct Kg50InputRequest {
    pub(super) input: loadcell::Kg50Input,
}
#[derive(serde::Deserialize)]
pub(super) struct Kg1000InputRequest {
    pub(super) input: loadcell::Kg1000Input,
}
#[derive(serde::Deserialize, serde::Serialize)]
pub(super) struct ChamberPtRequest {
    pub(super) installed: bool,
}
/// Whether a chamber pressure transducer is connected to the DAQ (P4).
pub(super) async fn get_chamber_pt(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let installed = state
        .loadcell_calibration
        .lock()
        .unwrap()
        .chamber_pt_installed;
    Json(ChamberPtRequest { installed }).into_response()
}
/// Station setting, saved with the calibration file. Not installed: the
/// chamber reads "not installed" instead of 0 psig and the DAQ's chamber
/// no-signal fault is neither listed nor announced. Nothing is sent to the
/// DAQ: an absent 0-5 V transducer and a vented one read the same there.
pub(super) async fn set_chamber_pt(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ChamberPtRequest>,
) -> axum::response::Response {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !principal_can_edit_calibration(&principal) {
        return calibration_edit_forbidden_response();
    }
    // A station input setting, not an operator action: it needs only the
    // calibration permission, also while board recovery keeps Actions closed.
    if let Some(refusal) = input_change_refusal(&state, "Changing the chamber PT setting") {
        return refusal;
    }
    {
        let mut current = state.loadcell_calibration.lock().unwrap();
        if current.chamber_pt_installed != req.installed {
            let mut cfg = current.clone();
            cfg.chamber_pt_installed = req.installed;
            if let Err(err) = loadcell::save(&mut cfg) {
                return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response();
            }
            *current = cfg;
        }
    }
    state
        .network_health
        .lock()
        .unwrap()
        .set_chamber_pt_installed(req.installed);
    Json(ChamberPtRequest {
        installed: req.installed,
    })
    .into_response()
}
#[derive(serde::Deserialize)]
pub(super) struct McpReferenceRequest {
    pub(super) mcp_vref_v: f32,
    /// Replaces the note when present (empty clears it); omitted keeps it.
    #[serde(default)]
    pub(super) note: Option<String>,
}
#[derive(serde::Serialize)]
pub(super) struct McpReferenceReply {
    pub(super) mcp_vref_v: f32,
    pub(super) mcp_vref_note: String,
    pub(super) nominal_v: f32,
    pub(super) min_v: f32,
    pub(super) max_v: f32,
    /// Why sending DAQ_MCP_REFERENCE and the converted calibrations failed
    /// (saved anyway; board config sync re-sends them).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) send_error: Option<String>,
}
pub(super) fn mcp_reference_reply(
    cfg: &loadcell::LoadcellCalibrationFile,
    send_error: Option<String>,
) -> McpReferenceReply {
    use loadcell::mcp_reference::*;
    McpReferenceReply {
        mcp_vref_v: cfg.mcp_vref_v,
        mcp_vref_note: cfg.mcp_vref_note.clone(),
        nominal_v: NOMINAL_MCP_VREF_V,
        min_v: MIN_MCP_VREF_V,
        max_v: MAX_MCP_VREF_V,
        send_error,
    }
}
/// The station's DAQ MCP3564R reference (V) and its note.
pub(super) async fn get_mcp_reference(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(mcp_reference_reply(
        &state.loadcell_calibration.lock().unwrap(),
        None,
    ))
    .into_response()
}
/// Station DAQ setting, saved with the calibration file and sent as
/// DAQ_MCP_REFERENCE. A change converts every load-cell calibration to the new
/// reference (kg for the same ADC code is unchanged) and re-sends them.
pub(super) async fn set_mcp_reference(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<McpReferenceRequest>,
) -> axum::response::Response {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !principal_can_edit_calibration(&principal) {
        return calibration_edit_forbidden_response();
    }
    if let Err(err) = loadcell::mcp_reference::validate(req.mcp_vref_v) {
        return (StatusCode::BAD_REQUEST, err).into_response();
    }
    let note = req.note.map(|n| n.trim().to_string());
    if note
        .as_ref()
        .is_some_and(|n| n.len() > loadcell::mcp_reference::MAX_NOTE_LEN)
    {
        return (StatusCode::BAD_REQUEST, "Reference note is too long").into_response();
    }
    // A station setting, not an operator action: calibration edit permission
    // only, also while board recovery keeps Actions closed. Refused during a
    // fill/launch sequence, a zero capture or a recording (below).
    if let Some(refusal) = input_change_refusal(&state, "Changing the DAQ reference") {
        return refusal;
    }
    if state.loadcell_calibration.lock().unwrap().mcp_vref_v != req.mcp_vref_v {
        if state.loadcell_processing.status().running {
            return (
                StatusCode::CONFLICT,
                "Stop the zero capture before changing the DAQ reference",
            )
                .into_response();
        }
        if state
            .recording_status_snapshot()
            .blocks_physical_input_change()
        {
            return (
                StatusCode::CONFLICT,
                "Stop recording before changing the DAQ reference",
            )
                .into_response();
        }
    }
    // Compare, convert, save and replace under one lock so a concurrent
    // calibration write is neither lost nor given the same revision.
    let (cfg, changed) = {
        let fill_mass_hold = crate::gse::kg50_guard::tank_may_hold_now(&state);
        let mut current = state.loadcell_calibration.lock().unwrap();
        let mut cfg = current.clone();
        let changed = cfg.mcp_vref_v != req.mcp_vref_v;
        if changed {
            if let Err(err) = loadcell::mcp_reference::set_reference(&mut cfg, req.mcp_vref_v) {
                return (StatusCode::BAD_REQUEST, err).into_response();
            }
            cfg.mcp_vref_changed_ms = crate::telemetry_task::get_current_timestamp_ms()
                .max(cfg.mcp_vref_changed_ms.saturating_add(1));
        }
        let note = note.unwrap_or_else(|| cfg.mcp_vref_note.clone());
        if changed || cfg.mcp_vref_note != note {
            cfg.mcp_vref_note = note;
            // The fill mass limit reads the 50 kg cell: never re-zero or
            // re-calibrate it while the tank may hold nitrous.
            if let Some(reason) = crate::gse::kg50_guard::refusal(fill_mass_hold, &current, &cfg) {
                return (StatusCode::CONFLICT, reason).into_response();
            }
            if let Err(err) = loadcell::save(&mut cfg) {
                return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response();
            }
            *current = cfg.clone();
        }
        (cfg, changed)
    };
    if changed {
        log::info!(
            "DAQ MCP3564R reference set to {} V; load-cell calibrations converted",
            cfg.mcp_vref_v
        );
        state.clear_kg50_samples();
        state.gse.lock().unwrap().observe_mass(None);
        state.broadcast_fill_targets_snapshot();
    }
    let send_error = publish_daq_calibration(&state, &cfg).err();
    if let Some(error) = &send_error {
        log::warn!("sending the DAQ reference: {error}");
    }
    Json(mcp_reference_reply(&cfg, send_error)).into_response()
}
/// Every DAQ load-cell input setting with its choices and current status,
/// so the app renders one control per setting (`loadcell::input_settings`).
pub(super) async fn get_loadcell_inputs(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let (kg50, kg1000) = {
        let cfg = state.loadcell_calibration.lock().unwrap();
        (cfg.kg50_input, cfg.kg1000_input)
    };
    let kg50 = serde_json::to_value(state.kg50_input_sync.status(kg50)).unwrap_or_default();
    let kg1000 = serde_json::to_value(state.kg1000_input_sync.status(kg1000)).unwrap_or_default();
    Json(serde_json::json!({ "inputs": loadcell::input_settings(kg50, kg1000) })).into_response()
}
/// The operator's selection against what the DAQ is reporting right now.
pub(super) async fn get_kg50_input_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let selected = state.loadcell_calibration.lock().unwrap().kg50_input;
    Json(state.kg50_input_sync.status(selected)).into_response()
}
/// The selection is durable once saved. A send the SDK refuses here is retried
/// from the board's next report, so it does not fail the operator's request.
pub(super) fn publish_kg50_input(state: &AppState, cfg: &loadcell::LoadcellCalibrationFile) {
    state.kg50_input_sync.note_selected();
    if let Err(error) = publish_daq_calibration(state, cfg) {
        log::warn!("sending DAQ 50 kg input: {error}");
    }
}
pub(super) async fn set_kg50_input(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Kg50InputRequest>,
) -> axum::response::Response {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !principal_can_edit_calibration(&principal) {
        return calibration_edit_forbidden_response();
    }
    // A station input setting, not an operator action: it needs only the
    // calibration permission, also while board recovery keeps Actions closed.
    if let Some(refusal) = input_change_refusal(&state, "Changing the 50 kg input") {
        return refusal;
    }
    if state.loadcell_processing.status().running {
        return (
            StatusCode::CONFLICT,
            "Stop the zero capture before changing input",
        )
            .into_response();
    }
    if state
        .recording_status_snapshot()
        .blocks_physical_input_change()
    {
        return (
            StatusCode::CONFLICT,
            "Stop recording before changing the physical load-cell input",
        )
            .into_response();
    }
    let cfg = {
        let fill_mass_hold = crate::gse::kg50_guard::tank_may_hold_now(&state);
        let mut current = state.loadcell_calibration.lock().unwrap();
        let mut cfg = current.clone();
        if cfg.kg50_input == req.input {
            drop(current);
            publish_kg50_input(&state, &cfg);
            return Json(cfg).into_response();
        }
        loadcell::switch_kg50_input(&mut cfg, req.input);
        cfg.kg50_input_stamp_ms = crate::telemetry_task::get_current_timestamp_ms()
            .max(cfg.kg50_input_stamp_ms.saturating_add(1));
        // The fill mass limit reads the 50 kg cell: never re-zero or
        // re-calibrate it while the tank may hold nitrous.
        if let Some(reason) = crate::gse::kg50_guard::refusal(fill_mass_hold, &current, &cfg) {
            return (StatusCode::CONFLICT, reason).into_response();
        }
        if let Err(err) = loadcell::save(&mut cfg) {
            return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response();
        }
        *current = cfg.clone();
        cfg
    };
    state.clear_kg50_samples();
    state.gse.lock().unwrap().observe_mass(None);
    publish_kg50_input(&state, &cfg);
    Json(cfg).into_response()
}
/// The 1000 kg input selection against what the DAQ is reporting right now.
pub(super) async fn get_kg1000_input_status(
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    let selected = state.loadcell_calibration.lock().unwrap().kg1000_input;
    Json(state.kg1000_input_sync.status(selected)).into_response()
}
pub(super) fn publish_kg1000_input(state: &AppState, cfg: &loadcell::LoadcellCalibrationFile) {
    state.kg1000_input_sync.note_selected();
    if let Err(error) = publish_daq_calibration(state, cfg) {
        log::warn!("sending DAQ 1000 kg input: {error}");
    }
}
/// Selects the DAQ's 1000 kg input (AMP1 or P5 differential), as
/// `set_kg50_input` does for the 50 kg input. Switching swaps in that input's
/// own KG1000 calibration; an input never calibrated needs calibration.
pub(super) async fn set_kg1000_input(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Kg1000InputRequest>,
) -> axum::response::Response {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !principal_can_edit_calibration(&principal) {
        return calibration_edit_forbidden_response();
    }
    // A station input setting, not an operator action: it needs only the
    // calibration permission, also while board recovery keeps Actions closed.
    if let Some(refusal) = input_change_refusal(&state, "Changing the 1000 kg input") {
        return refusal;
    }
    if state.loadcell_processing.status().running {
        return (
            StatusCode::CONFLICT,
            "Stop the zero capture before changing input",
        )
            .into_response();
    }
    if state
        .recording_status_snapshot()
        .blocks_physical_input_change()
    {
        return (
            StatusCode::CONFLICT,
            "Stop recording before changing the physical load-cell input",
        )
            .into_response();
    }
    let cfg = {
        let mut current = state.loadcell_calibration.lock().unwrap();
        let mut cfg = current.clone();
        if cfg.kg1000_input == req.input {
            drop(current);
            publish_kg1000_input(&state, &cfg);
            return Json(cfg).into_response();
        }
        loadcell::switch_kg1000_input(&mut cfg, req.input);
        cfg.kg1000_input_stamp_ms = crate::telemetry_task::get_current_timestamp_ms()
            .max(cfg.kg1000_input_stamp_ms.saturating_add(1));
        if let Err(err) = loadcell::save(&mut cfg) {
            return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response();
        }
        *current = cfg.clone();
        cfg
    };
    state.clear_kg1000_samples();
    state.gse.lock().unwrap().observe_mass(None);
    publish_kg1000_input(&state, &cfg);
    Json(cfg).into_response()
}
/// Captures a zero point for the selected loadcell sensor.
pub(super) async fn capture_loadcell_zero(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CaptureLoadcellPointReq>,
) -> impl IntoResponse {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if !principal_can_edit_calibration(&principal) {
        return calibration_edit_forbidden_response();
    }
    let Some(_claim) = crate::gse::claim_operator_dispatch(&state, admission_generation) else {
        return admission_refused(&state, "Capturing the zero point");
    };
    if let Some(refusal) =
        capture_over_range_refusal(&state, &req.sensor_id, req.capture_started_ms)
    {
        return refusal;
    }
    let updated = {
        let fill_mass_hold = crate::gse::kg50_guard::tank_may_hold_now(&state);
        let mut current = state.loadcell_calibration.lock().unwrap();
        if let Err(refusal) = loadcell::check_base(
            &current,
            req.revision,
            req.mcp_vref_v,
            loadcell::uses_mcp_reference(&req.sensor_id),
        ) {
            return calibration_refusal_response(refusal);
        }
        if let Some(refusal) =
            capture_reference_refusal(&current, capture_since_ms(req.capture_started_ms))
        {
            return refusal;
        }
        let mut cfg = current.clone();
        let temperature = loadcell::recent_adc_temperature(
            state.recent_telemetry_cache.lock().unwrap().iter(),
            "DAQ",
            time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64 / 1_000_000,
        );
        let Some(raw) =
            loadcell::temperature_corrected_raw(&cfg, &req.sensor_id, req.raw, temperature)
        else {
            return (
                StatusCode::BAD_REQUEST,
                "Fresh ADC temperature and finite raw input required",
            )
                .into_response();
        };
        loadcell::record_capture_temperature(&mut cfg, &req.sensor_id, 0.0, req.raw, temperature);
        loadcell::capture_zero(&mut cfg, &req.sensor_id, raw);
        // The fill mass limit reads the 50 kg cell: never re-zero or
        // re-calibrate it while the tank may hold nitrous.
        if let Some(reason) = crate::gse::kg50_guard::refusal(fill_mass_hold, &current, &cfg) {
            return (StatusCode::CONFLICT, reason).into_response();
        }
        if let Err(err) = loadcell::save(&mut cfg) {
            return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response();
        }
        *current = cfg.clone();
        cfg
    };
    if let Err(err) = publish_daq_calibration(&state, &updated) {
        return (StatusCode::SERVICE_UNAVAILABLE, err).into_response();
    }
    state.broadcast_fill_targets_snapshot();
    Json(updated).into_response()
}
/// Captures a known-mass span point for the selected loadcell sensor.
pub(super) async fn capture_loadcell_span(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CaptureLoadcellSpanReq>,
) -> impl IntoResponse {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if !principal_can_edit_calibration(&principal) {
        return calibration_edit_forbidden_response();
    }
    let Some(_claim) = crate::gse::claim_operator_dispatch(&state, admission_generation) else {
        return admission_refused(&state, "Capturing the span point");
    };
    if let Some(refusal) =
        capture_over_range_refusal(&state, &req.sensor_id, req.capture_started_ms)
    {
        return refusal;
    }
    let updated = {
        let fill_mass_hold = crate::gse::kg50_guard::tank_may_hold_now(&state);
        let mut current = state.loadcell_calibration.lock().unwrap();
        if let Err(refusal) = loadcell::check_base(
            &current,
            req.revision,
            req.mcp_vref_v,
            loadcell::uses_mcp_reference(&req.sensor_id),
        ) {
            return calibration_refusal_response(refusal);
        }
        if let Some(refusal) =
            capture_reference_refusal(&current, capture_since_ms(req.capture_started_ms))
        {
            return refusal;
        }
        let mut cfg = current.clone();
        let temperature = loadcell::recent_adc_temperature(
            state.recent_telemetry_cache.lock().unwrap().iter(),
            "DAQ",
            time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64 / 1_000_000,
        );
        let Some(raw) =
            loadcell::temperature_corrected_raw(&cfg, &req.sensor_id, req.raw, temperature)
        else {
            return (
                StatusCode::BAD_REQUEST,
                "Fresh ADC temperature and finite raw input required",
            )
                .into_response();
        };
        loadcell::record_capture_temperature(
            &mut cfg,
            &req.sensor_id,
            req.known_kg,
            req.raw,
            temperature,
        );
        loadcell::capture_span(&mut cfg, &req.sensor_id, raw, req.known_kg);
        // The fill mass limit reads the 50 kg cell: never re-zero or
        // re-calibrate it while the tank may hold nitrous.
        if let Some(reason) = crate::gse::kg50_guard::refusal(fill_mass_hold, &current, &cfg) {
            return (StatusCode::CONFLICT, reason).into_response();
        }
        if let Err(err) = loadcell::save(&mut cfg) {
            return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response();
        }
        *current = cfg.clone();
        cfg
    };
    if let Err(err) = publish_daq_calibration(&state, &updated) {
        return (StatusCode::SERVICE_UNAVAILABLE, err).into_response();
    }
    state.broadcast_fill_targets_snapshot();
    Json(updated).into_response()
}
/// Compatibility stub: the editor refits locally and saves through
/// `POST /api/calibration`. This writes nothing (the revision does not move)
/// and returns the current calibration.
pub(super) async fn refit_loadcell_channel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<RefitLoadcellReq>,
) -> impl IntoResponse {
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if !principal_can_edit_calibration(&principal) {
        return calibration_edit_forbidden_response();
    }
    let _ = req;
    Json(state.loadcell_calibration.lock().unwrap().clone()).into_response()
}
#[derive(Deserialize)]
pub(super) struct ThermalZeroReq {
    pub(super) sensor_id: String,
}
pub(super) async fn thermal_settling_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Query(req): axum::extract::Query<ThermalZeroReq>,
) -> axum::response::Response {
    if let Err(e) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return e;
    }
    if !matches!(req.sensor_id.as_str(), "KG1000" | "KG50") {
        return (StatusCode::BAD_REQUEST, "Select KG1000 or KG50").into_response();
    }
    let now = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let rows = state.recent_telemetry_snapshot();
    let cfg = state.loadcell_calibration.lock().unwrap().clone();
    Json(crate::thermal_settling::from_rows(
        &rows,
        &cfg,
        &req.sensor_id,
        now,
    ))
    .into_response()
}
pub(super) async fn capture_thermal_zero(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<ThermalZeroReq>,
) -> axum::response::Response {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let principal = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    if !principal_can_edit_calibration(&principal) {
        return calibration_edit_forbidden_response();
    }
    let Some(_claim) = crate::gse::claim_operator_dispatch(&state, admission_generation) else {
        return admission_refused(&state, "Capturing the thermal zero");
    };
    if !matches!(req.sensor_id.as_str(), "KG1000" | "KG50") {
        return (StatusCode::BAD_REQUEST, "Select KG1000 or KG50").into_response();
    }
    let now = (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
    let rows = state.recent_telemetry_snapshot();
    let calibration = state.loadcell_calibration.lock().unwrap().clone();
    // The settling window (thermal_settling::from_rows, 132 s) must hold no
    // over-range sample; such a sample also restarts the window.
    let over = crate::over_range::count_in(rows.iter(), &req.sensor_id, now - 132_000);
    if over > 0 {
        return (
            StatusCode::CONFLICT,
            crate::over_range::capture_refusal(&req.sensor_id, over),
        )
            .into_response();
    }
    let settling = crate::thermal_settling::from_rows(&rows, &calibration, &req.sensor_id, now);
    if !settling.ready {
        return (StatusCode::CONFLICT, settling.message).into_response();
    }
    let raw = settling.raw.unwrap() as f32;
    let temperature = settling.temperature_c.unwrap() as f32;
    let updated = {
        let fill_mass_hold = crate::gse::kg50_guard::tank_may_hold_now(&state);
        let mut slot = state.loadcell_calibration.lock().unwrap();
        let check = crate::thermal_settling::from_rows(&rows, &slot, &req.sensor_id, now);
        if !check.ready {
            return (StatusCode::CONFLICT, check.message).into_response();
        }
        // The settling window's volts must all be in the current reference.
        if let Some(refusal) = capture_reference_refusal(&slot, now - 132_000) {
            return refusal;
        }
        let mut cfg = slot.clone();
        if let Err(err) = loadcell::capture_thermal_zero(&mut cfg, &req.sensor_id, raw, temperature)
        {
            return (StatusCode::BAD_REQUEST, err).into_response();
        }
        // The fill mass limit reads the 50 kg cell: never re-zero or
        // re-calibrate it while the tank may hold nitrous.
        if let Some(reason) = crate::gse::kg50_guard::refusal(fill_mass_hold, &slot, &cfg) {
            return (StatusCode::CONFLICT, reason).into_response();
        }
        if let Err(err) = loadcell::save(&mut cfg) {
            return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response();
        }
        *slot = cfg.clone();
        cfg
    };
    if let Err(err) = publish_daq_calibration(&state, &updated) {
        return (StatusCode::SERVICE_UNAVAILABLE, err).into_response();
    }
    Json(updated).into_response()
}
#[derive(Deserialize)]
pub(super) struct LongZeroStart {
    pub(super) sensor_id: String,
    pub(super) duration_s: u64,
    pub(super) known_zero: bool,
}
#[derive(Deserialize)]
pub(super) struct LongZeroId {
    pub(super) session_id: String,
}
#[derive(Deserialize)]
pub(super) struct LongZeroApply {
    pub(super) session_id: String,
    pub(super) apply_thermal: bool,
    pub(super) tau_ms: f32,
}
pub(super) async fn long_zero_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(e) = authorize_headers(&state, &headers, Permission::ViewData).await {
        return e;
    }
    Json(state.loadcell_processing.status()).into_response()
}
pub(super) async fn long_zero_start(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<LongZeroStart>,
) -> axum::response::Response {
    let p = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(e) => return e,
    };
    if !principal_can_edit_calibration(&p) {
        return calibration_edit_forbidden_response();
    }
    match state.loadcell_processing.start_calibrated(
        &req.sensor_id,
        req.duration_s,
        req.known_zero,
        state.loadcell_calibration.lock().unwrap().clone(),
    ) {
        Ok(s) => Json(s).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}
pub(super) async fn long_zero_stop(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<LongZeroId>,
) -> axum::response::Response {
    let p = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(e) => return e,
    };
    if !principal_can_edit_calibration(&p) {
        return calibration_edit_forbidden_response();
    }
    match state.loadcell_processing.stop(&req.session_id) {
        Ok(()) => Json(state.loadcell_processing.status()).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}
pub(super) async fn long_zero_apply(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<LongZeroApply>,
) -> axum::response::Response {
    let admission_generation = crate::gse::capture_operator_origin(&state).unwrap_or(0);
    let p = match authorize_headers(&state, &headers, Permission::ViewData).await {
        Ok(p) => p,
        Err(e) => return e,
    };
    if !principal_can_edit_calibration(&p) {
        return calibration_edit_forbidden_response();
    }
    let Some(_claim) = crate::gse::claim_operator_dispatch(&state, admission_generation) else {
        return admission_refused(&state, "Applying the long zero");
    };
    let updated = {
        let fill_mass_hold = crate::gse::kg50_guard::tank_may_hold_now(&state);
        let mut slot = state.loadcell_calibration.lock().unwrap();
        if let Some(captured) = state
            .loadcell_processing
            .captured_mcp_vref_v(&req.session_id)
            && captured != slot.mcp_vref_v
        {
            return (
                StatusCode::CONFLICT,
                crate::loadcell_zero::reference_changed_message(captured, slot.mcp_vref_v),
            )
                .into_response();
        }
        let mut cfg = slot.clone();
        if let Err(e) = state.loadcell_processing.apply(
            &req.session_id,
            &mut cfg,
            req.apply_thermal,
            req.tau_ms,
        ) {
            return (StatusCode::BAD_REQUEST, e).into_response();
        }
        // The fill mass limit reads the 50 kg cell: never re-zero or
        // re-calibrate it while the tank may hold nitrous.
        if let Some(reason) = crate::gse::kg50_guard::refusal(fill_mass_hold, &slot, &cfg) {
            return (StatusCode::CONFLICT, reason).into_response();
        }
        if let Err(e) = loadcell::save(&mut cfg) {
            return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
        }
        *slot = cfg.clone();
        cfg
    };
    if let Err(e) = publish_daq_calibration(&state, &updated) {
        return (StatusCode::SERVICE_UNAVAILABLE, e).into_response();
    }
    state.broadcast_fill_targets_snapshot();
    Json(updated).into_response()
}

#[cfg(test)]
mod archived_input_readback_tests {
    use super::*;

    async fn readback(state: &Arc<AppState>, headers: &HeaderMap) -> serde_json::Value {
        let response = get_loadcell_calibration(State(state.clone()), headers.clone())
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn kg1000_archive_readback_distinguishes_saved_profiles_from_a_confirmed_input() {
        let (directory, state, _unused_commands, headers) =
            command_dispatch_tests::preauth_fixture().await;
        let marker = "synthetic-private-operator-note";
        let cfg: loadcell::LoadcellCalibrationFile = serde_json::from_value(serde_json::json!({
            "kg1000_input_profiles": {"p5_differential":{"private_note":marker},"future":{"extra":marker}}
        })).unwrap();
        let path = directory.0.join("synthetic-input-profiles.json");
        loadcell::save_at(&cfg, &path).unwrap();
        let persisted = std::fs::read_to_string(path).unwrap();
        assert!(persisted.contains(marker));
        *state.loadcell_calibration.lock().unwrap() = serde_json::from_str(&persisted).unwrap();
        let body = readback(&state, &headers).await;
        assert!(!body.to_string().contains(marker));
        let status = &body["kg1000_profile_status"];
        assert_eq!(status["has_local_archive"], true);
        assert_eq!(status["legacy_channel"], "ch1");
        assert_eq!(status["legacy_input"], "amp1");
        assert_eq!(status["selector_supported"], true);
        assert_eq!(
            status.get("confirmed_input"),
            Some(&serde_json::Value::Null)
        );
        assert!(body.get("kg1000_input_profiles").is_none());
        // An archive never selects an input: the selection stays AMP1.
        assert_eq!(body["kg1000_input"], "amp1");
        *state.loadcell_calibration.lock().unwrap() = loadcell::LoadcellCalibrationFile::default();
        let legacy = readback(&state, &headers).await;
        assert_eq!(legacy["kg1000_profile_status"]["has_local_archive"], false);
        assert!(legacy.get("kg1000_input_profiles").is_none());
    }
}
