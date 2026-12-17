//! Re-zero: only the zero and the revision change, undo, the guards, the
//! HTFP's view and the load-cell store's single publish.
use super::guards::launch_refusal;
use super::routes::{Effects, Request, Save, commit_loadcell, run, sensor};
use super::*;
use crate::htfp_live::calibration as htfp;
use crate::htfp_live::tests::{TEST_LOCK, station};
use crate::recording_export::tests::TestDirectory;
use crate::state::AppState;
use crate::telemetry_db::{DbQueueItem, DbWrite, LaunchClockKind, LaunchClockMsg};
use axum::body::Body;
use std::sync::Arc;
use tokio::sync::mpsc;
use tower::ServiceExt;

const NOW: i64 = 1_800_000_000_000;

fn linear(m: f32, b: f32, zero: Option<f32>) -> GenericCalibrationChannel {
    serde_json::from_value(serde_json::json!({
        "linear": {"m": m, "b": b}, "zero_raw": zero,
        "points": [{"expected": 0.0, "raw": 0.01}, {"expected": 100.0, "raw": 0.03}],
        "fit": {"type": "linear"}
    }))
    .unwrap()
}

fn layout() -> loadcell::CalibrationTabLayout {
    let paired = ["HTFP".to_string()].into_iter().collect();
    loadcell::calibration_tab_layout_for(loadcell::calibration_tab_layout(), &paired, "ox_tank")
}

fn spec(id: &str) -> CalibrationSensorSpec {
    let store = if id.starts_with("htfp_") {
        StoreKind::Htfp
    } else {
        StoreKind::Loadcell
    };
    sensor(&layout(), id, store).unwrap()
}

fn row(at: i64, data_type: &str, sender: &str, value: Option<f32>) -> TelemetryRow {
    TelemetryRow {
        timestamp_ms: at,
        data_type: data_type.into(),
        sender_id: sender.into(),
        values: vec![value],
        over_range: 0,
        over_range_low: 0,
    }
}

/// `n` samples of `value`, 20 ms apart, ending 10 ms before `NOW`.
fn stream(state: &AppState, data_type: &str, sender: &str, n: usize, value: f32) {
    let mut cache = state.recent_telemetry_cache.lock().unwrap();
    cache.clear();
    for i in 0..n {
        cache.push_back(row(
            NOW - 10 - 20 * (n - 1 - i) as i64,
            data_type,
            sender,
            Some(value),
        ));
    }
}

/// A station with the KG1000 calibrated (500 kg/V, zero 0.1 V).
async fn loadcell_station(root: &TestDirectory) -> (Arc<AppState>, mpsc::Receiver<DbQueueItem>) {
    let (state, rx) = station(root, 1_024).await;
    {
        let mut cfg = state.loadcell_calibration.lock().unwrap();
        let mut ch1 = linear(500.0, -50.0, Some(0.1));
        ch1.fitted_mcp_vref_v = Some(cfg.mcp_vref_v);
        cfg.extra_channels.insert("ch1".into(), ch1);
        // Mirror it into the legacy fields as a save does.
        loadcell::capture_zero(&mut cfg, "ch1", 0.1);
        cfg.revision = 40;
        cfg.thermal.clear();
        // KG50 not calibrated here.
        cfg.extra_channels
            .insert("kg50".into(), GenericCalibrationChannel::default());
    }
    *state.launch_clock.lock().unwrap() = LaunchClockMsg::idle();
    (state, rx)
}

fn zero_changes(rx: &mut mpsc::Receiver<DbQueueItem>) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    while let Ok(item) = rx.try_recv() {
        if let DbQueueItem::Write(DbWrite::Calibration {
            sender_id,
            config_json,
            ..
        }) = item
            && sender_id == HISTORY_SENDER
        {
            out.push(
                serde_json::from_str::<serde_json::Value>(&config_json).unwrap()["change"].clone(),
            );
        }
    }
    out
}

fn bump(cfg: &mut loadcell::LoadcellCalibrationFile) -> Result<(), String> {
    cfg.revision += 1;
    Ok(())
}

