use super::*;

const K: f32 = LEGACY_RAW_TO_VOLTS as f32;
// DAQ code 0xB40000 at 2.4 V / 2^23, test fire 2026-11-16 (legacy raw 0.19427338).
const CLIP_V: f32 = 0xB4_0000 as f32 * 2.4 / 8_388_608.0;
const ZERO_V: f32 = 0.01205 * K;
const LOAD_V: f32 = 0.0226 * K;

fn kg1000_update(
    points: &[(f32, f32)],
    zero_raw: Option<f32>,
    captures: &[f32],
) -> CalibrationUpdate {
    let mut calibration = LoadcellCalibrationFile::amp_inputs_for_test();
    calibration.extra_channels.insert(
        "ch1".into(),
        GenericCalibrationChannel {
            linear: ChannelLinear {
                m: Some(9481.619 / K),
                b: Some(0.0),
            },
            zero_raw,
            points: points
                .iter()
                .map(|(expected, raw)| CalibrationPoint {
                    expected: *expected,
                    raw: *raw,
                    ..Default::default()
                })
                .collect(),
            fit: None,
            fitted_mcp_vref_v: None,
            zero_changed_ms: None,
        },
    );
    calibration.temperature_captures.insert(
        "KG1000".into(),
        captures
            .iter()
            .map(|expected| TemperatureCapture {
                expected: *expected,
                raw: 0.013 * K,
                temperature_c: Some(21.0),
            })
            .collect(),
    );
    CalibrationUpdate::based_on(
        &LoadcellCalibrationFile::amp_inputs_for_test(),
        "ch1",
        calibration,
    )
}

#[test]
fn rails_are_volts_and_cover_the_test_fire_clip_and_low_rail_but_not_real_loads() {
    let amp2 = Kg50Input::Amp2;
    let (low, high) = loadcell_rail_limits(amp2, "KG1000").unwrap();
    assert_eq!(high, 2.4, "2^23 codes at the 2.4 V reference");
    assert!(
        (low - 0.0025 * K).abs() < 1e-7 && (low - 0.043431).abs() < 1e-5,
        "{low}"
    );
    assert_eq!(loadcell_rail_limits(amp2, "KG50"), Some((-2.4, 2.4)));
    assert_eq!(
        loadcell_rail_limits(Kg50Input::P6Differential, "kg50"),
        Some((-0.15, 0.15))
    );
    assert_eq!(loadcell_rail_limits(amp2, "IADC"), None);
    assert!(loadcell_volts_at_rail(amp2, "KG1000", CLIP_V));
    assert!(loadcell_volts_at_rail(amp2, "KG1000", 2.4));
    // The amplifier floor seen in the test fire (legacy raw 0.0012-0.0021).
    assert!(loadcell_volts_at_rail(amp2, "KG1000", 0.0012 * K));
    assert!(loadcell_volts_at_rail(amp2, "KG1000", 0.0021 * K));
    assert!(loadcell_volts_at_rail(amp2, "KG1000", f32::NAN));
    // Zero (~0.209 V), and the ~450 kgf thrust spikes, are in range.
    assert!(!loadcell_volts_at_rail(amp2, "KG1000", ZERO_V));
    assert!(!loadcell_volts_at_rail(amp2, "KG1000", 0.0595 * K));
    assert!(!loadcell_volts_at_rail(amp2, "KG1000", 2.39));
    let p6 = Kg50Input::P6Differential;
    assert!(!loadcell_volts_at_rail(p6, "KG50", 0.0042533));
    assert!(!loadcell_volts_at_rail(p6, "KG50", -0.0128));
    assert!(loadcell_volts_at_rail(p6, "KG50", 0.2109375));
    assert!(loadcell_volts_at_rail(p6, "KG50", -0.2109375));
    assert!(loadcell_volts_at_rail(amp2, "KG50", CLIP_V));
    assert!(!loadcell_volts_at_rail(amp2, "KG50", 1.0));
    assert!(!loadcell_volts_at_rail(amp2, "IADC", 1000.0));
}

#[test]
fn rails_match_the_former_raw_limits_through_k() {
    // Former limits: high 2^23 codes on the raw scale, KG1000 low raw 0.0025.
    let old_high = (8_388_608.0 * 2.2104 / 16_777_216.0 * 2.0 / 16.0) as f32;
    let (low, high) = loadcell_rail_limits(Kg50Input::Amp2, "KG1000").unwrap();
    assert!((old_high * K - high).abs() < 1e-5, "{old_high} {high}");
    assert!((0.0025 * K - low).abs() < 1e-7);
}

