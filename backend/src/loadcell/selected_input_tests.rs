//! The calibration tab's description of each DAQ load cell's selected input.
use super::*;

fn served(
    cfg: &LoadcellCalibrationFile,
    data_type: &str,
) -> (SensorInputSpec, &'static str, CaptureLimits) {
    selected_input_for(cfg, data_type, true).unwrap()
}

fn railed(limits: &CaptureLimits, volts: f64) -> bool {
    limits.rail_low.is_some_and(|low| volts <= low)
        || limits.rail_high.is_some_and(|high| volts >= high)
}

fn close(a: f64, b: f64, tolerance: f64) -> bool {
    (a - b).abs() <= tolerance
}

#[test]
fn amp1_keeps_the_capture_limits_the_app_used_to_hard_code() {
    let cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    let (input, unit, limits) = served(&cfg, "KG1000");
    assert_eq!(
        (input.id.as_str(), input.connector.as_str(), unit),
        ("amp1", "P7", "V")
    );
    // Amplifier floor legacy raw 0.0025 (0.043431 V), top at the 2.4 V reference.
    assert!(
        close(limits.rail_low.unwrap(), 0.043431, 1e-6),
        "{limits:?}"
    );
    assert!(close(limits.rail_high.unwrap(), 2.4, 1e-6), "{limits:?}");
    assert!(close(limits.max_spread, 4.3431e-3, 1e-7));
    assert_eq!(limits.max_settle, 1.0e-3);
    assert!(close(limits.outlier_floor.unwrap(), 1.737_242e-5, 1e-10));
    assert!(limits.refuse_unsteady);
    // Test-fire stuck amplifier (legacy raw 0.0012-0.0021) and the clip code.
    assert!(railed(&limits, 0.0012 * LEGACY_RAW_TO_VOLTS));
    assert!(railed(&limits, 0.0021 * LEGACY_RAW_TO_VOLTS));
    assert!(railed(&limits, 3.375));
    assert!(!railed(&limits, 0.01205 * LEGACY_RAW_TO_VOLTS));
}

#[test]
fn p5_has_no_amplifier_floor_and_rails_inside_a_quarter_of_the_reference() {
    let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    switch_kg1000_input(&mut cfg, Kg1000Input::P5Differential);
    let (input, unit, limits) = served(&cfg, "KG1000");
    assert_eq!(input.id, "p5_differential");
    assert_eq!(input.connector, "P5 pins 3/4");
    assert!(input.needs_calibration);
    // About 4.56 mV at 1000 kg: shown in mV.
    assert_eq!(unit, "mV");
    assert!(close(limits.rail_high.unwrap(), 0.588, 1e-6), "{limits:?}");
    assert!(close(limits.rail_low.unwrap(), -0.588, 1e-6), "{limits:?}");
    // No load reads near 0 V, slightly negative or positive: all valid.
    for volts in [0.0, 2.0e-6, -3.0e-6, 4.56e-3, -0.05, 0.5] {
        assert!(!railed(&limits, volts), "{volts}");
    }
    assert!(railed(&limits, 0.6) && railed(&limits, -0.6));
    assert_eq!(limits.max_spread, 1.0e-5);
    assert_eq!(limits.max_settle, 5.0e-6);
    assert_eq!(limits.outlier_floor, Some(1.0e-6));
    assert!(limits.refuse_unsteady);
    // The rails follow the measured reference.
    cfg.mcp_vref_v = 2.2;
    let (_, _, limits) = served(&cfg, "KG1000");
    assert!(close(limits.rail_high.unwrap(), 2.2 / 4.0 * 0.98, 1e-6));
}

#[test]
fn an_amp1_calibration_is_never_reported_as_calibrating_p5() {
    let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    let ch1 = cfg.extra_channels.entry("ch1".into()).or_default();
    ch1.linear = ChannelLinear {
        m: Some(2000.0),
        b: Some(-5.0),
    };
    sync_extra_channels_into_legacy(&mut cfg);
    normalize_calibration(&mut cfg);
    assert!(!served(&cfg, "KG1000").0.needs_calibration);
    switch_kg1000_input(&mut cfg, Kg1000Input::P5Differential);
    assert!(served(&cfg, "KG1000").0.needs_calibration);
    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 0.001), None);
}

