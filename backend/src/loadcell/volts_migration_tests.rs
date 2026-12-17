use super::*;

const K: f64 = LEGACY_RAW_TO_VOLTS;

/// DAQ formulas, as firmware computes them (binary32).
fn legacy_raw(code: i32) -> f32 {
    (((code as f32) * 2.2104_f32) / 16_777_216.0) * 2.0 / 16.0
}
fn volts(code: i32) -> f32 {
    (code as f32 * 2.4_f32) / 8_388_608.0
}

fn fit(kind: &str, terms: [f32; 5], x0: f32) -> Option<FitMeta> {
    Some(FitMeta {
        fit_type: Some(kind.into()),
        a: Some(terms[0]),
        b: Some(terms[1]),
        c: Some(terms[2]),
        d: Some(terms[3]),
        e: Some(terms[4]),
        x0: Some(x0),
    })
}

fn legacy_file(kg50_input: Kg50Input, kg50_fit: Option<FitMeta>) -> LoadcellCalibrationFile {
    // The 2026-11-16/17 test-fire KG1000 fit (kg/raw) and a KG50 fit.
    let kg1000 = GenericCalibrationChannel {
        linear: ChannelLinear {
            m: Some(9481.619),
            b: Some(-115.9939),
        },
        zero_raw: Some(0.0122373),
        points: vec![
            CalibrationPoint {
                expected: 20.4,
                raw: 0.01437773,
                ..Default::default()
            },
            CalibrationPoint {
                expected: 102.0,
                raw: 0.022947349,
                ..Default::default()
            },
        ],
        fit: fit("linear", [0.0; 5], 0.0),
        fitted_mcp_vref_v: None,
        zero_changed_ms: None,
    };
    let kg50 = GenericCalibrationChannel {
        linear: ChannelLinear {
            m: Some(22799.14),
            b: Some(-89.81956),
        },
        zero_raw: Some(0.0040061),
        points: vec![CalibrationPoint {
            expected: 20.0,
            raw: 0.004845549,
            ..Default::default()
        }],
        fit: kg50_fit,
        fitted_mcp_vref_v: None,
        zero_changed_ms: None,
    };
    let mut cfg = LoadcellCalibrationFile {
        version: 1,
        kg50_input,
        ch1: kg1000.linear.clone(),
        ch1_fit: kg1000.fit.clone(),
        ch1_zero_raw: kg1000.zero_raw,
        points_ch1: vec![PointCh1 {
            kg: 20.4,
            ch1_raw: 0.01437773,
        }],
        ..LoadcellCalibrationFile::default()
    };
    cfg.extra_channels.insert("ch1".into(), kg1000);
    cfg.thermal.insert(
        "KG1000".into(),
        ThermalCalibration {
            reference_c: 25.0,
            raw_per_c: 1.5e-6,
            points: vec![[20.0, 0.0122]],
            fitted_mcp_vref_v: None,
        },
    );
    cfg.noise.insert(
        "KG1000".into(),
        NoiseCalibration {
            sigma_raw: 2e-5,
            residual_sigma_raw: 1e-5,
            tau_ms: 50.0,
            session_id: "s".into(),
        },
    );
    cfg.temperature_captures.insert(
        "KG1000".into(),
        vec![TemperatureCapture {
            expected: 0.0,
            raw: 0.0122373,
            temperature_c: Some(30.3),
        }],
    );
    match kg50_input {
        Kg50Input::Amp2 => {
            cfg.extra_channels.insert("kg50".into(), kg50);
        }
        Kg50Input::P6Differential => {
            // P6 is the active (volts) KG50; AMP2 waits in its profile.
            let mut p6 = kg50.clone();
            p6.zero_raw = Some(0.0042);
            cfg.extra_channels.insert("kg50".into(), p6);
            cfg.kg50_input_profiles.insert(
                Kg50Input::Amp2.key().into(),
                Kg50InputProfile {
                    channel: Some(kg50),
                    thermal: None,
                    noise: None,
                    captures: vec![],
                },
            );
        }
    }
    cfg
}

