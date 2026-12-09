//! Raw volts and the station-owned HTFP calibration.
use super::tests::{TEST_LOCK, batch, post, sample, station};
use super::*;
use crate::recording_export::tests::TestDirectory;
use axum::body::Body;
use axum::http::Request;
use tokio::sync::mpsc;
use tower::ServiceExt;

/// A sample as an HTFP without calibrated cells sends it: utc_ms and raw
/// volts only.
fn raw_only(utc_ms: i64) -> SampleIn {
    SampleIn {
        utc_ms,
        kg1000_v: Some(0.001_234_567_8),
        kg50_v: Some(-0.000_5),
        pt_v: Some(0.512_345_678),
        ..SampleIn::default()
    }
}

fn raw_batch(stream_id: &str, samples: Vec<SampleIn>) -> Batch {
    let mut b = batch(stream_id, samples);
    b.kg1000_absent = true;
    b.kg50_absent = true;
    b.pressure_absent = true;
    b.tank_pressure_disabled = None;
    b.pressure_role = Some(PressureRole::Off);
    b
}

fn written(rx: &mut mpsc::Receiver<DbQueueItem>) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    while let Ok(DbQueueItem::Write(DbWrite::Telemetry {
        data_type,
        sender_id,
        values_json,
        ..
    })) = rx.try_recv()
    {
        out.push((data_type, sender_id, values_json.unwrap_or_default()));
    }
    out
}

#[test]
fn raw_only_samples_are_valid_and_raw_fields_are_range_checked() {
    let mut b = raw_batch("raw", (0..4).map(|i| raw_only(100 + i)).collect());
    b.samples[1].kg1000_v = Some(0.06);
    b.samples[2].pt_v = Some(-1.5);
    b.samples[3].kg50_v = Some(f64::NAN);
    let accepted = validate(&b, None);
    assert_eq!(accepted.counts.accepted, 4);
    assert_eq!(accepted.counts.no_values, 0);
    assert_eq!(accepted.counts.kg1000_v_out_of_range, 1);
    assert_eq!(accepted.counts.pt_v_out_of_range, 1);
    assert_eq!(accepted.counts.kg50_v_out_of_range, 1);
    assert_eq!(accepted.counts.out_of_range, 3);
    // Absent cells are no fault: nothing is counted missing.
    assert_eq!(accepted.counts.kg1000_missing, 0);
    assert_eq!(accepted.counts.kg50_missing, 0);
    assert_eq!(
        accepted.samples[0].volts,
        [Some(0.001_234_567_8), Some(-0.000_5), Some(0.512_345_678)]
    );
    // An out-of-range raw value drops only that field.
    assert_eq!(accepted.samples[1].volts[0], None);
    assert!(accepted.samples[1].volts[2].is_some());
    // Every raw field out of range and nothing else: dropped.
    let mut empty = raw_batch("raw", vec![raw_only(200)]);
    empty.samples[0].kg1000_v = Some(1.0);
    empty.samples[0].kg50_v = None;
    empty.samples[0].pt_v = Some(7.0);
    let accepted = validate(&empty, None);
    assert_eq!(
        (accepted.counts.accepted, accepted.counts.no_values),
        (0, 1)
    );
}

#[test]
fn old_clients_without_raw_fields_are_unchanged() {
    let b = batch("old", vec![sample(10)]);
    let json = serde_json::to_value(&b).unwrap();
    // Omitted raw fields and revision are not even serialised.
    for key in ["kg1000_v", "kg50_v", "pt_v"] {
        assert!(json["samples"][0].get(key).is_none());
    }
    assert!(json.get("calibration_revision").is_none());
    let parsed: Batch = serde_json::from_value(json).unwrap();
    let accepted = validate(&parsed, None);
    assert_eq!(accepted.counts.accepted, 1);
    assert_eq!(accepted.samples[0].volts, [None; 3]);
    assert_eq!(raw::writes(&accepted.samples[0], Some([None; 4])), 1);
    // A misspelt raw field is still refused (deny_unknown_fields).
    let bad = serde_json::json!({"schema": SCHEMA, "source": SOURCE, "stream_id": "x",
        "samples": [{"utc_ms": 1, "kg1000_volts": 0.1}]});
    assert!(serde_json::from_value::<Batch>(bad).is_err());
}

