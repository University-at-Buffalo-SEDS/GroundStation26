use super::prelude::*;
use super::{get_current_timestamp_ms, queue_db_write};

pub(super) const FILL_SYSTEM_LOW_VOLTAGE_WARN_THRESHOLD: f32 = 13.0;
pub(super) const FILL_SYSTEM_LOW_VOLTAGE_RELATCH_THRESHOLD: f32 = 15.0;
pub(super) const FILL_SYSTEM_LOW_VOLTAGE_WARNING: &str =
    "Critical: Fill system battery voltage below 13V!";
pub(super) static FILL_SYSTEM_LOW_VOLTAGE_LATCHED: OnceLock<Mutex<bool>> = OnceLock::new();

pub(super) const PARSE_ERROR_REPORT_INTERVAL_MS: u64 = 60_000;

#[derive(Debug, Default)]
pub(super) struct ParseErrorReportState {
    last_emit_ms: Option<u64>,
    pending_count: u64,
}

pub(super) static PARSE_ERROR_REPORTS: OnceLock<Mutex<HashMap<String, ParseErrorReportState>>> =
    OnceLock::new();

pub(super) const GPS_SATELLITES_DATA_TYPE: &str = "GPS_SATELLITE_NUMBER";
pub(super) const VEHICLE_SPEED_DATA_TYPE: &str = "VEHICLE_SPEED";
pub(super) const GRAVITY_MPS2: f32 = 9.80665;

pub(super) static BATTERY_ESTIMATOR_STATE: OnceLock<Mutex<HashMap<String, BatteryEstimatorState>>> =
    OnceLock::new();
pub(super) static SPEED_ESTIMATOR_STATE: OnceLock<Mutex<SpeedEstimatorState>> = OnceLock::new();
pub(super) static BATTERY_LAYOUT_CFG: OnceLock<layout::BatteryLayoutConfig> = OnceLock::new();
pub(super) static NETWORK_TIME_ROUTER: OnceLock<Arc<Router>> = OnceLock::new();
pub(super) const BATTERY_VOLTAGE_EMA_ALPHA: f32 = 0.06;
pub(super) const BATTERY_DROP_RATE_EMA_ALPHA: f32 = 0.10;
pub(super) const BATTERY_MAX_VOLTAGE_SLEW_V_PER_SEC: f32 = 0.035;
pub(super) const BATTERY_MIN_VOLTAGE_DEFAULT: f32 = 6.3;
pub(super) const BATTERY_MAX_VOLTAGE_DEFAULT: f32 = 8.4;

#[derive(Clone, Default)]
pub(super) struct DbOverflow;

pub(super) fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

pub(super) fn should_persist_telemetry_sample(
    data_type: &str,
    sender_id: &str,
    ts_ms: i64,
) -> bool {
    let _ = (data_type, sender_id, ts_ms);
    true
}

#[derive(Default)]
pub(super) struct BatteryEstimatorState {
    samples: VecDeque<(i64, f32)>,
    ema_voltage: Option<f32>,
    ema_drop_rate_v_per_min: Option<f32>,
    ema_remaining_min: Option<f32>,
    last_ts_ms: Option<i64>,
    last_remaining_ts_ms: Option<i64>,
}

#[derive(Default)]
pub(super) struct SpeedEstimatorState {
    speed_mps: Option<f32>,
    last_update_ts_ms: Option<i64>,
    accel_mps2: Option<f32>,
    accel_ts_ms: Option<i64>,
    last_baro_alt_sample: Option<(i64, f32)>,
    baro_speed_mps: Option<f32>,
    baro_speed_ts_ms: Option<i64>,
    last_gps_alt_sample: Option<(i64, f32)>,
    gps_speed_mps: Option<f32>,
    gps_speed_ts_ms: Option<i64>,
}

pub(super) fn battery_layout_cfg() -> &'static layout::BatteryLayoutConfig {
    BATTERY_LAYOUT_CFG.get_or_init(|| match layout::load_layout() {
        Ok(cfg) => cfg.battery,
        Err(err) => {
            eprintln!("WARNING: failed to load battery layout config: {err}");
            layout::BatteryLayoutConfig::default()
        }
    })
}

pub(super) fn push_battery_sample_and_compute_drop_rate(
    source_id: &str,
    ts_ms: i64,
    voltage: f32,
    window_ms: i64,
) -> (f32, Option<f32>) {
    // An unavailable ADC value must never seed an EMA: its next clamp would
    // panic with NaN bounds and terminate the entire telemetry worker.
    if !voltage.is_finite() {
        return (f32::NAN, None);
    }
    let by_source = BATTERY_ESTIMATOR_STATE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = by_source.lock().unwrap();
    let state = map.entry(source_id.to_string()).or_default();
    if state.ema_voltage.is_some_and(|v| !v.is_finite()) {
        *state = BatteryEstimatorState::default();
    }

    let dt_s = state
        .last_remaining_ts_ms
        .map(|t0| (ts_ms.saturating_sub(t0) as f32 / 1000.0).clamp(0.0, 10.0))
        .unwrap_or(0.0);
    state.last_remaining_ts_ms = Some(ts_ms);
    state.last_ts_ms = Some(ts_ms);

    // Clamp abrupt jumps first, then apply low-alpha EMA for heavy smoothing.
    let slewed = if let Some(prev) = state.ema_voltage {
        let max_step = BATTERY_MAX_VOLTAGE_SLEW_V_PER_SEC * dt_s.max(0.02);
        voltage.clamp(prev - max_step, prev + max_step)
    } else {
        voltage
    };
    let smoothed_voltage = state
        .ema_voltage
        .map(|prev| prev + BATTERY_VOLTAGE_EMA_ALPHA * (slewed - prev))
        .unwrap_or(slewed);
    state.ema_voltage = Some(smoothed_voltage);

    state.samples.push_back((ts_ms, smoothed_voltage));
    while let Some((old_ts, _)) = state.samples.front().copied() {
        if ts_ms.saturating_sub(old_ts) <= window_ms {
            break;
        }
        state.samples.pop_front();
    }

    if state.samples.len() < 2 {
        return (smoothed_voltage, None);
    }

    let t0 = state.samples.front().map(|(t, _)| *t).unwrap_or(ts_ms);
    let n = state.samples.len() as f64;
    let mut sum_x = 0.0f64;
    let mut sum_y = 0.0f64;
    let mut sum_xy = 0.0f64;
    let mut sum_x2 = 0.0f64;

    for (t, v) in state.samples.iter() {
        let x = ((*t - t0) as f64) / 1000.0;
        let y = *v as f64;
        sum_x += x;
        sum_y += y;
        sum_xy += x * y;
        sum_x2 += x * x;
    }

    let denom = n * sum_x2 - (sum_x * sum_x);
    if denom.abs() < f64::EPSILON {
        return (smoothed_voltage, None);
    }

    let slope_v_per_sec = (n * sum_xy - (sum_x * sum_y)) / denom;
    if slope_v_per_sec >= 0.0 {
        let dr = state
            .ema_drop_rate_v_per_min
            .map(|prev| prev + BATTERY_DROP_RATE_EMA_ALPHA * (0.0 - prev))
            .unwrap_or(0.0);
        state.ema_drop_rate_v_per_min = Some(dr);
        return (smoothed_voltage, Some(dr));
    }

    let raw_drop = (-slope_v_per_sec * 60.0) as f32;
    let smoothed_drop = state
        .ema_drop_rate_v_per_min
        .map(|prev| prev + BATTERY_DROP_RATE_EMA_ALPHA * (raw_drop - prev))
        .unwrap_or(raw_drop);
    state.ema_drop_rate_v_per_min = Some(smoothed_drop);
    (smoothed_voltage, Some(smoothed_drop))
}

pub(super) fn battery_percent(voltage: f32, empty: f32, full: f32, exponent: f32) -> f32 {
    if full <= empty {
        return 0.0;
    }
    let linear = ((voltage - empty) / (full - empty)).clamp(0.0, 1.0);
    let exp = exponent.max(0.1);
    (linear.powf(exp) * 100.0).clamp(0.0, 100.0)
}

pub(super) fn battery_runtime_parts_data_types(base_data_type: &str) -> (String, String, String) {
    if let Some(prefix) = base_data_type.strip_suffix("_REMAINING_MINUTES") {
        return (
            format!("{prefix}_REMAINING_DAYS"),
            format!("{prefix}_REMAINING_HOURS"),
            format!("{prefix}_REMAINING_MINUTES_PART"),
        );
    }

    (
        format!("{base_data_type}_DAYS"),
        format!("{base_data_type}_HOURS"),
        format!("{base_data_type}_MINUTES_PART"),
    )
}

