use super::prelude::*;
use super::{get_current_timestamp_ms, queue_db_write};

mod loadcell_rows;
mod packet_values;
pub(super) use loadcell_rows::*;
pub(crate) use packet_values::*;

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

#[cfg(test)]
mod chamber_pressure_tests;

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
            vec![
                (loadcell::DERIVED_WEIGHT_DATA_TYPE, vec![None]),
                (crate::thrust_load::DERIVED_DATA_TYPE, vec![None]),
            ]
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
