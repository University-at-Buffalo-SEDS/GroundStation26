//! HTTP API for the DAC signal generator. Errors are JSON `{"error": "..."}`.
use super::analysis::{self, Analysis};
use super::custom::{self, CustomTable};
use super::model::{self, Polarity, TARGETS, Target};
use super::sweep;
use super::upload::{self, Uploader};
use super::waveform;
use super::wire::{self, Command, Waveform};
use super::{COMMAND_NAME, ConfigRequest, Refusal, STATUS_FRESH_MS, Validation};
use crate::{auth::Permission, state::AppState, types::FlightState};
use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod sweep_upload;
mod validation;
pub(crate) use sweep_upload::*;
pub(crate) use validation::*;

pub(super) type ApiError = (StatusCode, String);

/// Channel c is the DAQ's board output OUTc+1 (DAQ-Board Core/Inc/daq_dac_map.h,
/// docs/dac-validation.md): P10 crosses the MCU channels, so OUT1 is pin 5.
const CHANNEL_LABELS: [&str; 2] = [
    "OUT1 -> P10 pin 5 (PA5, DAC1 OUT2)",
    "OUT2 -> P10 pin 2 (PA4, DAC1 OUT1)",
];
/// Validation warns when the target has been silent this long.
const SILENT_MS: i64 = 3_000;

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": message.into() }))).into_response()
}
fn error_response((status, message): ApiError) -> Response {
    json_error(status, message)
}
fn refusal_error(refusal: Refusal) -> ApiError {
    (
        StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::CONFLICT),
        refusal.message,
    )
}

/// Re-wrap a plain-text auth rejection as a JSON error.
async fn json_rejection(response: Response) -> Response {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&body).trim().to_string();
    json_error(
        status,
        if text.is_empty() {
            status
                .canonical_reason()
                .unwrap_or("Request refused")
                .to_string()
        } else {
            text
        },
    )
}

pub(super) fn local_authorization(
    anonymous: bool,
    allowed: bool,
    rrls: bool,
) -> Result<(), ApiError> {
    if anonymous {
        return Err((
            StatusCode::UNAUTHORIZED,
            "Sign in to control the DAQ DAC.".into(),
        ));
    }
    if !allowed {
        return Err((
            StatusCode::FORBIDDEN,
            format!("{COMMAND_NAME} command permission is required."),
        ));
    }
    if rrls {
        return Err((
            StatusCode::FORBIDDEN,
            "RRLS is read-only. Use the primary GroundStation to drive the DAQ DAC.".into(),
        ));
    }
    Ok(())
}

async fn authorize_write(state: &Arc<AppState>, headers: &HeaderMap) -> Result<(), Response> {
    let principal =
        match crate::web::authorize_headers(state, headers, Permission::SendCommands).await {
            Ok(p) => p,
            Err(response) => return Err(json_rejection(response).await),
        };
    local_authorization(
        principal.anonymous,
        principal.allows_command_name(COMMAND_NAME),
        crate::rrls::is_rrls(),
    )
    .map_err(error_response)
}

async fn authorize_read(state: &Arc<AppState>, headers: &HeaderMap) -> Result<(), Response> {
    match crate::web::authorize_headers(state, headers, Permission::ViewData).await {
        Ok(_) => Ok(()),
        Err(response) => Err(json_rejection(response).await),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(body: &Bytes) -> Result<T, Response> {
    serde_json::from_slice(body)
        .map_err(|e| json_error(StatusCode::BAD_REQUEST, format!("Invalid request: {e}")))
}

pub(super) struct Enabled {
    pub command: Command,
    pub clamped: Vec<&'static str>,
}

/// Gate, send and keep alive one configuration. Shared by the config
/// endpoint and the sweep.
pub(super) fn enable(state: &AppState, request: &ConfigRequest) -> Result<Enabled, ApiError> {
    let (command, clamped) =
        super::plan_command(request, 1).map_err(|m| (StatusCode::BAD_REQUEST, m))?;
    enable_command(state, request.clone(), command, clamped)
}

/// Gate, send and keep alive an already planned command.
pub(super) fn enable_command(
    state: &AppState,
    request: ConfigRequest,
    mut command: Command,
    clamped: Vec<&'static str>,
) -> Result<Enabled, ApiError> {
    let closed = || {
        (
            StatusCode::CONFLICT,
            crate::board_recovery::coordinator::admission_closed_message(
                state,
                "Driving the DAQ DAC",
            ),
        )
    };
    let generation = crate::gse::capture_operator_origin(state).ok_or_else(closed)?;
    let _claim = crate::gse::claim_operator_dispatch(state, generation).ok_or_else(closed)?;
    let router = state.topology_router.get().ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "DAQ network router is unavailable.".to_string(),
    ))?;
    let now = Instant::now();
    let status = super::daq_status(state, now);
    if let Some(refusal) = super::enable_refusal(
        state.local_flight_state_snapshot(),
        status.as_ref().map(|(s, age)| (s, *age)),
    ) {
        return Err(refusal_error(refusal));
    }
    command.sequence = state.daq_dac.next_sequence();
    super::send(router, &command).map_err(|e| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("DAQ DAC command could not be queued: {e}"),
        )
    })?;
    state.daq_dac.set_desired(request, command, now);
    Ok(Enabled { command, clamped })
}