pub(super) fn battery_runtime_parts(
    remaining_min: Option<f32>,
) -> (Option<f32>, Option<f32>, Option<f32>) {
    let Some(total_minutes_f32) = remaining_min else {
        return (None, None, None);
    };

    let mut total_minutes = total_minutes_f32.max(0.0).round() as i64;
    let days = total_minutes / (24 * 60);
    total_minutes %= 24 * 60;
    let hours = total_minutes / 60;
    let minutes = total_minutes % 60;

    (Some(days as f32), Some(hours as f32), Some(minutes as f32))
}

pub(super) fn update_speed_ema(prev: Option<f32>, sample: f32, alpha: f32) -> f32 {
    prev.map(|v| v + alpha * (sample - v)).unwrap_or(sample)
}

pub(super) fn ingest_altitude_velocity_sample(
    prev_sample: Option<(i64, f32)>,
    prev_speed: Option<f32>,
    ts_ms: i64,
    altitude_m: f32,
    min_dt_ms: i64,
    max_dt_ms: i64,
    alpha: f32,
) -> (Option<(i64, f32)>, Option<f32>, Option<i64>) {
    let next_sample = Some((ts_ms, altitude_m));
    let Some((prev_ts_ms, prev_altitude_m)) = prev_sample else {
        return (next_sample, prev_speed, None);
    };
    let dt_ms = ts_ms.saturating_sub(prev_ts_ms);
    if dt_ms < min_dt_ms || dt_ms > max_dt_ms {
        return (next_sample, prev_speed, None);
    }
    let dt_s = dt_ms as f32 / 1000.0;
    if dt_s <= 0.0 {
        return (next_sample, prev_speed, None);
    }
    let raw_speed_mps = ((altitude_m - prev_altitude_m) / dt_s).clamp(-800.0, 800.0);
    (
        next_sample,
        Some(update_speed_ema(prev_speed, raw_speed_mps, alpha)),
        Some(ts_ms),
    )
}

pub(super) fn fresh_sensor_value(
    sample: Option<f32>,
    sample_ts_ms: Option<i64>,
    now_ms: i64,
    max_age_ms: i64,
) -> Option<f32> {
    let value = sample?;
    let sample_ts_ms = sample_ts_ms?;
    (now_ms.saturating_sub(sample_ts_ms) <= max_age_ms).then_some(value)
}

pub(super) fn update_vehicle_speed_estimate(
    data_type: &str,
    ts_ms: i64,
    values: &[Option<f32>],
) -> Option<f32> {
    let state_cell =
        SPEED_ESTIMATOR_STATE.get_or_init(|| Mutex::new(SpeedEstimatorState::default()));
    let mut state = state_cell.lock().unwrap();
    update_vehicle_speed_state(&mut state, data_type, ts_ms, values)
}

fn update_vehicle_speed_state(
    state: &mut SpeedEstimatorState,
    data_type: &str,
    ts_ms: i64,
    values: &[Option<f32>],
) -> Option<f32> {
    match data_type {
        dt if dt == &*crate::telemetry_schema::data_type("ACCEL_DATA").as_str()
            || dt == &*crate::telemetry_schema::data_type("IMU_DATA").as_str() =>
        {
            if let Some(accel_z_mps2) = values.get(2).copied().flatten()
                && accel_z_mps2.is_finite()
            {
                state.accel_mps2 = Some((accel_z_mps2 - GRAVITY_MPS2).clamp(-200.0, 200.0));
                state.accel_ts_ms = Some(ts_ms);
            }
        }
        dt if dt == &*crate::telemetry_schema::data_type("BAROMETER_DATA").as_str() => {
            if let Some(altitude_m) = values
                .get(crate::telemetry_schema::baro::ALTITUDE_M)
                .copied()
                .flatten()
                && altitude_m.is_finite()
            {
                (
                    state.last_baro_alt_sample,
                    state.baro_speed_mps,
                    state.baro_speed_ts_ms,
                ) = ingest_altitude_velocity_sample(
                    state.last_baro_alt_sample,
                    state.baro_speed_mps,
                    ts_ms,
                    altitude_m,
                    10,
                    2_000,
                    0.22,
                );
            }
        }
        dt if dt == &*crate::telemetry_schema::data_type("GPS_DATA").as_str() => {
            if let Some(altitude_m) = values.get(2).copied().flatten()
                && altitude_m.is_finite()
            {
                (
                    state.last_gps_alt_sample,
                    state.gps_speed_mps,
                    state.gps_speed_ts_ms,
                ) = ingest_altitude_velocity_sample(
                    state.last_gps_alt_sample,
                    state.gps_speed_mps,
                    ts_ms,
                    altitude_m,
                    100,
                    10_000,
                    0.15,
                );
            }
        }
        _ => return None,
    }

    let accel_mps2 = fresh_sensor_value(state.accel_mps2, state.accel_ts_ms, ts_ms, 600);
    let baro_speed_mps =
        fresh_sensor_value(state.baro_speed_mps, state.baro_speed_ts_ms, ts_ms, 1_500);
    let gps_speed_mps =
        fresh_sensor_value(state.gps_speed_mps, state.gps_speed_ts_ms, ts_ms, 4_500);

    let dt_s = state
        .last_update_ts_ms
        .map(|last_ts_ms| (ts_ms.saturating_sub(last_ts_ms) as f32 / 1000.0).clamp(0.0, 0.25))
        .unwrap_or(0.0);

    let mut fused_speed_mps = state.speed_mps.unwrap_or_else(|| {
        let mut seed = 0.0;
        let mut weight = 0.0;
        if let Some(v) = baro_speed_mps {
            seed += v * 0.75;
            weight += 0.75;
        }
        if let Some(v) = gps_speed_mps {
            seed += v * 0.25;
            weight += 0.25;
        }
        if weight > 0.0 { seed / weight } else { 0.0 }
    });

    if let Some(a) = accel_mps2
        && dt_s > 0.0
    {
        fused_speed_mps += a * dt_s;
    }

    let mut has_measurement = false;
    if let Some(v_baro) = baro_speed_mps {
        fused_speed_mps += 0.35 * (v_baro - fused_speed_mps);
        has_measurement = true;
    }
    if let Some(v_gps) = gps_speed_mps {
        fused_speed_mps += 0.18 * (v_gps - fused_speed_mps);
        has_measurement = true;
    }

    if !has_measurement && accel_mps2.is_none() {
        // Invalid rows still prove transport activity, but cannot renew an
        // estimate after all contributing sensor samples have expired.
        state.speed_mps = None;
        state.last_update_ts_ms = None;
        return None;
    }
    if !has_measurement && state.speed_mps.is_none() {
        return None;
    }

    if let Some(prev_speed_mps) = state.speed_mps {
        let smooth_alpha = if dt_s <= 0.0 {
            1.0
        } else {
            (dt_s / 0.12).clamp(0.15, 1.0)
        };
        fused_speed_mps = prev_speed_mps + smooth_alpha * (fused_speed_mps - prev_speed_mps);
    }

    if fused_speed_mps.abs() < 0.02 {
        fused_speed_mps = 0.0;
    }

    fused_speed_mps = fused_speed_mps.clamp(-800.0, 800.0);
    state.speed_mps = Some(fused_speed_mps);
    state.last_update_ts_ms = Some(ts_ms);
    Some(fused_speed_mps)
}

pub(super) fn battery_bounds_for_source(source: &layout::BatterySourceConfig) -> (f32, f32) {
    let mut empty = if source.empty_voltage.is_finite() {
        source.empty_voltage
    } else {
        BATTERY_MIN_VOLTAGE_DEFAULT
    };
    let mut full = if source.full_voltage.is_finite() {
        source.full_voltage
    } else {
        BATTERY_MAX_VOLTAGE_DEFAULT
    };

    if full <= empty {
        empty = BATTERY_MIN_VOLTAGE_DEFAULT;
        full = BATTERY_MAX_VOLTAGE_DEFAULT;
    }
    (empty, full)
}

pub(super) fn telemetry_values_json(values: &[Option<f32>]) -> Option<String> {
    serde_json::to_string(
        &values
            .iter()
            .map(|v| v.map(|n| n as f64))
            .collect::<Vec<_>>(),
    )
    .ok()
}