#[test]
fn pt_volts_are_kept_in_every_pressure_role() {
    for role in [
        PressureRole::OxTank,
        PressureRole::Chamber,
        PressureRole::Off,
    ] {
        let mut b = batch("role", vec![raw_only(5)]);
        b.pressure_role = Some(role);
        b.tank_pressure_disabled = None;
        assert_eq!(check_batch(&b), Ok(()));
        let accepted = validate(&b, None);
        assert_eq!(
            accepted.samples[0].volts[2],
            Some(0.512_345_678),
            "{role:?}"
        );
    }
}

#[tokio::test]
async fn raw_volts_are_recorded_as_single_value_rows_and_shown_as_means() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = station(&root, 1_024).await;
    let start = now_ms() - 100;
    let mut samples: Vec<SampleIn> = (0..40).map(|i| raw_only(start + i)).collect();
    // One sample with calibrated values too.
    samples[0].kg1000 = Some(1.0);
    let mut b = raw_batch("raw-rec", samples);
    b.kg1000_absent = false;
    let (code, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    assert_eq!(reply["accepted"], 40);
    let rows = written(&mut rx);
    let count = |kind: &str| {
        rows.iter()
            .filter(|(k, s, _)| k == kind && s == SOURCE)
            .count()
    };
    // HTFP_LIVE only for the sample with a calibrated value: raw-only
    // samples add no all-null row.
    assert_eq!(count(DATA_TYPE), 1);
    for kind in raw::RAW_DATA_TYPES {
        assert_eq!(count(kind), 40, "{kind}");
    }
    assert!(
        rows.iter()
            .any(|(k, _, v)| k == "HTFP_PT_V" && v.starts_with("[0.512345")),
        "{rows:?}"
    );
    let shown: Vec<TelemetryRow> = state
        .recent_telemetry_cache
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.data_type == "HTFP_KG1000_V")
        .cloned()
        .collect();
    assert!(
        (1..=3).contains(&shown.len()),
        "{} display rows",
        shown.len()
    );
    assert!(
        shown
            .iter()
            .all(|r| r.values.len() == 1 && r.sender_id == SOURCE)
    );
}

fn channel_json(fit: serde_json::Value, m: Option<f32>) -> serde_json::Value {
    serde_json::json!({"linear": {"m": m, "b": 0.0}, "zero_raw": 0.001,
        "points": [{"expected": 0.0, "raw": 0.001}, {"expected": 500.0, "raw": 0.021}],
        "fit": fit})
}

async fn call(
    state: &Arc<AppState>,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    if body.is_some() {
        request = request.header("Content-Type", "application/json");
    }
    let response = routes()
        .with_state(state.clone())
        .oneshot(
            request
                .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::String(text)),
    )
}

/// The `viewer` session may edit calibrations.
fn let_viewer_edit_calibration(root: &TestDirectory) {
    let path = root.0.join("auth.json");
    let mut auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    auth["users"][1]["calibration_access"] = serde_json::json!({"view": true, "edit": true});
    std::fs::write(&path, auth.to_string()).unwrap();
}

#[tokio::test]
async fn the_htfp_fetches_the_calibration_with_its_upload_token_or_a_session() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 64).await;
    for token in [Some("htfp-token"), Some("viewer-token")] {
        let (code, body) = call(&state, "GET", calibration::ROUTE, token, None).await;
        assert_eq!(code, StatusCode::OK, "{token:?}: {body}");
        assert_eq!(
            body,
            serde_json::json!({"revision": 0, "channels":
                {"htfp_kg1000": null, "htfp_kg50": null, "htfp_pt": null}})
        );
    }
    let (code, _) = call(&state, "GET", calibration::ROUTE, Some("nope"), None).await;
    assert!(code.is_client_error());
    // The upload token cannot save, a viewer without calibration edit
    // access neither.
    let save = serde_json::json!({"channel": "htfp_pt", "revision": 0,
        "calibration": {"extra_channels": {"htfp_pt": channel_json(serde_json::json!({"type": "linear"}), Some(200.0))}}});
    let (code, _) = call(
        &state,
        "POST",
        calibration::EDITOR_ROUTE,
        Some("htfp-token"),
        Some(save.clone()),
    )
    .await;
    assert!(code.is_client_error(), "{code}");
    let (code, _) = call(
        &state,
        "POST",
        calibration::EDITOR_ROUTE,
        Some("viewer-token"),
        Some(save),
    )
    .await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    assert_eq!(calibration::revision(), 0);
    reset_for_test();
}

