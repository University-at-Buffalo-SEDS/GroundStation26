use super::*;
fn json(cfg: &LoadcellCalibrationFile) -> serde_json::Value {
    serde_json::to_value(cfg).unwrap()
}
#[test]
fn stale_save_and_reset_preserve_the_other_loadcell_in_both_directions() {
    let mut current = LoadcellCalibrationFile::amp_inputs_for_test();
    normalize_calibration(&mut current);
    current.extra_channels.get_mut("ch1").unwrap().linear.m = Some(1234.0);
    current.extra_channels.get_mut("ch1").unwrap().zero_raw = Some(0.03);
    current
        .extra_channels
        .get_mut("ch1")
        .unwrap()
        .points
        .push(CalibrationPoint {
            expected: 8.0,
            raw: 0.04,
            ..Default::default()
        });
    current
        .thermal
        .insert("KG1000".into(), ThermalCalibration::default());
    // Also stamps each load cell with its MCP3564R reference.
    normalize_calibration(&mut current);
    let original = json(&current);
    let mut stale = LoadcellCalibrationFile::amp_inputs_for_test();
    normalize_calibration(&mut stale);
    stale.extra_channels.get_mut("kg50").unwrap().linear.m = Some(5678.0);
    let saved = merge_channel_update(
        &current,
        &CalibrationUpdate::based_on(&current, "kg50", stale),
    )
    .unwrap();
    assert_eq!(
        json(&saved)["extra_channels"]["ch1"],
        original["extra_channels"]["ch1"]
    );
    assert_eq!(
        json(&saved)["thermal"]["KG1000"],
        original["thermal"]["KG1000"]
    );
    assert_eq!(saved.ch1.m, Some(1234.0));
    assert_eq!(saved.extra_channels["kg50"].linear.m, Some(5678.0));
    let reset = merge_channel_update(
        &saved,
        &CalibrationUpdate::based_on(
            &saved,
            "ch1",
            LoadcellCalibrationFile::amp_inputs_for_test(),
        ),
    )
    .unwrap();
    assert_eq!(
        json(&reset)["extra_channels"]["kg50"],
        json(&saved)["extra_channels"]["kg50"]
    );
    assert!(reset.ch1.m.is_none() && reset.ch1_zero_raw.is_none() && reset.points_ch1.is_empty());
}
#[test]
fn saving_backs_up_the_previous_file_and_unchanged_saves_do_not_add_backups() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "gs-calibration-backup-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("calibration.json");
    let mut cfg = LoadcellCalibrationFile::amp_inputs_for_test();
    save_at(&cfg, &path).unwrap();
    let previous = std::fs::read(&path).unwrap();
    cfg.ch1.m = Some(100.0);
    save_at(&cfg, &path).unwrap();
    let backups: Vec<_> = std::fs::read_dir(dir.join("calibration_backups"))
        .unwrap()
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(
        std::fs::read(backups[0].as_ref().unwrap().path()).unwrap(),
        previous
    );
    save_at(&cfg, &path).unwrap();
    assert_eq!(
        std::fs::read_dir(dir.join("calibration_backups"))
            .unwrap()
            .count(),
        1
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
#[test]
fn unscoped_save_is_rejected_and_source_guard_applies_only_to_kg50() {
    assert!(
        serde_json::from_value::<CalibrationUpdate>(json(
            &LoadcellCalibrationFile::amp_inputs_for_test()
        ))
        .is_err()
    );
    let mut current = LoadcellCalibrationFile::amp_inputs_for_test();
    switch_kg50_input(&mut current, Kg50Input::P6Differential);
    let stale = LoadcellCalibrationFile::amp_inputs_for_test();
    assert!(
        merge_channel_update(
            &current,
            &CalibrationUpdate::based_on(&current, "kg50", stale.clone())
        )
        .is_err()
    );
    let saved = merge_channel_update(
        &current,
        &CalibrationUpdate::based_on(&current, "ch1", stale),
    )
    .unwrap();
    assert_eq!(saved.kg50_input, Kg50Input::P6Differential);
    assert_eq!(
        json(&saved)["kg50_input_profiles"],
        json(&current)["kg50_input_profiles"]
    );
}

#[test]
fn kg1000_archive_survives_startup_rewrite_without_applying_stored_profiles() {
    let directory =
        std::env::temp_dir().join(format!("gs-archived-input-{}", rand::random::<u128>()));
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("synthetic.json");
    let mut original = json(&LoadcellCalibrationFile::amp_inputs_for_test());
    original["version"] = 1.into();
    let archives = serde_json::json!({
        "amp1": {"source_note": "first archived fixture", "channel": {"linear": {"m": 42}}},
        "p5_differential": {"source_note": "second archived fixture", "channel": {"linear": {"m": 73}}},
        "unknown_fixture": {"future_fields": [1, "retained"], "revision": "numeric fixture"}
    });
    let mut with_archives = original.clone();
    with_archives["kg1000_input_profiles"] = archives.clone();
    // A future producer may use a wider identifier than a JSON Value stores exactly.
    let precise_id = "1844674407370955163511";
    let document = serde_json::to_string(&with_archives)
        .unwrap()
        .replace("\"numeric fixture\"", precise_id);
    let archives =
        serde_json::from_str::<serde_json::Value>(&document).unwrap()["kg1000_input_profiles"]
            .clone();
    std::fs::write(&path, document).unwrap();
    let baseline_path = directory.join("legacy.json");
    std::fs::write(&baseline_path, serde_json::to_vec(&original).unwrap()).unwrap();
    let established = json(&load_or_default_at(&baseline_path, false));
    let established_disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&baseline_path).unwrap()).unwrap();
    let first = json(&load_or_default_at(&path, false));
    let restart = json(&load_or_default_at(&path, false));
    let persisted = std::fs::read_to_string(path).unwrap();
    let saved: serde_json::Value = serde_json::from_str(&persisted).unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    assert_eq!(saved["kg1000_input_profiles"], archives);
    assert_eq!(saved["ch1"], established_disk["ch1"]);
    assert_eq!(
        saved["extra_channels"]["ch1"],
        established_disk["extra_channels"]["ch1"]
    );
    for current in [first, restart] {
        assert!(current.get("kg1000_input_profiles").is_none());
        assert_eq!(current["ch1"], established["ch1"]);
        assert_eq!(
            current["extra_channels"]["ch1"],
            established["extra_channels"]["ch1"]
        );
        // An archive never selects an input.
        assert_eq!(current["kg1000_input"], "amp1");
    }
    assert!(established.get("kg1000_input_profiles").is_none());
    assert!(
        persisted.contains(precise_id),
        "archived source identifiers stay exact"
    );
}