pub(super) fn maybe_take_parse_error_report(key: &str, now_ms: u64) -> Option<u64> {
    let reports = PARSE_ERROR_REPORTS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut reports = reports.lock().unwrap();
    let state = reports.entry(key.to_string()).or_default();
    state.pending_count = state.pending_count.saturating_add(1);

    let should_emit = state
        .last_emit_ms
        .map(|last_emit_ms| now_ms.saturating_sub(last_emit_ms) >= PARSE_ERROR_REPORT_INTERVAL_MS)
        .unwrap_or(true);
    if !should_emit {
        return None;
    }

    let count = state.pending_count;
    state.pending_count = 0;
    state.last_emit_ms = Some(now_ms);
    Some(count)
}

pub(super) fn should_report_parse_error(data_type: &str) -> bool {
    !matches!(
        data_type,
        "HEARTBEAT"
            | "DISCOVERY_ANNOUNCE"
            | "DISCOVERY_TIMESYNC_SOURCES"
            | "TIME_SYNC_ANNOUNCE"
            | "TIME_SYNC_REQUEST"
            | "TIME_SYNC_RESPONSE"
            | "VALVE_COMMAND"
            | "FLIGHT_COMMAND"
            | "ACTUATOR_COMMAND"
            | "ABORT"
    )
}

pub(super) fn report_parse_error(
    state: &Arc<AppState>,
    sender_id: &str,
    data_type: &str,
    detail: &str,
) {
    if !should_report_parse_error(data_type) {
        return;
    }
    let now_ms = get_current_timestamp_ms();
    let key = format!("{sender_id}:{data_type}:{detail}");
    let Some(count) = maybe_take_parse_error_report(&key, now_ms) else {
        return;
    };
    let message = format!(
        "{sender_id}: {data_type} parse errors: {count} packet(s) in the last {}s ({detail})",
        PARSE_ERROR_REPORT_INTERVAL_MS / 1000
    );
    let _ = state.add_backend_message(message);
}