fn assert_same_kg(before: Option<f32>, after: Option<f32>, what: &str) {
    let (before, after) = (before.unwrap(), after.unwrap());
    // binary32 coefficients and inputs: a few ulps of the result.
    assert!(
        (before - after).abs() <= 1e-3 + before.abs() * 1e-5,
        "{what}: {before} kg on the raw scale, {after} kg in volts"
    );
}

#[test]
fn factor_is_exact() {
    assert_eq!(LEGACY_RAW_TO_VOLTS, 16000.0 / 921.0);
    assert!((K - (2.4 / 8_388_608.0) / (2.2104 / 134_217_728.0)).abs() < 1e-12);
    for code in [1, -1, 790_001, 2_097_152, 0xB4_0000, 8_388_607, -8_388_608] {
        let converted = legacy_raw_to_volts(legacy_raw(code));
        assert!(
            (converted - volts(code)).abs() <= volts(code).abs() * 4.8e-7,
            "{code}"
        );
    }
}

#[test]
fn migration_round_trip_gives_the_same_kg_for_the_same_adc_code() {
    let poly = |kind| fit(kind, [-3.0e7, 4.0e6, -1.5e5, 8.0e3, -2.0], 0.004);
    for (kg50_input, kg50_fit) in [
        (Kg50Input::Amp2, fit("linear", [0.0; 5], 0.0)),
        (Kg50Input::Amp2, poly("poly2")),
        (Kg50Input::Amp2, poly("poly3")),
        (Kg50Input::Amp2, poly("poly4")),
        (Kg50Input::P6Differential, poly("poly3")),
    ] {
        let old = legacy_file(kg50_input, kg50_fit);
        let mut new = old.clone();
        migrate_calibration(&mut new);
        assert_eq!(new.version, CALIBRATION_VERSION);
        // Intercepts unchanged, slopes / k, inputs * k.
        assert_eq!(new.ch1.b, old.ch1.b);
        assert_eq!(new.ch1.m, old.ch1.m.map(|m| (m as f64 / K) as f32));
        assert_eq!(new.ch1_zero_raw, old.ch1_zero_raw.map(legacy_raw_to_volts));
        assert_eq!(
            new.points_ch1[0].ch1_raw,
            legacy_raw_to_volts(old.points_ch1[0].ch1_raw)
        );
        assert_eq!(
            new.extra_channels["ch1"].points[1].raw,
            legacy_raw_to_volts(0.022947349)
        );
        assert_eq!(new.thermal["KG1000"].reference_c, 25.0);
        assert_eq!(new.thermal["KG1000"].points[0][0], 20.0);
        assert_eq!(
            new.thermal["KG1000"].points[0][1],
            legacy_raw_to_volts(0.0122)
        );
        assert_eq!(new.noise["KG1000"].tau_ms, 50.0);
        assert_eq!(
            new.temperature_captures["KG1000"][0].raw,
            legacy_raw_to_volts(0.0122373)
        );
        for code in [600_000, 700_005, 790_001, 1_000_000, 1_300_000, 1_500_000] {
            let (raw, v) = (legacy_raw(code), volts(code));
            assert_same_kg(
                calibrated_weight_kg(&old, "KG1000", raw),
                calibrated_weight_kg(&new, "KG1000", v),
                &format!("KG1000 code {code}"),
            );
            let generic_old = calibrated_channel_value(&old, "ch1", raw);
            let generic_new = calibrated_channel_value(&new, "ch1", v);
            assert_same_kg(generic_old, generic_new, "ch1 generic");
            if kg50_input == Kg50Input::Amp2 {
                let code = code / 4;
                assert_same_kg(
                    calibrated_weight_kg(&old, "KG50", legacy_raw(code)),
                    calibrated_weight_kg(&new, "KG50", volts(code)),
                    &format!("AMP2 KG50 code {code}"),
                );
            }
        }
        if kg50_input == Kg50Input::P6Differential {
            // The active P6 calibration was volts already: untouched.
            let (old_p6, new_p6) = (&old.extra_channels["kg50"], &new.extra_channels["kg50"]);
            assert_eq!(
                serde_json::to_value(old_p6).unwrap(),
                serde_json::to_value(new_p6).unwrap()
            );
            // The stored AMP2 profile is converted for when it is selected again.
            let old_amp2 = old.kg50_input_profiles["amp2"].channel.as_ref().unwrap();
            let new_amp2 = new.kg50_input_profiles["amp2"].channel.as_ref().unwrap();
            for code in [200_000, 260_000, 300_000] {
                assert_same_kg(
                    eval_channel_with_zero(
                        &old_amp2.linear,
                        old_amp2.fit.as_ref(),
                        old_amp2.zero_raw,
                        legacy_raw(code),
                    ),
                    eval_channel_with_zero(
                        &new_amp2.linear,
                        new_amp2.fit.as_ref(),
                        new_amp2.zero_raw,
                        volts(code),
                    ),
                    "AMP2 profile",
                );
            }
        }
        // The DAQ polynomial the station publishes keeps the on-board kg too.
        if kg50_input == Kg50Input::Amp2 {
            let (c_old, c_new) = (
                kg50_daq_coefficients(&old).unwrap(),
                kg50_daq_coefficients(&new).unwrap(),
            );
            let daq = |c: [f32; 7], x: f32| {
                let x = x - c[5];
                c[0] + c[1] * x + c[2] * x * x + c[3] * x * x * x + c[4] * x * x * x * x - c[6]
            };
            for code in [150_000, 197_500, 250_000] {
                let (before, after) = (daq(c_old, legacy_raw(code)), daq(c_new, volts(code)));
                assert!(
                    (before - after).abs() <= 1e-3 + before.abs() * 1e-5,
                    "{before} {after}"
                );
            }
        }
        // A migrated file is not converted again.
        let mut again = new.clone();
        migrate_calibration(&mut again);
        assert_eq!(
            serde_json::to_value(&again).unwrap(),
            serde_json::to_value(&new).unwrap()
        );
    }
}

