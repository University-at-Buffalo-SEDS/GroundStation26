//! Vehicle speed, GPS/IMU value decoding, chamber pressure rows and telemetry rows from packets.

use super::*;

pub(in crate::telemetry_task) async fn emit_derived_vehicle_speed_row(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    ts_ms: i64,
    source_timestamp_ms: Option<i64>,
    speed_mps: f32,
    payload_json: &str,
) {
    emit_derived_values_row(
        state,
        db_tx,
        db_overflow,
        (ts_ms, source_timestamp_ms),
        (VEHICLE_SPEED_DATA_TYPE, ""),
        vec![Some(speed_mps)],
        payload_json,
    )
    .await;
}

/// A derived row (`data_type` from `sender_id`): stored, cached and sent
/// to the UIs like a received one.
pub(in crate::telemetry_task) async fn emit_derived_values_row(
    state: &Arc<AppState>,
    db_tx: &mpsc::Sender<DbQueueItem>,
    db_overflow: &DbOverflow,
    (ts_ms, source_timestamp_ms): (i64, Option<i64>),
    (data_type, sender_id): (&str, &str),
    values: Vec<Option<f32>>,
    payload_json: &str,
) {
    if should_persist_telemetry_sample(data_type, sender_id, ts_ms) {
        queue_db_write(
            state,
            db_tx,
            db_overflow,
            DbWrite::Telemetry {
                timestamp_ms: ts_ms,
                source_timestamp_ms,
                data_type: data_type.to_string(),
                sender_id: sender_id.to_string(),
                values_json: telemetry_values_json(&values),
                payload_json: payload_json.to_string(),
            },
        )
        .await;
    }

    let row = TelemetryRow {
        timestamp_ms: ts_ms,
        data_type: data_type.to_string(),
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
                super::super::procedure_clock::timestamp_ms(),
            )
        }),
    );
    state.cache_recent_telemetry(row.clone());
    let _ = state.ws_tx.send(row);
}
pub(in crate::telemetry_task) fn normalized_gps_values(
    state: &Arc<AppState>,
    sender_id: &str,
    raw_values: &[Option<f32>],
) -> Vec<Option<f32>> {
    // Keep every element: GPS_NAV (11 values: position, NED velocity,
    // accuracies, fix type, satellites) or GPS_DATA (3). Readers decode both
    // through crate::gps_fix::GpsFix. Anything shorter than lat/lon/alt is
    // padded so the position indices stay addressable.
    let mut values = raw_values.to_vec();
    if values.len() < crate::gps_fix::GPS_DATA_LEN {
        values.resize(crate::gps_fix::GPS_DATA_LEN, None);
    }

    {
        let mut fixes = state.latest_gps_fix_by_sender.lock().unwrap();
        fixes.insert(sender_id.to_string(), values.clone());
    }

    values
}
pub(in crate::telemetry_task) fn f32_values_from_payload_bytes(
    bytes: &[u8],
) -> Option<Vec<Option<f32>>> {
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
pub(in crate::telemetry_task) fn telemetry_f32_values(pkt: &Packet) -> Option<Vec<Option<f32>>> {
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
pub(in crate::telemetry_task) fn telemetry_f32_values_marked(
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
pub(super) type TelemetryValues = Vec<Option<f32>>;
pub(in crate::telemetry_task) fn split_imu_values(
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
pub(super) fn chamber_pressure_rows(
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
/// `DAQ_LOADCELL_CHAMBER` [AMP1 volts, chamber psig, chamber V]: the KG1000
/// row only while the station selects AMP1, so a stale AMP1 report never
/// takes the P5 calibration. The chamber rows are kept either way.
pub(crate) fn amp1_chamber_rows(
    sender: &str,
    selected: loadcell::Kg1000Input,
    values: &[Option<f32>],
    chamber_pt_installed: bool,
) -> Vec<(String, Vec<Option<f32>>)> {
    let mut rows = chamber_pressure_rows(sender, values, chamber_pt_installed);
    if selected != loadcell::Kg1000Input::Amp1 {
        rows.retain(|(kind, _)| kind != loadcell::RAW_LOADCELL_DATA_TYPE_1000KG);
    }
    rows
}
/// `DAQ_KG1000_SELECTED` [source 1 = P5, P5 volts, chamber psig, chamber V]:
/// the same rows as `DAQ_LOADCELL_CHAMBER`, the raw vector under its own
/// name, and the KG1000 row only while the station selects P5.
pub(crate) fn kg1000_selected_rows(
    sender: &str,
    selected: loadcell::Kg1000Input,
    values: &[Option<f32>],
    chamber_pt_installed: bool,
) -> Vec<(String, Vec<Option<f32>>)> {
    if values.len() != 4 || values[0] != Some(1.0) {
        return Vec::new();
    }
    let mut rows = chamber_pressure_rows(sender, &values[1..], chamber_pt_installed);
    if let Some(first) = rows.first_mut() {
        *first = ("DAQ_KG1000_SELECTED".into(), values.to_vec());
    }
    if selected != loadcell::Kg1000Input::P5Differential {
        rows.retain(|(kind, _)| kind != loadcell::RAW_LOADCELL_DATA_TYPE_1000KG);
    }
    rows
}
/// The station's chamber PT calibration applied to the DAQ's chamber
/// connector volts (`COMBUSTION_CHAMBER_VOLTAGE`): a
/// `COMBUSTION_CHAMBER_PRESSURE_CALIBRATED` row (psi) beside the DAQ's own
/// psig, which stays unchanged. None without a usable calibration or volts;
/// an over-range volts marker gives an over-range row. Display and record
/// only: no automatic decision reads it.
pub(crate) fn calibrated_chamber_row(
    rows: &[(String, Vec<Option<f32>>)],
    channel: Option<&loadcell::GenericCalibrationChannel>,
) -> Option<(String, Vec<Option<f32>>)> {
    let channel = channel?;
    let volts = rows
        .iter()
        .find(|(kind, _)| kind == loadcell::CHAMBER_VOLTAGE_DATA_TYPE)?
        .1
        .first()
        .copied()
        .flatten()?;
    let psi = if volts.is_infinite() {
        volts
    } else {
        loadcell::eval_generic_channel(channel, volts)?
    };
    Some((
        loadcell::DERIVED_CHAMBER_CALIBRATED_DATA_TYPE.into(),
        vec![Some(psi)],
    ))
}
pub(in crate::telemetry_task) fn telemetry_rows_from_packet_values(
    state: &Arc<AppState>,
    pkt: &Packet,
    sender_id: &str,
    mut values: Vec<Option<f32>>,
) -> Vec<(String, Vec<Option<f32>>)> {
    let kind = pkt.data_type().as_str();
    if matches!(&*kind, "DAQ_LOADCELL_CHAMBER" | "DAQ_KG1000_SELECTED") {
        if sender_id == "DAQ" {
            if let Some(reported) = loadcell::reported_kg1000_input(&kind, &values) {
                state.kg1000_input_sync.observe(reported);
            }
        }
        let (installed, chamber_channel, selected) = {
            let cfg = state.loadcell_calibration.lock().unwrap();
            (
                cfg.chamber_pt_installed,
                cfg.extra_channels.get(loadcell::CHAMBER_CHANNEL).cloned(),
                cfg.kg1000_input,
            )
        };
        let mut rows = if &*kind == "DAQ_KG1000_SELECTED" {
            kg1000_selected_rows(sender_id, selected, &values, installed)
        } else {
            amp1_chamber_rows(sender_id, selected, &values, installed)
        };
        rows.extend(calibrated_chamber_row(&rows, chamber_channel.as_ref()));
        // Display-only "no sensor" status beside the unchanged rows.
        let t_ms = i64::try_from(pkt.timestamp()).unwrap_or(i64::MAX);
        if let Some(status) = crate::daq_pt_sensor::live_chamber_status_row(t_ms, &rows) {
            rows.push(status);
        }
        return rows;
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
        ty if ty == crate::telemetry_schema::data_type("GPS_DATA")
            || ty == crate::telemetry_schema::data_type("GPS_NAV") =>
        {
            values = normalized_gps_values(state, sender_id, &values);
            vec![(ty.as_str().to_string(), values)]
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
pub(in crate::telemetry_task) fn is_fill_system_battery_sender(sender_id: &str) -> bool {
    matches!(
        canonical_sender_id(sender_id),
        sender if sender == Board::GatewayBoard.sender_id()
    )
}
pub(in crate::telemetry_task) fn update_fill_system_low_voltage_latch(voltage: f32) -> bool {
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
pub(in crate::telemetry_task) fn reset_fill_system_low_voltage_latch_for_tests() {
    if let Some(latched) = FILL_SYSTEM_LOW_VOLTAGE_LATCHED.get() {
        *latched.lock().unwrap() = false;
    }
}
pub(in crate::telemetry_task) async fn handle_gps_satellite_count_packet(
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
pub(in crate::telemetry_task) fn smooth_remaining_minutes(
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
