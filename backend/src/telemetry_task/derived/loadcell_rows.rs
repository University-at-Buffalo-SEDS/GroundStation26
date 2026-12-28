//! Derived battery and load-cell rows, rail latches and rail warnings.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(in crate::telemetry_task) async fn emit_derived_battery_rows(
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
                        super::super::procedure_clock::timestamp_ms(),
                    )
                }),
            );
            state.cache_recent_telemetry(row.clone());
            let _ = state.ws_tx.send(row);
        }
    }
}
pub(in crate::telemetry_task) struct DerivedLoadcellSample<'a> {
    pub(in crate::telemetry_task) ts_ms: i64,
    pub(in crate::telemetry_task) source_timestamp_ms: Option<i64>,
    pub(in crate::telemetry_task) sender_id: &'a str,
    pub(in crate::telemetry_task) sensor_id: &'a str,
    pub(in crate::telemetry_task) raw_value: f32,
    pub(in crate::telemetry_task) payload_json: &'a str,
    pub(in crate::telemetry_task) receipt: crate::gse::ValveReceipt,
}
pub(in crate::telemetry_task) struct PreparedLoadcellRows {
    pub(super) rows: Vec<(&'static str, Vec<Option<f32>>)>,
    pub(super) calibration_sensor_id: String,
    pub(super) config_json: String,
}
/// Perform live conversion exactly once, before any recording await.
pub(in crate::telemetry_task) fn prepare_derived_loadcell_rows(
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
    // An invalid Valve Board tank reading (NaN, negative, or at the 2000 psi
    // clamp of a railed or disconnected transducer) is no pressure: the last
    // good value is cleared and no calibrated row is derived.
    if calibration_sensor_id == loadcell::RAW_PRESSURE_TRANSDUCER_DATA_TYPE
        && calibration_sensor_id != sample.sensor_id
        && !crate::gse::overpressure::valid_psi(sample.raw_value)
    {
        let _ = state.loadcell_processing.filter(
            &cfg,
            sample.sender_id,
            calibration_sensor_id,
            sample.ts_ms,
            f32::NAN,
        );
        state.gse.lock().unwrap().observe_pressure(None);
        *state.latest_ox_tank_pressure.lock().unwrap() = None;
        return None;
    }
    // An over-range input (±Inf marker from the DAQ) carries no value: the
    // derived weight (and fill percentage) are published as over range, the
    // filters and zero/noise captures see no sample, and the operator alert
    // comes from DAQ_INPUT_HEALTH (daq_input_health.rs).
    if sample.raw_value.is_infinite() {
        observe_fill_mass_limit(state, sample, calibration_sensor_id, None);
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
        observe_fill_mass_limit(state, sample, calibration_sensor_id, None);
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
        observe_fill_mass_limit(state, sample, calibration_sensor_id, None);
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
        loadcell::RAW_LOADCELL_DATA_TYPE_50KG => {
            // The fill mass limit reads this cell itself, whatever the fill
            // source; an uncalibrated value is no mass.
            observe_fill_mass_limit(
                state,
                sample,
                calibration_sensor_id,
                cfg.extra_channels
                    .contains_key("kg50")
                    .then_some(calibrated_value),
            );
            // Uncalibrated KG50 is a raw display fallback, never a mass.
            if cfg.extra_channels.contains_key("kg50") {
                with_thrust_load(sample.sender_id, |live| {
                    live.observe_kg50(sample.ts_ms, calibrated_value)
                });
            }
            vec![(
                loadcell::DERIVED_WEIGHT_50_DATA_TYPE,
                vec![Some(calibrated_value)],
            )]
        }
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

    if calibration_sensor_id == loadcell::RAW_LOADCELL_DATA_TYPE_1000KG {
        // The 1000 kg load including the KG50 unloading (thrust_load.rs);
        // display and record only, never the fill mass.
        let t0 = crate::telemetry_task::launch_clock_t0_ms(&state.launch_clock_snapshot());
        let load = with_thrust_load(sample.sender_id, |live| {
            live.load(sample.ts_ms, calibrated_value, t0)
        });
        // The integrated ground test's thrust source streams the DAQ load.
        if let Some(kg) =
            load.filter(|_| sample.sender_id == crate::types::Board::DaqBoard.sender_id())
        {
            state
                .igt
                .thrust_stream
                .observe_load(sample.ts_ms, f64::from(kg));
        }
        rows.push((crate::thrust_load::DERIVED_DATA_TYPE, vec![load]));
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
/// The DAQ's 50 kg cell feeds the fixed fill mass limit (`gse::mass_lock`):
/// its calibrated kg, or None for a railed, over-range, invalid or
/// uncalibrated sample.
fn observe_fill_mass_limit(
    state: &AppState,
    sample: &DerivedLoadcellSample<'_>,
    sensor: &str,
    kg: Option<f32>,
) {
    if sensor == loadcell::RAW_LOADCELL_DATA_TYPE_50KG
        && sample.sender_id == crate::types::Board::DaqBoard.sender_id()
    {
        crate::gse::mass_lock::observe(state, kg);
    }
}
/// Rows published for a clipped load-cell sample: the weight (and fill
/// percentage, when this sensor drives fill) is explicitly invalid.
pub(super) fn railed_loadcell_rows(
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
    if sensor == loadcell::RAW_LOADCELL_DATA_TYPE_1000KG {
        rows.push((crate::thrust_load::DERIVED_DATA_TYPE, vec![None]));
    }
    rows
}
/// Re-alert on a new rail episode no sooner than this after the last alert,
/// so an input flapping at the rail cannot flood the alert list.
pub(super) const LOADCELL_RAIL_ALERT_HOLDOFF_MS: i64 = 30_000;
#[derive(Debug, Default)]
pub(in crate::telemetry_task) struct LoadcellRailLatch {
    pub(super) railed: bool,
    pub(super) last_alert_ms: Option<i64>,
}
impl LoadcellRailLatch {
    /// True when this sample starts a rail episode that should raise an alert.
    pub(in crate::telemetry_task) fn observe(&mut self, railed: bool, now_ms: i64) -> bool {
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
pub(super) static LOADCELL_RAIL_LATCHES: OnceLock<Mutex<HashMap<String, LoadcellRailLatch>>> =
    OnceLock::new();
pub(super) fn observe_loadcell_rail(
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
pub(in crate::telemetry_task) fn claim_daq_rail_alert(
    sender: &str,
    sensor: &str,
    now_ms: i64,
) -> bool {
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
pub(in crate::telemetry_task) fn loadcell_rail_warning(sensor: &str, raw: f32) -> String {
    let label = if sensor == loadcell::RAW_LOADCELL_DATA_TYPE_1000KG {
        "1000 kg"
    } else {
        "50 kg"
    };
    format!(
        "{label} load cell input is at its ADC/amplifier rail ({raw} V); weight is shown as invalid until it returns to range. Check the load cell wiring and DAQ supply."
    )
}
pub(in crate::telemetry_task) async fn emit_derived_loadcell_rows(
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
                    super::super::procedure_clock::timestamp_ms(),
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

static THRUST_LOAD: OnceLock<Mutex<HashMap<String, crate::thrust_load::Live>>> = OnceLock::new();

/// The live 1000 kg load tracker of `sender` (thrust_load.rs).
fn with_thrust_load<R>(sender: &str, f: impl FnOnce(&mut crate::thrust_load::Live) -> R) -> R {
    let mut map = THRUST_LOAD
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !map.contains_key(sender) && map.len() >= 16 {
        map.clear();
    }
    f(map.entry(sender.to_string()).or_default())
}
