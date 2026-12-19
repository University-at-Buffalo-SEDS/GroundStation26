//! Synthetic records only: the preview's size and peak, its cache, the
//! no-data case and an old record's first list.
use super::*;
use crate::recording_export::tests::{TestDirectory, export_state};
use crate::recording_store::{Capture, EventKind, SEGMENT_PREFIX, materialize, rolling_dir, stamp};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use tower::ServiceExt;

const T0: i64 = 1_800_000_000_000;

/// A 10 s burn sampled every 1 ms with a single-sample spike at 3.217 s.
fn spiky_curve() -> Vec<[f64; 2]> {
    (0..10_000)
        .map(|i| {
            let t = i as f64 / 1000.0;
            let f = if i == 3217 {
                4321.04
            } else {
                1500.0 + (t * 3.0).sin() * 200.0
            };
            [t, f]
        })
        .collect()
}

fn curve_csv(points: &[[f64; 2]]) -> String {
    let mut out = String::from("t_s,thrust_n\n");
    for [t, f] in points {
        out.push_str(&format!("{t:.3},{f:.2}\n"));
    }
    out
}

#[test]
fn a_preview_is_small_and_keeps_the_peak_and_the_ends() {
    let curve = spiky_curve();
    let p = preview(&curve, THRUST);
    let (x, y) = (p["x_s"].as_array().unwrap(), p["y"].as_array().unwrap());
    assert_eq!(p["kind"], THRUST);
    assert_eq!(x.len(), y.len());
    assert!(
        x.len() <= PREVIEW_POINTS && x.len() >= PREVIEW_POINTS - 4,
        "{}",
        x.len()
    );
    let peak = y.iter().filter_map(Value::as_f64).fold(f64::MIN, f64::max);
    assert_eq!(
        peak, 4321.0,
        "the one-sample peak survives, rounded to 0.1 N"
    );
    let at = y.iter().position(|v| v.as_f64() == Some(4321.0)).unwrap();
    assert_eq!(x[at].as_f64(), Some(3.22));
    assert_eq!(x.first().unwrap().as_f64(), Some(0.0));
    assert_eq!(x.last().unwrap().as_f64(), Some(10.0));
    let times: Vec<f64> = x.iter().filter_map(Value::as_f64).collect();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "time order kept");
    // A short curve is served whole; fewer than two points is no preview.
    assert_eq!(
        preview(&curve[..10], THRUST)["x_s"]
            .as_array()
            .unwrap()
            .len(),
        10
    );
    assert!(preview(&curve[..1], THRUST).is_null());
    assert!(preview(&[[0.0, f64::NAN], [1.0, 2.0]], THRUST).is_null());
}

#[test]
fn a_fire_preview_is_cached_and_redone_only_when_its_curve_changes() {
    let dir = TestDirectory::new();
    let folder = dir.0.join("fire");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("thrust.csv"), curve_csv(&spiky_curve())).unwrap();
    let first = fire(&folder);
    assert_eq!(first["kind"], THRUST);
    assert!(folder.join(SIDECAR).is_file());
    // Mark the cached copy: a second list serves it without reading the curve.
    let mut doc: Value =
        serde_json::from_slice(&std::fs::read(folder.join(SIDECAR)).unwrap()).unwrap();
    doc["preview"]["y"][0] = json!(-1.0);
    std::fs::write(folder.join(SIDECAR), serde_json::to_vec(&doc).unwrap()).unwrap();
    assert_eq!(fire(&folder)["y"][0], -1.0, "served from the sidecar");
    // A rewritten curve (an SD merge, say) gets a fresh preview.
    std::fs::write(folder.join("thrust.csv"), curve_csv(&spiky_curve()[..5000])).unwrap();
    let redone = fire(&folder);
    assert_ne!(redone["y"][0], -1.0);
    assert_eq!(
        redone["x_s"].as_array().unwrap().last().unwrap(),
        5.0,
        "0.01 s"
    );
}

#[test]
fn a_fire_without_a_curve_has_no_preview() {
    let dir = TestDirectory::new();
    let folder = dir.0.join("fire");
    std::fs::create_dir_all(&folder).unwrap();
    assert!(fire(&folder).is_null());
    assert!(!folder.join(SIDECAR).exists(), "nothing kept for no file");
    std::fs::write(folder.join("thrust.csv"), "t_s,thrust_n\n0.000,1.0\n").unwrap();
    assert!(fire(&folder).is_null(), "one point is no chart");
}

