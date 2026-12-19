//! The adapter against a made-up worker that speaks the worker API over
//! pipes (synthetic numbers only; FlightForge itself is never run here).
use super::refine::{self, Inputs};
use super::*;
use crate::sim_progress as live;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};

/// The adapter's worker slot is the process's: these tests take turns.
pub(crate) static SERIAL: Mutex<()> = Mutex::new(());

/// A synthetic climb: 120 m/s for 10 s then a parabola to apogee.
fn climb(t: f64, scale: f64) -> f64 {
    let v = 120.0 * scale;
    if t < 0.0 {
        0.0
    } else if t < 10.0 {
        0.5 * (v / 10.0) * t * t
    } else {
        let h0 = 0.5 * v * 10.0;
        let tt = t - 10.0;
        (h0 + v * tt - 0.5 * 9.8 * tt * tt).max(0.0)
    }
}

/// Starts a made-up worker answering `api` with `capabilities`; returns
/// its connection and every call it received.
pub(crate) fn fake(
    api: &'static str,
    capabilities: &'static [&'static str],
) -> (Arc<Connection>, Arc<Mutex<Vec<Value>>>) {
    let (to_worker_r, to_worker_w) = std::io::pipe().unwrap();
    let (from_worker_r, from_worker_w) = std::io::pipe().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    std::thread::spawn(move || {
        let mut out = from_worker_w;
        let mut tasks: HashMap<String, String> = HashMap::new();
        for line in BufReader::new(to_worker_r).lines() {
            let Ok(line) = line else { break };
            let msg: Value = serde_json::from_str(&line).unwrap();
            seen.lock().unwrap().push(msg.clone());
            let p = &msg["params"];
            let task = p["task"].as_str().unwrap_or_default().to_owned();
            let mut event = None;
            let result = match msg["method"].as_str().unwrap() {
                "system.hello" => {
                    json!({"program": "0.0.0-test", "api": api, "model": 1, "commit": "000000000000",
                                         "capabilities": capabilities, "setup": {}, "unfinished_jobs": 0})
                }
                "system.allow" => json!({"stopped_parts": 0}),
                "blob.put" => {
                    json!({"received": p["total"], "complete": true, "blob": format!("sha256:{}", p["sha256"].as_str().unwrap())})
                }
                "flight.submit" => {
                    let scale = p["vehicle"]["cd_scale"].as_f64().unwrap_or(1.0);
                    tasks.insert(task.clone(), format!("flight:{scale}"));
                    json!({"task": task, "state": "queued"})
                }
                "flights.refine" => {
                    tasks.insert(task.clone(), "refine".into());
                    json!({"task": task, "state": "queued"})
                }
                "task.watch" => {
                    event = Some(json!({"jsonrpc": "2.0", "method": "event", "params": {
                        "watch": "w1", "task": task, "kind": "refine", "stage": "fitting", "n": 2,
                        "state": "running", "done": 3, "total": 10, "unit": "steps"}}));
                    json!({"watch": "w1", "snapshot": {"task": task, "kind": "x", "n": 1, "state": "running", "done": 0, "total": 10, "unit": "steps", "stage": "running"}})
                }
                "task.get" => {
                    let kind = tasks.get(&task).cloned().unwrap_or_default();
                    let result = if let Some(scale) = kind.strip_prefix("flight:") {
                        // A lower drag (cd_scale) climbs a little higher.
                        let s = 1.0 + (1.0 - scale.parse::<f64>().unwrap()) * 0.1;
                        let t: Vec<f64> = (0..400).map(|i| i as f64 * 0.1).collect();
                        let h: Vec<f64> = t.iter().map(|t| climb(*t, s)).collect();
                        json!({"flight": {"track": {"time_s": t, "altitude_agl_m": h}}, "model": "simple", "warnings": []})
                    } else {
                        json!({"fitted": {"cd_scale": {"value": 1.12, "sigma": 0.03, "start": 1.0, "at_limit": false}},
                               "correlation": null,
                               "quality": {"points": 120, "effective_points": 40.0, "window_s": [1.2, 22.0], "align_height_m": 30.0,
                                           "time_shift_s": 0.4, "iterations": 6, "evaluations": 18, "rms_before_m": 61.0, "rms_after_m": 8.5,
                                           "max_abs_residual_m": 21.0, "apogee": {"measured_m": 1840.0, "before_m": 1930.0, "after_m": 1846.0},
                                           "apogee_time_s": {"measured": 22.1, "before": 22.9, "after": 22.2},
                                           "max_speed_m_s": {"measured": null, "before": 131.0, "after": 126.0}},
                               "curves": {"time_s": [0.0, 10.0, 20.0], "measured_m": [0.0, 600.0, 1800.0], "before_m": [0.0, 640.0, 1900.0], "after_m": [0.0, 605.0, 1810.0]},
                               "vehicle": {"cd_scale": 1.12}, "recording": {}, "flight": "t-x", "model": "simple", "warnings": ["made up"]})
                    };
                    json!({"task": task, "kind": kind, "n": 3, "state": "finished", "done": 10, "total": 10, "unit": "steps",
                           "stage": "finished", "label": "", "created": "", "ended": "", "request": {}, "owner": null, "files": [], "result": result})
                }
                "task.cancel" => json!({"state": "cancelled"}),
                other => panic!("the adapter must not call {other}"),
            };
            let reply = json!({"jsonrpc": "2.0", "id": msg["id"], "result": result});
            if writeln!(out, "{reply}").is_err() {
                break;
            }
            if let Some(e) = event {
                let _ = writeln!(out, "{e}");
            }
        }
    });
    let conn = Connection::new(
        Box::new(to_worker_w),
        Box::new(BufReader::new(from_worker_r)),
        on_event,
    );
    (conn, calls)
}

