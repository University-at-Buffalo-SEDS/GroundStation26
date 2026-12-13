use super::{CHAMBER_PT_INSTALLED_DATA_TYPE, calibrated_chamber_row, chamber_pressure_rows};
#[test]
fn combined_preserves_loadcell_and_valid_zero_pressure() {
    let rows = chamber_pressure_rows("DAQ", &[Some(-0.125), Some(0.0), Some(0.0)], true);
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[1], ("KG1000".into(), vec![Some(-0.125)]));
    assert_eq!(
        rows[2],
        ("COMBUSTION_CHAMBER_PRESSURE".into(), vec![Some(0.0)])
    );
}
#[test]
fn omega_overrange_remains_visible_and_is_flagged() {
    let rows = chamber_pressure_rows("DAQ", &[Some(1.0), Some(1020.0), Some(5.1)], true);
    assert!(
        rows.iter()
            .any(|(kind, v)| kind == "COMBUSTION_CHAMBER_PRESSURE" && v == &vec![Some(1020.0)])
    );
    assert!(
        rows.iter()
            .any(|(kind, v)| kind == "COMBUSTION_CHAMBER_RANGE_STATUS" && v == &vec![Some(1.0)])
    );
}
#[test]
fn chamber_pt_not_installed_reads_not_installed_never_zero_psig() {
    // No PT on P4 (2026-11-16): the open input reads about 0 V.
    let rows = chamber_pressure_rows("DAQ", &[Some(0.209), Some(1.6), Some(0.008)], false);
    let get = |kind: &str| rows.iter().find(|(k, _)| k == kind).map(|(_, v)| v.clone());
    assert_eq!(
        get("COMBUSTION_CHAMBER_PRESSURE"),
        Some(vec![None]),
        "no 0 psig"
    );
    assert_eq!(get("COMBUSTION_CHAMBER_RANGE_STATUS"), Some(vec![None]));
    assert_eq!(get("COMBUSTION_CHAMBER_VOLTAGE"), None);
    assert_eq!(get(CHAMBER_PT_INSTALLED_DATA_TYPE), Some(vec![Some(0.0)]));
    assert_eq!(
        get("KG1000"),
        Some(vec![Some(0.209)]),
        "the load cell is unaffected"
    );
    assert_eq!(
        get("DAQ_LOADCELL_CHAMBER"),
        Some(vec![Some(0.209), Some(1.6), Some(0.008)]),
        "raw kept"
    );
    let rows = chamber_pressure_rows("DAQ", &[Some(0.209), Some(1.6), Some(0.008)], true);
    let get = |kind: &str| rows.iter().find(|(k, _)| k == kind).map(|(_, v)| v.clone());
    assert_eq!(get("COMBUSTION_CHAMBER_PRESSURE"), Some(vec![Some(1.6)]));
    assert_eq!(get(CHAMBER_PT_INSTALLED_DATA_TYPE), Some(vec![Some(1.0)]));
}

#[test]
fn invalid_loadcell_does_not_hide_valid_chamber_pressure() {
    let rows = chamber_pressure_rows("DAQ", &[None, Some(500.0), Some(2.5)], true);
    assert!(!rows.iter().any(|(kind, _)| kind == "KG1000"));
    assert!(rows.iter().any(
        |(kind, values)| kind == "COMBUSTION_CHAMBER_PRESSURE" && values == &vec![Some(500.0)]
    ));
    assert!(
        rows.iter()
            .any(|(kind, _)| kind == "COMBUSTION_CHAMBER_VOLTAGE")
    );
}

#[test]
fn conditioned_zero_does_not_hide_raw_electrical_range_faults() {
    for raw_voltage in [-0.03, 5.01] {
        let rows = chamber_pressure_rows("DAQ", &[Some(1.25), Some(0.0), Some(raw_voltage)], true);
        assert!(
            rows.iter()
                .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_PRESSURE"
                    && values == &vec![Some(0.0)])
        );
        assert!(
            rows.iter()
                .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_VOLTAGE"
                    && values == &vec![Some(raw_voltage)])
        );
        assert!(
            rows.iter()
                .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_RANGE_STATUS"
                    && values == &vec![Some(1.0)])
        );
        assert_eq!(rows[1], ("KG1000".into(), vec![Some(1.25)]));
    }
}

#[test]
fn source_pressure_is_forwarded_without_a_second_cutoff_or_offset() {
    for (pressure, raw_voltage) in [(3.0, 0.015), (0.0, 0.0224), (4.5, 0.0225), (500.0, 2.5)] {
        let rows = chamber_pressure_rows(
            "DAQ",
            &[Some(1.25), Some(pressure), Some(raw_voltage)],
            true,
        );
        // Historical/older-source readings stay as recorded; conditioning
        // belongs to the DAQ firmware and is not silently applied twice.
        assert_eq!(
            rows[0].1,
            vec![Some(1.25), Some(pressure), Some(raw_voltage)]
        );
        assert!(
            rows.iter()
                .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_PRESSURE"
                    && values == &vec![Some(pressure)])
        );
        assert!(
            rows.iter()
                .any(|(kind, values)| kind == "COMBUSTION_CHAMBER_RANGE_STATUS"
                    && values == &vec![Some(0.0)])
        );
    }
}