#[cfg(test)]
pub(super) fn reset_parse_error_reports() {
    if let Some(reports) = PARSE_ERROR_REPORTS.get() {
        reports.lock().unwrap().clear();
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn emit_derived_battery_rows(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    ts_ms: i64,
    source_timestamp_ms: Option<i64>,
    sender_id: &str,
    input_data_type: &str,
    voltage: f32,
    payload_json: &str,
) {
    if !voltage.is_finite() {
        return;
    }
    let cfg = battery_layout_cfg().clone();
    if cfg.sources.is_empty() {
        return;
    }

    let window_ms = (cfg.estimator.window_seconds.max(30) as i64) * 1000;
    let min_drop_rate = cfg.estimator.min_drop_rate_v_per_min.max(0.000001);

    for source in cfg.sources.iter() {
        if source.sender_id != sender_id || source.input_data_type != input_data_type {
            continue;
        }

        let (_smoothed_voltage, drop_rate_v_per_min) =
            push_battery_sample_and_compute_drop_rate(&source.id, ts_ms, voltage, window_ms);

        let (empty_v, full_v) = battery_bounds_for_source(source);
        let pct = battery_percent(voltage, empty_v, full_v, source.curve_exponent);
        let raw_remaining_min = drop_rate_v_per_min.and_then(|rate| {
            if rate < min_drop_rate {
                return None;
            }
            let remaining_voltage = (voltage - empty_v).max(0.0);
            Some(remaining_voltage / rate)
        });
        let remaining_min = smooth_remaining_minutes(&source.id, ts_ms, raw_remaining_min);
        let (remaining_days, remaining_hours, remaining_minutes_part) =
            battery_runtime_parts(remaining_min);
        let (remaining_days_data_type, remaining_hours_data_type, remaining_minutes_part_data_type) =
            battery_runtime_parts_data_types(&source.remaining_minutes_data_type);

        let rows: Vec<(String, Vec<Option<f32>>)> = vec![
            (source.percent_data_type.clone(), vec![Some(pct)]),
            (
                source.drop_rate_data_type.clone(),
                vec![drop_rate_v_per_min],
            ),
            (
                source.remaining_minutes_data_type.clone(),
                vec![remaining_min],
            ),
            (remaining_days_data_type, vec![remaining_days]),
            (remaining_hours_data_type, vec![remaining_hours]),
            (
                remaining_minutes_part_data_type,
                vec![remaining_minutes_part],
            ),
        ];

        for (data_type, values) in rows {
            if should_persist_telemetry_sample(&data_type, sender_id, ts_ms) {
                queue_db_write(
                    state,
                    db_tx,
                    db_overflow,
                    DbWrite::Telemetry {
                        timestamp_ms: ts_ms,
                        source_timestamp_ms,
                        data_type: data_type.clone(),
                        sender_id: sender_id.to_string(),
                        values_json: telemetry_values_json(&values),
                        payload_json: payload_json.to_string(),
                    },
                )
                .await;
            }

            let row = TelemetryRow {
                timestamp_ms: ts_ms,
                data_type,
                sender_id: sender_id.to_string(),
                values,
                over_range: 0,
                over_range_low: 0,
            };
            crate::telemetry_provenance::note(
                &row,
                source_timestamp_ms.and_then(|source| {
                    crate::telemetry_provenance::canonical_source(
                        source,
                        super::procedure_clock::timestamp_ms(),
                    )
                }),
            );
            state.cache_recent_telemetry(row.clone());
            let _ = state.ws_tx.send(row);
        }
    }
}

pub(super) struct DerivedLoadcellSample<'a> {
    pub(super) ts_ms: i64,
    pub(super) source_timestamp_ms: Option<i64>,
    pub(super) sender_id: &'a str,
    pub(super) sensor_id: &'a str,
    pub(super) raw_value: f32,
    pub(super) payload_json: &'a str,
    pub(super) receipt: crate::gse::ValveReceipt,
}

pub(super) struct PreparedLoadcellRows {
    rows: Vec<(&'static str, Vec<Option<f32>>)>,
    calibration_sensor_id: String,
    config_json: String,
}

/// Perform live conversion exactly once, before any recording await.
pub(super) fn prepare_derived_loadcell_rows(
    state: &Arc<AppState>,
    sample: &DerivedLoadcellSample<'_>,
) -> Option<PreparedLoadcellRows> {
    let calibration_sensor_id = if crate::telemetry_schema::canonical_type_name(sample.sensor_id)
        == crate::telemetry_schema::OX_TANK_PRESSURE
    {
        loadcell::RAW_PRESSURE_TRANSDUCER_DATA_TYPE
    } else {
        sample.sensor_id
    };
    let cfg = state.loadcell_calibration.lock().unwrap().clone();
    let fill_targets = state.fill_targets_snapshot();
    let fill_source = fill_targets.fill_source;
    let temperature = loadcell::recent_adc_temperature(
        state.recent_telemetry_cache.lock().unwrap().iter(),
        sample.sender_id,
        sample.ts_ms,
    );
    // An over-range input (±Inf marker from the DAQ) carries no value: the
    // derived weight (and fill percentage) are published as over range, the
    // filters and zero/noise captures see no sample, and the operator alert
    // comes from DAQ_INPUT_HEALTH (daq_input_health.rs).
    if sample.raw_value.is_infinite() {
        let _ = state.loadcell_processing.filter(
            &cfg,
            sample.sender_id,
            calibration_sensor_id,
            sample.ts_ms,
            f32::NAN,
        );
        state
            .loadcell_processing
            .observe_source(crate::loadcell_zero::SourceSample {
                sender: sample.sender_id,
                sensor: calibration_sensor_id,
                timestamp_ms: sample.ts_ms,
                source_timestamp_ms: sample.source_timestamp_ms,
                source_epoch: sample.receipt.source_epoch,
                received_network_ms: sample.receipt.network_ms,
                raw: sample.raw_value,
                temperature,
            });
        let is_fill_source = calibration_sensor_id == fill_source.sensor();
        if is_fill_source && sample.sender_id == crate::types::Board::DaqBoard.sender_id() {
            *state.latest_fill_mass_kg.lock().unwrap() = None;
            state.gse.lock().unwrap().observe_mass(None);
        }
        let config_json = serde_json::json!({"calibration":cfg,
            "fill_targets":fill_targets,"flight_state":format!("{:?}", *state.state.lock().unwrap())})
        .to_string();
        let marker = Some(sample.raw_value);
        let rows = railed_loadcell_rows(calibration_sensor_id, is_fill_source)
            .into_iter()
            .map(|(kind, _)| (kind, vec![marker]))
            .collect();
        return Some(PreparedLoadcellRows {
            rows,
            calibration_sensor_id: calibration_sensor_id.into(),
            config_json,
        });
    }
    // A clipped load-cell input carries no load information. The raw row is
    // still recorded by the caller; only the converted weight is withheld.
    let railed = loadcell::daq_rails_apply()
        && loadcell::loadcell_volts_at_rail_for(&cfg, calibration_sensor_id, sample.raw_value);
    if let Some(message) = observe_loadcell_rail(
        calibration_sensor_id,
        sample.sender_id,
        railed,
        sample.ts_ms,
        sample.raw_value,
    ) {
        crate::web::emit_warning(state, message);
    }
    state
        .loadcell_processing
        .observe_source(crate::loadcell_zero::SourceSample {
            sender: sample.sender_id,
            sensor: calibration_sensor_id,
            timestamp_ms: sample.ts_ms,
            source_timestamp_ms: sample.source_timestamp_ms,
            source_epoch: sample.receipt.source_epoch,
            received_network_ms: sample.receipt.network_ms,
            // A zero/noise capture must reject clipped samples, never average them.
            raw: if railed { f32::NAN } else { sample.raw_value },
            temperature,
        });
    if railed {
        let _ = state.loadcell_processing.filter(
            &cfg,
            sample.sender_id,
            calibration_sensor_id,
            sample.ts_ms,
            f32::NAN,
        );
        let is_fill_source = calibration_sensor_id == fill_source.sensor();
        if is_fill_source && sample.sender_id == crate::types::Board::DaqBoard.sender_id() {
            *state.latest_fill_mass_kg.lock().unwrap() = None;
            state.gse.lock().unwrap().observe_mass(None);
        }
        let config_json = serde_json::json!({"calibration":cfg,
            "fill_targets":fill_targets,"flight_state":format!("{:?}", *state.state.lock().unwrap())})
        .to_string();
        return Some(PreparedLoadcellRows {
            rows: railed_loadcell_rows(calibration_sensor_id, is_fill_source),
            calibration_sensor_id: calibration_sensor_id.into(),
            config_json,
        });
    }
    let Some(calibrated_value) = loadcell::temperature_corrected_raw(
        &cfg,
        calibration_sensor_id,
        sample.raw_value,
        temperature,
    )
    .map(|raw| {
        state.loadcell_processing.filter(
            &cfg,
            sample.sender_id,
            calibration_sensor_id,
            sample.ts_ms,
            raw,
        )
    })
    .and_then(|raw| loadcell::calibrated_sensor_value(&cfg, calibration_sensor_id, raw)) else {
        let _ = state.loadcell_processing.filter(
            &cfg,
            sample.sender_id,
            calibration_sensor_id,
            sample.ts_ms,
            f32::NAN,
        );
        match calibration_sensor_id {
            sensor
                if sensor == fill_source.sensor()
                    && sample.sender_id == crate::types::Board::DaqBoard.sender_id() =>
            {
                let mut latest = state.latest_fill_mass_kg.lock().unwrap();
                *latest = None;
                state.gse.lock().unwrap().observe_mass(None);
            }
            loadcell::RAW_PRESSURE_TRANSDUCER_DATA_TYPE => {
                state.gse.lock().unwrap().observe_pressure(None);
                let mut pressure = state.latest_ox_tank_pressure.lock().unwrap();
                *pressure = None;
            }
            _ => {}
        }
        return None;
    };
    let mut rows: Vec<(&str, Vec<Option<f32>>)> = match calibration_sensor_id {
        loadcell::RAW_LOADCELL_DATA_TYPE_1000KG => vec![(
            loadcell::DERIVED_WEIGHT_DATA_TYPE,
            vec![Some(calibrated_value)],
        )],
        loadcell::RAW_LOADCELL_DATA_TYPE_50KG => vec![(
            loadcell::DERIVED_WEIGHT_50_DATA_TYPE,
            vec![Some(calibrated_value)],
        )],
        loadcell::RAW_PRESSURE_TRANSDUCER_DATA_TYPE => {
            state.gse.lock().unwrap().observe_pressure_source(
                Some(calibrated_value),
                sample.source_timestamp_ms,
                sample.receipt,
            );
            {
                let mut pressure = state.latest_ox_tank_pressure.lock().unwrap();
                *pressure = Some(calibrated_value);
            }
            vec![(
                loadcell::DERIVED_PRESSURE_TRANSDUCER_CALIBRATED_DATA_TYPE,
                vec![Some(calibrated_value)],
            )]
        }
        _ => Vec::new(),
    };
    if calibration_sensor_id == fill_source.sensor() {
        // KG50 retains a raw display fallback for old layouts, but raw units
        // without a saved calibration must never drive automatic mass cutoff.
        let mass = if calibration_sensor_id == "KG50" && !cfg.extra_channels.contains_key("kg50") {
            None
        } else {
            Some(fill_source.mass(calibrated_value))
        };
        let flight_state = *state.state.lock().unwrap();
        let target = loadcell::active_fill_target_mass_kg(&fill_targets, flight_state);
        if sample.sender_id == crate::types::Board::DaqBoard.sender_id() {
            *state.latest_fill_mass_kg.lock().unwrap() = mass;
            state.gse.lock().unwrap().observe_mass_source(
                mass,
                sample.source_timestamp_ms,
                sample.receipt,
                crate::gse::mass_calibration_signature(&cfg),
            );
        }
        rows.push((
            loadcell::DERIVED_FILL_PERCENT_DATA_TYPE,
            vec![mass.map(|mass| loadcell::fill_percent(target, mass))],
        ));
    }

    let config_json = serde_json::json!({"calibration":cfg,
        "fill_targets":fill_targets,"flight_state":format!("{:?}", *state.state.lock().unwrap())})
    .to_string();
    Some(PreparedLoadcellRows {
        rows,
        calibration_sensor_id: calibration_sensor_id.into(),
        config_json,
    })
}

/// Rows published for a clipped load-cell sample: the weight (and fill
/// percentage, when this sensor drives fill) is explicitly invalid.
fn railed_loadcell_rows(
    sensor: &str,
    is_fill_source: bool,
) -> Vec<(&'static str, Vec<Option<f32>>)> {
    let kind = if sensor == loadcell::RAW_LOADCELL_DATA_TYPE_1000KG {
        loadcell::DERIVED_WEIGHT_DATA_TYPE
    } else {
        loadcell::DERIVED_WEIGHT_50_DATA_TYPE
    };
    let mut rows = vec![(kind, vec![None])];
    if is_fill_source {
        rows.push((loadcell::DERIVED_FILL_PERCENT_DATA_TYPE, vec![None]));
    }
    rows
}

/// Re-alert on a new rail episode no sooner than this after the last alert,
/// so an input flapping at the rail cannot flood the alert list.
const LOADCELL_RAIL_ALERT_HOLDOFF_MS: i64 = 30_000;

#[derive(Debug, Default)]
pub(super) struct LoadcellRailLatch {
    railed: bool,
    last_alert_ms: Option<i64>,
}

impl LoadcellRailLatch {
    /// True when this sample starts a rail episode that should raise an alert.
    pub(super) fn observe(&mut self, railed: bool, now_ms: i64) -> bool {
        if !railed {
            self.railed = false;
            return false;
        }
        if self.railed {
            return false;
        }
        self.railed = true;
        let due = self.last_alert_ms.is_none_or(|last| {
            now_ms.saturating_sub(last) >= LOADCELL_RAIL_ALERT_HOLDOFF_MS || now_ms < last
        });
        if due {
            self.last_alert_ms = Some(now_ms);
        }
        due
    }
}

static LOADCELL_RAIL_LATCHES: OnceLock<Mutex<HashMap<String, LoadcellRailLatch>>> = OnceLock::new();

fn observe_loadcell_rail(
    sensor: &str,
    sender: &str,
    railed: bool,
    now_ms: i64,
    raw: f32,
) -> Option<String> {
    if !matches!(
        sensor,
        loadcell::RAW_LOADCELL_DATA_TYPE_1000KG | loadcell::RAW_LOADCELL_DATA_TYPE_50KG
    ) {
        return None;
    }
    let mut latches = LOADCELL_RAIL_LATCHES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap();
    let start = latches
        .entry(format!("{sender}:{sensor}"))
        .or_default()
        .observe(railed, now_ms);
    start.then(|| loadcell_rail_warning(sensor, raw))
}

/// DAQ_INPUT_HEALTH reported `sensor` at a rail. True when the live-sample
/// rail alert above has not already told the operator: the input is not at a
/// rail in the live stream now and no rail alert went out within the holdoff.
/// Claiming stamps the shared holdoff, so neither path repeats the other.
pub(super) fn claim_daq_rail_alert(sender: &str, sensor: &str, now_ms: i64) -> bool {
    let mut latches = LOADCELL_RAIL_LATCHES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap();
    let latch = latches.entry(format!("{sender}:{sensor}")).or_default();
    let recent = latch.last_alert_ms.is_some_and(|last| {
        now_ms >= last && now_ms.saturating_sub(last) < LOADCELL_RAIL_ALERT_HOLDOFF_MS
    });
    if latch.railed || recent {
        return false;
    }
    latch.last_alert_ms = Some(now_ms);
    true
}

pub(super) fn loadcell_rail_warning(sensor: &str, raw: f32) -> String {
    let label = if sensor == loadcell::RAW_LOADCELL_DATA_TYPE_1000KG {
        "1000 kg"
    } else {
        "50 kg"
    };
    format!(
        "{label} load cell input is at its ADC/amplifier rail ({raw} V); weight is shown as invalid until it returns to range. Check the load cell wiring and DAQ supply."
    )
}

pub(super) async fn emit_derived_loadcell_rows(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    sample: DerivedLoadcellSample<'_>,
    prepared: PreparedLoadcellRows,
) {
    let PreparedLoadcellRows {
        rows,
        calibration_sensor_id,
        config_json,
    } = prepared;
    for (data_type, values) in rows {
        if should_persist_telemetry_sample(data_type, sample.sender_id, sample.ts_ms) {
            queue_db_write(
                state,
                db_tx,
                db_overflow,
                DbWrite::Telemetry {
                    timestamp_ms: sample.ts_ms,
                    source_timestamp_ms: sample.source_timestamp_ms,
                    data_type: data_type.to_string(),
                    sender_id: sample.sender_id.to_string(),
                    values_json: crate::over_range::marked_values_json(&values),
                    payload_json: sample.payload_json.to_string(),
                },
            )
            .await;
        }

        let row = TelemetryRow::marked(
            sample.ts_ms,
            data_type.to_string(),
            sample.sender_id.to_string(),
            values,
        );
        crate::telemetry_provenance::note(
            &row,
            sample.source_timestamp_ms.and_then(|source| {
                crate::telemetry_provenance::canonical_source(
                    source,
                    super::procedure_clock::timestamp_ms(),
                )
            }),
        );
        state.cache_recent_telemetry(row.clone());
        let _ = state.ws_tx.send(row);
    }
    static RECORDED: OnceLock<Mutex<HashMap<String, (String, i64)>>> = OnceLock::new();
    let key = format!(
        "{}:{:?}:{}:{}",
        state.placeholder_db_path,
        state.recording_status_snapshot().db_path,
        sample.sender_id,
        calibration_sensor_id
    );
    let changed = {
        let mut last = RECORDED
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        let changed = last.get(&key).is_none_or(|(value, ts)| {
            value != &config_json
                || sample.ts_ms.saturating_sub(*ts) >= 10_000
                || sample.ts_ms < *ts
        });
        if changed {
            if last.len() >= 128 {
                last.clear();
            }
            last.insert(key, (config_json.clone(), sample.ts_ms));
        }
        changed
    };
    if changed {
        queue_db_write(
            state,
            db_tx,
            db_overflow,
            DbWrite::Calibration {
                timestamp_ms: sample.ts_ms,
                sender_id: sample.sender_id.into(),
                sensor_id: calibration_sensor_id,
                config_json,
            },
        )
        .await;
    }
}

pub(super) async fn emit_derived_vehicle_speed_row(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    ts_ms: i64,
    source_timestamp_ms: Option<i64>,
    speed_mps: f32,
    payload_json: &str,
) {
    let values = vec![Some(speed_mps)];
    if should_persist_telemetry_sample(VEHICLE_SPEED_DATA_TYPE, "", ts_ms) {
        queue_db_write(
            state,
            db_tx,
            db_overflow,
            DbWrite::Telemetry {
                timestamp_ms: ts_ms,
                source_timestamp_ms,
                data_type: VEHICLE_SPEED_DATA_TYPE.to_string(),
                sender_id: String::new(),
                values_json: telemetry_values_json(&values),
                payload_json: payload_json.to_string(),
            },
        )
        .await;
    }

    let row = TelemetryRow {
        timestamp_ms: ts_ms,
        data_type: VEHICLE_SPEED_DATA_TYPE.to_string(),
        sender_id: String::new(),
        values,
        over_range: 0,
        over_range_low: 0,
    };
    crate::telemetry_provenance::note(
        &row,
        source_timestamp_ms.and_then(|source| {
            crate::telemetry_provenance::canonical_source(
                source,
                super::procedure_clock::timestamp_ms(),
            )
        }),
    );
    state.cache_recent_telemetry(row.clone());
    let _ = state.ws_tx.send(row);
}

pub(super) fn normalized_gps_values(
    state: &Arc<AppState>,
    sender_id: &str,
    raw_values: &[Option<f32>],
) -> Vec<Option<f32>> {
    let lat = raw_values.first().copied().flatten();
    let lon = raw_values.get(1).copied().flatten();
    let alt = raw_values.get(2).copied().flatten();

    {
        let mut fixes = state.latest_gps_fix_by_sender.lock().unwrap();
        fixes.insert(sender_id.to_string(), vec![lat, lon, alt]);
    }

    vec![lat, lon, alt]
}

pub(super) fn f32_values_from_payload_bytes(bytes: &[u8]) -> Option<Vec<Option<f32>>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(size_of::<f32>()) {
        return None;
    }

    Some(
        bytes
            .as_chunks::<{ size_of::<f32>() }>()
            .0
            .iter()
            .map(|chunk| {
                let value = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                value.is_finite().then_some(value)
            })
            .collect(),
    )
}

pub(super) fn telemetry_f32_values(pkt: &Packet) -> Option<Vec<Option<f32>>> {
    match pkt.data_as_f32() {
        Ok(values) => Some(
            values
                .into_iter()
                .map(|v| v.is_finite().then_some(v))
                .collect(),
        ),
        Err(_) if pkt.data_type() == crate::telemetry_schema::data_type("GPS_DATA") => {
            f32_values_from_payload_bytes(pkt.payload())
        }
        Err(_) => None,
    }
}

/// Like [`telemetry_f32_values`], but a DAQ over-range type keeps its ±Inf
/// over-range markers (crate::over_range); NaN is still "no data".
pub(super) fn telemetry_f32_values_marked(
    pkt: &Packet,
    sender_id: &str,
) -> Option<Vec<Option<f32>>> {
    if !crate::over_range::daq_type_carries_markers(sender_id, &pkt.data_type().as_str()) {
        return telemetry_f32_values(pkt);
    }
    pkt.data_as_f32().ok().map(|values| {
        values
            .into_iter()
            .map(|v| (!v.is_nan()).then_some(v))
            .collect()
    })
}

type TelemetryValues = Vec<Option<f32>>;

pub(super) fn split_imu_values(
    values: &[Option<f32>],
) -> Option<(TelemetryValues, TelemetryValues)> {
    if values.len() < 6 {
        return None;
    }

    Some((values[..3].to_vec(), values[3..6].to_vec()))
}

// Combined publication occupies one existing DAQ load-cell packet slot.
// Keep the original vector for raw exports plus canonical KG1000 so existing
// calibration, derived mass, charts and recordings retain their exact path.
/// Station-side chamber PT presence (LoadcellCalibrationFile::chamber_pt_installed),
/// 1 = installed, 0 = not installed; shown as a label on the chamber card.
pub(crate) const CHAMBER_PT_INSTALLED_DATA_TYPE: &str = "COMBUSTION_CHAMBER_PT_INSTALLED";

fn chamber_pressure_rows(
    sender: &str,
    values: &[Option<f32>],
    chamber_pt_installed: bool,
) -> Vec<(String, Vec<Option<f32>>)> {
    if sender != "DAQ" || values.len() != 3 {
        return Vec::new();
    }
    let mut rows = vec![("DAQ_LOADCELL_CHAMBER".into(), values.to_vec())];
    // The pressure input is independent of the load cell. A failed load-cell
    // conversion must not hide an otherwise valid chamber-pressure sample.
    // An over-range KG1000 (±Inf marker) is published as over range.
    if values[0].is_some_and(|v| !v.is_nan()) {
        rows.push(("KG1000".into(), vec![values[0]]));
    }
    if !chamber_pt_installed {
        // An open 0-5 V input reads about 0 V: never show it as 0 psig. The
        // raw DAQ_LOADCELL_CHAMBER vector above is still recorded.
        rows.push(("COMBUSTION_CHAMBER_PRESSURE".into(), vec![None]));
        rows.push(("COMBUSTION_CHAMBER_RANGE_STATUS".into(), vec![None]));
        rows.push((CHAMBER_PT_INSTALLED_DATA_TYPE.into(), vec![Some(0.0)]));
        return rows;
    }
    // CH6 over range (±Inf from the DAQ in psig and/or volts): every chamber
    // row derived from it is over range too, never a number.
    let marker = [values[1], values[2]]
        .into_iter()
        .flatten()
        .find(|x| x.is_infinite());
    if let Some(marker) = marker {
        rows.push(("COMBUSTION_CHAMBER_PRESSURE".into(), vec![Some(marker)]));
        let volts = values[2].filter(|x| x.is_infinite()).unwrap_or(marker);
        rows.push(("COMBUSTION_CHAMBER_VOLTAGE".into(), vec![Some(volts)]));
        rows.push(("COMBUSTION_CHAMBER_RANGE_STATUS".into(), vec![Some(marker)]));
        rows.push((CHAMBER_PT_INSTALLED_DATA_TYPE.into(), vec![Some(1.0)]));
        return rows;
    }
    if values[1].is_some_and(|x| x.is_finite() && (-5280.0..=5280.0).contains(&x))
        && values[2].is_some_and(|x| x.is_finite() && (-26.4..=26.4).contains(&x))
    {
        rows.push(("COMBUSTION_CHAMBER_PRESSURE".into(), vec![values[1]]));
        rows.push(("COMBUSTION_CHAMBER_VOLTAGE".into(), vec![values[2]]));
        // Source-owned idle suppression may report zero pressure while its
        // raw connector voltage still reveals an electrical range fault.
        let outside_nominal = values[1].is_some_and(|x| !(0.0..=1000.0).contains(&x))
            || values[2].is_some_and(|x| !(0.0..=5.0).contains(&x));
        rows.push((
            "COMBUSTION_CHAMBER_RANGE_STATUS".into(),
            vec![Some(if outside_nominal { 1.0 } else { 0.0 })],
        ));
        rows.push((CHAMBER_PT_INSTALLED_DATA_TYPE.into(), vec![Some(1.0)]));
    }
    rows
}

#[cfg(test)]
mod chamber_pressure_tests {
    use super::{CHAMBER_PT_INSTALLED_DATA_TYPE, chamber_pressure_rows};
    #[test]
    fn combined_preserves_loadcell_and_valid_zero_pressure() {
        let rows = chamber_pressure_rows("DAQ", &[Some(-0.125), Some(0.0), Some(0.0)], true);
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[1], ("KG1000".into(), vec![Some(-0.125)]));
        assert_eq!(
            rows[2],
            ("COMBUSTION_CHAMBER_PRESSURE".into(), vec![Some(0.0)])
        );
    }
    #[test]
    fn omega_overrange_remains_visible_and_is_flagged() {
        let rows = chamber_pressure_rows("DAQ", &[Some(1.0), Some(1020.0), Some(5.1)], true);
        assert!(
            rows.iter()
                .any(|(kind, v)| kind == "COMBUSTION_CHAMBER_PRESSURE" && v == &vec![Some(1020.0)])
        );
        assert!(rows.iter().any(|(kind,v)|kind=="COMBUSTION_CHAMBER_RANGE_STATUS"&&v==&vec![Some(1.0)]));
    }
    #[test]
    fn chamber_pt_not_installed_reads_not_installed_never_zero_psig() {
        // No PT on P4 (2026-11-16): the open input reads about 0 V.
        let rows = chamber_pressure_rows("DAQ", &[Some(0.209), Some(1.6), Some(0.008)], false);
        let get = |kind: &str| rows.iter().find(|(k, _)| k == kind).map(|(_, v)| v.clone());
        assert_eq!(
            get("COMBUSTION_CHAMBER_PRESSURE"),
            Some(vec![None]),
            "no 0 psig"
        );
        assert_eq!(get("COMBUSTION_CHAMBER_RANGE_STATUS"), Some(vec![None]));
        assert_eq!(get("COMBUSTION_CHAMBER_VOLTAGE"), None);
        assert_eq!(get(CHAMBER_PT_INSTALLED_DATA_TYPE), Some(vec![Some(0.0)]));
        assert_eq!(
            get("KG1000"),
            Some(vec![Some(0.209)]),
            "the load cell is unaffected"
        );
        assert_eq!(
            get("DAQ_LOADCELL_CHAMBER"),
            Some(vec![Some(0.209), Some(1.6), Some(0.008)]),
            "raw kept"
        );
        let rows = chamber_pressure_rows("DAQ", &[Some(0.209), Some(1.6), Some(0.008)], true);
        let get = |kind: &str| rows.iter().find(|(k, _)| k == kind).map(|(_, v)| v.clone());
        assert_eq!(get("COMBUSTION_CHAMBER_PRESSURE"), Some(vec![Some(1.6)]));
        assert_eq!(get(CHAMBER_PT_INSTALLED_DATA_TYPE), Some(vec![Some(1.0)]));
    }

    #[test]
    fn invalid_loadcell_does_not_hide_valid_chamber_pressure() {
        let rows = chamber_pressure_rows("DAQ", &[None, Some(500.0), Some(2.5)], true);
        assert!(!rows.iter().any(|(kind, _)| kind == "KG1000"));
        assert!(
            rows.iter()
                .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_PRESSURE"
                    && values == &vec![Some(500.0)])
        );
        assert!(
            rows.iter()
                .any(|(kind, _)| kind == "COMBUSTION_CHAMBER_VOLTAGE")
        );
    }

    #[test]
    fn conditioned_zero_does_not_hide_raw_electrical_range_faults() {
        for raw_voltage in [-0.03, 5.01] {
            let rows =
                chamber_pressure_rows("DAQ", &[Some(1.25), Some(0.0), Some(raw_voltage)], true);
            assert!(
                rows.iter()
                    .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_PRESSURE"
                        && values == &vec![Some(0.0)])
            );
            assert!(
                rows.iter()
                    .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_VOLTAGE"
                        && values == &vec![Some(raw_voltage)])
            );
            assert!(
                rows.iter()
                    .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_RANGE_STATUS"
                        && values == &vec![Some(1.0)])
            );
            assert_eq!(rows[1], ("KG1000".into(), vec![Some(1.25)]));
        }
    }

    #[test]
    fn source_pressure_is_forwarded_without_a_second_cutoff_or_offset() {
        for (pressure, raw_voltage) in [(3.0, 0.015), (0.0, 0.0224), (4.5, 0.0225), (500.0, 2.5)] {
            let rows = chamber_pressure_rows(
                "DAQ",
                &[Some(1.25), Some(pressure), Some(raw_voltage)],
                true,
            );
            // Historical/older-source readings stay as recorded; conditioning
            // belongs to the DAQ firmware and is not silently applied twice.
            assert_eq!(
                rows[0].1,
                vec![Some(1.25), Some(pressure), Some(raw_voltage)]
            );
            assert!(
                rows.iter()
                    .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_PRESSURE"
                        && values == &vec![Some(pressure)])
            );
            assert!(
                rows.iter()
                    .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_RANGE_STATUS"
                        && values == &vec![Some(0.0)])
            );
        }
    }

    #[test]
    fn missing_or_nonfinite_chamber_source_is_never_fabricated_zero() {
        for (pressure, voltage) in [
            (None, None),
            (Some(f32::NAN), Some(0.015)),
            (Some(0.0), Some(f32::NAN)),
            (Some(f32::NAN), Some(f32::NAN)),
        ] {
            let rows = chamber_pressure_rows("DAQ", &[Some(1.25), pressure, voltage], true);
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1], ("KG1000".into(), vec![Some(1.25)]));
        }
    }

    #[test]
    fn over_range_chamber_and_loadcell_publish_markers_never_numbers() {
        // CH6 above +full scale: the DAQ publishes +Inf psig and +Inf V.
        let rows = chamber_pressure_rows(
            "DAQ",
            &[Some(1.25), Some(f32::INFINITY), Some(f32::INFINITY)],
            true,
        );
        let get = |kind: &str| rows.iter().find(|(k, _)| k == kind).map(|(_, v)| v.clone());
        assert_eq!(
            get("COMBUSTION_CHAMBER_PRESSURE"),
            Some(vec![Some(f32::INFINITY)])
        );
        assert_eq!(
            get("COMBUSTION_CHAMBER_VOLTAGE"),
            Some(vec![Some(f32::INFINITY)])
        );
        assert_eq!(
            get("COMBUSTION_CHAMBER_RANGE_STATUS"),
            Some(vec![Some(f32::INFINITY)])
        );
        assert_eq!(get("KG1000"), Some(vec![Some(1.25)]));
        // KG1000 below -full scale with a valid chamber.
        let rows = chamber_pressure_rows(
            "DAQ",
            &[Some(f32::NEG_INFINITY), Some(500.0), Some(2.5)],
            true,
        );
        let get = |kind: &str| rows.iter().find(|(k, _)| k == kind).map(|(_, v)| v.clone());
        assert_eq!(get("KG1000"), Some(vec![Some(f32::NEG_INFINITY)]));
        assert_eq!(get("COMBUSTION_CHAMBER_PRESSURE"), Some(vec![Some(500.0)]));
        // The markers become None plus over-range bits in the published row.
        let row = crate::types::TelemetryRow::marked(
            1,
            "KG1000".into(),
            "DAQ".into(),
            get("KG1000").unwrap(),
        );
        assert_eq!(
            (row.values.clone(), row.over_range, row.over_range_low),
            (vec![None], 1, 1)
        );
        let json = serde_json::to_value(&row).unwrap();
        assert_eq!(json["values"], serde_json::json!([null]));
        assert_eq!(
            (json["over_range"].as_u64(), json["over_range_low"].as_u64()),
            (Some(1), Some(1))
        );
        let plain =
            crate::types::TelemetryRow::marked(1, "KG1000".into(), "DAQ".into(), vec![Some(1.0)]);
        let json = serde_json::to_value(&plain).unwrap();
        assert!(
            json.get("over_range").is_none() && json.get("over_range_low").is_none(),
            "omitted when 0"
        );
        let back: crate::types::TelemetryRow =
            serde_json::from_value(serde_json::to_value(&row).unwrap()).unwrap();
        assert_eq!((back.over_range, back.over_range_low), (1, 1));
    }

    #[test]
    fn malformed_or_other_sender_cannot_fabricate_pressure() {
        assert!(chamber_pressure_rows("VB", &[Some(1.0); 3], true).is_empty());
        assert!(chamber_pressure_rows("DAQ", &[Some(1.0); 2], true).is_empty());
        let rows = chamber_pressure_rows("DAQ", &[Some(1.0), None, Some(f32::NAN)], true);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].0, "KG1000");
    }
}

