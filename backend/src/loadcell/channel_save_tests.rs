use super::*;
fn json(cfg: &LoadcellCalibrationFile) -> serde_json::Value {
    serde_json::to_value(cfg).unwrap()
}
#[test]
fn stale_save_and_reset_preserve_the_other_loadcell_in_both_directions() {
    let mut current = LoadcellCalibrationFile::default();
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
    let mut stale = LoadcellCalibrationFile::default();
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
        &CalibrationUpdate::based_on(&saved, "ch1", LoadcellCalibrationFile::default()),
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
    let mut cfg = LoadcellCalibrationFile::default();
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
        serde_json::from_value::<CalibrationUpdate>(json(&LoadcellCalibrationFile::default()))
            .is_err()
    );
    let mut current = LoadcellCalibrationFile::default();
    switch_kg50_input(&mut current, Kg50Input::P6Differential);
    let stale = LoadcellCalibrationFile::default();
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