fn offline(_: &loadcell::LoadcellCalibrationFile) -> Result<(), String> {
    Err("no router in this test".into())
}

/// The station's effects without its shared calibration file or the DAQ.
const EFFECTS: Effects<'static> = Effects {
    persist: &bump,
    publish: &offline,
};

fn preview_of(state: &AppState, id: &str) -> Result<serde_json::Value, Refusal> {
    run(
        state,
        &spec(id),
        Request::Preview {
            sensor_id: id.into(),
        },
        None,
        NOW,
        &EFFECTS,
    )
}

fn apply(
    state: &AppState,
    id: &str,
    preview: &serde_json::Value,
) -> Result<serde_json::Value, Refusal> {
    run(
        state,
        &spec(id),
        Request::Apply {
            sensor_id: id.into(),
            preview_id: preview["preview_id"].as_str().unwrap().into(),
        },
        Some("op".into()),
        NOW,
        &EFFECTS,
    )
}

fn slope(channel: &GenericCalibrationChannel, at: f32) -> f32 {
    (loadcell::eval_generic_channel(channel, at + 0.001).unwrap()
        - loadcell::eval_generic_channel(channel, at).unwrap())
        / 0.001
}

#[tokio::test]
async fn a_rezero_changes_only_the_zero_and_the_revision_and_undo_restores_it() {
    let _guard = TEST_LOCK.lock().await;
    let root = TestDirectory::new();
    let (state, mut rx) = loadcell_station(&root).await;
    let before = state.loadcell_calibration.lock().unwrap().clone();
    stream(&state, "KG1000", "DAQ", 100, 0.12);

    let preview = preview_of(&state, "KG1000").unwrap();
    assert_eq!(preview["previous_zero_raw"], serde_json::json!(0.1f32));
    assert_eq!(preview["zero_raw"], serde_json::json!(0.12f32));
    assert_eq!(preview["samples"], 100);
    assert_eq!(preview["window_ms"], WINDOW_MS);
    assert_eq!(preview["unit"], "kg");
    // It reads 10 kg at the new zero now; nothing is saved by a preview.
    assert!((preview["reading_before"].as_f64().unwrap() - 10.0).abs() < 1e-3);
    assert!((preview["previous_zero_reading_after"].as_f64().unwrap() + 10.0).abs() < 1e-3);
    assert_eq!(state.loadcell_calibration.lock().unwrap().revision, 40);

    let change = apply(&state, "KG1000", &preview).unwrap();
    assert_eq!(
        (change["kind"].as_str(), change["action"].as_str()),
        (Some("zero"), Some("rezero"))
    );
    assert_eq!(
        (
            change["previous_revision"].as_u64(),
            change["revision"].as_u64()
        ),
        (Some(40), Some(41))
    );
    let after = state.loadcell_calibration.lock().unwrap().clone();
    assert_eq!(after.revision, 41);
    let (old, new) = (&before.extra_channels["ch1"], &after.extra_channels["ch1"]);
    // Only zero_raw moved: points, fit, linear and the reference stamp kept.
    assert_eq!(new.zero_raw, Some(0.12));
    assert_eq!(after.ch1_zero_raw, Some(0.12));
    // The re-zero is dated for the calibration page.
    assert!(old.zero_changed_ms.is_none() && new.zero_changed_ms.is_some());
    let strip = |c: &GenericCalibrationChannel| {
        let mut c = with_zero(c, None);
        c.zero_changed_ms = None;
        serde_json::to_value(c).unwrap()
    };
    assert_eq!(strip(old), strip(new));
    let mut rest_before = serde_json::to_value(&before).unwrap();
    let mut rest_after = serde_json::to_value(&after).unwrap();
    for doc in [&mut rest_before, &mut rest_after] {
        let obj = doc.as_object_mut().unwrap();
        obj.remove("revision");
        obj.remove("ch1_zero_raw");
        obj["extra_channels"]["ch1"]
            .as_object_mut()
            .unwrap()
            .remove("zero_raw");
        obj["extra_channels"]["ch1"]
            .as_object_mut()
            .unwrap()
            .remove("zero_changed_ms");
    }
    assert_eq!(rest_before, rest_after);
    // 0 at the new zero, same slope: the curve shifted, its shape is kept.
    assert_eq!(loadcell::eval_generic_channel(new, 0.12), Some(0.0));
    assert!((slope(new, 0.2) - slope(old, 0.2)).abs() < 1e-2);
    // The preview is used up.
    assert!(apply(&state, "KG1000", &preview).is_err());

    // Undo puts the old zero back as another revision.
    let undo = run(
        &state,
        &spec("KG1000"),
        Request::Undo {
            sensor_id: "KG1000".into(),
            revision: Some(41),
            from_zero_raw: Some(0.12),
            to_zero_raw: Some(0.1),
        },
        None,
        NOW,
        &EFFECTS,
    )
    .unwrap();
    assert_eq!(
        (undo["action"].as_str(), undo["revision"].as_u64()),
        (Some("undo"), Some(42))
    );
    let undone = state.loadcell_calibration.lock().unwrap().clone();
    assert_eq!(undone.extra_channels["ch1"].zero_raw, Some(0.1));
    assert_eq!(strip(&undone.extra_channels["ch1"]), strip(old));
    // A second undo of the same change is refused (the zero moved on).
    let again = run(
        &state,
        &spec("KG1000"),
        Request::Undo {
            sensor_id: "KG1000".into(),
            revision: Some(42),
            from_zero_raw: Some(0.12),
            to_zero_raw: Some(0.1),
        },
        None,
        NOW,
        &EFFECTS,
    );
    assert_eq!(again.unwrap_err().0, StatusCode::CONFLICT);

    // Both are in calibration_history, marked as zero changes.
    let history = zero_changes(&mut rx);
    assert_eq!(history.len(), 2);
    assert_eq!(history[0]["kind"], "zero");
    assert_eq!(history[0]["action"], "rezero");
    assert_eq!(history[0]["by"], "op");
    assert_eq!(history[1]["action"], "undo");
    assert_eq!(history[1]["zero_raw"], serde_json::json!(0.1f32));
}

