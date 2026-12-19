//! The 1000 kg input selector: AMP1 (CH0) or P5 (MCP3564R CH4-CH5 at x4).
use super::*;

fn amp1_calibrated() -> LoadcellCalibrationFile {
    let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    let ch1 = cfg.extra_channels.entry("ch1".into()).or_default();
    ch1.linear = ChannelLinear {
        m: Some(2000.0),
        b: Some(-5.0),
    };
    ch1.zero_raw = Some(0.0025);
    sync_extra_channels_into_legacy(&mut cfg);
    normalize_calibration(&mut cfg);
    cfg
}

#[test]
fn switching_keeps_one_profile_per_input_and_p5_starts_uncalibrated() {
    let mut cfg = amp1_calibrated();
    let amp1_kg = calibrated_weight_kg(&cfg, "KG1000", 0.1);
    assert!(amp1_kg.is_some());
    switch_kg1000_input(&mut cfg, Kg1000Input::P5Differential);
    assert_eq!(cfg.kg1000_input, Kg1000Input::P5Differential);
    // An AMP1 calibration never applies to P5: KG1000 needs calibration.
    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 0.1), None);
    assert!(kg1000_needs_calibration(&cfg));
    // Calibrate P5, switch back: AMP1's own calibration returns.
    cfg.extra_channels.get_mut("ch1").unwrap().linear = ChannelLinear {
        m: Some(63750.0),
        b: Some(0.0),
    };
    sync_extra_channels_into_legacy(&mut cfg);
    assert!(!kg1000_needs_calibration(&cfg));
    let p5_kg = calibrated_weight_kg(&cfg, "KG1000", 0.001);
    switch_kg1000_input(&mut cfg, Kg1000Input::Amp1);
    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 0.1), amp1_kg);
    let restored: LoadcellCalibrationFile =
        serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
    assert_eq!(restored.kg1000_input, Kg1000Input::Amp1);
    let mut again = restored;
    switch_kg1000_input(&mut again, Kg1000Input::P5Differential);
    assert_eq!(calibrated_weight_kg(&again, "KG1000", 0.001), p5_kg);
}

#[test]
fn the_daq_always_gets_the_amp1_coefficients() {
    let mut cfg = amp1_calibrated();
    let amp1 = daq_board_calibration(&cfg).ch1.m;
    switch_kg1000_input(&mut cfg, Kg1000Input::P5Differential);
    assert_eq!(daq_board_calibration(&cfg).ch1.m, amp1);
    assert_eq!(daq_board_calibration(&cfg).kg1000_input, Kg1000Input::Amp1);
}

#[test]
fn the_report_stream_names_the_input_the_board_scans() {
    assert_eq!(
        reported_kg1000_input("DAQ_LOADCELL_CHAMBER", &[Some(0.1), None, None]),
        Some(Kg1000Input::Amp1)
    );
    assert_eq!(
        reported_kg1000_input(
            "DAQ_KG1000_SELECTED",
            &[Some(1.0), Some(0.001), Some(0.0), Some(0.0)]
        ),
        Some(Kg1000Input::P5Differential)
    );
    assert_eq!(
        reported_kg1000_input("DAQ_KG1000_SELECTED", &[Some(2.0), Some(0.001)]),
        None
    );
    assert_eq!(reported_kg1000_input("KG50", &[Some(0.1)]), None);
    assert_eq!(Kg1000Input::Amp1.wire(), 0);
    assert_eq!(Kg1000Input::P5Differential.wire(), 1);
    assert_eq!(
        serde_json::to_value(Kg1000Input::P5Differential).unwrap(),
        "p5_differential"
    );
}

#[test]
fn p5_rails_are_the_x4_differential_full_scale() {
    let mut cfg = amp1_calibrated();
    // AMP1 keeps its low floor; a P5 bridge sits near 0 V and may go negative.
    assert!(loadcell_volts_at_rail_for(&cfg, "KG1000", 0.001));
    switch_kg1000_input(&mut cfg, Kg1000Input::P5Differential);
    assert!(!loadcell_volts_at_rail_for(&cfg, "KG1000", 0.001));
    assert!(!loadcell_volts_at_rail_for(&cfg, "KG1000", -0.002));
    let fs = mcp_reference::p5_full_scale_v(cfg.mcp_vref_v);
    assert!((fs - cfg.mcp_vref_v / 4.0).abs() < 1e-6);
    assert!(loadcell_volts_at_rail_for(&cfg, "KG1000", fs));
    assert!(loadcell_volts_at_rail_for(&cfg, "KG1000", -fs));
}

#[test]
fn a_reference_change_converts_the_stored_profile_too() {
    // The stored AMP1 profile converts exactly as the active AMP1 channel does.
    let mut active = amp1_calibrated();
    mcp_reference::set_reference(&mut active, 2.2).unwrap();
    let mut cfg = amp1_calibrated();
    switch_kg1000_input(&mut cfg, Kg1000Input::P5Differential);
    mcp_reference::set_reference(&mut cfg, 2.2).unwrap();
    let stored = cfg.kg1000_profiles["amp1"].channel.as_ref().unwrap();
    assert_ne!(stored.linear.m, amp1_calibrated().ch1.m);
    assert_eq!(stored.linear.m, active.ch1.m);
    assert_eq!(stored.fitted_mcp_vref_v, Some(2.2));
}

#[test]
fn an_editor_save_made_under_the_other_input_is_refused() {
    let mut current = amp1_calibrated();
    let editor = current.clone();
    switch_kg1000_input(&mut current, Kg1000Input::P5Differential);
    let mut update = CalibrationUpdate::based_on(&current, "ch1", editor);
    update.calibration.version = CALIBRATION_VERSION;
    let refused = merge_channel_update(&current, &update);
    assert!(
        matches!(&refused, Err(UpdateRefusal::Stale(m)) if m.contains("1000 kg input changed")),
        "{refused:?}"
    );
}
