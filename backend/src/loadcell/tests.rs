use super::*;

#[test]
fn kg50_calibration_is_independent_and_matches_daq_polynomial_with_tare() {
    let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    assert_eq!(calibrated_weight_kg(&cfg, "KG50", 2.0), Some(2.0));
    cfg.extra_channels.insert(
        "kg50".into(),
        GenericCalibrationChannel {
            linear: ChannelLinear {
                m: Some(3.0),
                b: Some(4.0),
            },
            zero_raw: Some(2.0),
            ..Default::default()
        },
    );
    assert_eq!(calibrated_weight_kg(&cfg, "KG50", 5.0), Some(9.0));
    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 5.0), Some(5.0));
    for degree in 1..=4 {
        cfg.extra_channels.get_mut("kg50").unwrap().fit = Some(FitMeta {
            fit_type: Some(if degree == 1 {
                "linear".into()
            } else {
                format!("poly{degree}")
            }),
            a: Some(0.5),
            b: Some(-2.0),
            c: Some(3.0),
            d: Some(4.0),
            e: Some(1.0),
            x0: Some(1.0),
        });
        let c = kg50_daq_coefficients(&cfg).unwrap();
        for raw in [-3.0, 0.0, 2.0, 5.0] {
            let x = raw - c[5];
            let sd = ((((c[4] * x + c[3]) * x + c[2]) * x + c[1]) * x + c[0]) - c[6];
            assert_eq!(Some(sd), calibrated_weight_kg(&cfg, "KG50", raw));
        }
    }
    let saved = serde_json::to_string(&cfg).unwrap();
    let restored = serde_json::from_str(&saved).unwrap();
    assert_eq!(
        kg50_daq_coefficients(&cfg),
        kg50_daq_coefficients(&restored)
    );
}

#[test]
fn captured_zero_shifts_linear_output_without_refit() {
    let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    cfg.extra_channels.insert(
        "ch1".to_string(),
        GenericCalibrationChannel {
            linear: ChannelLinear {
                m: Some(2.0),
                b: Some(1.0),
            },
            ..GenericCalibrationChannel::default()
        },
    );
    sync_extra_channels_into_legacy(&mut cfg);

    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 10.0), Some(21.0));

    capture_zero(&mut cfg, "ch1", 10.0);

    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 10.0), Some(0.0));
    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 9.0), Some(-2.0));
    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 12.0), Some(4.0));
}

#[test]
fn reversed_load_readings_are_not_clipped_at_132_kg() {
    // Coefficients reconstructed from the recording; mass must remain
    // linear outside its observed -132.95 kg minimum. Only fill percentage
    // is intentionally restricted to 0..100, never the measured mass.
    let cfg = LoadcellCalibrationFile {
        ch1: ChannelLinear {
            m: Some(9977.795),
            b: Some(-147.32314),
        },
        ..LoadcellCalibrationFile::amp_inputs_for_test()
    };
    let floor = calibrated_weight_kg(&cfg, "KG1000", 0.0014401439).unwrap();
    assert!((floor + 132.95367).abs() < 0.001);
    assert!(calibrated_weight_kg(&cfg, "KG1000", 0.0).unwrap() < -147.0);
    assert!(calibrated_weight_kg(&cfg, "KG1000", -0.01).unwrap() < -247.0);
    assert!(calibrated_weight_kg(&cfg, "KG1000", 0.04).unwrap() > 251.0);
}

#[test]
fn captured_zero_shifts_polynomial_output_without_refit() {
    let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    cfg.extra_channels.insert(
        "ch1".to_string(),
        GenericCalibrationChannel {
            fit: Some(FitMeta {
                fit_type: Some("poly2".to_string()),
                a: Some(1.0),
                b: Some(0.0),
                c: Some(5.0),
                ..FitMeta::default()
            }),
            ..GenericCalibrationChannel::default()
        },
    );
    sync_extra_channels_into_legacy(&mut cfg);

    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 3.0), Some(14.0));

    capture_zero(&mut cfg, "ch1", 3.0);

    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 3.0), Some(0.0));
    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 2.0), Some(-5.0));
    assert_eq!(calibrated_weight_kg(&cfg, "KG1000", 4.0), Some(7.0));
}
