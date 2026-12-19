use super::*;
use crate::contract_fixtures::{call, station};
use crate::station_mode::Mode;
use axum::body::Body;
use axum::http::Request;
use std::sync::Arc;
use tower::ServiceExt;

/// The run slot is the process's: these tests take turns.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A testing station with the internal flight sim (simulated data).
fn simulated() -> (
    crate::runtime_mode::test_support::ThreadMode,
    crate::flight_sim::test_support::ThreadSim,
) {
    (
        crate::runtime_mode::test_support::thread_mode(Mode::Testing),
        crate::flight_sim::test_support::thread_sim(true),
    )
}

fn app(state: &Arc<AppState>) -> axum::Router {
    routes().with_state(state.clone())
}

async fn raw(app: &axum::Router, path: &str, user: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .uri(path)
        .header("Authorization", format!("Bearer {user}-token"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 26)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// Starts a run and waits for it to finish.
async fn run(app: &axum::Router, body: Value) -> Value {
    let (status, started) = call(
        app.clone(),
        "POST",
        "/api/sim/runs",
        Some("operator"),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    assert_eq!(started["status"], "running");
    assert_eq!(started["label"], LABEL);
    let id = started["id"].as_str().unwrap().to_string();
    for _ in 0..1500 {
        let (_, doc) = call(
            app.clone(),
            "GET",
            &format!("/api/sim/runs/{id}"),
            Some("viewer"),
            None,
        )
        .await;
        if doc["status"] != "running" {
            assert_eq!(doc["status"], "done", "{}", doc["error"]);
            return doc;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the run did not finish");
}

fn col(doc: &Value, key: &str) -> Vec<f64> {
    doc["result"]["series"][key]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_f64().unwrap_or(f64::NAN))
        .collect()
}

#[test]
fn only_a_simulated_station_runs_one() {
    assert_eq!(refusal_for(true, Mode::Normal), None);
    assert_eq!(refusal_for(true, Mode::Testing), None);
    for mode in [
        Mode::Normal,
        Mode::Hitl,
        Mode::TestFire,
        Mode::IntegratedGroundTest,
        Mode::Testing,
    ] {
        let why = refusal_for(false, mode).unwrap();
        assert!(why.contains(crate::runtime_mode::label(mode)), "{why}");
        assert!(why.contains("real hardware"), "{why}");
    }
}

#[tokio::test]
async fn a_real_station_refuses_to_run_and_says_why() {
    let _turn = SERIAL.lock().await;
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let _mode = crate::runtime_mode::test_support::thread_mode(Mode::Hitl);
    let _sim = crate::flight_sim::test_support::thread_sim(false);
    let app = app(&state);
    let (status, catalog) =
        call(app.clone(), "GET", "/api/sim/catalog", Some("viewer"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(catalog["run"]["allowed"], false);
    assert!(catalog["run"]["reason"].as_str().unwrap().contains("HITL"));
    let (status, refused) = call(
        app.clone(),
        "POST",
        "/api/sim/runs",
        Some("operator"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert!(refused["error"].as_str().unwrap().contains("real hardware"));
    assert!(
        store::list(&store::directory(&state)).is_empty(),
        "nothing saved"
    );
}

#[tokio::test]
async fn a_flight_run_from_the_page_matches_the_engine_and_never_commands() {
    let _turn = SERIAL.lock().await;
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let _sim = simulated();
    let app = app(&state);
    // The catalog: allowed, the station's motor models, the radio choices.
    let (_, catalog) = call(app.clone(), "GET", "/api/sim/catalog", Some("viewer"), None).await;
    assert_eq!(catalog["run"]["allowed"], true, "{}", catalog["run"]);
    assert_eq!(catalog["label"], LABEL);
    let models: Vec<&str> = catalog["motor_models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(models, vec!["physics", "scaling", "curve"]);
    assert_eq!(catalog["radio_loss_pct"], json!([0.0, 10.0, 30.0, 50.0]));
    assert_eq!(catalog["engines"][2]["available"], false);
    assert!(catalog["engines"][2]["reason"].as_str().unwrap().len() > 20);
    // A viewer may look but not run.
    let (status, _) = call(
        app.clone(),
        "POST",
        "/api/sim/runs",
        Some("viewer"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let commands_before = state.cmd_tx.capacity();
    let doc = run(
        &app,
        json!({"name": "nominal", "fill_kg": 8.2, "supercharge_psi": 750.0, "tank_temp_c": 15.0,
               "motor_model": "scaling", "wind": {"speed_mps": 4.0, "from_deg": 300.0},
               "radio_loss_pct": 10.0, "dispersion_samples": 20, "seed": 3}),
    )
    .await;
    assert_eq!(
        state.cmd_tx.capacity(),
        commands_before,
        "no command queued"
    );
    assert_eq!(doc["simulated"], true);
    assert!(
        doc.get("plan").is_none(),
        "the engine document only in the export"
    );
    let full = store::load(&store::directory(&state), doc["id"].as_str().unwrap()).unwrap();
    let plan = &full["plan"];
    let res = &doc["result"];
    // The figures are the engine's.
    for (stat, summary) in [
        ("apogee_m", "apogee_m"),
        ("max_mach", "max_mach"),
        ("time_to_apogee_s", "time_to_apogee_s"),
        ("rail_exit_mps", "rail_exit_mps"),
    ] {
        assert_eq!(res["stats"][stat], plan["summary"][summary], "{stat}");
    }
    // The series: the trajectory's altitude and speed, one time axis.
    let t = col(&doc, "t_s");
    let alt = col(&doc, "altitude_m");
    let speed = col(&doc, "speed_mps");
    assert_eq!(t.len(), plan["points"].as_array().unwrap().len());
    assert_eq!(alt.len(), t.len());
    assert!(t.windows(2).all(|w| w[1] >= w[0]));
    let apogee = plan["summary"]["apogee_m"].as_f64().unwrap();
    let top = alt.iter().copied().fold(f64::MIN, f64::max);
    assert!((top - apogee).abs() < 2.0, "{top} vs {apogee}");
    let fastest = speed.iter().copied().fold(0.0, f64::max);
    assert!((res["stats"]["max_speed_mps"].as_f64().unwrap() - fastest).abs() < 0.11);
    let thrust = col(&doc, "thrust_n");
    assert!(thrust.iter().any(|f| *f > 500.0) && thrust.last() == Some(&0.0));
    // The drift and its bearing from the pad match the landing point.
    let land = &res["stats"]["landing"];
    let (e, n) = (land["e_m"].as_f64().unwrap(), land["n_m"].as_f64().unwrap());
    let drift = land["drift_m"].as_f64().unwrap();
    assert!(
        ((e * e + n * n).sqrt() - drift).abs() < 1.0,
        "{e} {n} {drift}"
    );
    let bearing = e.atan2(n).to_degrees().rem_euclid(360.0);
    assert!((bearing - land["drift_bearing_deg"].as_f64().unwrap()).abs() < 0.5);
    // Wind from 300°: the drift goes toward about 120°.
    assert!((bearing - 120.0).abs() < 45.0, "{bearing}");
    // The events in order, labelled; the phases cover the flight.
    let kinds: Vec<&str> = res["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    for k in ["liftoff", "burnout", "apogee", "drogue", "main", "landing"] {
        assert!(kinds.contains(&k), "{k}: {kinds:?}");
    }
    assert!(
        res["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["label"].is_string())
    );
    let phases: Vec<&str> = res["phases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["phase"].as_str().unwrap())
        .collect();
    assert_eq!(phases.first(), Some(&"boost"));
    assert!(phases.contains(&"coast") && phases.contains(&"drogue"));
    // The radio: 10 % of the fixes lost, none cut.
    let frac = res["link"]["received_fraction"].as_f64().unwrap();
    assert!((0.8..0.97).contains(&frac), "{frac}");
    assert!(res["link"]["los"].is_null());
    let checks: Vec<&str> = res["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert!(
        checks.contains(&"rail_exit") && checks.contains(&"landing_circle"),
        "{checks:?}"
    );
    assert_eq!(doc["headline"]["apogee_m"], res["stats"]["apogee_m"]);
    assert!(
        doc["inputs_summary"]
            .as_str()
            .unwrap()
            .contains("10 % radio loss")
    );
    // The CSV export carries the label and the series.
    let (status, csv) = raw(
        &app,
        &format!("/api/sim/runs/{}/csv", doc["id"].as_str().unwrap()),
        "viewer",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(csv.starts_with("# SIMULATION: nominal"));
    assert_eq!(csv.lines().count(), t.len() + 2);
}

#[tokio::test]
async fn a_radio_cut_hands_over_to_the_loss_of_signal_estimate() {
    let _turn = SERIAL.lock().await;
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let _sim = simulated();
    let app = app(&state);
    let doc = run(
        &app,
        json!({"fill_kg": 8.2, "motor_model": "scaling", "wind": {"speed_mps": 5.0, "from_deg": 270.0},
               "radio_cut_s": 40.0, "dispersion_samples": 0}),
    )
    .await;
    let res = &doc["result"];
    let kinds: Vec<&str> = res["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    let cut = kinds.iter().position(|k| *k == "radio_cut").unwrap();
    let los = kinds.iter().position(|k| *k == "los_fallback").unwrap();
    assert!(cut < los, "{kinds:?}");
    let estimate = &res["link"]["los"];
    assert!(estimate["last_fix_s"].as_f64().unwrap() < 40.0);
    let error = estimate["error_m"].as_f64().unwrap();
    assert!(error.is_finite() && error < 1500.0, "{error}");
    assert!(
        res["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "los_landing")
    );
    let received = res["link"]["received_t_s"].as_array().unwrap();
    assert!(received.iter().all(|t| t.as_f64().unwrap() < 40.0));
}

#[tokio::test]
async fn a_ground_test_run_streams_the_burn_over_the_modelled_radio() {
    let Some(_) = crate::apogee_planner::hybrid::loaded_or_skip() else {
        return;
    };
    let _turn = SERIAL.lock().await;
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let _sim = simulated();
    let app = app(&state);
    let clean = run(
        &app,
        json!({"kind": "ground_test", "fill_kg": 8.0, "motor_model": "physics"}),
    )
    .await;
    let res = &clean["result"];
    assert_eq!(res["kind"], "ground_test");
    assert!(
        res["series"]["tank_psi"][0].as_f64().unwrap() > 300.0,
        "the physics model's tank"
    );
    assert_eq!(res["link"]["filled_batches"], 0);
    assert!(
        res["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["pass"] == true),
        "{}",
        res["checks"]
    );
    let cut = run(&app, json!({"kind": "ground_test", "fill_kg": 8.0, "motor_model": "physics", "radio_cut_s": 1.0})).await;
    let res = &cut["result"];
    assert_eq!(res["link"]["fell_back"], true, "{}", res["link"]);
    assert!(
        res["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "fallback")
    );
    assert!(
        res["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == "no_fallback" && c["pass"] == false)
    );
    assert_eq!(cut["headline"]["fell_back"], true);
}

#[tokio::test]
async fn runs_are_renamed_pinned_deleted_and_retained_and_recordings_are_never_touched() {
    let _turn = SERIAL.lock().await;
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let _sim = simulated();
    let app = app(&state);
    let dir = store::directory(&state);
    // A recording and a flight plan beside the runs: never touched.
    let data = dir.parent().unwrap().to_path_buf();
    let recording = data.join("recordings").join("flight-2026-12-01.db");
    std::fs::create_dir_all(recording.parent().unwrap()).unwrap();
    std::fs::write(&recording, b"real flight").unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let stray = dir.join("notes.json");
    std::fs::write(&stray, b"{}").unwrap();
    let a = run(
        &app,
        json!({"fill_kg": 8.0, "motor_model": "scaling", "dispersion_samples": 0}),
    )
    .await;
    let b = run(
        &app,
        json!({"fill_kg": 7.0, "motor_model": "scaling", "dispersion_samples": 0}),
    )
    .await;
    let c = run(
        &app,
        json!({"fill_kg": 6.0, "motor_model": "scaling", "dispersion_samples": 0}),
    )
    .await;
    let id = |d: &Value| d["id"].as_str().unwrap().to_string();
    // Rename, note, pin.
    let (status, edited) = call(
        app.clone(),
        "PATCH",
        &format!("/api/sim/runs/{}", id(&a)),
        Some("operator"),
        Some(json!({"name": "pinned one", "note": "keep", "pinned": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["name"], "pinned one");
    assert_eq!(edited["pinned"], true);
    let (status, _) = call(
        app.clone(),
        "PATCH",
        &format!("/api/sim/runs/{}", id(&a)),
        Some("viewer"),
        Some(json!({"name": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        app.clone(),
        "PATCH",
        &format!("/api/sim/runs/{}", id(&a)),
        Some("operator"),
        Some(json!({"name": ""})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // The list: newest first, with the storage.
    let (_, list) = call(app.clone(), "GET", "/api/sim/runs", Some("viewer"), None).await;
    let ids: Vec<String> = list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, vec![id(&c), id(&b), id(&a)]);
    assert_eq!(list["storage"]["runs"], 3);
    assert_eq!(list["storage"]["pinned"], 1);
    assert!(list["storage"]["bytes"].as_u64().unwrap() > 1000);
    // Retention: at most one run kept; the pinned one stays beyond it.
    let (status, kept) = call(
        app.clone(),
        "PUT",
        "/api/sim/settings",
        Some("operator"),
        Some(json!({"keep_days": 30, "max_runs": 1, "landing_radius_m": 2000.0})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    let removed: Vec<String> = kept["removed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        removed,
        vec![id(&b)],
        "the newest unpinned fills the one slot; the pinned one is extra"
    );
    assert!(store::load(&dir, &id(&a)).is_some() && store::load(&dir, &id(&c)).is_some());
    // Old unpinned runs go by age too.
    let old = store::retain(
        &dir,
        &store::Settings {
            keep_days: 1,
            max_runs: 100,
            landing_radius_m: 2000.0,
        },
        c["created_ms"].as_i64().unwrap() + 3 * 86_400_000,
    );
    assert_eq!(old, vec![id(&c)]);
    // Delete (the station's delete checks: an administrator, a pinned run
    // needs `protected`): one, then many; a path outside the runs is refused.
    let (status, _) = call(
        app.clone(),
        "DELETE",
        "/api/sim/runs/..%2Frecordings%2Fflight-2026-12-01",
        Some("administrator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let many = |protected: bool| json!({"ids": [id(&a), "flight-2026-12-01", "../recordings/flight-2026-12-01.db"], "protected": protected});
    let (status, _) = call(
        app.clone(),
        "POST",
        "/api/sim/runs/delete",
        Some("operator"),
        Some(many(true)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "operators no longer delete runs"
    );
    let (status, _) = call(
        app.clone(),
        "DELETE",
        &format!("/api/sim/runs/{}", id(&a)),
        Some("administrator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "a pinned run needs protected");
    let (status, deleted) = call(
        app.clone(),
        "POST",
        "/api/sim/runs/delete",
        Some("administrator"),
        Some(many(true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deleted["deleted"], json!([id(&a)]));
    assert_eq!(deleted["not_deleted"].as_array().unwrap().len(), 2);
    assert!(store::list(&dir).is_empty());
    assert_eq!(std::fs::read(&recording).unwrap(), b"real flight");
    assert!(stray.exists());
}

#[tokio::test]
async fn an_exported_run_imports_under_a_new_id_and_presets_are_kept() {
    let _turn = SERIAL.lock().await;
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let _sim = simulated();
    let app = app(&state);
    let doc = run(&app, json!({"name": "to share", "fill_kg": 8.0, "motor_model": "scaling", "dispersion_samples": 0})).await;
    let (status, file) = raw(
        &app,
        &format!("/api/sim/runs/{}/json", doc["id"].as_str().unwrap()),
        "viewer",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let exported: Value = serde_json::from_str(&file).unwrap();
    assert!(
        exported["plan"].is_object(),
        "the export carries the engine's document"
    );
    let (status, imported) = call(
        app.clone(),
        "POST",
        "/api/sim/runs/import",
        Some("operator"),
        Some(exported.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    assert_ne!(imported["id"], doc["id"]);
    assert_eq!(imported["imported"], true);
    assert_eq!(imported["name"], "to share");
    let (status, _) = call(
        app.clone(),
        "POST",
        "/api/sim/runs/import",
        Some("operator"),
        Some(json!({"format": "gs26.flight_plan"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Presets: the station's own and a saved one.
    let (status, preset) = call(app.clone(), "POST", "/api/sim/presets", Some("operator"),
        Some(json!({"name": "windy cut", "request": {"radio_cut_s": 30.0, "wind": {"speed_mps": 8.0, "from_deg": 250.0}}}))).await;
    assert_eq!(status, StatusCode::CREATED, "{preset}");
    let (_, catalog) = call(app.clone(), "GET", "/api/sim/catalog", Some("viewer"), None).await;
    let names: Vec<&str> = catalog["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"windy cut") && names.len() >= 6,
        "{names:?}"
    );
    let (status, _) = call(
        app.clone(),
        "DELETE",
        "/api/sim/presets/builtin-nominal",
        Some("operator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        app.clone(),
        "DELETE",
        &format!("/api/sim/presets/{}", preset["id"].as_str().unwrap()),
        Some("operator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn one_run_at_a_time_and_a_stopped_run_keeps_no_results() {
    let _turn = SERIAL.lock().await;
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let _sim = simulated();
    let dir = store::directory(&state);
    assert!(store::claim("sim-1-00000000"));
    assert!(!store::claim("sim-2-00000000"), "the slot is taken");
    assert!(store::request_stop("sim-1-00000000"));
    let mut doc = json!({"format": FORMAT, "version": VERSION, "id": "sim-1-00000000", "status": "running", "created_ms": 1});
    store::save(&dir, &doc).unwrap();
    routes::finish_for_test(&state, doc.clone());
    doc = store::load(&dir, "sim-1-00000000").unwrap();
    assert_eq!(doc["status"], "stopped");
    assert!(doc["result"].is_null());
    assert_eq!(store::running_id(), None, "released");
}

/// Live progress (msg384): a run reports its stages and the dispersion's
/// flights in order, ends with what it made, and Cancel stops it through the
/// progress route.
#[tokio::test]
async fn a_run_reports_its_progress_in_order_and_can_be_cancelled() {
    use crate::sim_progress as live;
    let _turn = SERIAL.lock().await;
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = station(&root.0).await;
    let _sim = simulated();
    let app = routes().merge(live::routes()).with_state(state.clone());
    let runs_before = live::snapshot().revisions.runs;
    let doc = run(
        &app,
        json!({"name": "progress", "fill_kg": 8.2, "motor_model": "scaling",
               "dispersion_samples": 100, "seed": 5}),
    )
    .await;
    let task = routes::progress_id(doc["id"].as_str().unwrap());
    // Every published snapshot of this run, in order.
    let seen: Vec<live::Task> = live::tests::published(&task)
        .into_iter()
        .map(|(_, t)| t)
        .collect();
    assert_eq!(seen.first().map(|t| t.stage.as_str()), Some("Queued"));
    let last = live::snapshot()
        .tasks
        .into_iter()
        .find(|t| t.id == task)
        .expect("the ended run stays listed");
    assert_eq!(last.state, live::TaskState::Finished);
    assert_eq!(last.result.as_ref().unwrap().kind, "sim_run");
    assert_eq!(
        last.result.as_ref().unwrap().id,
        doc["id"].as_str().unwrap()
    );
    assert_eq!(last.kind, "flight");
    assert!(!last.cancellable && last.error.is_none());
    let fractions: Vec<f64> = seen.iter().filter_map(|t| t.fraction).collect();
    assert!(fractions.windows(2).all(|w| w[0] <= w[1]), "{fractions:?}");
    assert!(
        live::snapshot().revisions.runs >= runs_before + 2,
        "started and finished"
    );
    // The dispersion's flights, counted: the stage change is always published.
    let d = seen
        .iter()
        .find(|t| t.stage == "Landing dispersion")
        .expect("the dispersion's progress was published");
    assert_eq!(d.unit.as_deref(), Some("flights"));
    assert_eq!(d.total, Some(100));
    assert!(d.done.unwrap() <= 100);
    let stages: Vec<&str> = seen.iter().map(|t| t.stage.as_str()).collect();
    let pos = |s: &str| stages.iter().position(|x| *x == s).unwrap();
    assert!(pos("Flying the model") < pos("Landing dispersion"));
    assert!(pos("Landing dispersion") < pos("Modelling the radio link"));
    assert!(pos("Modelling the radio link") < pos("Finished"));

    // Cancel: a run claimed and in progress stops through the progress route.
    assert!(store::claim("sim-9-00000000"));
    live::start(
        &routes::progress_id("sim-9-00000000"),
        live::Source::SimRun,
        "flight",
        "Long run",
        None,
        Some(Box::new(|| store::request_stop("sim-9-00000000"))),
    );
    let (status, _) = call(
        app.clone(),
        "POST",
        "/api/sim/progress/run:sim-9-00000000/cancel",
        Some("viewer"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer cannot stop it");
    let (status, body) = call(
        app.clone(),
        "POST",
        "/api/sim/progress/run:sim-9-00000000/cancel",
        Some("operator"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(store::stop_requested("sim-9-00000000"));
    let dir = store::directory(&state);
    let pending = json!({"format": FORMAT, "version": VERSION, "id": "sim-9-00000000",
                         "status": "running", "created_ms": 1});
    store::save(&dir, &pending).unwrap();
    routes::finish_for_test(&state, pending);
    let (_, snap) = call(
        app.clone(),
        "GET",
        "/api/sim/progress",
        Some("viewer"),
        None,
    )
    .await;
    let row = snap["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "run:sim-9-00000000")
        .cloned()
        .unwrap();
    assert_eq!(row["state"], "cancelled");
    assert_eq!(row["error"], "Stopped before it finished.");
    assert_eq!(store::running_id(), None);
}

#[test]
fn a_list_rows_preview_has_the_shape_of_the_other_list_previews() {
    // Invented series: a ground test's thrust, a flight's altitude.
    let t: Vec<f64> = (0..200).map(|i| i as f64 * 0.05).collect();
    let thrust: Vec<f64> = t
        .iter()
        .map(|t| if *t < 5.0 { 1000.0 + t * 10.0 } else { 0.0 })
        .collect();
    let fire = serde_json::json!({"kind": "ground_test", "series": {"t_s": t, "thrust_n": thrust}});
    let p = super::engine::preview(&fire);
    assert_eq!(p["kind"], "thrust_n");
    let (x, y) = (p["x_s"].as_array().unwrap(), p["y"].as_array().unwrap());
    assert_eq!(x.len(), y.len());
    assert!(x.len() <= super::engine::PREVIEW_POINTS + 2 && x.len() > 10);
    assert_eq!(
        y.iter().filter_map(Value::as_f64).fold(0.0, f64::max),
        1049.5,
        "the peak is kept"
    );
    let flight = serde_json::json!({"kind": "flight", "series": {"t_s": [0.0, 1.0, 2.0], "altitude_m": [0.0, 50.0, 90.0], "thrust_n": [0.0, 900.0, 0.0]}});
    assert_eq!(super::engine::preview(&flight)["kind"], "altitude_m");
    let short =
        serde_json::json!({"kind": "flight", "series": {"t_s": [0.0], "altitude_m": [0.0]}});
    assert!(super::engine::preview(&short).is_null());
}