#[tokio::test]
async fn the_loadcell_store_publishes_once_per_rezero() {
    let _guard = TEST_LOCK.lock().await;
    let root = TestDirectory::new();
    let (state, _rx) = loadcell_station(&root).await;
    let signature =
        crate::gse::mass_calibration_signature(&state.loadcell_calibration.lock().unwrap());
    let spec = spec("KG1000");
    // Its own file (never the shared calibration file) and a counted publish.
    let file = root.0.join("loadcell.json");
    let persist = |cfg: &mut loadcell::LoadcellCalibrationFile| {
        cfg.revision += 1;
        loadcell::save_at(cfg, &file)
    };
    let published = std::cell::RefCell::new(Vec::new());
    let fail = std::cell::Cell::new(false);
    let publish = |cfg: &loadcell::LoadcellCalibrationFile| {
        published.borrow_mut().push(cfg.revision);
        if fail.get() {
            Err("router down".to_string())
        } else {
            Ok(())
        }
    };
    let effects = Effects {
        persist: &persist,
        publish: &publish,
    };
    let save = |expect_revision, expect_zero, zero| Save {
        spec: &spec,
        action: "rezero",
        expect_revision,
        expect_zero: Some(expect_zero),
        zero: Some(zero),
        by: None,
        samples: Some(100),
    };
    let change = commit_loadcell(&state, &save(40, 0.1, 0.11), &effects).unwrap();
    // One save, one revision, one publish of exactly that revision.
    assert_eq!(*published.borrow(), vec![41]);
    assert_eq!(change.revision, 41);
    assert!(change.warning.is_none());
    let on_disk: loadcell::LoadcellCalibrationFile =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(on_disk.revision, 41);
    assert_eq!(on_disk.extra_channels["ch1"].zero_raw, Some(0.11));
    // The mass signature moves like any calibration save (Turbocharge
    // evidence is rebound), the reason a running fill refuses a re-zero.
    assert_ne!(
        crate::gse::mass_calibration_signature(&state.loadcell_calibration.lock().unwrap()),
        signature
    );
    // A failed publish keeps the save and says so.
    fail.set(true);
    let change = commit_loadcell(&state, &save(41, 0.11, 0.115), &effects).unwrap();
    assert_eq!(change.revision, 42);
    assert!(change.warning.unwrap().contains("router down"));
    // A stale revision saves and publishes nothing.
    let stale = commit_loadcell(&state, &save(41, 0.115, 0.2), &effects);
    assert_eq!(stale.unwrap_err().0, StatusCode::CONFLICT);
    assert_eq!(*published.borrow(), vec![41, 42]);
    assert_eq!(state.loadcell_calibration.lock().unwrap().revision, 42);
}