#[test]
fn save_rejects_points_or_zero_captured_at_a_rail() {
    let _sim = crate::flight_sim::test_support::thread_sim(false);
    let current = LoadcellCalibrationFile::amp_inputs_for_test();
    let err = merge_channel_update(
        &current,
        &kg1000_update(&[(100.0, CLIP_V)], Some(ZERO_V), &[]),
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("rail") && err.contains("100") && err.contains(" V "),
        "{err}"
    );
    let err = merge_channel_update(
        &current,
        &kg1000_update(&[(100.0, LOAD_V)], Some(0.001935 * K), &[]),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("zero") && err.contains("rail"), "{err}");
    let ok = merge_channel_update(
        &current,
        &kg1000_update(&[(100.0, LOAD_V)], Some(ZERO_V), &[]),
    )
    .unwrap();
    assert_eq!(ok.extra_channels["ch1"].points.len(), 1);
    // The P6 differential KG50 scale is not mistaken for a clip.
    let mut p6 = LoadcellCalibrationFile::amp_inputs_for_test();
    switch_kg50_input(&mut p6, Kg50Input::P6Differential);
    let mut update = p6.clone();
    update.extra_channels.insert(
        "kg50".into(),
        GenericCalibrationChannel {
            zero_raw: Some(0.0040061),
            points: vec![CalibrationPoint {
                expected: 5.0,
                raw: 0.0042256,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    assert!(merge_channel_update(&p6, &CalibrationUpdate::based_on(&p6, "kg50", update)).is_ok());
}

#[test]
fn save_refuses_a_legacy_raw_scale_calibration() {
    let current = LoadcellCalibrationFile::amp_inputs_for_test();
    let mut update = kg1000_update(&[(100.0, LOAD_V)], Some(ZERO_V), &[]);
    update.calibration.version = 1;
    let err = merge_channel_update(&current, &update)
        .unwrap_err()
        .to_string();
    assert!(err.contains("reload"), "{err}");
    // A save without a version field is a legacy client.
    let legacy: CalibrationUpdate =
        serde_json::from_str(r#"{"channel":"ch1","calibration":{}}"#).unwrap();
    assert!(merge_channel_update(&current, &legacy).is_err());
}

#[test]
fn save_drops_temperature_captures_without_a_matching_point() {
    let current = LoadcellCalibrationFile::amp_inputs_for_test();
    let saved = merge_channel_update(
        &current,
        &kg1000_update(&[(100.0, LOAD_V)], Some(ZERO_V), &[0.0, 50.0, 100.0]),
    )
    .unwrap();
    let kept: Vec<f32> = saved.temperature_captures["KG1000"]
        .iter()
        .map(|c| c.expected)
        .collect();
    assert_eq!(kept, vec![0.0, 100.0]);
    let saved = merge_channel_update(
        &current,
        &kg1000_update(&[(100.0, LOAD_V)], None, &[0.0, 50.0]),
    )
    .unwrap();
    assert!(!saved.temperature_captures.contains_key("KG1000"));
}

#[test]
fn history_replay_withholds_weight_for_railed_volts_and_keeps_volts() {
    let _sim = crate::flight_sim::test_support::thread_sim(false);
    let cfg = LoadcellCalibrationFile {
        ch1: ChannelLinear {
            m: Some(9481.619 / K),
            b: Some(-114.0),
        },
        ..LoadcellCalibrationFile::amp_inputs_for_test()
    };
    let mut replay =
        HistoryCalibration::new(cfg, &FillTargetsConfig::default(), FlightState::Startup);
    let row = |timestamp_ms, value| crate::types::TelemetryRow {
        timestamp_ms,
        data_type: "KG1000".into(),
        sender_id: "DAQ".into(),
        values: vec![Some(value)],
        over_range: 0,
        over_range_low: 0,
    };
    let out = replay.project(row(100, CLIP_V));
    assert_eq!(out[0].values, vec![Some(CLIP_V)]);
    assert_eq!(out[1].data_type, DERIVED_WEIGHT_DATA_TYPE);
    assert_eq!(out[1].values, vec![None]);
    let out = replay.project(row(200, 0.0122373 * K));
    assert!(out[1].values[0].is_some());
}

#[test]
fn rails_apply_to_daq_volts_but_not_to_the_station_simulator_kg() {
    {
        let _sim = crate::flight_sim::test_support::thread_sim(false);
        assert!(
            daq_rails_apply(),
            "hardware or FirmwareSimulator: ADC-pin volts"
        );
    }
    let _sim = crate::flight_sim::test_support::thread_sim(true);
    assert!(!daq_rails_apply(), "testing mode's simulator publishes kg");
    // A simulated calibration has points in kg (raw 5 and 10), past the 2.4 V
    // rail as volts: it saves under the simulator.
    let update = kg1000_update(&[(5.0, 5.0), (10.0, 10.0)], Some(0.0), &[]);
    assert!(
        merge_channel_update(&LoadcellCalibrationFile::amp_inputs_for_test(), &update).is_ok(),
        "kg points are not volts at a rail"
    );
}