const ALL: &[&str] = &[
    "blobs",
    "tasks",
    "flight",
    "flight_track",
    "flight_simple",
    "flight_refine",
];

#[test]
fn each_feature_needs_its_worker_api_and_an_older_worker_turns_it_off() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    set_starter(Some(Arc::new(|| {
        connected(fake("1.6", &["blobs", "tasks", "flight_simple"]).0)
    })));
    let doc = status_doc();
    assert_eq!(doc["running"], true);
    assert_eq!(doc["api"], "1.6");
    let feature = |id: &str| {
        doc["features"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(feature("progress")["available"], true);
    assert_eq!(feature("refine")["available"], false);
    assert_eq!(feature("refine")["needs_api"], "1.8");
    assert!(
        feature("refine")["reason"]
            .as_str()
            .unwrap()
            .contains("1.8"),
        "{doc}"
    );
    let err = for_feature("refine").err().unwrap();
    assert!(err.contains("this FlightForge has 1.6"), "{err}");

    // A 1.8 worker without the capability is named for what it lacks.
    set_starter(Some(Arc::new(|| {
        connected(fake("1.8", &["blobs", "tasks", "flight_simple"]).0)
    })));
    assert_eq!(
        for_feature("refine").err().unwrap(),
        "This FlightForge lacks flight_refine."
    );
    assert!(for_feature("manual_refine").is_ok());

    // No FlightForge: every feature off with the reason.
    set_starter(Some(Arc::new(|| {
        Err("FlightForge is not installed on this station.".into())
    })));
    let doc = status_doc();
    assert_eq!(doc["running"], false);
    assert!(
        doc["features"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["available"] == false
                && f["reason"] == "FlightForge is not installed on this station.")
    );
    set_starter(None);
}

fn inputs() -> Inputs {
    let measured: Vec<[f64; 2]> = (0..300)
        .map(|i| {
            let t = i as f64 * 0.1;
            // The pad at 200 m, lift-off 2 s into the file.
            [t, 200.0 + climb(t - 2.0, 1.0)]
        })
        .collect();
    Inputs {
        motor_csv: "time_s,thrust_n\n0,0\n0.5,1000\n4,1000\n4.5,0\n".into(),
        recording_csv: refine::recording_csv(&measured).unwrap(),
        measured,
        vehicle: json!({"dry_mass_kg": 20.0, "diameter_m": 0.1, "cd_scale": 1.0}),
        rail: json!({"length_m": 6.0, "angle_deg": 2.0, "azimuth_deg": 0.0}),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refine_reports_progress_saves_its_fit_and_uses_only_the_needed_calls() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::contract_fixtures::station(&root.0).await;
    let (conn, calls) = fake("1.8", ALL);
    let worker = Arc::new(connected(conn).unwrap());
    let dir = refine::dir(&state);
    let doc = json!({"id": "refine-1", "label": "Run A to Flight 2", "run_name": "Run A", "created_ms": 1,
                     "fit": ["cd_scale"], "state": "running", "manual": [], "recording_id": "capture-x", "run_id": "sim-1"});
    refine::save(&dir, &doc).unwrap();
    let progress = progress_id("refine-1");
    live::start(
        &progress,
        live::Source::Flightforge,
        "refine",
        "Refine Run A",
        None,
        Some(canceller(&progress)),
    );
    let (st, w, d) = (state.clone(), worker.clone(), doc.clone());
    tokio::task::spawn_blocking(move || refine::run_fit(st, w, d, inputs()))
        .await
        .unwrap();

    let saved = refine::load(&dir, "refine-1").unwrap();
    assert_eq!(saved["state"], "finished", "{saved}");
    assert_eq!(saved["result"]["fitted"]["cd_scale"]["value"], json!(1.12));
    assert_eq!(saved["result"]["quality"]["rms_after_m"], json!(8.5));
    assert!(saved["flight_task"].as_str().unwrap().starts_with("t-gs-"));
    let ended = live::snapshot()
        .tasks
        .into_iter()
        .find(|t| t.id == progress)
        .unwrap();
    assert_eq!(ended.state, live::TaskState::Finished);
    assert_eq!(
        ended.result.as_ref().map(|r| (r.kind, r.id.as_str())),
        Some(("refine", "refine-1"))
    );
    // FlightForge's own progress reached the row: its stage and parts.
    let seen = live::tests::published(&progress);
    assert!(
        seen.iter()
            .any(|(_, t)| t.stage == "Fitting to the recording"
                && t.done == Some(3)
                && t.total == Some(10)),
        "{:?}",
        seen.iter()
            .map(|(_, t)| (&t.stage, t.done))
            .collect::<Vec<_>>()
    );
    let fractions: Vec<f64> = seen.iter().filter_map(|(_, t)| t.fraction).collect();
    assert!(fractions.windows(2).all(|w| w[0] <= w[1]));
    // Only the calls the station needs.
    let methods: std::collections::BTreeSet<String> = calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| c["method"].as_str().unwrap().to_owned())
        .collect();
    for m in &methods {
        assert!(
            [
                "system.hello",
                "system.allow",
                "blob.put",
                "flight.submit",
                "flights.refine",
                "task.watch",
                "task.get"
            ]
            .contains(&m.as_str()),
            "{m}"
        );
    }
    assert!(methods.contains("flights.refine") && methods.contains("blob.put"));
    // The fit flew the simple model only.
    let submit = calls
        .lock()
        .unwrap()
        .iter()
        .find(|c| c["method"] == "flight.submit")
        .cloned()
        .unwrap();
    assert_eq!(submit["params"]["model"], "simple");
    assert_eq!(submit["params"]["motor_file"]["name"], "motor.csv");

    // A manual try is flown and compared here.
    let mp = "ff:refine-1-m1".to_owned();
    live::start(
        &mp,
        live::Source::Flightforge,
        "manual_refine",
        "Try values",
        None,
        None,
    );
    let (st, w, d, task) = (state.clone(), worker.clone(), saved.clone(), mp.clone());
    tokio::task::spawn_blocking(move || {
        refine::run_manual(st, w, d, inputs(), (Some(1.0), None), task)
    })
    .await
    .unwrap();
    let saved = refine::load(&dir, "refine-1").unwrap();
    let tries = saved["manual"].as_array().unwrap();
    assert_eq!(tries.len(), 1, "{saved}");
    assert!(
        tries[0]["rms_m"].as_f64().unwrap() < 2.0,
        "the same climb lines up: {}",
        tries[0]["rms_m"]
    );
    assert!(
        (tries[0]["measured_apogee_m"].as_f64().unwrap() - climb(10.0 + 120.0 / 9.8, 1.0)).abs()
            < 5.0
    );
    assert_eq!(tries[0]["cd_scale"], json!(1.0));
    // Kept values are labelled "refined" and read through the accessor.
    let kept = routes::values_of(&saved, "fit", None).unwrap();
    assert_eq!(kept.label, "refined");
    assert_eq!(kept.cd_scale, Some(1.12));
    refine::write_refined(&dir, &kept).unwrap();
    assert_eq!(refine::refined_values(&state).unwrap().cd_scale, Some(1.12));
    assert_eq!(
        routes::values_of(&saved, "manual", Some(0))
            .unwrap()
            .cd_scale,
        Some(1.0)
    );
    assert!(routes::values_of(&saved, "manual", Some(4)).is_none());
}

#[test]
fn a_record_left_running_by_a_restart_reads_as_interrupted() {
    let root = crate::recording_export::tests::TestDirectory::new();
    let dir = root.0.join(refine::DIR);
    refine::save(
        &dir,
        &json!({"id": "refine-9", "state": "running", "created_ms": 5}),
    )
    .unwrap();
    let doc = refine::get(&dir, "refine-9").unwrap();
    assert_eq!(doc["state"], "interrupted");
    assert_eq!(doc["error"], "The station restarted while it ran.");
    assert_eq!(
        refine::load(&dir, "refine-9").unwrap()["state"],
        "interrupted",
        "saved so"
    );
    assert!(refine::get(&dir, "../x").is_none());
}

#[test]
fn stages_read_as_words() {
    assert_eq!(stage_label("fitting"), "Fitting to the recording");
    assert_eq!(stage_label("new_stage"), "New stage");
    assert_eq!(
        task_id("Refine 1!").len(),
        "t-gs-".len() + 13 + 1 + "refine1".len()
    );
}