#[tokio::test]
async fn each_guard_refuses_with_a_reason() {
    let _guard = TEST_LOCK.lock().await;
    let root = TestDirectory::new();
    let (state, _rx) = loadcell_station(&root).await;
    let refused = |state: &AppState, id: &str| preview_of(state, id).unwrap_err().1;

    // Absent: an HTFP channel while no HTFP is paired.
    let unpaired = loadcell::calibration_tab_layout_for(
        loadcell::calibration_tab_layout(),
        &Default::default(),
        "ox_tank",
    );
    let absent = sensor(&unpaired, "htfp_kg1000", StoreKind::Htfp).unwrap_err();
    assert_eq!(absent.0, StatusCode::NOT_FOUND);
    assert!(absent.1.contains("not present"), "{}", absent.1);
    // No calibration to re-zero.
    stream(&state, "KG50", "DAQ", 50, 0.001);
    assert!(refused(&state, "KG50").contains("no calibration"));
    // No fresh sample: the newest is 600 ms old.
    {
        let mut cache = state.recent_telemetry_cache.lock().unwrap();
        cache.clear();
        for i in 0..50 {
            cache.push_back(row(NOW - 1_600 + i, "KG1000", "DAQ", Some(0.12)));
        }
    }
    assert!(refused(&state, "KG1000").contains("No fresh live"));
    // Too few samples.
    stream(&state, "KG1000", "DAQ", MIN_SAMPLES - 1, 0.12);
    assert!(refused(&state, "KG1000").contains("at least"));
    // Another board's rows are not this sensor's.
    stream(&state, "KG1000", "VB", 100, 0.12);
    assert!(refused(&state, "KG1000").contains("No fresh live"));
    // Faulted: over range, or a sample without a value.
    stream(&state, "KG1000", "DAQ", 100, 0.12);
    state.recent_telemetry_cache.lock().unwrap()[50].over_range = 1;
    assert!(refused(&state, "KG1000").contains("over range"));
    stream(&state, "KG1000", "DAQ", 100, 0.12);
    state.recent_telemetry_cache.lock().unwrap()[50].values = vec![None];
    assert!(refused(&state, "KG1000").contains("faulted"));
    // The MCP reference changed after the window started.
    stream(&state, "KG1000", "DAQ", 100, 0.12);
    state
        .loadcell_calibration
        .lock()
        .unwrap()
        .mcp_vref_changed_ms = NOW as u64 - 100;
    assert!(refused(&state, "KG1000").contains("MCP3564R reference"));
    state
        .loadcell_calibration
        .lock()
        .unwrap()
        .mcp_vref_changed_ms = 0;
    // The chamber PT set as not installed.
    {
        let mut cfg = state.loadcell_calibration.lock().unwrap();
        cfg.extra_channels.insert(
            loadcell::CHAMBER_CHANNEL.into(),
            linear(100.0, 0.0, Some(0.5)),
        );
        cfg.chamber_pt_installed = false;
    }
    stream(&state, loadcell::CHAMBER_VOLTAGE_DATA_TYPE, "DAQ", 100, 0.5);
    assert!(refused(&state, loadcell::CHAMBER_SENSOR).contains("not installed"));

    // Owners: a tare capture of the same load cell, a fill, the countdown.
    stream(&state, "KG1000", "DAQ", 100, 0.12);
    state.auto_zero.lock().unwrap().set_pending_for_test(true);
    assert!(refused(&state, "KG1000").contains("automatic zero"));
    state.auto_zero.lock().unwrap().set_pending_for_test(false);
    state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Filling;
    assert!(refused(&state, "KG1000").contains("fill or GSE sequence"));
    state.gse.lock().unwrap().engine.status.phase = gse_sequence::Phase::Idle;
    *state.launch_clock.lock().unwrap() = LaunchClockMsg {
        kind: LaunchClockKind::TMinus,
        anchor_timestamp_ms: Some(crate::telemetry_task::procedure_clock::timestamp_ms()),
        duration_ms: Some(60_000),
    };
    assert!(refused(&state, "KG1000").contains("Re-zero before the countdown"));
    *state.launch_clock.lock().unwrap() = LaunchClockMsg::idle();
    // Nothing above saved anything.
    assert_eq!(state.loadcell_calibration.lock().unwrap().revision, 40);
    // With every guard clear it measures.
    assert!(preview_of(&state, "KG1000").is_ok());
}