#[derive(Serialize)]
struct PinView {
    waveform: Waveform,
    amplitude_v: f32,
    offset_v: f32,
    frequency_hz: f32,
    steps: u16,
    dwell_ms: u32,
}

pub(crate) async fn post_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = authorize_write(&state, &headers).await {
        return response;
    }
    let request: ConfigRequest = match parse(&body) {
        Ok(r) => r,
        Err(response) => return response,
    };
    if state.daq_dac.inner.lock().unwrap().sweep.state == sweep::State::Running {
        return json_error(
            StatusCode::CONFLICT,
            "A DAC sweep is running; cancel it before setting the output by hand.",
        );
    }
    if request.waveform == Waveform::Arbitrary {
        return post_arbitrary(&state, request);
    }
    match enable(&state, &request) {
        Ok(Enabled { command, clamped }) => {
            let message = if clamped.is_empty() {
                format!(
                    "DAC channel {} output on; keeping it alive.",
                    command.channel
                )
            } else {
                format!(
                    "DAC channel {} output on with {} clamped to the DAC's limits.",
                    command.channel,
                    clamped.join(", ")
                )
            };
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({
                    "accepted": true,
                    "sequence": command.sequence,
                    "dac_pin": PinView {
                        waveform: command.waveform,
                        amplitude_v: command.amplitude_v,
                        offset_v: command.offset_v,
                        frequency_hz: command.frequency_hz,
                        steps: command.steps,
                        dwell_ms: command.dwell_ms,
                    },
                    "clamped": clamped,
                    "message": message,
                })),
            )
                .into_response()
        }
        Err(error) => error_response(error),
    }
}

/// `{"channel": 0}`, `{"channel": 1}` or `{"channel": "all"}`.
pub(super) fn parse_disable_channel(value: &serde_json::Value) -> Result<Option<u8>, String> {
    match value.get("channel") {
        Some(serde_json::Value::String(s)) if s == "all" => Ok(None),
        Some(serde_json::Value::Number(n)) if n.as_u64().is_some_and(|c| c <= 1) => {
            Ok(Some(n.as_u64().unwrap() as u8))
        }
        _ => Err("channel must be 0, 1 or \"all\".".to_string()),
    }
}

pub(crate) async fn disable(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = authorize_write(&state, &headers).await {
        return response;
    }
    let value: serde_json::Value = match parse(&body) {
        Ok(v) => v,
        Err(response) => return response,
    };
    let channel = match parse_disable_channel(&value) {
        Ok(c) => c,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    // A sweep or table upload for this channel stops too.
    {
        let inner = state.daq_dac.inner.lock().unwrap();
        if inner.upload.state == UploadState::Running
            && (channel.is_none() || inner.upload.channel == channel)
            && let Some(cancel) = &inner.upload.cancel
        {
            cancel.store(true, Ordering::Release);
        }
        if inner.sweep.state == sweep::State::Running
            && (channel.is_none() || inner.sweep.channel == channel)
            && let Some(cancel) = &inner.sweep.cancel
        {
            cancel.store(true, Ordering::Release);
        }
    }
    let command = state.daq_dac.request_disable(channel, Instant::now());
    state.daq_dac.wake.notify_one();
    let Some(router) = state.topology_router.get() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "DAQ network router is unavailable.",
        );
    };
    if let Err(error) = super::send(router, &command) {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "DAQ DAC disable could not be queued ({error}); the GroundStation keeps retrying."
            ),
        );
    }
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "accepted": true,
            "sequence": command.sequence,
            "message": "Disable sent; the GroundStation repeats it until the DAQ reports the output off.",
        })),
    )
        .into_response()
}