pub(super) fn telemetry_rows_from_packet_values(
    state: &Arc<AppState>,
    pkt: &Packet,
    sender_id: &str,
    mut values: Vec<Option<f32>>,
) -> Vec<(String, Vec<Option<f32>>)> {
    if &*pkt.data_type().as_str() == "DAQ_LOADCELL_CHAMBER" {
        let installed = state
            .loadcell_calibration
            .lock()
            .unwrap()
            .chamber_pt_installed;
        return chamber_pressure_rows(sender_id, &values, installed);
    }
    if matches!(&*pkt.data_type().as_str(), "KG50" | "DAQ_KG50_SELECTED") {
        if sender_id != "DAQ" {
            return Vec::new();
        }
        if let Some(reported) = loadcell::reported_kg50_input(&pkt.data_type().as_str(), &values) {
            state.kg50_input_sync.observe(reported);
        }
        let input = state.loadcell_calibration.lock().unwrap().kg50_input;
        return loadcell::selected_kg50_value(input, &pkt.data_type().as_str(), &values)
            .map(|value| vec![("KG50".into(), vec![Some(value)])])
            .unwrap_or_default();
    }
    match pkt.data_type() {
        ty if ty == crate::telemetry_schema::data_type("GPS_DATA") => {
            values = normalized_gps_values(state, sender_id, &values);
            vec![(
                crate::telemetry_schema::data_type("GPS_DATA")
                    .as_str()
                    .to_string(),
                values,
            )]
        }
        ty if ty == crate::telemetry_schema::data_type("IMU_DATA") => split_imu_values(&values)
            .map(|(accel, gyro)| {
                vec![
                    (
                        crate::telemetry_schema::data_type("ACCEL_DATA")
                            .as_str()
                            .to_string(),
                        accel,
                    ),
                    (
                        crate::telemetry_schema::data_type("GYRO_DATA")
                            .as_str()
                            .to_string(),
                        gyro,
                    ),
                ]
            })
            .unwrap_or_else(|| {
                vec![(
                    crate::telemetry_schema::data_type("IMU_DATA")
                        .as_str()
                        .to_string(),
                    values,
                )]
            }),
        // A legacy wire name (e.g. FUEL_TANK_PRESSURE from older valve-board
        // firmware) becomes its canonical row name here, at ingress.
        ty => vec![(
            crate::telemetry_schema::canonical_type_name(&ty.as_str()).to_string(),
            values,
        )],
    }
}