#[test]
fn the_countdown_and_the_fire_window_own_the_burn_sensors() {
    let t0 = 100_000;
    let countdown = LaunchClockMsg {
        kind: LaunchClockKind::TMinus,
        anchor_timestamp_ms: Some(t0 - 60_000),
        duration_ms: Some(60_000),
    };
    let message = launch_refusal(&countdown, t0 - 30_000, "htfp_kg50", false)
        .unwrap()
        .1;
    assert!(
        message.starts_with(
            "Re-zero before the countdown: the 50 kg cell is the KG50 reference for load_kg during the burn."
        ),
        "{message}"
    );
    for id in ["KG1000", "KG50", "CHAMBER_PT", "htfp_kg1000", "IADC"] {
        assert!(
            launch_refusal(&countdown, t0 - 30_000, id, false).is_some(),
            "{id}"
        );
    }
    assert!(
        launch_refusal(&countdown, t0 - 30_000, "htfp_pt", true)
            .unwrap()
            .1
            .contains("chamber PT")
    );
    let fired = LaunchClockMsg {
        kind: LaunchClockKind::TPlus,
        anchor_timestamp_ms: Some(t0),
        duration_ms: None,
    };
    for at in [t0, t0 + 10_000, t0 + 20_000] {
        let message = launch_refusal(&fired, at, "KG1000", false).unwrap().1;
        assert!(
            message.contains("after the fire window (T+20 s)"),
            "{message}"
        );
    }
    assert!(launch_refusal(&fired, t0 + 20_001, "KG1000", false).is_none());
    assert!(launch_refusal(&LaunchClockMsg::idle(), t0, "KG50", false).is_none());
}