#[tokio::test]
async fn a_save_bumps_only_the_htfp_revision_and_reaches_the_htfp() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 1_024).await;
    let_viewer_edit_calibration(&root);
    let loadcell_before = state.loadcell_calibration.lock().unwrap().clone();
    let signature = crate::gse::turbocharge::mass_calibration_signature(&loadcell_before);
    // A linear fit as the tab saves it (linear.m) and a poly2 one (a, b).
    let linear = channel_json(serde_json::json!({"type": "linear"}), Some(25_000.0));
    let poly = channel_json(
        serde_json::json!({"type": "poly2", "a": 1.0, "b": 24_000.0, "c": 0.0}),
        None,
    );
    let (code, doc) = call(
        &state,
        "GET",
        calibration::EDITOR_ROUTE,
        Some("viewer-token"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(
        (doc["revision"].as_u64(), doc["version"].as_u64()),
        (Some(0), Some(2))
    );
    for (n, (channel, value)) in [("htfp_kg1000", &linear), ("htfp_kg50", &poly)]
        .into_iter()
        .enumerate()
    {
        let save = serde_json::json!({"channel": channel, "revision": n,
            "calibration": {"version": 2, "extra_channels": {channel: value}}});
        let (code, doc) = call(
            &state,
            "POST",
            calibration::EDITOR_ROUTE,
            Some("viewer-token"),
            Some(save),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{doc}");
        assert_eq!(doc["revision"], n + 1);
    }
    // A save from the old revision is stale; one without a revision 428.
    let stale = serde_json::json!({"channel": "htfp_pt", "revision": 0, "calibration": {}});
    let (code, _) = call(
        &state,
        "POST",
        calibration::EDITOR_ROUTE,
        Some("viewer-token"),
        Some(stale),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT);
    let blind = serde_json::json!({"channel": "htfp_pt", "calibration": {}});
    let (code, _) = call(
        &state,
        "POST",
        calibration::EDITOR_ROUTE,
        Some("viewer-token"),
        Some(blind),
    )
    .await;
    assert_eq!(code, StatusCode::PRECONDITION_REQUIRED);
    let unknown = serde_json::json!({"channel": "ch1", "revision": 2, "calibration": {}});
    let (code, _) = call(
        &state,
        "POST",
        calibration::EDITOR_ROUTE,
        Some("viewer-token"),
        Some(unknown),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT);
    // The HTFP sees both channels as station-owned, the PT as null.
    let (_, view) = call(&state, "GET", calibration::ROUTE, Some("htfp-token"), None).await;
    assert_eq!(view["revision"], 2);
    let kg1000 = &view["channels"]["htfp_kg1000"];
    assert_eq!(kg1000["linear"]["m"], 25_000.0);
    assert!(kg1000.get("fitted_mcp_vref_v").is_none(), "{kg1000}");
    let kg50 = &view["channels"]["htfp_kg50"];
    assert_eq!(kg50["fit"]["type"], "poly2");
    assert!(kg50["fit"]["a"].is_number() && kg50["fit"]["b"].is_number());
    assert!(view["channels"]["htfp_pt"].is_null());
    // Every ingest reply and the status carry the revision; the batch's own
    // revision is surfaced as current or not.
    let mut b = batch("cal", vec![sample(now_ms())]);
    b.calibration_revision = Some(1);
    let (code, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    assert_eq!(reply["htfp_calibration_revision"], 2);
    let s = status(&state, now_ms());
    assert_eq!(
        (s.htfp_calibration_revision, s.calibration_revision),
        (2, Some(1))
    );
    assert!(!s.calibration_current);
    let mut b = batch("cal", vec![sample(now_ms() + 1)]);
    b.calibration_revision = Some(2);
    post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert!(status(&state, now_ms()).calibration_current);
    let json = serde_json::to_value(status(&state, now_ms())).unwrap();
    assert_eq!(json["htfp_calibration_revision"], 2);
    // The load-cell calibration is untouched: same revision and signature,
    // so the mass binding holds and nothing is published to the DAQ.
    let loadcell_after = state.loadcell_calibration.lock().unwrap().clone();
    assert_eq!(loadcell_after.revision, loadcell_before.revision);
    assert_eq!(
        crate::gse::turbocharge::mass_calibration_signature(&loadcell_after),
        signature
    );
    // The store survives a reload from its file.
    let path = calibration::path();
    assert!(
        path.ends_with("htfp_calibration.json") || path.ends_with("htfp_calibration_testing.json")
    );
    let stored: calibration::Store =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(stored.revision, 2);
    reset_for_test();
}

#[tokio::test]
async fn repeated_points_are_kept_and_the_previous_calibration_is_backed_up() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 1_024).await;
    let_viewer_edit_calibration(&root);
    let points = serde_json::json!([
        {"expected": 100.0, "raw": 0.00065, "direction": "up", "at_ms": 1_796_900_000_000_i64},
        {"expected": 200.0, "raw": 0.0013, "direction": "up", "at_ms": 1_796_900_060_000_i64},
        {"expected": 100.0, "raw": 0.000652, "direction": "down", "at_ms": 1_796_900_120_000_i64},
    ]);
    let mut first = channel_json(serde_json::json!({"type": "linear"}), Some(154_000.0));
    first["points"] = points.clone();
    let second = channel_json(serde_json::json!({"type": "linear"}), Some(1.0));
    for (revision, value) in [(0, &first), (1, &second)] {
        let save = serde_json::json!({"channel": "htfp_kg1000", "revision": revision,
            "calibration": {"version": 2, "extra_channels": {"htfp_kg1000": value}}});
        let (code, doc) = call(
            &state,
            "POST",
            calibration::EDITOR_ROUTE,
            Some("viewer-token"),
            Some(save),
        )
        .await;
        assert_eq!(code, StatusCode::OK, "{doc}");
        if revision == 0 {
            let saved = &doc["extra_channels"]["htfp_kg1000"]["points"];
            for (i, sent) in points.as_array().unwrap().iter().enumerate() {
                assert_eq!(saved[i]["direction"], sent["direction"]);
                assert_eq!(saved[i]["at_ms"], sent["at_ms"]);
            }
        }
    }
    // Revision 1 (all three points) is kept beside the file revision 2 replaced.
    let path = calibration::path();
    let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
    let backup = std::fs::read_dir(path.parent().unwrap().join("calibration_backups"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("{stem}-r1-"))
        })
        .max()
        .expect("a backup of revision 1");
    let kept: calibration::Store = serde_json::from_slice(&std::fs::read(backup).unwrap()).unwrap();
    assert_eq!(kept.revision, 1);
    assert_eq!(kept.channels["htfp_kg1000"].points.len(), 3);
    assert_eq!(kept.channels["htfp_kg1000"].linear.m, Some(154_000.0));
    reset_for_test();
}

