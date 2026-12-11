//! Recordings and layouts saved by older stations still replay.
use super::*;

/// Legacy session files from before the GS_STATION_MODE row, the barometer
/// label fix and DAQ_INPUT_HEALTH v2 replay with their mode inferred, raw
/// load-cell rows converted and both health layouts decoded.
#[tokio::test]
async fn legacy_recordings_replay_with_inferred_mode_and_legacy_decoders() {
    let _live = thread_mode(Mode::Normal);
    let h = harness().await;
    let legacy = "groundstation_recording_2026-11-09_06-26-25_821.db";
    let path = h.root.join(legacy);
    // Written without the station schema helper: no loadcell_units mark.
    {
        let db = sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=rwc", path.display()))
            .await
            .unwrap();
        sqlx::query("CREATE TABLE telemetry (id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp_ms INTEGER NOT NULL, source_timestamp_ms INTEGER, data_type TEXT NOT NULL, sender_id TEXT, values_json TEXT, payload_json TEXT)").execute(&db).await.unwrap();
        let mut v1: Vec<u8> = Vec::new();
        let words_v1: [u32; 10] = [
            1,
            0x0001_0001,
            0,
            0,
            0,
            0,
            11_000 | (11_100 << 16),
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            8 | (17 << 16),
        ];
        words_v1.iter().for_each(|w| v1.extend(w.to_le_bytes()));
        let mut v2 = v1.clone();
        v2[0] = 2;
        for w in [
            48u32 | (600 << 16),
            0x8000_FFFF,
            0x8000_FFFF,
            0x8000_FFFF,
            0xFFFF_FFFF,
            0,
            0,
            0,
        ] {
            v2.extend(w.to_le_bytes());
        }
        for (ts, sender, ty, values, payload) in [
            (T0, "FC", "BAROMETER_DATA", "[-0.64, 98221.9, 24.15]", None),
            (
                T0 + 10,
                "DAQ",
                "DAQ_INPUT_HEALTH",
                "[1]",
                Some(serde_json::to_string(&v1).unwrap()),
            ),
            (
                T0 + 20,
                "DAQ",
                "DAQ_INPUT_HEALTH",
                "[2]",
                Some(serde_json::to_string(&v2).unwrap()),
            ),
            (T0 + 30, "FC", "FLIGHT_STATE", "[1]", None),
        ] {
            sqlx::query("INSERT INTO telemetry(timestamp_ms,data_type,sender_id,values_json,payload_json) VALUES(?,?,?,?,?)")
                .bind(ts).bind(ty).bind(sender).bind(values).bind(payload).execute(&db).await.unwrap();
        }
        db.close().await;
    }
    let ctx = h.context(legacy).await;
    assert_eq!(ctx["source_kind"], "legacy");
    assert_eq!(
        (ctx["recorded_mode"].as_str(), ctx["mode_source"].as_str()),
        (Some("normal"), Some("inferred"))
    );
    assert_eq!(ctx["provenance"], "unknown");
    assert_eq!(
        ctx["compatibility"]["daq_input_health_versions"],
        json!([1, 2])
    );
    assert_eq!(
        ctx["compatibility"]["loadcell_units"],
        "legacy_raw_converted"
    );
    assert_eq!(ctx["compatibility"]["barometer_order"], "alt_prs_tmp");
    let rows = h
        .rows(legacy, &["DAQ_INPUT_HEALTH", "BAROMETER_DATA"])
        .await;
    let health: Vec<&Value> = rows
        .iter()
        .filter(|r| r["data_type"] == "DAQ_INPUT_HEALTH")
        .collect();
    assert_eq!(health[0]["decoded"]["version"], 1);
    assert!(health[0]["decoded"].get("noise").is_none());
    assert_eq!(health[1]["decoded"]["version"], 2);
    assert_eq!(health[1]["decoded"]["noise"][0]["noise_uv"], 48);
    let baro = rows
        .iter()
        .find(|r| r["data_type"] == "BAROMETER_DATA")
        .unwrap();
    let values: Vec<f64> = baro["values"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap())
        .collect();
    for (got, want) in values.iter().zip([-0.64, 98221.9, 24.15]) {
        assert!(
            (got - want).abs() < 0.01,
            "raw values in FC order: {values:?}"
        );
    }
    // The shipped layout labels them in that order.
    let layout = h.layout(legacy, None).await;
    let tab = layout["data_tab"]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "BAROMETER_DATA")
        .unwrap();
    assert_eq!(tab["channels"], json!(["Altitude", "Pressure", "Temp"]));
}

