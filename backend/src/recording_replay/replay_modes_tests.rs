//! Replay from every saved file kind, in every recorded station mode, without
//! touching the live station.
use super::sources::{self, Source};
use crate::recording_export::tests::{TestDirectory, export_state};
use crate::recording_store::{
    self, CAPTURE_FILE, Capture, EventKind, MANIFEST_FILE, SEGMENT_PREFIX, materialize,
    rolling_dir, stamp,
};
use crate::runtime_mode::test_support::thread_mode;
use crate::station_mode::Mode;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower::ServiceExt;

const T0: i64 = 1_800_000_000_000;

/// One saved telemetry row: (timestamp, sender, data type, values, payload).
type Row<'a> = (i64, &'a str, &'a str, Option<&'a str>, Option<&'a str>);

async fn write_db(path: &Path, rows: &[Row<'_>]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let (db, _) = crate::telemetry_db::open_telemetry_db(path).await.unwrap();
    for (ts, sender, ty, values, payload) in rows {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,data_type,sender_id,values_json,payload_json) VALUES(?,?,?,?,?,?)")
            .bind(ts)
            .bind(ts)
            .bind(ty)
            .bind(sender)
            .bind(values)
            .bind(payload)
            .execute(&db)
            .await
            .unwrap();
    }
    crate::telemetry_db::close_and_finalize_sqlite(db, &path.to_string_lossy()).await;
}