#[test]
fn only_a_usable_fit_is_station_owned() {
    let channel = |v: serde_json::Value| -> crate::loadcell::GenericCalibrationChannel {
        serde_json::from_value(v).unwrap()
    };
    assert!(calibration::usable(&channel(channel_json(
        serde_json::json!({"type": "linear"}),
        Some(1.0)
    ))));
    assert!(calibration::usable(&channel(channel_json(
        serde_json::json!({"type": "poly3", "a": 1.0, "b": 2.0}),
        None
    ))));
    // A poly fit without b and no linear slope, or a reset channel: null.
    assert!(!calibration::usable(&channel(channel_json(
        serde_json::json!({"type": "poly2", "a": 1.0}),
        None
    ))));
    assert!(!calibration::usable(&channel(serde_json::json!({}))));
}

/// The calibration tab's sensor ids as the station serves them now.
async fn tab_sensors(state: &AppState) -> Vec<(String, String)> {
    crate::loadcell::calibration_tab_layout_for(
        crate::loadcell::calibration_tab_layout(),
        &crate::device_pairing::paired_kinds(state).await,
        pressure_role().as_str(),
    )
    .sensors
    .into_iter()
    .map(|s| (s.id, s.label))
    .collect()
}

fn htfp_ids(sensors: &[(String, String)]) -> Vec<&str> {
    sensors
        .iter()
        .filter(|(id, _)| id.starts_with("htfp_"))
        .map(|(id, _)| id.as_str())
        .collect()
}

