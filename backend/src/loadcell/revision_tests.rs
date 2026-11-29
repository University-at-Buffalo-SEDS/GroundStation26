use super::*;

fn loaded() -> LoadcellCalibrationFile {
    let mut cfg = LoadcellCalibrationFile::default();
    normalize_calibration(&mut cfg);
    cfg.revision = 7;
    cfg
}

fn edit(base: &LoadcellCalibrationFile, m: f32) -> LoadcellCalibrationFile {
    let mut cfg = base.clone();
    let ch1 = cfg.extra_channels.entry("ch1".into()).or_default();
    ch1.linear = ChannelLinear {
        m: Some(m),
        b: Some(0.0),
    };
    ch1.fit = None;
    cfg
}

#[test]
fn a_file_saved_before_revisions_loads_as_revision_zero_and_loading_does_not_bump_it() {
    let dir = std::env::temp_dir().join(format!(
        "gs-calibration-revision-{}-{}",
        std::process::id(),
        time::OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("calibration.json");
    let mut legacy = serde_json::to_value(LoadcellCalibrationFile::default()).unwrap();
    let object = legacy.as_object_mut().unwrap();
    object.remove("revision");
    object.remove("mcp_vref_changed_ms");
    object.insert("kg50_input_stamp_ms".into(), 5.into());
    std::fs::write(&path, legacy.to_string()).unwrap();
    let cfg = load_or_default_at(&path, false);
    assert_eq!((cfg.revision, cfg.mcp_vref_changed_ms), (0, 0));
    assert_eq!(
        load_or_default_at(&path, false).revision,
        0,
        "a restart is not a write"
    );
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(written["revision"], 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn save_moves_the_revision_and_a_failed_save_does_not() {
    // Its own process: other tests save the same scratch calibration.
    if crate::operator_queue::isolated_case(
        module_path!(),
        "save_moves_the_revision_and_a_failed_save_does_not",
    ) {
        return;
    }
    let mut cfg = load_or_default();
    let before = cfg.revision;
    save(&mut cfg).unwrap();
    assert_eq!(cfg.revision, before + 1);
    assert_eq!(load_or_default().revision, before + 1, "persisted");
    let mut guarded = cfg.clone();
    let outcome = save_guarded(&mut guarded, |_| Err("refused".into()));
    assert!(outcome.is_err());
    assert_eq!(
        guarded.revision,
        before + 1,
        "a refused write keeps the revision"
    );
    save_guarded(&mut guarded, |_| Ok(())).unwrap();
    assert_eq!(guarded.revision, before + 2);
}

#[test]
fn an_editor_save_must_be_based_on_the_current_revision() {
    let current = loaded();
    let saved = merge_channel_update(
        &current,
        &CalibrationUpdate::based_on(&current, "ch1", edit(&current, 900.0)),
    )
    .unwrap();
    assert_eq!(saved.extra_channels["ch1"].linear.m, Some(900.0));
    assert_eq!(
        saved.revision, current.revision,
        "merge does not bump; save does"
    );

    let mut older = current.clone();
    older.revision = 6;
    let refusal = merge_channel_update(
        &current,
        &CalibrationUpdate::based_on(&older, "ch1", edit(&current, 900.0)),
    )
    .unwrap_err();
    assert!(matches!(refusal, UpdateRefusal::Stale(_)), "{refusal:?}");
    let text = refusal.to_string();
    assert!(
        text.contains("changed on the station since it was loaded") && text.contains("reload"),
        "{text}"
    );
    assert!(
        text.contains("revision 6") && text.contains("revision 7"),
        "{text}"
    );

    let mut missing = CalibrationUpdate::based_on(&current, "ch1", edit(&current, 900.0));
    missing.revision = None;
    assert!(matches!(
        merge_channel_update(&current, &missing),
        Err(UpdateRefusal::RevisionRequired(_))
    ));
    // A body from a client that predates revisions.
    let old_client: CalibrationUpdate = serde_json::from_value(serde_json::json!({
        "channel": "iadc",
        "calibration": serde_json::to_value(&current).unwrap(),
    }))
    .unwrap();
    assert!(matches!(
        merge_channel_update(&current, &old_client),
        Err(UpdateRefusal::RevisionRequired(_))
    ));
}

#[test]
fn a_fit_is_stamped_with_the_reference_it_was_made_at_never_the_current_setting() {
    // The editor loaded at the nominal reference; the station then moved
    // to 2.2 V (converting its own copy). The old fit is refused, not
    // stamped 2.2 V, even if it names the current revision.
    let loaded_at_nominal = loaded();
    let mut current = loaded_at_nominal.clone();
    mcp_reference::set_reference(&mut current, 2.2).unwrap();
    let mut update = CalibrationUpdate::based_on(&current, "ch1", edit(&loaded_at_nominal, 900.0));
    update.fitted_mcp_vref_v = Some(2.4);
    let refusal = merge_channel_update(&current, &update).unwrap_err();
    assert!(matches!(refusal, UpdateRefusal::Stale(_)), "{refusal:?}");
    let text = refusal.to_string();
    assert!(
        text.contains("2.4 V") && text.contains("2.2 V") && text.contains("reload"),
        "{text}"
    );

    update.fitted_mcp_vref_v = None;
    assert!(matches!(
        merge_channel_update(&current, &update),
        Err(UpdateRefusal::ReferenceRequired(_))
    ));

    // A nested per-channel stamp cannot stand in for the explicit one.
    let mut nested = edit(&current, 900.0);
    nested
        .extra_channels
        .get_mut("ch1")
        .unwrap()
        .fitted_mcp_vref_v = Some(2.2);
    let mut update = CalibrationUpdate::based_on(&current, "ch1", nested);
    update.fitted_mcp_vref_v = None;
    assert!(matches!(
        merge_channel_update(&current, &update),
        Err(UpdateRefusal::ReferenceRequired(_))
    ));

    let mut thermal = edit(&current, 900.0);
    thermal.thermal.insert(
        "KG1000".into(),
        ThermalCalibration {
            reference_c: 20.0,
            raw_per_c: 1e-4,
            points: vec![],
            fitted_mcp_vref_v: None,
        },
    );
    let saved = merge_channel_update(
        &current,
        &CalibrationUpdate::based_on(&current, "ch1", thermal),
    )
    .unwrap();
    assert_eq!(saved.extra_channels["ch1"].fitted_mcp_vref_v, Some(2.2));
    assert_eq!(saved.thermal["KG1000"].fitted_mcp_vref_v, Some(2.2));
    assert_eq!(
        saved.extra_channels["ch1"].linear.m,
        Some(900.0),
        "not converted"
    );

    // IADC is not an MCP3564R input: no reference needed or stamped.
    let mut iadc = CalibrationUpdate::based_on(&current, "iadc", current.clone());
    iadc.fitted_mcp_vref_v = None;
    let saved = merge_channel_update(&current, &iadc).unwrap();
    assert_eq!(saved.extra_channels["iadc"].fitted_mcp_vref_v, None);
}

#[test]
fn capture_checks_share_the_revision_and_reference_rules() {
    let current = loaded();
    assert!(check_base(&current, Some(7), Some(2.4), true).is_ok());
    assert!(matches!(
        check_base(&current, None, Some(2.4), true),
        Err(UpdateRefusal::RevisionRequired(_))
    ));
    assert!(matches!(
        check_base(&current, Some(8), Some(2.4), true),
        Err(UpdateRefusal::Stale(_))
    ));
    assert!(matches!(
        check_base(&current, Some(7), None, true),
        Err(UpdateRefusal::ReferenceRequired(_))
    ));
    assert!(matches!(
        check_base(&current, Some(7), Some(2.2), true),
        Err(UpdateRefusal::Stale(_))
    ));
    assert!(check_base(&current, Some(7), None, false).is_ok());
    assert!(
        uses_mcp_reference("KG1000") && uses_mcp_reference("kg50") && !uses_mcp_reference("iadc")
    );
}

#[test]
fn a_thermal_point_is_stamped_with_the_reference_it_was_taken_under() {
    let mut cfg = loaded();
    mcp_reference::set_reference(&mut cfg, 2.2).unwrap();
    capture_thermal_zero(&mut cfg, "KG1000", 0.2, 21.0).unwrap();
    assert_eq!(cfg.thermal["KG1000"].fitted_mcp_vref_v, Some(2.2));
}