pub(super) fn is_fill_system_battery_sender(sender_id: &str) -> bool {
    matches!(
        canonical_sender_id(sender_id),
        sender if sender == Board::GatewayBoard.sender_id()
    )
}

pub(super) fn update_fill_system_low_voltage_latch(voltage: f32) -> bool {
    if !voltage.is_finite() {
        return false;
    }

    let mut latched = FILL_SYSTEM_LOW_VOLTAGE_LATCHED
        .get_or_init(|| Mutex::new(false))
        .lock()
        .unwrap();
    if voltage > FILL_SYSTEM_LOW_VOLTAGE_RELATCH_THRESHOLD {
        *latched = false;
        return false;
    }

    if voltage <= FILL_SYSTEM_LOW_VOLTAGE_WARN_THRESHOLD && !*latched {
        *latched = true;
        return true;
    }

    false
}

#[cfg(test)]
pub(super) fn reset_fill_system_low_voltage_latch_for_tests() {
    if let Some(latched) = FILL_SYSTEM_LOW_VOLTAGE_LATCHED.get() {
        *latched.lock().unwrap() = false;
    }
}

pub(super) async fn handle_gps_satellite_count_packet(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    pkt: &Packet,
    payload_json: &str,
) -> Option<TelemetryRow> {
    let count = pkt.data_as_u8().ok().and_then(|v| v.first().copied())?;
    let ts_ms = get_current_timestamp_ms() as i64;
    let sender_id = state.canonical_network_sender_id(pkt.sender());
    crate::antenna::observe_source_satellites(
        &sender_id,
        count,
        crate::network_stamp::Stamp::of(pkt),
    );

    {
        let mut sats = state.latest_gps_satellites_by_sender.lock().unwrap();
        sats.insert(sender_id.clone(), count);
    }

    let values = vec![Some(count as f32)];
    if should_persist_telemetry_sample(GPS_SATELLITES_DATA_TYPE, &sender_id, ts_ms) {
        queue_db_write(
            state,
            db_tx,
            db_overflow,
            DbWrite::Telemetry {
                timestamp_ms: ts_ms,
                source_timestamp_ms: Some(pkt.timestamp() as i64),
                data_type: GPS_SATELLITES_DATA_TYPE.to_string(),
                sender_id: sender_id.clone(),
                values_json: telemetry_values_json(&values),
                payload_json: payload_json.to_string(),
            },
        )
        .await;
    }

    Some(TelemetryRow {
        timestamp_ms: ts_ms,
        data_type: GPS_SATELLITES_DATA_TYPE.to_string(),
        sender_id,
        values,
        over_range: 0,
        over_range_low: 0,
    })
}