#[tokio::test]
async fn htfp_channels_show_only_while_an_htfp_is_paired() {
    let _guard = TEST_LOCK.lock().await;
    reset_for_test();
    let root = TestDirectory::new();
    let (state, _rx) = station(&root, 1_024).await;
    let path = root.0.join("auth.json");
    let mut auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    auth["users"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!(
        {"username": "administrator", "roles": ["admin"],
         "password": {"salt_b64": "", "hash_b64": ""}, "permissions": {"view_data": true}}));
    std::fs::write(&path, auth.to_string()).unwrap();
    // A stored HTFP calibration stays whatever the pairing does.
    calibration::save(
        &calibration::EditorSave {
            channel: "htfp_pt".into(),
            calibration: calibration::EditorDocument {
                extra_channels: [(
                    "htfp_pt".to_string(),
                    serde_json::from_value(channel_json(
                        serde_json::json!({"type": "linear"}),
                        Some(200.0),
                    ))
                    .unwrap(),
                )]
                .into(),
            },
            revision: Some(0),
        },
        None,
    )
    .unwrap();
    // Unpaired: hidden, the station's own sensors stay.
    let sensors = tab_sensors(&state).await;
    assert!(htfp_ids(&sensors).is_empty(), "{sensors:?}");
    assert!(sensors.iter().any(|(id, _)| id == "IADC"));
    let device = crate::auth::PairedDevice {
        kind: "HTFP".into(),
        device_name: "bench".into(),
        device_id: "htfp-1".into(),
    };
    let pair = || async {
        state
            .auth
            .issue_paired_upload_token(&state.auth_db, "administrator", device.clone(), Some(1))
            .await
            .unwrap();
    };
    // Paired: shown, the PT labelled for its role (ox tank before any batch).
    pair().await;
    let sensors = tab_sensors(&state).await;
    assert_eq!(htfp_ids(&sensors), ["htfp_kg1000", "htfp_kg50", "htfp_pt"]);
    let label = |sensors: &[(String, String)]| {
        sensors
            .iter()
            .find(|(id, _)| id == "htfp_pt")
            .unwrap()
            .1
            .clone()
    };
    assert_eq!(label(&sensors), "HTFP Tank PT");
    // The HTFP switches its PT to the chamber role: the chamber PT.
    let mut b = batch("role", vec![sample(now_ms())]);
    b.pressure_role = Some(PressureRole::Chamber);
    b.tank_pressure_disabled = None;
    b.samples[0].tank_psi = None;
    b.samples[0].chamber_psi = Some(300.0);
    b.samples[0].pt_v = Some(1.5);
    let (code, _, reply) = post(
        &state,
        Some("htfp-token"),
        serde_json::to_string(&b).unwrap(),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{reply}");
    assert_eq!(label(&tab_sensors(&state).await), "HTFP Chamber PT");
    // Unpaired (its token revoked): hidden again, calibration kept.
    state
        .auth
        .revoke_paired_device_tokens(&state.auth_db, "HTFP", "htfp-1")
        .await
        .unwrap();
    assert!(htfp_ids(&tab_sensors(&state).await).is_empty());
    assert_eq!(calibration::revision(), 1);
    assert!(calibration::current().view()["channels"]["htfp_pt"].is_object());
    // Paired again: back.
    pair().await;
    assert_eq!(htfp_ids(&tab_sensors(&state).await).len(), 3);
    reset_for_test();
}
