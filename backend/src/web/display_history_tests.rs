use super::*;
#[test]
fn large_reseed_preserves_latest_sparse_pressure_and_extrema_with_a_fixed_payload_bound() {
    let mut input = Vec::new();
    let names = [
        "KG1000",
        "KG50",
        "COMBUSTION_CHAMBER_PRESSURE",
        "COMBUSTION_CHAMBER_VOLTAGE",
        "LOADCELL_WEIGHT_KG",
        "LOADCELL_50_WEIGHT_KG",
        "DAQ_ADC_TEMPERATURE",
        "DAQ_SAR_VOLTAGES",
        "DAQ_CURRENT_SENSE",
        "DAQ_POWER_MONITOR",
        "BATTERY_VOLTAGE",
        "BATTERY_CURRENT",
    ];
    for sample in 0..175_000i64 {
        input.push(TelemetryRow {
            timestamp_ms: sample * 5,
            sender_id: "DAQ".into(),
            data_type: names[(sample % 12) as usize].into(),
            values: vec![Some(if sample == 77_772 {
                9999.0
            } else {
                (sample % 100) as f32
            })],
            over_range: 0,
            over_range_low: 0,
        });
    }
    input.push(TelemetryRow {
        timestamp_ms: 1,
        sender_id: "VB".into(),
        data_type: "OX_TANK_PRESSURE".into(),
        values: vec![Some(12.0)],
        over_range: 0,
        over_range_low: 0,
    });
    input.push(TelemetryRow {
        timestamp_ms: 874_998,
        sender_id: "VB".into(),
        data_type: "OX_TANK_PRESSURE".into(),
        values: vec![Some(42.0)],
        over_range: 0,
        over_range_low: 0,
    });
    input.sort_by_key(|row| row.timestamp_ms);
    let mut latest = HashMap::new();
    for row in &input {
        latest.insert(
            (row.sender_id.clone(), row.data_type.clone()),
            row.timestamp_ms,
        );
    }
    let full = recent_rows_for_request(input.clone(), i64::MIN, &RecentDisplayParams::default());
    assert_eq!(
        full.len(),
        input.len(),
        "analysis history remains unchanged without display mode"
    );
    let sampled = recent_rows_for_request(
        input,
        i64::MIN,
        &RecentDisplayParams {
            display: true,
            max_rows: Some(12_000),
        },
    );
    assert!(sampled.len() <= 12_000);
    for ((sender, ty), timestamp) in latest {
        assert!(
            sampled.iter().any(|row| row.sender_id == sender
                && row.data_type == ty
                && row.timestamp_ms == timestamp),
            "latest missing: {sender}/{ty}"
        );
    }
    assert_eq!(
        sampled
            .iter()
            .filter(|row| row.data_type == "OX_TANK_PRESSURE")
            .count(),
        2
    );
    assert!(sampled.iter().any(|row| row.values == vec![Some(9999.0)]));
    if let Ok(path) = std::env::var("GS_DISPLAY_HISTORY_FIXTURE") {
        std::fs::write(path, serde_json::to_vec(&sampled).unwrap()).unwrap();
    }
}