#[test]
fn kg50_inputs_keep_their_limits() {
    let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    let (input, unit, amp2) = served(&cfg, "KG50");
    assert_eq!((input.id.as_str(), unit), ("amp2", "V"));
    assert_eq!(
        (amp2.rail_low, amp2.rail_high),
        (Some(-2.4f32 as f64), Some(2.4f32 as f64))
    );
    assert!(close(amp2.max_spread, 2.4e-3, 1e-12) && close(amp2.max_settle, 2.4e-3, 1e-12));
    switch_kg50_input(&mut cfg, Kg50Input::P6Differential);
    let (input, unit, p6) = served(&cfg, "KG50");
    assert_eq!((input.id.as_str(), unit), ("p6_differential", "mV"));
    assert!(close(p6.rail_high.unwrap(), 0.15, 1e-7) && close(p6.rail_low.unwrap(), -0.15, 1e-7));
    assert!(!railed(&p6, 0.004251) && !railed(&p6, -0.0128) && railed(&p6, 0.2109375));
    assert_eq!((p6.max_spread, p6.max_settle), (2.0e-5, 1.0e-5));
    assert_eq!(p6.outlier_floor, Some(1.0e-6));
    assert!(input.needs_calibration);
    assert!(selected_input_for(&cfg, "OX_TANK_PRESSURE", true).is_none());
}

#[test]
fn readings_in_kg_from_the_station_flight_model_get_no_rails() {
    let (_, _, limits) = selected_input_for(
        &LoadcellCalibrationFile::amp_inputs_for_test(),
        "KG1000",
        false,
    )
    .unwrap();
    assert_eq!((limits.rail_low, limits.rail_high), (None, None));
    assert!(limits.refuse_unsteady);
}

#[test]
fn the_served_layout_describes_the_selected_inputs_and_keeps_configured_limits() {
    let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    switch_kg1000_input(&mut cfg, Kg1000Input::P5Differential);
    let mut layout = built_in_calibration_tab_layout();
    let configured = CaptureLimits {
        rail_low: Some(-1.0),
        rail_high: Some(1.0),
        max_spread: 0.5,
        max_settle: 0.5,
        outlier_floor: None,
        refuse_unsteady: false,
    };
    layout
        .sensors
        .iter_mut()
        .find(|s| s.id == "KG50")
        .unwrap()
        .capture_limits = Some(configured);
    apply_selected_inputs(&mut layout, &cfg);
    let json = serde_json::to_value(&layout).unwrap();
    let by_id = |id: &str| {
        json["sensors"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .cloned()
            .unwrap()
    };
    let kg1000 = by_id("KG1000");
    assert_eq!(kg1000["raw_label"], "mV");
    assert_eq!(kg1000["input"]["id"], "p5_differential");
    assert_eq!(kg1000["input"]["label"], "P5 differential (x4)");
    assert_eq!(kg1000["input"]["needs_calibration"], true);
    assert_eq!(kg1000["capture_limits"]["refuse_unsteady"], true);
    // The volt rails describe the DAQ's ADC; the flight model (testing mode)
    // publishes kg, so it serves none.
    if daq_rails_apply() {
        assert!(kg1000["capture_limits"]["rail_low"].as_f64().unwrap() < 0.0);
    } else {
        assert!(kg1000["capture_limits"]["rail_low"].is_null());
    }
    // A limit set in calibration_config.json wins.
    let kg50 = by_id("KG50");
    assert_eq!(kg50["capture_limits"]["max_spread"], 0.5);
    assert_eq!(kg50["input"]["id"], "amp2");
    // Other sensors are untouched; the input is never read from a file.
    assert!(by_id("IADC").get("input").is_none());
    assert!(by_id("htfp_kg1000").get("input").is_none());
    assert_eq!(
        by_id("htfp_kg1000")["capture_limits"]["rail_high"],
        0.025266
    );
    let reread: CalibrationTabLayout = serde_json::from_value(json).unwrap();
    assert!(reread.sensors.iter().all(|s| s.input.is_none()));
}