async fn write_segment(root: &Path, start_ms: i64, rows: &[Row<'_>]) -> String {
    let dir = rolling_dir(root);
    let stem = format!("{SEGMENT_PREFIX}{}", stamp(start_ms));
    write_db(&dir.join(format!("{stem}.db")), rows).await;
    recording_store::RecordingId::segment_id(&stem)
}

fn mode_row(mode: &str, provenance: &str, igt: bool, hitl_replay: bool) -> String {
    json!({"mode": mode, "igt_active": igt, "mock_wet_dress": false, "hitl_replay": hitl_replay,
           "provenance": provenance, "firmware_sim": provenance == "firmware_sim"})
    .to_string()
}

fn capture(kind: EventKind, mode: &str, provenance: &str, start: i64, end: i64) -> Capture {
    Capture {
        serial: 1,
        kind,
        key: "k".into(),
        label: format!("{kind:?} replay fixture"),
        event_start_ms: start,
        window_start_ms: start - 10_000,
        event_end_ms: Some(end),
        post_roll_ms: 5_000,
        max_end_ms: end + 3_600_000,
        result: Some("Done".into()),
        operator: None,
        station_mode: mode.into(),
        provenance: Some(provenance.into()),
        details: Value::Null,
        materializing: false,
    }
}

struct Harness {
    _root: TestDirectory,
    root: PathBuf,
    app: Router,
}

async fn harness() -> Harness {
    sources::clear_cache().await;
    let root = TestDirectory::new();
    let path = root.0.clone();
    let state = export_state(&path, true).await;
    let app = crate::recording_export::routes().with_state(state.clone());
    Harness {
        _root: root,
        root: path,
        app,
    }
}

impl Harness {
    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        let response = self
            .app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into())),
        )
    }
    async fn ok(&self, uri: &str) -> Value {
        let (status, value) = self.get(uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {value}");
        value
    }
    async fn context(&self, id: &str) -> Value {
        self.ok(&format!("/api/recordings/{}/replay/context", enc(id)))
            .await
    }
    async fn layout(&self, id: &str, view: Option<&str>) -> Value {
        let q = view.map(|v| format!("?view={v}")).unwrap_or_default();
        self.ok(&format!("/api/recordings/{}/replay/layout{q}", enc(id)))
            .await
    }
    /// Every row of `types` in the replay, through the bounded window API.
    async fn rows(&self, id: &str, types: &[&str]) -> Vec<Value> {
        let snap = self
            .ok(&format!("/api/recordings/{}/replay", enc(id)))
            .await;
        let (Some(start), Some(end)) = (snap["start_ms"].as_i64(), snap["end_ms"].as_i64()) else {
            return Vec::new();
        };
        let upper = snap["upper_id"].as_i64().unwrap();
        let types = enc(&serde_json::to_string(types).unwrap());
        let mut out = Vec::new();
        let mut from = start;
        while from <= end {
            let to = (from + 29_999).min(end);
            let mut after = 0;
            loop {
                let page = self
                    .ok(&format!("/api/recordings/{}/replay/window?upper_id={upper}&after_id={after}&start_ms={from}&end_ms={to}&types={types}", enc(id)))
                    .await;
                out.extend(page["rows"].as_array().unwrap().iter().cloned());
                after = page["next_id"].as_i64().unwrap();
                if !page["has_more"].as_bool().unwrap() {
                    break;
                }
            }
            from = to + 1;
        }
        out
    }
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Rows every mode fixture carries, plus each mode's own.
fn mode_rows<'a>(mode_payload: &'a str, mode: &str) -> Vec<Row<'a>> {
    let mut rows: Vec<Row<'a>> = vec![
        (T0, "GS", "GS_STATION_MODE", None, Some(mode_payload)),
        (
            T0 + 1_000,
            "VB",
            "PRESSURE_TRANSDUCER_CALIBRATED",
            Some("[512.5]"),
            None,
        ),
        (
            T0 + 2_000,
            "DAQ",
            "LOADCELL_50_WEIGHT_KG",
            Some("[3.25]"),
            None,
        ),
    ];
    match mode {
        "test_fire" => rows.extend([
            (
                T0 + 3_000,
                "DAQ",
                "LOADCELL_WEIGHT_KG",
                Some("[812.0]"),
                None,
            ),
            (
                T0 + 3_100,
                "DAQ",
                "COMBUSTION_CHAMBER_PRESSURE",
                Some("[402.0]"),
                None,
            ),
        ]),
        "integrated_ground_test" => rows.extend([
            (T0 + 500, "GS", "GS_IGT", None, Some(r#"{"fc_mode":"sim"}"#)),
            (T0 + 3_000, "DAQ", "LOADCELL_WEIGHT_KG", Some("[0.4]"), None),
            (
                T0 + 3_100,
                "FC",
                "SIM_SAMPLE",
                Some("[1200.0, 85.0, 1.0]"),
                None,
            ),
            (
                T0 + 3_200,
                "FC",
                "BAROMETER_DATA",
                Some("[0.5, 98765.0, 21.5]"),
                None,
            ),
            (
                T0 + 3_300,
                "FC",
                "GPS_DATA",
                Some("[45.0, -73.0, 120.0]"),
                None,
            ),
            (T0 + 3_400, "FC", "FLIGHT_STATE", Some("[8]"), None),
        ]),
        _ => rows.extend([
            (
                T0 + 3_000,
                "FC",
                "BAROMETER_DATA",
                Some("[150.0, 98000.0, 20.0]"),
                None,
            ),
            (T0 + 3_100, "FC", "FLIGHT_STATE", Some("[8]"), None),
        ]),
    }
    rows
}

/// A round trip per recorded mode, from the rolling segment and from the
/// event capture made of it: the replay presents the recorded mode's view,
/// tabs, bodies and banners while the station stays in normal mode.
#[tokio::test]
async fn every_mode_replays_in_its_own_view_from_segments_and_captures() {
    let _live = thread_mode(Mode::Normal);
    // (recorded mode, provenance, igt, hitl replay, expected default view)
    let cases = [
        ("normal", "hardware", false, false, "normal"),
        ("test_fire", "hardware", false, false, "test_fire"),
        ("testing", "hardware", false, false, "testing"),
        ("hitl", "hardware", false, false, "hitl"),
        (
            "integrated_ground_test",
            "hardware",
            true,
            false,
            "integrated_ground_test",
        ),
        ("normal", "firmware_sim", false, false, "normal"),
        ("test_fire", "firmware_sim", false, false, "test_fire"),
        (
            "integrated_ground_test",
            "firmware_sim",
            true,
            false,
            "integrated_ground_test",
        ),
    ];
    for (mode, provenance, igt, hitl_replay, view) in cases {
        let h = harness().await;
        let payload = mode_row(mode, provenance, igt, hitl_replay);
        let rows = mode_rows(&payload, mode);
        let segment = write_segment(&h.root, T0 - 1_000, &rows).await;
        let saved = materialize(
            &h.root,
            &capture(EventKind::Manual, mode, provenance, T0 + 2_000, T0 + 3_000),
            T0 + 20_000,
        )
        .await
        .unwrap();
        for id in [segment.as_str(), saved.id.as_str()] {
            let ctx = h.context(id).await;
            let label = format!("{mode}/{provenance} {id}");
            assert_eq!(ctx["replay"], true, "{label}");
            assert_eq!(ctx["read_only"], true, "{label}");
            assert_eq!(ctx["recorded_mode"], mode, "{label}");
            assert_eq!(ctx["mode_source"], "recording_rows", "{label}");
            assert_eq!(ctx["default_view"], view, "{label}");
            assert_eq!(ctx["provenance"], provenance, "{label}");
            assert_eq!(ctx["firmware_sim"], provenance == "firmware_sim", "{label}");
            assert_eq!(
                ctx["simulated"],
                provenance != "hardware" || mode == "hitl",
                "{label}"
            );
            assert_eq!(ctx["igt"], igt, "{label}");
            assert_eq!(ctx["test_fire"], mode == "test_fire", "{label}");
            assert_eq!(ctx["live_station_mode"], "normal", "{label}");
            let tabs: Vec<&str> = ctx["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t.as_str().unwrap())
                .collect();
            match mode {
                "test_fire" => {
                    assert!(
                        tabs.contains(&"gse") && tabs.contains(&"thrust") && !tabs.contains(&"map"),
                        "{label} {tabs:?}"
                    );
                }
                "integrated_ground_test" => {
                    assert!(
                        tabs.contains(&"stand")
                            && tabs.contains(&"rocket")
                            && tabs.contains(&"estimator"),
                        "{label}"
                    );
                    let bodies = ctx["bodies"].as_array().unwrap();
                    assert_eq!(bodies[0]["label"], "Stand (real)");
                    assert_eq!(bodies[1]["label"], "Rocket flight (replayed)");
                    assert_eq!(bodies[1]["simulated_types"], json!(["SIM_SAMPLE"]));
                    assert!(
                        bodies[0]["senders"]
                            .as_array()
                            .unwrap()
                            .contains(&json!("DAQ"))
                    );
                    assert!(
                        bodies[1]["senders"]
                            .as_array()
                            .unwrap()
                            .contains(&json!("FC"))
                    );
                    assert_eq!(ctx["sim_sample_rows"], 1, "{label}");
                }
                _ => assert!(
                    tabs.contains(&"map")
                        && tabs.contains(&"estimator")
                        && tabs.contains(&"recovery"),
                    "{label}"
                ),
            }
            if mode != "integrated_ground_test" {
                assert!(ctx["bodies"].as_array().unwrap().is_empty(), "{label}");
            }
            if id == saved.id {
                assert_eq!(ctx["source_kind"], "capture");
                assert_eq!(ctx["manifest"]["station_mode"], mode);
            }
            // The recorded mode's layout, read only.
            let layout = h.layout(id, None).await;
            assert_eq!(layout["replay"]["view"], view, "{label}");
            assert_eq!(layout["replay"]["read_only"], true);
            assert!(
                layout["actions_tab"]["actions"]
                    .as_array()
                    .unwrap()
                    .is_empty(),
                "replay layouts carry no commands"
            );
            assert_eq!(layout["test_fire_mode"], view == "test_fire", "{label}");
            assert_eq!(
                layout["igt_mode"],
                view == "integrated_ground_test",
                "{label}"
            );
            // The recorded rows replay, including the replayed (SIM_SAMPLE) flight.
            let rows = h
                .rows(
                    id,
                    &["SIM_SAMPLE", "LOADCELL_50_WEIGHT_KG", "BAROMETER_DATA"],
                )
                .await;
            assert!(
                rows.iter()
                    .any(|r| r["data_type"] == "LOADCELL_50_WEIGHT_KG"),
                "{label}"
            );
            assert_eq!(
                rows.iter().any(|r| r["data_type"] == "SIM_SAMPLE"),
                mode == "integrated_ground_test",
                "{label}"
            );
        }
        assert_eq!(
            crate::runtime_mode::current(),
            Mode::Normal,
            "replay never changes the live mode"
        );
    }
}

/// HITL simulates any configuration: the view picker offers every mode's
/// layout, defaults to the recorded HITL configuration (the ground-test
/// replay opens in the IGT view) and never changes the live station mode.
#[tokio::test]
async fn hitl_replay_offers_every_view_and_defaults_to_its_configuration() {
    let _live = thread_mode(Mode::TestFire);
    let h = harness().await;
    let plain = mode_row("hitl", "hardware", false, false);
    let plain_id = write_segment(&h.root, T0, &mode_rows(&plain, "hitl")).await;
    let ctx = h.context(&plain_id).await;
    assert_eq!(
        (ctx["hitl"].as_bool(), ctx["default_view"].as_str()),
        (Some(true), Some("hitl"))
    );
    assert_eq!(
        ctx["view_options"],
        json!([
            "normal",
            "test_fire",
            "testing",
            "hitl",
            "integrated_ground_test"
        ])
    );
    for view in [
        "normal",
        "test_fire",
        "testing",
        "hitl",
        "integrated_ground_test",
    ] {
        let layout = h.layout(&plain_id, Some(view)).await;
        assert_eq!(layout["replay"]["view"], view);
        assert_eq!(layout["test_fire_mode"], view == "test_fire");
        assert_eq!(layout["igt_mode"], view == "integrated_ground_test");
        assert!(
            layout["actions_tab"]["actions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(
        h.get(&format!(
            "/api/recordings/{plain_id}/replay/layout?view=launch"
        ))
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    let with_replay = mode_row("hitl", "hardware", true, true);
    let replay_id = write_segment(
        &h.root,
        T0 + 3_600_000,
        &mode_rows(&with_replay, "integrated_ground_test"),
    )
    .await;
    let ctx = h.context(&replay_id).await;
    assert_eq!(ctx["hitl_replay"], true);
    assert_eq!(ctx["igt"], true);
    assert_eq!(ctx["default_view"], "integrated_ground_test");
    assert_eq!(
        h.layout(&replay_id, None).await["replay"]["view"],
        "integrated_ground_test"
    );
    assert_eq!(
        crate::runtime_mode::current(),
        Mode::TestFire,
        "the picker never changes the live mode"
    );
}

/// A range of the rolling store spanning several segments replays as one
/// recording, keeps every row once and starts from the mode in force.
#[tokio::test]
async fn rolling_range_spans_segments_with_the_mode_in_force() {
    let _live = thread_mode(Mode::Normal);
    let h = harness().await;
    let tf = mode_row("test_fire", "hardware", false, false);
    write_segment(
        &h.root,
        T0,
        &[
            (T0, "GS", "GS_STATION_MODE", None, Some(&tf)),
            (T0 + 1_000, "DAQ", "LOADCELL_WEIGHT_KG", Some("[1.0]"), None),
            (
                T0 + 50_000,
                "DAQ",
                "LOADCELL_WEIGHT_KG",
                Some("[2.0]"),
                None,
            ),
        ],
    )
    .await;
    write_segment(
        &h.root,
        T0 + 60_000,
        &[
            (T0 + 60_000, "GS", "GS_STATION_MODE", None, Some(&tf)),
            (
                T0 + 61_000,
                "DAQ",
                "LOADCELL_WEIGHT_KG",
                Some("[3.0]"),
                None,
            ),
            (
                T0 + 70_000,
                "DAQ",
                "LOADCELL_WEIGHT_KG",
                Some("[4.0]"),
                None,
            ),
        ],
    )
    .await;
    write_segment(
        &h.root,
        T0 + 120_000,
        &[
            (T0 + 120_000, "GS", "GS_STATION_MODE", None, Some(&tf)),
            (
                T0 + 125_000,
                "DAQ",
                "LOADCELL_WEIGHT_KG",
                Some("[5.0]"),
                None,
            ),
        ],
    )
    .await;
    let id = format!("range.{}.{}", T0 + 10_000, T0 + 122_000);
    let ctx = h.context(&id).await;
    assert_eq!(ctx["source_kind"], "range");
    assert_eq!(
        ctx["recorded_mode"], "test_fire",
        "context row from before the range start"
    );
    let values: Vec<f64> = h
        .rows(&id, &["LOADCELL_WEIGHT_KG"])
        .await
        .iter()
        .map(|r| r["values"][0].as_f64().unwrap())
        .collect();
    assert_eq!(
        values,
        vec![2.0, 3.0, 4.0],
        "rows of the range from three segments, each once"
    );
    // Malformed and oversized ranges are refused; a range with no segments is not found.
    assert_eq!(
        h.get(&format!("/api/recordings/range.{}.{}/replay", T0, T0))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        h.get(&format!(
            "/api/recordings/range.{}.{}/replay",
            T0,
            T0 + sources::MAX_RANGE_MS + 1
        ))
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        h.get("/api/recordings/range.5.10/replay").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        h.get("/api/recordings/range.x.10/replay").await.0,
        StatusCode::BAD_REQUEST
    );
}

const BOARD_HEADER: &str = "timestamp_ms,monotonic_ms,sensor,value,raw_adc_code,raw_value,calibrated_value,time_source,adc_temperature_c,adc_temperature_code,uptime_ticks,uptime_frequency_hz,record_sequence";

fn attach_board_file(
    folder: &Path,
    board: &str,
    name: &str,
    lines: &[String],
    lead_up: Option<(&str, &[String])>,
) {
    let dir = folder.join("board_sd").join(board);
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, lines: &[String]| {
        std::fs::write(
            dir.join(name),
            format!(
                "{BOARD_HEADER}\n# calibration,ch0,1,0\n{}\n",
                lines.join("\n")
            ),
        )
        .unwrap();
    };
    write(name, lines);
    if let Some((lead, lines)) = lead_up {
        write(lead, lines);
    }
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(folder.join(MANIFEST_FILE)).unwrap()).unwrap();
    manifest["board_sd"].as_array_mut().unwrap().push(json!({
        "board": board, "file": name, "bytes": 1, "sha256": "00", "data_from_ms": T0, "data_to_ms": T0 + 10_000,
        "rows": lines.len(), "matched_by": "utc_window", "source": "network_download",
        "lead_up_file": lead_up.map(|(n, _)| n), "lead_up_from_ms": null, "lead_up_rows": lead_up.map_or(0, |(_, l)| l.len()),
    }));
    std::fs::write(
        folder.join(MANIFEST_FILE),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

mod board_sd;
mod isolation_and_access;
mod legacy;