#[test]
fn missing_or_nonfinite_chamber_source_is_never_fabricated_zero() {
    for (pressure, voltage) in [
        (None, None),
        (Some(f32::NAN), Some(0.015)),
        (Some(0.0), Some(f32::NAN)),
        (Some(f32::NAN), Some(f32::NAN)),
    ] {
        let rows = chamber_pressure_rows("DAQ", &[Some(1.25), pressure, voltage], true);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1], ("KG1000".into(), vec![Some(1.25)]));
    }
}

#[test]
fn over_range_chamber_and_loadcell_publish_markers_never_numbers() {
    // CH6 above +full scale: the DAQ publishes +Inf psig and +Inf V.
    let rows = chamber_pressure_rows(
        "DAQ",
        &[Some(1.25), Some(f32::INFINITY), Some(f32::INFINITY)],
        true,
    );
    let get = |kind: &str| rows.iter().find(|(k, _)| k == kind).map(|(_, v)| v.clone());
    assert_eq!(
        get("COMBUSTION_CHAMBER_PRESSURE"),
        Some(vec![Some(f32::INFINITY)])
    );
    assert_eq!(
        get("COMBUSTION_CHAMBER_VOLTAGE"),
        Some(vec![Some(f32::INFINITY)])
    );
    assert_eq!(
        get("COMBUSTION_CHAMBER_RANGE_STATUS"),
        Some(vec![Some(f32::INFINITY)])
    );
    assert_eq!(get("KG1000"), Some(vec![Some(1.25)]));
    // KG1000 below -full scale with a valid chamber.
    let rows = chamber_pressure_rows(
        "DAQ",
        &[Some(f32::NEG_INFINITY), Some(500.0), Some(2.5)],
        true,
    );
    let get = |kind: &str| rows.iter().find(|(k, _)| k == kind).map(|(_, v)| v.clone());
    assert_eq!(get("KG1000"), Some(vec![Some(f32::NEG_INFINITY)]));
    assert_eq!(get("COMBUSTION_CHAMBER_PRESSURE"), Some(vec![Some(500.0)]));
    // The markers become None plus over-range bits in the published row.
    let row = crate::types::TelemetryRow::marked(
        1,
        "KG1000".into(),
        "DAQ".into(),
        get("KG1000").unwrap(),
    );
    assert_eq!(
        (row.values.clone(), row.over_range, row.over_range_low),
        (vec![None], 1, 1)
    );
    let json = serde_json::to_value(&row).unwrap();
    assert_eq!(json["values"], serde_json::json!([null]));
    assert_eq!(
        (json["over_range"].as_u64(), json["over_range_low"].as_u64()),
        (Some(1), Some(1))
    );
    let plain =
        crate::types::TelemetryRow::marked(1, "KG1000".into(), "DAQ".into(), vec![Some(1.0)]);
    let json = serde_json::to_value(&plain).unwrap();
    assert!(
        json.get("over_range").is_none() && json.get("over_range_low").is_none(),
        "omitted when 0"
    );
    let back: crate::types::TelemetryRow =
        serde_json::from_value(serde_json::to_value(&row).unwrap()).unwrap();
    assert_eq!((back.over_range, back.over_range_low), (1, 1));
}

#[test]
fn malformed_or_other_sender_cannot_fabricate_pressure() {
    assert!(chamber_pressure_rows("VB", &[Some(1.0); 3], true).is_empty());
    assert!(chamber_pressure_rows("DAQ", &[Some(1.0); 2], true).is_empty());
    let rows = chamber_pressure_rows("DAQ", &[Some(1.0), None, Some(f32::NAN)], true);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].0, "KG1000");
}

/// The station's chamber PT calibration (the calibration tab's CHAMBER_PT,
/// channel `chamber`) turns the DAQ's chamber connector volts into psi beside
/// the DAQ's own psig, which is unchanged.
#[test]
fn the_station_chamber_calibration_converts_the_daq_chamber_volts() {
    let channel: crate::loadcell::GenericCalibrationChannel = serde_json::from_value(
        serde_json::json!({"linear": {"m": 250.0, "b": 0.0}, "zero_raw": 0.5, "fit": {"type": "linear"}}),
    )
    .unwrap();
    let rows = chamber_pressure_rows("DAQ", &[Some(0.2), Some(400.0), Some(2.0)], true);
    assert_eq!(
        calibrated_chamber_row(&rows, Some(&channel)),
        Some((
            "COMBUSTION_CHAMBER_PRESSURE_CALIBRATED".into(),
            vec![Some(375.0)]
        ))
    );
    assert!(rows.contains(&("COMBUSTION_CHAMBER_PRESSURE".into(), vec![Some(400.0)])));
    // No calibration, a reset one, no volts (PT not installed): no row.
    assert_eq!(calibrated_chamber_row(&rows, None), None);
    let reset = crate::loadcell::GenericCalibrationChannel::default();
    assert_eq!(calibrated_chamber_row(&rows, Some(&reset)), None);
    let absent = chamber_pressure_rows("DAQ", &[Some(0.2), Some(400.0), Some(2.0)], false);
    assert_eq!(calibrated_chamber_row(&absent, Some(&channel)), None);
    // Over range volts: over range psi, never a number.
    let over = chamber_pressure_rows(
        "DAQ",
        &[Some(0.2), Some(f32::INFINITY), Some(f32::INFINITY)],
        true,
    );
    assert_eq!(
        calibrated_chamber_row(&over, Some(&channel)).unwrap().1,
        vec![Some(f32::INFINITY)]
    );
}