#[derive(Serialize)]
struct ChannelView {
    channel: u8,
    label: &'static str,
    desired: Option<ConfigRequest>,
    active: bool,
    waveform: &'static str,
    amplitude_v: f64,
    offset_v: f64,
    frequency_hz: f64,
    steps: u16,
    dwell_ms: u32,
    clamped: Vec<&'static str>,
    output_v: Option<f64>,
    readback_v: Option<f64>,
    last_result: &'static str,
    disable_reason: &'static str,
    sequence: u32,
    update_hz: f64,
    samples: u16,
    phase_deg: f64,
    duty_pct: Option<f64>,
    ramp_down: bool,
    log_sweep: bool,
    table_len: u16,
    /// CRC-32 of the codes the DAQ's DMA plays.
    table_crc: String,
    /// Whether that CRC matches the table the GS computes from the applied
    /// parameters (None when it cannot tell, e.g. an unknown shape).
    table_crc_ok: Option<bool>,
}

#[derive(Serialize)]
struct TableView {
    state: &'static str,
    len: u16,
    upload_id: u32,
    shape_crc: String,
    computed_crc: String,
    chunks_received: u32,
    chunk_count: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum UploadState {
    #[default]
    Idle,
    Running,
    Done,
    Failed,
}

/// Progress of the arbitrary-shape upload the GS runs before enabling.
#[derive(Default)]
pub(super) struct UploadCtl {
    pub state: UploadState,
    pub channel: Option<u8>,
    pub phase: Option<upload::Phase>,
    pub chunks_confirmed: usize,
    pub chunk_count: usize,
    pub resent_chunks: usize,
    pub shape_crc: Option<u32>,
    pub message: Option<String>,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Serialize)]
struct UploadView {
    state: UploadState,
    channel: Option<u8>,
    phase: Option<upload::Phase>,
    chunks_confirmed: usize,
    chunk_count: usize,
    resent_chunks: usize,
    shape_crc: Option<String>,
    message: Option<String>,
}

#[derive(Serialize)]
struct InputView {
    id: &'static str,
    label: &'static str,
    unit: &'static str,
    valid_range: [f64; 2],
    stream_hz: f64,
    needs_attenuator: bool,
    model: &'static str,
}

#[derive(Serialize)]
struct StatusView {
    allowed: bool,
    refusal: Option<String>,
    flight_state: FlightState,
    daq_flight_state: Option<u8>,
    status_age_ms: Option<u64>,
    status_fresh: bool,
    any_active: bool,
    /// An ST-Link bench output is running on the DAQ.
    bench_output: bool,
    /// The DAQ's write-level guard clamped a code since boot (a fault).
    guard_clamped: bool,
    buffer_gain: f64,
    dac_pin_range_v: [f64; 2],
    connector_range_v: [f64; 2],
    channels: Vec<ChannelView>,
    inputs: Vec<InputView>,
    /// Why the GS last turned the output off on its own, if it did.
    last_auto_off: Option<String>,
    table: Option<TableView>,
    upload: UploadView,
    limits: serde_json::Value,
}

fn hex(v: u32) -> String {
    format!("{v:08X}")
}

/// DAC limits for the UI (DAQ-Board docs/dac-waveforms.md).
pub(super) fn limits() -> serde_json::Value {
    serde_json::json!({
        "frequency_hz": [waveform::FREQ_MIN_HZ, waveform::FREQ_MAX_HZ],
        "noise_rate_hz": [waveform::NOISE_RATE_MIN_HZ, waveform::UPDATE_MAX_HZ],
        "update_max_hz": waveform::UPDATE_MAX_HZ,
        "periodic_samples": [waveform::PERIODIC_LEN_MIN, waveform::PERIODIC_LEN_MAX],
        "shape_samples": [waveform::ARB_LEN_MIN, waveform::ARB_LEN_MAX],
        "steps": [waveform::STEPS_MIN, waveform::STEPS_MAX],
        "dwell_ms": [waveform::DWELL_MIN_MS, waveform::DWELL_MAX_MS],
        "sweep_s": [f64::from(waveform::SWEEP_MIN_MS) / 1000.0, f64::from(waveform::SWEEP_MAX_MS) / 1000.0],
        "duty_pct": [1.0, 99.0],
        "dac_bits": 12,
        "code_lsb_v": 3.3 / 4095.0 * model::BUFFER_GAIN,
        "wav_max_bytes": super::audio::MAX_FILE_BYTES,
        "expression": super::expr::vocabulary(),
    })
}

fn connector(pin: f32) -> Option<f64> {
    pin.is_finite().then(|| f64::from(pin) * model::BUFFER_GAIN)
}