pub(super) fn smooth_remaining_minutes(
    source_id: &str,
    ts_ms: i64,
    raw: Option<f32>,
) -> Option<f32> {
    const REMAINING_EMA_ALPHA: f32 = 0.05;
    const REMAINING_MAX_STEP_MIN_PER_SEC: f32 = 0.08;

    let by_source = BATTERY_ESTIMATOR_STATE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = by_source.lock().unwrap();
    let state = map.entry(source_id.to_string()).or_default();
    let Some(raw_val) = raw.filter(|v| v.is_finite()) else {
        state.ema_remaining_min = None;
        return None;
    };

    let dt_s = state
        .last_ts_ms
        .map(|t0| (ts_ms.saturating_sub(t0) as f32 / 1000.0).clamp(0.0, 10.0))
        .unwrap_or(0.0);
    let prev = state
        .ema_remaining_min
        .filter(|v| v.is_finite())
        .unwrap_or(raw_val);
    let max_step = REMAINING_MAX_STEP_MIN_PER_SEC * dt_s.max(0.02);
    let slewed = raw_val.clamp(prev - max_step, prev + max_step);
    let smoothed = prev + REMAINING_EMA_ALPHA * (slewed - prev);
    state.ema_remaining_min = Some(smoothed.max(0.0));
    state.ema_remaining_min
}

