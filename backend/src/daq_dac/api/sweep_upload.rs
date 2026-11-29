//! Sweeps, arbitrary uploads and previews.

use super::*;

pub(crate) async fn get_sweep(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize_read(&state, &headers).await {
        return response;
    }
    Json(sweep_view(&state)).into_response()
}
pub(crate) async fn post_sweep(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = authorize_write(&state, &headers).await {
        return response;
    }
    let request: SweepRequest = match parse(&body) {
        Ok(r) => r,
        Err(response) => return response,
    };
    let target = match check_selection(&request.target, request.channel, request.attenuation) {
        Ok(t) => t,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let steps = request.steps.unwrap_or(sweep::DEFAULT_STEPS);
    if !(2..=101).contains(&steps) {
        return json_error(StatusCode::BAD_REQUEST, "steps must be 2..101.");
    }
    let dwell_ms = request.dwell_ms.unwrap_or(sweep::DEFAULT_DWELL_MS);
    if !(100..=60_000).contains(&dwell_ms) {
        return json_error(StatusCode::BAD_REQUEST, "dwell_ms must be 100..60000.");
    }
    let model = target.model(request.attenuation, request.load_cell_polarity);
    let levels = model::sweep_levels(target, model, steps);
    let response = match request.preset.as_deref() {
        None | Some("linearity") => None,
        Some("frequency_response") => {
            // A quarter of the stream rate keeps four samples per period.
            let top = target.stream_hz / 4.0;
            let start = request.start_hz.unwrap_or(top / 50.0);
            let stop = request.stop_hz.unwrap_or(top);
            if !(start > 0.0 && stop > start && stop <= waveform::FREQ_MAX_HZ) {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "Frequency response needs 0 < start_hz < stop_hz <= 10000.",
                );
            }
            if levels.len() < 2 {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "{} has no usable DAC range with this attenuator.",
                        target.label
                    ),
                );
            }
            let (lo, hi) = (levels[0], levels[levels.len() - 1]);
            Some(sweep::Response {
                frequencies_hz: sweep::response_frequencies(start, stop, steps.min(25)),
                offset_pin_v: (lo + hi) / 2.0,
                amplitude_pin_v: 0.4 * (hi - lo),
            })
        }
        Some(other) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("Unknown sweep preset {other:?}; use linearity or frequency_response."),
            );
        }
    };
    if levels.len() < 2 {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "With k = {} the DAC reaches only {} level(s) inside {}'s range; change the attenuator or polarity.",
                fmt_num(request.attenuation),
                levels.len(),
                target.label
            ),
        );
    }
    let now = Instant::now();
    let status = super::super::daq_status(&state, now);
    if let Some(refusal) = super::super::enable_refusal(
        state.local_flight_state_snapshot(),
        status.as_ref().map(|(s, age)| (s, *age)),
    ) {
        return error_response(refusal_error(refusal));
    }
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut inner = state.daq_dac.inner.lock().unwrap();
        if inner.sweep.state == sweep::State::Running {
            return json_error(StatusCode::CONFLICT, "A DAC sweep is already running.");
        }
        inner.sweep = sweep::Ctl {
            state: sweep::State::Running,
            step: 0,
            steps: response
                .as_ref()
                .map_or(levels.len(), |r| r.frequencies_hz.len()),
            message: None,
            report: None,
            cancel: Some(cancel.clone()),
            channel: Some(request.channel),
        };
    }
    let plan = sweep::Plan {
        target,
        channel: request.channel,
        attenuation: request.attenuation,
        polarity: request.load_cell_polarity,
        levels,
        dwell: Duration::from_millis(dwell_ms),
        response,
    };
    tokio::spawn(sweep::run(state.clone(), plan, cancel));
    (StatusCode::ACCEPTED, Json(sweep_view(&state))).into_response()
}
pub(crate) async fn sweep_cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_write(&state, &headers).await {
        return response;
    }
    if let Some(cancel) = &state.daq_dac.inner.lock().unwrap().sweep.cancel {
        cancel.store(true, Ordering::Release);
    }
    (StatusCode::ACCEPTED, Json(sweep_view(&state))).into_response()
}
pub(super) fn bad_request(message: String) -> ApiError {
    (StatusCode::BAD_REQUEST, message)
}
/// The length of the verified shape on the DAQ, to reuse when it still fits.
pub(super) fn verified_shape(state: &AppState) -> Option<wire::TableStatus> {
    super::super::daq_status(state, Instant::now())
        .filter(|(_, age)| *age <= STATUS_FRESH_MS)
        .map(|(s, _)| s.table)
        .filter(|t| t.state == wire::TABLE_READY)
}
/// Sample the custom source, then either enable at once (the DAQ already
/// holds this exact shape: a pure amplitude/offset/phase/frequency change) or
/// upload it first in the background.
pub(super) fn post_arbitrary(state: &Arc<AppState>, request: ConfigRequest) -> Response {
    let Some(source) = request.custom.clone() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "An arbitrary waveform needs a custom source (expression, values or WAV).",
        );
    };
    let on_daq = verified_shape(state);
    let table = match custom::build(&source, request.frequency_hz, on_daq.map(|t| t.len)) {
        Ok(t) => t,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    let mut slim = request.clone();
    slim.custom = Some(source.slim());
    slim.frequency_hz = Some(table.frequency_hz);
    let (_, clamped) = match super::super::plan_arbitrary(&slim, &table, 1) {
        Ok(p) => p,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    if on_daq.is_some_and(|t| t.len == table.samples && t.crc == table.shape_crc) {
        state.daq_dac.inner.lock().unwrap().shape = Some((table.shape_crc, table.shape.clone()));
        let (command, clamped) =
            super::super::plan_arbitrary(&slim, &table, 1).expect("planned above");
        return match enable_command(state, slim, command, clamped) {
            Ok(Enabled { command, clamped }) => (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "accepted": true,
                    "uploading": false,
                    "sequence": command.sequence,
                    "samples": table.samples,
                    "shape_crc": hex(table.shape_crc),
                    "clamped": clamped,
                    "warnings": table.warnings,
                    "message": format!(
                        "DAC channel {} plays the shape already on the DAQ, re-scaled; no upload needed.",
                        command.channel
                    ),
                })),
            )
                .into_response(),
            Err(error) => error_response(error),
        };
    }
    if let Some(refusal) = super::super::enable_refusal(
        state.local_flight_state_snapshot(),
        super::super::daq_status(state, Instant::now())
            .as_ref()
            .map(|(s, a)| (s, *a)),
    ) {
        return error_response(refusal_error(refusal));
    }
    if crate::gse::capture_operator_origin(state).is_none() {
        return error_response((
            StatusCode::CONFLICT,
            crate::board_recovery::coordinator::admission_closed_message(
                state,
                "Driving the DAQ DAC",
            ),
        ));
    }
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut inner = state.daq_dac.inner.lock().unwrap();
        if inner.upload.state == UploadState::Running {
            return json_error(
                StatusCode::CONFLICT,
                "A DAC shape upload is already running.",
            );
        }
        inner.upload = UploadCtl {
            state: UploadState::Running,
            channel: Some(request.channel),
            phase: Some(upload::Phase::Begin),
            chunk_count: usize::from(table.samples).div_ceil(wire::CHUNK_SAMPLES),
            shape_crc: Some(table.shape_crc),
            cancel: Some(cancel.clone()),
            ..UploadCtl::default()
        };
    }
    let response = serde_json::json!({
        "accepted": true,
        "uploading": true,
        "samples": table.samples,
        "shape_crc": hex(table.shape_crc),
        "clamped": clamped,
        "warnings": table.warnings,
        "message": format!(
            "Uploading a {}-sample shape (CRC {}) to the DAQ; channel {} starts once the DAQ confirms it.",
            table.samples,
            hex(table.shape_crc),
            request.channel
        ),
    });
    tokio::spawn(run_upload(state.clone(), slim, table, cancel));
    (StatusCode::ACCEPTED, Json(response)).into_response()
}
pub(super) fn upload_finish(state: &AppState, outcome: Result<String, String>) {
    let mut inner = state.daq_dac.inner.lock().unwrap();
    inner.upload.cancel = None;
    match outcome {
        Ok(message) => {
            inner.upload.state = UploadState::Done;
            inner.upload.message = Some(message);
        }
        Err(message) => {
            log::warn!("DAQ DAC shape upload: {message}");
            inner.upload.state = UploadState::Failed;
            inner.upload.message = Some(message);
        }
    }
}
pub(super) async fn run_upload(
    state: Arc<AppState>,
    request: ConfigRequest,
    table: CustomTable,
    cancel: Arc<AtomicBool>,
) {
    let Some(router) = state.topology_router.get() else {
        return upload_finish(&state, Err("DAQ network router is unavailable.".into()));
    };
    let mut up = Uploader::new(
        rand::random::<u32>() | 1,
        table.shape.clone(),
        Instant::now(),
    );
    loop {
        if cancel.load(Ordering::Acquire) {
            return upload_finish(&state, Err("Upload cancelled.".into()));
        }
        let now = Instant::now();
        let status = super::super::daq_status(&state, now);
        if let Some(refusal) = super::super::enable_refusal(
            state.local_flight_state_snapshot(),
            status.as_ref().map(|(s, a)| (s, *a)),
        ) {
            return upload_finish(&state, Err(format!("Upload stopped: {}", refusal.message)));
        }
        let table_status = status.and_then(|(s, age)| {
            now.checked_sub(Duration::from_millis(age))
                .map(|at| (s.table, at))
        });
        let messages = up.step(now, table_status);
        for (i, message) in messages.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(upload::CHUNK_GAP).await;
            }
            if let Err(error) = super::super::send_table(router, message) {
                log::warn!("DAQ DAC table chunk could not be queued: {error}");
            }
        }
        {
            let mut inner = state.daq_dac.inner.lock().unwrap();
            inner.upload.phase = Some(up.phase);
            inner.upload.chunks_confirmed = up.chunks_confirmed;
            inner.upload.resent_chunks = up.resent_chunks;
        }
        match up.phase {
            upload::Phase::Done => break,
            upload::Phase::Failed => {
                return upload_finish(
                    &state,
                    Err(up.error.clone().unwrap_or_else(|| "Upload failed.".into())),
                );
            }
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    state.daq_dac.inner.lock().unwrap().shape = Some((table.shape_crc, table.shape.clone()));
    let outcome = super::super::plan_arbitrary(&request, &table, 1)
        .map_err(|m| m.to_string())
        .and_then(|(command, clamped)| {
            enable_command(&state, request, command, clamped).map_err(|(_, m)| m)
        })
        .map(|enabled| {
            format!(
                "Shape {} verified on the DAQ ({} chunks, {} resent); channel {} on.",
                hex(table.shape_crc),
                up.chunk_count(),
                up.resent_chunks,
                enabled.command.channel
            )
        });
    upload_finish(&state, outcome);
}
#[derive(Serialize)]
pub(super) struct PreviewView {
    pub(super) waveform: Waveform,
    pub(super) samples: u16,
    pub(super) update_hz: f64,
    pub(super) requested_frequency_hz: Option<f64>,
    /// What the DAQ will play (period rate; noise: sample rate).
    pub(super) frequency_hz: f64,
    pub(super) frequency_error_ppm: Option<f64>,
    pub(super) dwell_ms: u32,
    /// CRC-32 the DAQ will report for the play table.
    pub(super) table_crc: String,
    /// Arbitrary: the shape's CRC and whether a new upload is needed.
    pub(super) shape_crc: Option<String>,
    pub(super) upload_needed: Option<bool>,
    /// One period (or the staircase/noise table) in P10 connector volts.
    pub(super) connector_v: Vec<f64>,
    /// Arbitrary: the normalized shape (-1..1) before amplitude/offset.
    pub(super) shape: Option<Vec<f64>>,
    pub(super) duty_achieved_pct: Option<f64>,
    pub(super) clamped: Vec<&'static str>,
    pub(super) warnings: Vec<String>,
}
/// What a configuration will play, without sending anything: the exact
/// table, achieved frequency, CRC and warnings.
pub(in crate::daq_dac) fn preview(
    state: Option<&AppState>,
    request: &ConfigRequest,
) -> Result<serde_json::Value, ApiError> {
    let mut warnings = Vec::new();
    let (command, clamped, plan, shape, upload_needed) = if request.waveform == Waveform::Arbitrary
    {
        let source = request
            .custom
            .as_ref()
            .ok_or_else(|| bad_request("An arbitrary waveform needs a custom source.".into()))?;
        let on_daq = state.and_then(verified_shape);
        let table = custom::build(source, request.frequency_hz, on_daq.map(|t| t.len))
            .map_err(bad_request)?;
        warnings.extend(table.warnings.iter().cloned());
        let mut r = request.clone();
        r.frequency_hz = Some(table.frequency_hz);
        let (command, clamped) =
            super::super::plan_arbitrary(&r, &table, 1).map_err(bad_request)?;
        let plan = waveform::plan_shape(&command, &table.shape)
            .ok_or_else(|| bad_request("The DAQ timer cannot reach this rate.".into()))?;
        let needed = !on_daq.is_some_and(|t| t.len == table.samples && t.crc == table.shape_crc);
        if table.depends_on_frequency {
            warnings.push("The expression uses t (or T, f, fs), so its shape changes with the frequency; a frequency change re-samples and re-uploads it.".into());
        }
        (
            command,
            clamped,
            plan,
            Some((table.shape_crc, table.shape)),
            Some(needed),
        )
    } else {
        let (command, clamped) = super::super::plan_command(request, 1).map_err(bad_request)?;
        let plan = waveform::plan(&command)
            .ok_or_else(|| bad_request("The DAQ timer cannot reach this rate.".into()))?;
        (command, clamped, plan, None, None)
    };
    let w = command.waveform;
    let requested = w.uses_frequency().then(|| f64::from(command.frequency_hz));
    let error_ppm = requested
        .filter(|f| *f > 0.0 && plan.frequency_hz > 0.0)
        .map(|f| (plan.frequency_hz - f) / f * 1e6);
    if w == Waveform::Chirp {
        warnings.push(format!(
            "The chirp table is one sine period of {} samples; the DAQ retunes it every 50 ms from {} Hz to {} Hz over {} s ({}).",
            plan.samples,
            command.frequency_hz,
            command.frequency_stop_hz,
            f64::from(command.sweep_ms) / 1000.0,
            if command.flags & wire::FLAG_LOG_SWEEP != 0 { "logarithmic" } else { "linear" }
        ));
    }
    if w.is_periodic() && plan.samples < 32 {
        warnings.push(format!(
            "Only {} samples per period at this frequency (200 kS/s limit): expect visible steps.",
            plan.samples
        ));
    }
    let duty = (w == Waveform::Square).then(|| {
        let high = plan
            .table
            .iter()
            .filter(|c| **c > waveform::volts_to_code(f64::from(command.offset_v)))
            .count();
        high as f64 * 100.0 / f64::from(plan.samples)
    });
    let view = PreviewView {
        waveform: w,
        samples: plan.samples,
        update_hz: plan.update_hz,
        requested_frequency_hz: requested,
        frequency_hz: plan.frequency_hz,
        frequency_error_ppm: error_ppm,
        dwell_ms: plan.dwell_ms,
        table_crc: hex(plan.table_crc),
        shape_crc: shape.as_ref().map(|(c, _)| hex(*c)),
        upload_needed,
        connector_v: plan
            .table
            .iter()
            .map(|c| waveform::code_to_volts(*c) * model::BUFFER_GAIN)
            .collect(),
        shape: shape.map(|(_, s)| s.iter().map(|q| f64::from(*q) / 32767.0).collect()),
        duty_achieved_pct: duty,
        clamped,
        warnings,
    };
    Ok(serde_json::to_value(view).expect("preview serializes"))
}
pub(crate) async fn post_preview(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = authorize_read(&state, &headers).await {
        return response;
    }
    let request: ConfigRequest = match parse(&body) {
        Ok(r) => r,
        Err(response) => return response,
    };
    match preview(Some(&state), &request) {
        Ok(view) => Json(view).into_response(),
        Err(error) => error_response(error),
    }
}
