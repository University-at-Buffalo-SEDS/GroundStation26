use super::{CHAMBER_PT_INSTALLED_DATA_TYPE, chamber_pressure_rows};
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