#[test]
fn files_without_a_version_are_legacy_and_new_files_are_volts() {
    let legacy: LoadcellCalibrationFile =
        serde_json::from_str(r#"{"ch1":{"m":9481.619,"b":-115.9939}}"#).unwrap();
    assert_eq!(legacy.version, 1);
    assert_eq!(
        LoadcellCalibrationFile::default().version,
        CALIBRATION_VERSION
    );
    let saved = serde_json::to_value(LoadcellCalibrationFile::default()).unwrap();
    assert_eq!(saved["version"], 2);
}

#[test]
fn loading_a_legacy_file_migrates_it_and_keeps_the_original() {
    let dir = std::env::temp_dir().join(format!("gs-volts-migration-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("loadcell_calibration.json");
    let old = legacy_file(Kg50Input::Amp2, fit("linear", [0.0; 5], 0.0));
    std::fs::write(&path, serde_json::to_string(&old).unwrap()).unwrap();
    let loaded = load_or_default_at(&path, false);
    let reloaded = load_or_default_at(&path, false);
    assert_eq!(loaded.version, CALIBRATION_VERSION);
    assert_eq!(loaded.ch1.m, Some((9481.619_f64 / K) as f32));
    let on_disk: LoadcellCalibrationFile =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(on_disk.version, CALIBRATION_VERSION);
    assert_eq!(on_disk.ch1.m, loaded.ch1.m, "saved once, in volts");
    assert_eq!(reloaded.ch1.m, loaded.ch1.m, "not converted twice");
    let kept: LoadcellCalibrationFile = serde_json::from_str(
        &std::fs::read_to_string(dir.join("loadcell_calibration.json.v1-raw")).unwrap(),
    )
    .unwrap();
    assert_eq!((kept.version, kept.ch1.m), (1, Some(9481.619)));
    // A simulator's identity calibration (input already in kg) is only
    // relabelled.
    let sim = dir.join("sim.json");
    std::fs::write(&sim, r#"{"ch1":{"m":1.0,"b":0.0}}"#).unwrap();
    let loaded = load_or_default_at(&sim, true);
    assert_eq!(
        (loaded.version, loaded.ch1.m),
        (CALIBRATION_VERSION, Some(1.0))
    );
    assert!(!dir.join("sim.json.v1-raw").exists());
    std::fs::remove_dir_all(dir).unwrap();
}
