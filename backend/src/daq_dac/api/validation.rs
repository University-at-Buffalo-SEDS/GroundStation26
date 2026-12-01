//! DAC status and validation.

use super::*;

pub(super) fn status_view(state: &AppState) -> StatusView {
    let now = Instant::now();
    let flight_state = state.local_flight_state_snapshot();
    let status = super::super::daq_status(state, now);
    let refusal = super::super::enable_refusal(flight_state, status.as_ref().map(|(s, a)| (s, *a)));
    let desired = [
        state.daq_dac.desired_request(0),
        state.daq_dac.desired_request(1),
    ];
    let (shape, upload_view) = {
        let inner = state.daq_dac.inner.lock().unwrap();
        let u = &inner.upload;
        (
            inner.shape.clone(),
            UploadView {
                state: u.state,
                channel: u.channel,
                phase: u.phase,
                chunks_confirmed: u.chunks_confirmed,
                chunk_count: u.chunk_count,
                resent_chunks: u.resent_chunks,
                shape_crc: u.shape_crc.map(hex),
                message: u.message.clone(),
            },
        )
    };
    // Only a shape the DAQ holds verified can predict an arbitrary channel.
    let shape = shape.filter(|(crc, _)| {
        status
            .as_ref()
            .is_some_and(|(s, _)| s.table.state == wire::TABLE_READY && s.table.crc == *crc)
    });
    let channels = (0..2)
        .map(|c| {
            let ch = status
                .as_ref()
                .map(|(s, _)| s.channels[c])
                .unwrap_or_default();
            ChannelView {
                channel: c as u8,
                label: CHANNEL_LABELS[c],
                desired: desired[c].clone(),
                active: ch.active,
                waveform: Waveform::from_u8(ch.waveform)
                    .unwrap_or(Waveform::Dc)
                    .name(),
                amplitude_v: connector(ch.amplitude_v).unwrap_or(0.0),
                offset_v: connector(ch.offset_v).unwrap_or(0.0),
                frequency_hz: f64::from(ch.frequency_hz),
                steps: ch.steps,
                dwell_ms: ch.dwell_ms,
                clamped: wire::clamp_names(ch.clamp_flags),
                output_v: if ch.active {
                    connector(ch.output_v)
                } else {
                    None
                },
                readback_v: connector(ch.readback_v),
                last_result: wire::last_result_name(ch.last_result),
                disable_reason: wire::disable_reason_name(ch.disable_reason),
                sequence: ch.sequence,
                update_hz: f64::from(ch.update_hz),
                samples: ch.samples,
                phase_deg: f64::from(ch.phase_q16) * 360.0 / 65536.0,
                duty_pct: (ch.waveform == Waveform::Square as u8)
                    .then(|| f64::from(ch.duty_q16) * 100.0 / 65536.0),
                ramp_down: ch.waveform == Waveform::Sawtooth as u8
                    && ch.flags & wire::FLAG_RAMP_DOWN != 0,
                log_sweep: ch.waveform == Waveform::Chirp as u8
                    && ch.flags & wire::FLAG_LOG_SWEEP != 0,
                table_len: ch.table_len,
                table_crc: hex(ch.table_crc),
                table_crc_ok: ch
                    .active
                    .then(|| expected_crc(&ch, &shape))
                    .flatten()
                    .map(|c| c == ch.table_crc),
            }
        })
        .collect::<Vec<_>>();
    let any_active = channels.iter().any(|c| c.active) || desired.iter().any(Option::is_some);
    StatusView {
        allowed: refusal.is_none(),
        refusal: refusal.map(|r| r.message),
        flight_state,
        daq_flight_state: status.as_ref().map(|(s, _)| s.flight_state),
        status_age_ms: status.as_ref().map(|(_, age)| *age),
        status_fresh: status
            .as_ref()
            .is_some_and(|(_, age)| *age <= STATUS_FRESH_MS),
        any_active,
        bench_output: status
            .as_ref()
            .is_some_and(|(s, _)| s.flags & wire::FLAG_BENCH_OUTPUT != 0),
        guard_clamped: status
            .as_ref()
            .is_some_and(|(s, _)| s.flags & wire::FLAG_GUARD_CLAMPED != 0),
        buffer_gain: model::BUFFER_GAIN,
        dac_pin_range_v: [model::DAC_MIN_V, model::DAC_MAX_V],
        connector_range_v: [
            model::DAC_MIN_V * model::BUFFER_GAIN,
            model::DAC_MAX_V * model::BUFFER_GAIN,
        ],
        channels,
        inputs: TARGETS
            .iter()
            .map(|t| InputView {
                id: t.id,
                label: t.label,
                unit: "V",
                valid_range: [t.valid_vin.0, t.valid_vin.1],
                stream_hz: t.stream_hz,
                needs_attenuator: t.needs_attenuator(),
                model: t.model_text(),
            })
            .collect(),
        last_auto_off: state.daq_dac.last_drop(),
        table: status.as_ref().map(|(s, _)| TableView {
            state: wire::table_state_name(s.table.state),
            len: s.table.len,
            upload_id: s.table.upload_id,
            shape_crc: hex(s.table.expected_crc),
            computed_crc: hex(s.table.crc),
            chunks_received: s.table.chunks.count_ones(),
            chunk_count: usize::from(s.table.len).div_ceil(wire::CHUNK_SAMPLES),
        }),
        upload: upload_view,
        limits: limits(),
    }
}
/// The play-table CRC a channel should report: from its applied parameters,
/// and for an arbitrary wave from the shape the GS uploaded.
pub(super) fn expected_crc(
    ch: &wire::ChannelStatus,
    shape: &Option<(u32, Vec<i16>)>,
) -> Option<u32> {
    if ch.waveform != Waveform::Arbitrary as u8 {
        return waveform::expected_status_crc(ch);
    }
    let (_, shape) = shape
        .as_ref()
        .filter(|(_, s)| s.len() == usize::from(ch.table_len))?;
    let params = waveform::Params::from_status(ch)?;
    waveform::fill_shape(&params, shape).map(|t| waveform::crc32(&t))
}
pub(crate) async fn get_status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize_read(&state, &headers).await {
        return response;
    }
    Json(status_view(&state)).into_response()
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ValidationRequest {
    pub(super) target: Option<String>,
    #[serde(default)]
    pub(super) channel: u8,
    #[serde(default = "unity")]
    pub(super) attenuation: f64,
    #[serde(default)]
    pub(super) load_cell_polarity: Polarity,
}
pub(super) fn unity() -> f64 {
    1.0
}
pub(in crate::daq_dac) fn check_selection(
    target: &str,
    channel: u8,
    attenuation: f64,
) -> Result<&'static Target, String> {
    let target =
        model::target(target).ok_or_else(|| format!("Unknown validation target {target:?}."))?;
    if channel > 1 {
        return Err(format!("DAC channel {channel} does not exist; use 0 or 1."));
    }
    if !attenuation.is_finite() || attenuation <= 0.0 || attenuation > 1.0 {
        return Err(
            "Attenuation k is the external divider ratio: more than 0 and at most 1.".into(),
        );
    }
    Ok(target)
}
#[derive(Serialize, Default)]
pub(in crate::daq_dac) struct Series {
    pub t_ms: Vec<i64>,
    pub measured: Vec<f64>,
    pub expected: Vec<f64>,
}
#[derive(Serialize)]
pub(super) struct ValidationView {
    pub(super) target: Option<&'static str>,
    pub(super) channel: Option<u8>,
    pub(super) attenuation: Option<f64>,
    pub(super) load_cell_polarity: Option<Polarity>,
    pub(super) warnings: Vec<String>,
    pub(super) series: Series,
    pub(super) analysis: Option<Analysis>,
}
pub(super) fn fmt_num(x: f64) -> String {
    // 2.0 -> "2", 0.25 -> "0.25"
    let s = format!("{:.3}", x);
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}
pub(in crate::daq_dac) struct Snapshot {
    pub target: &'static Target,
    pub channel: u8,
    pub attenuation: f64,
    pub polarity: Polarity,
    pub samples: Vec<(i64, f64)>,
    pub wave: Option<analysis::Wave>,
    pub active: bool,
}
/// Plot series, analysis and operator warnings for one validation snapshot.
pub(in crate::daq_dac) fn evaluate(
    snap: &Snapshot,
    status_fresh: bool,
    now_ms: i64,
) -> (Series, Option<Analysis>, Vec<String>) {
    let target = snap.target;
    let model = target.model(snap.attenuation, snap.polarity);
    let mut warnings = Vec::new();
    if target.needs_attenuator() && snap.attenuation >= 1.0 {
        warnings.push(format!(
            "{} needs an external attenuator: the DAC's lowest output ({} V) is above its {} V range. Enter the attenuator ratio k.",
            target.label,
            fmt_num(model::DAC_MIN_V * model::BUFFER_GAIN),
            fmt_num(target.valid_vin.1)
        ));
    }
    if !status_fresh {
        warnings.push("DAQ DAC status is not fresh; the output state is unknown.".into());
    } else if !snap.active {
        warnings.push(format!("DAC channel {} is off.", snap.channel));
    }
    if let Some(wave) = snap.wave {
        if let Some(f) = wave.period_hz()
            && f > target.stream_hz / 4.0
        {
            warnings.push(format!(
                "Frequency {} Hz is above a quarter of the {} Hz stream rate.",
                fmt_num(f),
                fmt_num(target.stream_hz)
            ));
        }
        let (lo, hi) = target.reported_range();
        let a = model.reported(wave.offset_v - wave.amplitude_v);
        let b = model.reported(wave.offset_v + wave.amplitude_v);
        let margin = 0.001 * (hi - lo);
        if a.min(b) < lo - margin || a.max(b) > hi + margin {
            warnings.push(format!(
                "The expected signal ({} .. {} V) leaves {}'s valid range ({} .. {} V); readings may clip.",
                fmt_num(a.min(b)),
                fmt_num(a.max(b)),
                target.label,
                fmt_num(lo),
                fmt_num(hi)
            ));
        }
    }
    if snap.active
        && snap
            .samples
            .last()
            .is_none_or(|(t, _)| now_ms - *t > SILENT_MS)
    {
        let hint = match target.id {
            "p6_diff" => " (P6 needs the KG50 input set to P6 differential)",
            "loadcell_kg50" => " (needs the KG50 input set to AMP2)",
            _ => "",
        };
        warnings.push(format!(
            "No samples from {} in the last {} s{hint}.",
            target.label,
            SILENT_MS / 1000
        ));
    }
    if let Some(wave) = snap.wave.filter(|w| !w.modelled()) {
        warnings.push(format!(
            "No expected trace is modelled for a {} output; compare the measured trace with the preview.",
            wave.waveform.name()
        ));
        return (
            Series {
                t_ms: snap.samples.iter().map(|(t, _)| *t).collect(),
                measured: snap.samples.iter().map(|(_, v)| *v).collect(),
                expected: Vec::new(),
            },
            None,
            warnings,
        );
    }
    let Some(wave) = snap.wave.filter(|_| !snap.samples.is_empty()) else {
        return (Series::default(), None, warnings);
    };
    let t_s: Vec<f64> = snap
        .samples
        .iter()
        .map(|(t, _)| *t as f64 / 1000.0)
        .collect();
    let y: Vec<f64> = snap.samples.iter().map(|(_, v)| *v).collect();
    let (expected, result) = analysis::analyse(&t_s, &y, &wave, model);
    (
        Series {
            t_ms: snap.samples.iter().map(|(t, _)| *t).collect(),
            measured: y,
            expected,
        },
        Some(result),
        warnings,
    )
}
pub(super) fn validation_view(state: &AppState) -> ValidationView {
    let snap = {
        let inner = state.daq_dac.inner.lock().unwrap();
        inner.validation.as_ref().map(|v| Snapshot {
            target: v.target,
            channel: v.channel,
            attenuation: v.attenuation,
            polarity: v.polarity,
            samples: v.samples.iter().copied().collect(),
            wave: v.wave,
            active: inner.channels[usize::from(v.channel)].active.is_some(),
        })
    };
    let Some(snap) = snap else {
        return ValidationView {
            target: None,
            channel: None,
            attenuation: None,
            load_cell_polarity: None,
            warnings: Vec::new(),
            series: Series::default(),
            analysis: None,
        };
    };
    let fresh = super::super::daq_status(state, Instant::now())
        .is_some_and(|(_, age)| age <= STATUS_FRESH_MS);
    let now_ms = crate::telemetry_task::get_current_timestamp_ms() as i64;
    let (series, analysis, warnings) = evaluate(&snap, fresh, now_ms);
    ValidationView {
        target: Some(snap.target.id),
        channel: Some(snap.channel),
        attenuation: Some(snap.attenuation),
        load_cell_polarity: Some(snap.polarity),
        warnings,
        series,
        analysis,
    }
}
pub(crate) async fn get_validation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize_read(&state, &headers).await {
        return response;
    }
    Json(validation_view(&state)).into_response()
}
pub(crate) async fn post_validation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = authorize_write(&state, &headers).await {
        return response;
    }
    let request: ValidationRequest = match parse(&body) {
        Ok(r) => r,
        Err(response) => return response,
    };
    {
        let mut inner = state.daq_dac.inner.lock().unwrap();
        match request.target.as_deref() {
            None => inner.validation = None,
            Some(id) => {
                let target = match check_selection(id, request.channel, request.attenuation) {
                    Ok(t) => t,
                    Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
                };
                let active = inner.channels[usize::from(request.channel)].active;
                inner.validation = Some(Validation {
                    target,
                    channel: request.channel,
                    attenuation: request.attenuation,
                    polarity: request.load_cell_polarity,
                    samples: VecDeque::new(),
                    wave: active.map(|a| a.wave),
                    sequence: active.map(|a| a.sequence),
                    last_primary_ms: None,
                });
            }
        }
        state.daq_dac.refresh_collecting(&inner);
    }
    Json(validation_view(&state)).into_response()
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SweepRequest {
    pub(super) target: String,
    #[serde(default)]
    pub(super) channel: u8,
    #[serde(default = "unity")]
    pub(super) attenuation: f64,
    #[serde(default)]
    pub(super) steps: Option<usize>,
    #[serde(default)]
    pub(super) dwell_ms: Option<u64>,
    #[serde(default)]
    pub(super) load_cell_polarity: Polarity,
    /// "linearity" (DC steps, default) or "frequency_response" (sine steps).
    #[serde(default)]
    pub(super) preset: Option<String>,
    #[serde(default)]
    pub(super) start_hz: Option<f64>,
    #[serde(default)]
    pub(super) stop_hz: Option<f64>,
}
#[derive(Serialize)]
pub(super) struct Progress {
    pub(super) step: usize,
    pub(super) steps: usize,
}
#[derive(Serialize)]
pub(super) struct SweepView {
    pub(super) state: sweep::State,
    pub(super) progress: Option<Progress>,
    pub(super) message: Option<String>,
    pub(super) report: Option<sweep::Report>,
}
pub(super) fn sweep_view(state: &AppState) -> SweepView {
    let inner = state.daq_dac.inner.lock().unwrap();
    let s = &inner.sweep;
    SweepView {
        state: s.state,
        progress: (s.state != sweep::State::Idle).then_some(Progress {
            step: s.step,
            steps: s.steps,
        }),
        message: s.message.clone(),
        report: s.report.clone(),
    }
}