/// An old archive record (saved before previews existed) gets its preview
/// on its first `GET /api/fire_archive`, and keeps it.
#[tokio::test]
async fn an_old_fire_record_is_backfilled_on_its_first_list() {
    let state = crate::fire_archive::tests::http_state().await;
    let data = crate::fire_archive::data_dir(&state);
    let id = "2031-04-01_010101_hitl";
    let folder = data.join("fire_archive").join(id);
    std::fs::create_dir_all(&folder).unwrap();
    let record = json!({"id": id, "label": "Test fire", "date": "2031-04-01",
                        "source": "import", "impulse_ns": 9000.0, "peak_thrust_n": 4321.0,
                        "review": {"status": "accepted"}});
    std::fs::write(folder.join("fire.json"), record.to_string()).unwrap();
    std::fs::write(folder.join("thrust.csv"), curve_csv(&spiky_curve())).unwrap();
    assert!(!folder.join(SIDECAR).exists());
    let (status, body) = crate::fire_archive::tests::call(
        &state,
        "GET",
        "/api/fire_archive",
        Some("viewer-token"),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row = body["fires"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == id)
        .cloned()
        .unwrap();
    assert_eq!(row["preview"]["kind"], THRUST);
    assert!(row["preview"]["x_s"].as_array().unwrap().len() <= PREVIEW_POINTS);
    assert!(folder.join(SIDECAR).is_file(), "kept beside the record");
}

async fn write_segment(root: &Path, start_ms: i64, rows: &[(i64, &str, String)]) {
    let dir = rolling_dir(root);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{SEGMENT_PREFIX}{}.db", stamp(start_ms)));
    let (db, _) = crate::telemetry_db::open_telemetry_db(&path).await.unwrap();
    for (ts, ty, values) in rows {
        sqlx::query("INSERT INTO telemetry(timestamp_ms,source_timestamp_ms,data_type,sender_id,values_json) VALUES(?,?,?,?,?)")
            .bind(ts)
            .bind(ts)
            .bind(ty)
            .bind("FC")
            .bind(values)
            .execute(&db)
            .await
            .unwrap();
    }
    crate::telemetry_db::close_and_finalize_sqlite(db, &path.to_string_lossy()).await;
}

fn launch(start: i64, end: i64) -> Capture {
    Capture {
        serial: 1,
        kind: EventKind::Launch,
        key: "k".into(),
        label: "Preview fixture".into(),
        event_start_ms: start,
        window_start_ms: start - 10_000,
        event_end_ms: Some(end),
        post_roll_ms: 5_000,
        max_end_ms: end + 3_600_000,
        result: Some("Done".into()),
        operator: None,
        station_mode: "normal".into(),
        provenance: Some("hardware".into()),
        details: Value::Null,
        materializing: false,
    }
}

/// A flight saved before previews existed: its first
/// `GET /api/recordings/flights` reads the capture once and keeps the
/// altitude chart; the next list only reads the sidecar.
#[tokio::test]
async fn an_old_flight_is_backfilled_on_its_first_list_then_served_from_its_sidecar() {
    crate::recording_replay::sources::clear_cache().await;
    let root = TestDirectory::new();
    let state = export_state(&root.0, true).await;
    // A 60 s ascent and descent every 50 ms, apogee 1234.5 m at 20 s.
    let rows: Vec<(i64, &str, String)> = (0..1200)
        .map(|i| {
            let t = i as f64 * 0.05;
            let alt = if t <= 20.0 {
                1234.5 * (t / 20.0)
            } else {
                1234.5 - (t - 20.0) * 30.0
            };
            let ty = if t <= 20.0 {
                "ASCENT_STATE"
            } else {
                "DESCENT_STATE"
            };
            let values = if t <= 20.0 {
                format!("[0,0,0,0,{alt},0]")
            } else {
                format!("[0,0,{alt},0]")
            };
            (T0 + i * 50, ty, values)
        })
        .collect();
    write_segment(&root.0, T0 - 30_000, &rows).await;
    let saved = materialize(&root.0, &launch(T0, T0 + 60_000), T0 + 120_000)
        .await
        .unwrap();
    let sidecar = saved.folder.join(SIDECAR);
    assert!(!sidecar.exists());
    let app = crate::recording_export::routes().with_state(state.clone());
    let list = |app: axum::Router| async move {
        let response = app
            .oneshot(
                Request::get("/api/recordings/flights")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    let body = list(app.clone()).await;
    let p = &body["flights"][0]["preview"];
    assert_eq!(p["kind"], ALTITUDE, "{body}");
    let y = p["y"].as_array().unwrap();
    assert!(y.len() <= PREVIEW_POINTS && y.len() > 50, "{}", y.len());
    let top = y.iter().filter_map(Value::as_f64).fold(f64::MIN, f64::max);
    assert_eq!(top, 1234.5, "the apogee survives");
    assert!(sidecar.is_file());
    // Served from the sidecar: a marked copy comes back unchanged.
    let mut doc: Value = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
    doc["preview"]["y"][0] = json!(-7.0);
    std::fs::write(&sidecar, serde_json::to_vec(&doc).unwrap()).unwrap();
    assert_eq!(
        list(app.clone()).await["flights"][0]["preview"]["y"][0],
        -7.0
    );
}

/// A flight with no altitude data lists with a null preview (kept, so the
/// capture is not read again).
#[tokio::test]
async fn a_flight_without_altitude_has_a_null_preview() {
    crate::recording_replay::sources::clear_cache().await;
    let root = TestDirectory::new();
    let _state = export_state(&root.0, true).await;
    write_segment(
        &root.0,
        T0 - 30_000,
        &[(T0 + 1_000, "GPS_DATA", "[43,-78,300]".into())],
    )
    .await;
    let saved = materialize(&root.0, &launch(T0, T0 + 3_000), T0 + 30_000)
        .await
        .unwrap();
    let p = flight(&root.0, &saved.id, &saved.id).await;
    assert!(p.is_null(), "{p}");
    let doc: Value =
        serde_json::from_slice(&std::fs::read(saved.folder.join(SIDECAR)).unwrap()).unwrap();
    assert!(doc["preview"].is_null());
}