#[cfg(test)]
mod invalid_analog_tests {
    use super::*;
    #[test]
    fn missing_sensor_values_cannot_refresh_an_expired_vehicle_speed() {
        let mut state = SpeedEstimatorState::default();
        let baro = crate::telemetry_schema::data_type("BAROMETER_DATA").as_str();
        assert!(
            update_vehicle_speed_state(
                &mut state,
                &baro,
                1000,
                &[Some(100.0), Some(100000.0), Some(20.0)]
            )
            .is_none()
        );
        assert!(
            update_vehicle_speed_state(
                &mut state,
                &baro,
                1200,
                &[Some(102.0), Some(100000.0), Some(20.0)]
            )
            .is_some()
        );
        assert!(update_vehicle_speed_state(&mut state, &baro, 2700, &[None, None, None]).is_some());
        // The last actual altitude-derived speed is now beyond the existing
        // 1500 ms barometer freshness bound. No other sensor ever contributed.
        assert!(update_vehicle_speed_state(&mut state, &baro, 2701, &[None, None, None]).is_none());
        assert!(
            update_vehicle_speed_state(&mut state, &baro, 60000, &[None, None, None]).is_none()
        );
        assert!(state.speed_mps.is_none());
        assert!(state.last_update_ts_ms.is_none());
        // Recovery needs actual altitude samples; the expired estimate is not
        // used to seed a new speed merely because a packet arrived.
        assert!(
            update_vehicle_speed_state(
                &mut state,
                &baro,
                60200,
                &[Some(200.0), Some(100000.0), Some(20.0)]
            )
            .is_none()
        );
        assert!(
            update_vehicle_speed_state(
                &mut state,
                &baro,
                60400,
                &[Some(202.0), Some(100000.0), Some(20.0)]
            )
            .is_some()
        );
    }
    /// BAROMETER_DATA arrives as (alt, prs, tmp): speed follows the altitude,
    /// not the constant sensor temperature.
    #[test]
    fn vehicle_speed_reads_barometer_altitude_in_fc_order() {
        let mut state = SpeedEstimatorState::default();
        let baro = crate::telemetry_schema::data_type("BAROMETER_DATA").as_str();
        update_vehicle_speed_state(
            &mut state,
            &baro,
            1000,
            &[Some(100.0), Some(100_000.0), Some(21.5)],
        );
        let speed = update_vehicle_speed_state(
            &mut state,
            &baro,
            1200,
            &[Some(104.0), Some(99_950.0), Some(21.5)],
        )
        .expect("two altitude samples give a speed");
        assert!(speed > 1.0, "{speed}");
    }
    #[test]
    fn speed_expiry_preserves_existing_accelerometer_and_gps_bounds() {
        let baro = crate::telemetry_schema::data_type("BAROMETER_DATA").as_str();
        let mut state = SpeedEstimatorState {
            speed_mps: Some(5.0),
            last_update_ts_ms: Some(1000),
            accel_mps2: Some(0.0),
            accel_ts_ms: Some(1000),
            ..Default::default()
        };
        assert!(update_vehicle_speed_state(&mut state, &baro, 1600, &[None, None, None]).is_some());
        assert!(update_vehicle_speed_state(&mut state, &baro, 1601, &[None, None, None]).is_none());
        state = SpeedEstimatorState {
            speed_mps: Some(5.0),
            gps_speed_mps: Some(5.0),
            gps_speed_ts_ms: Some(1000),
            ..Default::default()
        };
        assert!(update_vehicle_speed_state(&mut state, &baro, 5500, &[None, None, None]).is_some());
        assert!(update_vehicle_speed_state(&mut state, &baro, 5501, &[None, None, None]).is_none());
    }
    #[test]
    fn unavailable_adc_values_do_not_poison_battery_estimator() {
        let source = "invalid-analog-regression";
        let (invalid, rate) =
            push_battery_sample_and_compute_drop_rate(source, 1000, f32::NAN, 60000);
        assert!(invalid.is_nan() && rate.is_none());
        let (valid, _) = push_battery_sample_and_compute_drop_rate(source, 2000, 12.0, 60000);
        assert_eq!(valid, 12.0);
        push_battery_sample_and_compute_drop_rate(source, 3000, f32::INFINITY, 60000);
        let (valid, _) = push_battery_sample_and_compute_drop_rate(source, 4000, 12.0, 60000);
        assert_eq!(valid, 12.0);
        assert!(smooth_remaining_minutes(source, 1000, Some(f32::NAN)).is_none());
        assert_eq!(
            smooth_remaining_minutes(source, 2000, Some(10.0)),
            Some(10.0)
        );
    }
    #[test]
    fn nonfinite_wire_values_are_missing_without_discarding_other_channels() {
        let bytes: Vec<u8> = [f32::NAN, 0.0000277, f32::INFINITY, f32::NEG_INFINITY]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        assert_eq!(
            f32_values_from_payload_bytes(&bytes),
            Some(vec![None, Some(0.0000277), None, None])
        );
    }
}

#[cfg(test)]
mod loadcell_rail_tests {
    use super::*;

    #[test]
    fn daq_rail_reports_and_live_rail_alerts_share_one_holdoff() {
        let sender = "DAQRAILCLAIM";
        // Live samples alerted first: the DAQ report is not repeated.
        assert!(observe_loadcell_rail("KG1000", sender, true, 1_000, 3.375).is_some());
        assert!(!claim_daq_rail_alert(sender, "KG1000", 2_000), "railed now");
        assert!(observe_loadcell_rail("KG1000", sender, false, 3_000, 0.2).is_none());
        assert!(
            !claim_daq_rail_alert(sender, "KG1000", 20_000),
            "within 30 s of the live alert"
        );
        // A brief rail the stream missed: the DAQ report alerts once, and
        // holds off the next live-sample alert.
        assert!(claim_daq_rail_alert(sender, "KG1000", 40_000));
        assert!(!claim_daq_rail_alert(sender, "KG1000", 41_000));
        assert!(observe_loadcell_rail("KG1000", sender, true, 45_000, 3.375).is_none());
        assert!(
            claim_daq_rail_alert(sender, "KG50", 45_000),
            "each load cell separately"
        );
    }

    #[test]
    fn rail_alert_fires_once_per_episode_with_holdoff() {
        let mut latch = LoadcellRailLatch::default();
        assert!(latch.observe(true, 1_000));
        assert!(
            !latch.observe(true, 1_100),
            "continuing episode is not re-alerted"
        );
        assert!(!latch.observe(false, 1_200));
        assert!(
            !latch.observe(true, 1_300),
            "flapping inside the holdoff stays quiet"
        );
        assert!(!latch.observe(false, 40_000));
        assert!(
            latch.observe(true, 40_100),
            "a new episode after the holdoff alerts"
        );
    }

    #[test]
    fn railed_rows_publish_invalid_weight_and_fill() {
        assert_eq!(
            railed_loadcell_rows("KG1000", false),
            vec![(loadcell::DERIVED_WEIGHT_DATA_TYPE, vec![None])]
        );
        assert_eq!(
            railed_loadcell_rows("KG50", true),
            vec![
                (loadcell::DERIVED_WEIGHT_50_DATA_TYPE, vec![None]),
                (loadcell::DERIVED_FILL_PERCENT_DATA_TYPE, vec![None]),
            ]
        );
        assert!(loadcell_rail_warning("KG1000", 0.19427338).contains("1000 kg"));
    }
}