async fn get_htfp(state: &Arc<AppState>) -> serde_json::Value {
    let response = crate::htfp_live::routes()
        .with_state(state.clone())
        .oneshot(
            axum::http::Request::builder()
                .uri(htfp::ROUTE)
                .header("Authorization", "Bearer htfp-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn the_htfp_sees_the_new_zero_under_a_new_revision_and_undo_under_another() {
    let _guard = TEST_LOCK.lock().await;
    htfp::reset_for_test();
    let root = TestDirectory::new();
    let (state, mut rx) = loadcell_station(&root).await;
    let loadcell_revision = state.loadcell_calibration.lock().unwrap().revision;
    // htfp_kg1000 station-owned (linear), htfp_pt a poly2 in PT volts,
    // htfp_kg50 not station-owned.
    let pt: GenericCalibrationChannel = serde_json::from_value(serde_json::json!({
        "fit": {"type": "poly2", "a": 2.0, "b": 250.0, "c": -125.0}, "zero_raw": 0.5
    }))
    .unwrap();
    htfp::commit(|current| {
        let mut next = current.clone();
        next.channels
            .insert("htfp_kg1000".into(), linear(20_000.0, 0.0, Some(0.001)));
        next.channels.insert("htfp_pt".into(), pt.clone());
        Ok(next)
    })
    .unwrap();
    let base = htfp::revision();
    let view = get_htfp(&state).await;
    assert_eq!(view["revision"], base);

    stream(&state, "HTFP_PT_V", "HTFP", 100, 0.52);
    let preview = preview_of(&state, "htfp_pt").unwrap();
    assert_eq!(preview["store"], "htfp");
    assert_eq!(preview["raw_unit"], "V");
    let change = apply(&state, "htfp_pt", &preview).unwrap();
    assert_eq!(change["revision"], base + 1);
    let after = get_htfp(&state).await;
    assert_eq!(after["revision"], base + 1);
    // The new zero in PT volts; the fit (and so the HTFP's usability rule)
    // exactly as before.
    assert_eq!(
        after["channels"]["htfp_pt"]["zero_raw"],
        serde_json::json!(0.52f32)
    );
    assert_eq!(
        after["channels"]["htfp_pt"]["fit"],
        view["channels"]["htfp_pt"]["fit"]
    );
    let saved = &htfp::current().channels["htfp_pt"];
    assert!(htfp::usable(saved));
    assert_eq!(loadcell::eval_generic_channel(saved, 0.52), Some(0.0));
    assert_eq!(
        after["channels"]["htfp_kg1000"],
        view["channels"]["htfp_kg1000"]
    );
    assert!(after["channels"]["htfp_kg50"].is_null());
    // The load-cell store did not move.
    assert_eq!(
        state.loadcell_calibration.lock().unwrap().revision,
        loadcell_revision
    );

    // Undo: the old zero, under yet another revision (never reused).
    run(
        &state,
        &spec("htfp_pt"),
        Request::Undo {
            sensor_id: "htfp_pt".into(),
            revision: Some(base + 1),
            from_zero_raw: Some(0.52),
            to_zero_raw: Some(0.5),
        },
        None,
        NOW,
        &EFFECTS,
    )
    .unwrap();
    let undone = get_htfp(&state).await;
    assert_eq!(undone["revision"], base + 2);
    assert_eq!(
        undone["channels"]["htfp_pt"]["zero_raw"],
        serde_json::json!(0.5f32)
    );
    assert_eq!(
        undone["channels"]["htfp_pt"]["fit"],
        view["channels"]["htfp_pt"]["fit"]
    );

    // A channel the station does not own is refused, and stays null.
    stream(&state, "HTFP_KG50_V", "HTFP", 100, 0.001);
    assert!(
        preview_of(&state, "htfp_kg50")
            .unwrap_err()
            .1
            .contains("no calibration")
    );
    assert!(get_htfp(&state).await["channels"]["htfp_kg50"].is_null());
    assert_eq!(htfp::revision(), base + 2);
    assert_eq!(zero_changes(&mut rx).len(), 2);
    htfp::reset_for_test();
}

/// The Pi on 13 Dec: P6 selected, the station's recorded `KG50` rows carry the
/// P6 volts; the re-zero must read them (it refused "No fresh live 50kg").
#[test]
fn a_p6_selection_reads_the_station_kg50_rows() {
    let rows: Vec<TelemetryRow> = (0..50)
        .map(|i| row(NOW - 10 - 20 * (49 - i), "KG50", "DAQ", Some(0.00189)))
        .collect();
    for input in [
        loadcell::Kg50Input::P6Differential,
        loadcell::Kg50Input::Amp2,
    ] {
        let window = average(&spec("KG50"), input, rows.iter(), NOW)
            .unwrap_or_else(|r| panic!("{input:?}: {}", r.1));
        assert_eq!(window.samples, 50);
        assert!((window.mean - 0.00189).abs() < 1e-7);
    }
    // A raw P6 report while AMP2 is selected is still not this calibration's.
    let raw: Vec<TelemetryRow> = (0..50)
        .map(|i| TelemetryRow {
            values: vec![Some(1.0), Some(0.00189)],
            ..row(NOW - 10 - 20 * (49 - i), "DAQ_KG50_SELECTED", "DAQ", None)
        })
        .collect();
    assert!(average(&spec("KG50"), loadcell::Kg50Input::Amp2, raw.iter(), NOW).is_err());
}

/// The 50 kg P6 calibration of station 474e9dad (2026-12-16): six points, the
/// least-squares line through them, and a later re-zero at 2.379 mV.
fn kg50_p6_case() -> loadcell::LoadcellCalibrationFile {
    let channel: GenericCalibrationChannel = serde_json::from_value(serde_json::json!({
        "linear": {"m": 14693.906, "b": -28.686523}, "zero_raw": 0.0023790319,
        "points": [
            {"expected": 24.005638, "raw": 0.0036034803},
            {"expected": 25.139618, "raw": 0.0036043602},
            {"expected": 22.871656, "raw": 0.0035247714},
            {"expected": 18.335733, "raw": 0.0032226066},
            {"expected": 13.799809, "raw": 0.0029090384},
            {"expected": 2.46, "raw": 0.0021049397}
        ],
        "fit": {"type": "linear"}, "fitted_mcp_vref_v": 2.4
    }))
    .unwrap();
    let mut cfg = loadcell::LoadcellCalibrationFile::default();
    cfg.kg50_input = loadcell::Kg50Input::P6Differential;
    cfg.thermal.clear();
    cfg.extra_channels.insert("kg50".into(), channel);
    cfg
}

#[test]
fn live_kg50_reads_zero_at_the_rezero_and_points_move_by_one_offset() {
    let cfg = kg50_p6_case();
    let channel = &cfg.extra_channels["kg50"];
    let (m, b, zero) = (14693.906_f64, -28.686523_f64, 0.0023790319_f64);
    let live = |v: f32| loadcell::calibrated_weight_kg(&cfg, "KG50", v).unwrap() as f64;
    // Live is m*(V - zero_raw) = base(V) - base(zero_raw): 0 kg at the re-zero.
    assert!(live(zero as f32).abs() < 1e-3, "{}", live(zero as f32));
    let offset = m * zero + b; // what the fit reads at the zero
    assert!((offset - 6.2707).abs() < 1e-3, "{offset}");
    for p in &channel.points {
        let fit = m * p.raw as f64 + b;
        // Every point reads its fit value minus the one re-zero offset ...
        assert!((live(p.raw) - (fit - offset)).abs() < 2e-3);
        // ... and the fit itself is within 0.9 kg of the known load.
        assert!((fit - p.expected as f64).abs() < 0.9);
    }
    // The 2.46 kg point reads -4.03 kg live: the cell's empty reading moved
    // by 0.427 mV (6.27 kg) between the calibration and the re-zero.
    assert!((live(0.0021049397) + 4.027).abs() < 5e-3);

    // A further re-zero moves every reading by one constant, slope kept.
    let mut moved = cfg.clone();
    loadcell::set_zero(&mut moved, "kg50", Some(0.0025), NOW);
    let shift = loadcell::calibrated_weight_kg(&moved, "KG50", 0.003).unwrap() as f64 - live(0.003);
    for v in [0.0019_f32, 0.0023790319, 0.0029090384, 0.0036043602] {
        let after = loadcell::calibrated_weight_kg(&moved, "KG50", v).unwrap() as f64;
        assert!((after - live(v) - shift).abs() < 2e-3, "{v}");
    }
    assert!((shift + m * (0.0025 - zero)).abs() < 2e-3, "{shift}");
    assert_eq!(moved.extra_channels["kg50"].zero_changed_ms, Some(NOW));
    // The DAQ's own copy subtracts the same tare (c[6] = base(zero_raw)).
    let c = loadcell::kg50_daq_coefficients(&cfg).unwrap();
    assert!((c[6] as f64 - offset).abs() < 1e-3 && (c[1] as f64 - m).abs() < 1e-2);
}

#[test]
fn kg_sensors_get_the_recalibration_threshold() {
    let mut layout = layout();
    loadcell::apply_recalibrate_offset(&mut layout, 2.0);
    for sensor in &layout.sensors {
        let expected = (sensor.expected_label == "kg").then_some(2.0);
        assert_eq!(sensor.recalibrate_offset, expected, "{}", sensor.id);
    }
    assert!(
        layout
            .sensors
            .iter()
            .any(|s| s.recalibrate_offset.is_some())
    );
    assert!(
        layout
            .sensors
            .iter()
            .any(|s| s.recalibrate_offset.is_none())
    );
}