/// The chamber PT is a calibration channel of the station calibration: a
/// save of `chamber` is accepted (with the DAQ reference its volts are in),
/// stored in `extra_channels` and follows a reference change.
#[test]
fn the_chamber_channel_saves_like_the_load_cells() {
    use crate::loadcell::*;
    let current = LoadcellCalibrationFile::default();
    let mut edited = current.clone();
    edited.extra_channels.insert(
        CHAMBER_CHANNEL.into(),
        serde_json::from_value(
            serde_json::json!({"linear": {"m": 200.0, "b": 0.0}, "fit": {"type": "linear"}}),
        )
        .unwrap(),
    );
    let mut update = CalibrationUpdate::based_on(&current, CHAMBER_CHANNEL, edited);
    let saved = merge_channel_update(&current, &update).unwrap();
    let channel = &saved.extra_channels[CHAMBER_CHANNEL];
    assert_eq!(channel.linear.m, Some(200.0));
    assert_eq!(channel.fitted_mcp_vref_v, Some(current.mcp_vref_v));
    assert_eq!(eval_generic_channel(channel, 2.0), Some(400.0));
    // Its volts come through the MCP3564R: a save must name the reference.
    update.fitted_mcp_vref_v = None;
    assert!(matches!(
        merge_channel_update(&current, &update),
        Err(UpdateRefusal::ReferenceRequired(_))
    ));
    // A reference change converts it like the load cells.
    let mut moved = saved.clone();
    mcp_reference::set_reference(&mut moved, 2.2).unwrap();
    let converted = &moved.extra_channels[CHAMBER_CHANNEL];
    let same_code_volts = 2.0 * 2.2 / mcp_reference::NOMINAL_MCP_VREF_V;
    assert!((eval_generic_channel(converted, same_code_volts).unwrap() - 400.0).abs() < 0.01);
}

#[test]
fn p5_reports_carry_the_1000_kg_volts_and_the_chamber_only_when_p5_is_selected() {
    use super::kg1000_selected_rows;
    use crate::loadcell::Kg1000Input;
    let values = [Some(1.0), Some(0.004), Some(500.0), Some(2.5)];
    let rows = kg1000_selected_rows("DAQ", Kg1000Input::P5Differential, &values, true);
    let get = |rows: &[(String, Vec<Option<f32>>)], k: &str| {
        rows.iter()
            .find(|(kind, _)| kind == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(get(&rows, "DAQ_KG1000_SELECTED"), Some(values.to_vec()));
    assert_eq!(get(&rows, "KG1000"), Some(vec![Some(0.004)]));
    assert_eq!(
        get(&rows, "COMBUSTION_CHAMBER_PRESSURE"),
        Some(vec![Some(500.0)])
    );
    assert_eq!(get(&rows, "DAQ_LOADCELL_CHAMBER"), None);
    // The station still wants AMP1: the chamber stays, the P5 volts never
    // become KG1000 under the AMP1 calibration.
    let rows = kg1000_selected_rows("DAQ", Kg1000Input::Amp1, &values, true);
    assert_eq!(get(&rows, "KG1000"), None);
    assert_eq!(
        get(&rows, "COMBUSTION_CHAMBER_PRESSURE"),
        Some(vec![Some(500.0)])
    );
    // Another source tag or sender is not a P5 report.
    let other = [Some(2.0), Some(0.004), Some(500.0), Some(2.5)];
    assert!(kg1000_selected_rows("DAQ", Kg1000Input::P5Differential, &other, true).is_empty());
    assert!(kg1000_selected_rows("FC", Kg1000Input::P5Differential, &values, true).is_empty());
}

#[test]
fn an_amp1_report_does_not_feed_kg1000_while_p5_is_selected() {
    use super::amp1_chamber_rows;
    use crate::loadcell::Kg1000Input;
    let values = [Some(0.2), Some(500.0), Some(2.5)];
    let has = |rows: &[(String, Vec<Option<f32>>)], k: &str| rows.iter().any(|(kind, _)| kind == k);
    let rows = amp1_chamber_rows("DAQ", Kg1000Input::Amp1, &values, true);
    assert!(has(&rows, "KG1000") && has(&rows, "COMBUSTION_CHAMBER_PRESSURE"));
    let rows = amp1_chamber_rows("DAQ", Kg1000Input::P5Differential, &values, true);
    assert!(!has(&rows, "KG1000") && has(&rows, "COMBUSTION_CHAMBER_PRESSURE"));
}