/// Bytes 14 and 15 were EvaluationRelax and EvaluationFocus, retired with
/// the FC's estimator guard. A HITL recording that carries them still replays
/// them as ordinary FLIGHT_COMMAND rows; nothing parses them as a command.
#[tokio::test]
async fn hitl_recordings_with_the_retired_evaluation_commands_still_replay() {
    let _live = thread_mode(Mode::Normal);
    let h = harness().await;
    let payload = mode_row("hitl", "hardware", false, false);
    let mut rows = mode_rows(&payload, "hitl");
    rows.extend([
        (T0 + 3_500, "GS", "FLIGHT_COMMAND", Some("[14]"), None),
        (T0 + 3_600, "GS", "FLIGHT_COMMAND", Some("[15]"), None),
        (T0 + 3_700, "GS", "FLIGHT_COMMAND", Some("[16]"), None),
    ]);
    let segment = write_segment(&h.root, T0 - 1_000, &rows).await;
    let ctx = h.context(&segment).await;
    assert_eq!(ctx["recorded_mode"], "hitl");
    let commands: Vec<Value> = h
        .rows(&segment, &["FLIGHT_COMMAND"])
        .await
        .into_iter()
        .map(|r| r["values"].clone())
        .collect();
    assert_eq!(commands, vec![json!([14.0]), json!([15.0]), json!([16.0])]);
    // The live command set no longer has them.
    for retired in ["EvaluationRelax", "EvaluationFocus"] {
        assert!(serde_json::from_value::<crate::types::TelemetryCommand>(json!(retired)).is_err());
    }
}

/// A layout saved before the label fix (in an SD import manifest or portable
/// replay) is relabelled; the shipped layouts are already right.
#[test]
fn layouts_saved_before_the_barometer_fix_are_relabelled() {
    let mut old = json!({
        "data_tab": {"tabs": [{"id": "BAROMETER_DATA", "label": "Barometer Data", "channels": ["Pressure", "Temp", "Altitude"]}]},
        "state_tab": {"states": [{"sections": [{"widgets": [
            {"data_type": "BAROMETER_DATA", "items": [{"label": "Pressure", "index": 0}, {"label": "Temp", "index": 1}, {"label": "Baro Alt", "index": 2}]},
            {"chart_series": [{"data_type": "BAROMETER_DATA", "index": 2, "label": "Barometer"}]}
        ]}]}]}
    });
    assert!(crate::layout::relabel_legacy_barometer(&mut old));
    assert_eq!(
        old["data_tab"]["tabs"][0]["channels"],
        json!(["Altitude", "Pressure", "Temp"])
    );
    let items = &old["state_tab"]["states"][0]["sections"][0]["widgets"][0]["items"];
    assert_eq!(
        items,
        &json!([{"label": "Pressure", "index": 1}, {"label": "Temp", "index": 2}, {"label": "Baro Alt", "index": 0}])
    );
    assert_eq!(
        old["state_tab"]["states"][0]["sections"][0]["widgets"][1]["chart_series"][0]["index"],
        0
    );
    for file in ["layout.json", "layout_hitl.json", "layout_test_fire.json"] {
        let mut shipped: Value = serde_json::from_str(
            &std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("layout")
                    .join(file),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            !crate::layout::relabel_legacy_barometer(&mut shipped),
            "{file} is already in FC order"
        );
    }
}