#[test]
fn kg1000_archive_remains_owned_by_the_station_during_an_unrelated_edit() {
    let mut source = json(&LoadcellCalibrationFile::amp_inputs_for_test());
    let archives = serde_json::json!({"p5_differential":{"opaque":{"source_id":"fixture-only"}}});
    source["kg1000_input_profiles"] = archives.clone();
    let current: LoadcellCalibrationFile = serde_json::from_value(source.clone()).unwrap();
    source["kg1000_input_profiles"] = serde_json::json!({"amp1":{"from":"old editor"}});
    let editor = serde_json::from_value(source).unwrap();
    let saved = merge_channel_update(
        &current,
        &CalibrationUpdate::based_on(&current, "iadc", editor),
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!("gs-input-edit-{}", rand::random::<u128>()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("synthetic.json");
    save_at(&saved, &path).unwrap();
    let disk: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(disk["kg1000_input_profiles"], archives);
    assert!(json(&saved).get("kg1000_input_profiles").is_none());
}

#[test]
fn kg1000_archive_private_data_is_absent_from_shared_wire_and_recording_serializers() {
    let marker = "synthetic-private-source-note";
    let raw = serde_json::json!({"kg1000_input_profiles":{
        "p5_differential":{"note":marker}, "unrecognized-input":{"future":marker}
    }});
    let cfg: LoadcellCalibrationFile = serde_json::from_value(raw).unwrap();
    let websocket = serde_json::to_string(&cfg).unwrap();
    let recording = serde_json::json!({"calibration":cfg});
    assert!(!websocket.contains(marker));
    assert!(!websocket.contains("kg1000_input_profiles"));
    assert!(
        recording["calibration"]
            .get("kg1000_input_profiles")
            .is_none()
    );
}
