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
                    // A motor package (API 1.10) is burnt in flight; a motor file is not.
                    let coupled = if p["motor"].is_string() { "c" } else { "" };
                    tasks.insert(task.clone(), format!("flight{coupled}:{scale}"));
                    json!({"task": task, "state": "queued"})
                }
                "targets.solve" => {
                    tasks.insert(task.clone(), "flightc:1".into());
                    json!({"task": task, "state": "queued"})
                }
                "fires.adapt" => {
                    tasks.insert(task.clone(), "adapt".into());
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
                    let result = if let Some((coupled, scale)) =
                        kind.strip_prefix("flight").and_then(|k| k.split_once(':'))
                    {
                        // A lower drag (cd_scale) climbs a little higher.
                        let s = 1.0 + (1.0 - scale.parse::<f64>().unwrap()) * 0.1;
                        let t: Vec<f64> = (0..400).map(|i| i as f64 * 0.1).collect();
                        let h: Vec<f64> = t.iter().map(|t| climb(*t, s)).collect();
                        let mut r = json!({"flight": {"track": {"time_s": t, "altitude_agl_m": h},
                            "pad": {"lat": 40.0, "lon": -100.0, "altitude_m": 300.0, "source": "typed", "time": ""},
                            "landing": {"predicted": {"east_m": 300.0, "north_m": -400.0, "up_m": 0.0}},
                            "figures": [{"key": "apogee", "label": "Apogee", "value": 1.0, "unit": "m"}]},
                            "model": "simple", "warnings": [], "notes": ["made up note"]});
                        if coupled == "c" {
                            r["coupled"] = json!({"passes": 3, "converged": true, "model": "simple", "most_passes": 5, "tolerance_m": 0.5,
                                "last_change_m": 0.2, "nozzle_flow": "attached", "pad_pressure_pa": 90000.0,
                                "tries": [{"pass": 1, "apogee_agl_m": 1800.0, "impulse_ns": 5000.0, "peak_thrust_n": 1200.0, "max_velocity_m_s": 200.0}]});
                            r["impulse_ns"] = json!(5040.0);
                            r["pad_impulse_ns"] = json!(5000.0);
                            r["impulse_gain_ns"] = json!(40.0);
                            r["impulse_gain_percent"] = json!(0.8);
                            r["peak_thrust_n"] = json!(1210.0);
                            r["pad_peak_thrust_n"] = json!(1200.0);
                            r["curves"] = json!({"time_s": [0.0, 1.0, 2.0], "flight_thrust_n": [0.0, 1210.0, 0.0], "pad_thrust_n": [0.0, 1200.0, 0.0]});
                        }
                        r
                    } else if kind == "adapt" {
                        json!({"by_hand": true, "factors": {"cstar_efficiency": {"value": 0.9, "sigma": null}},
                               "comparison": {"measured": {"impulse_ns": 5000.0}, "before": {"impulse_ns": 5300.0}, "after": {"impulse_ns": 5050.0}},
                               "curves": {"time_s": [0.0, 1.0], "measured_n": [0.0, 1000.0]}, "run_inputs": {"cstar_efficiency": 0.9},
                               "conditions": {}, "warnings": []})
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
    "fires",
    "adapt",
    "coupled_flight",
    "targets",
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
        run: json!({"id": "sim-1"}),
    }
}

// The serial lock is a std Mutex held for the whole test on purpose: these
// tests share one process-wide slot and must not overlap.
#[allow(clippy::await_holding_lock)]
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

/// Checked New flight options (invented values): the vehicle and rail, no weather.
pub(crate) fn checked(coupled: bool, nozzle: Option<&str>) -> flight_form::Checked {
    flight_form::Checked {
        coupled,
        goal: flight_form::Goal::Fly,
        vehicle: json!({"dry_mass_kg": 20.0, "diameter_m": 0.1, "cd_scale": 1.0}),
        rail: json!({"length_m": 6.0, "angle_deg": 2.0, "azimuth_deg": 0.0}),
        conditions: None,
        wind_profile: Vec::new(),
        weather: "standard".into(),
        weather_label: "Standard air".into(),
        nozzle_flow: nozzle.map(str::to_owned),
        notes: Vec::new(),
    }
}

/// A run whose motor is a FlightForge package (invented names and values).
pub(crate) fn ff_run() -> Value {
    json!({"id": "sim-2", "name": "Run B", "kind": "flight", "status": "done",
           "motor_provider": {"provider": "flightforge", "motor_file": {"name": "test-motor"}},
           "plan": {"inputs": {"fill_kg": 6.5, "supercharge_psi": 700.0}},
           "request": {"tank_temp_c": 18.0},
           "result": {"series": {"t_s": [0.0, 0.5, 4.0, 4.5], "thrust_n": [0.0, 1000.0, 1000.0, 0.0]}}})
}

#[test]
fn coupled_flight_and_motor_by_hand_need_their_worker_versions() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // "1.10" is newer than "1.9": compared as numbers, not text.
    let w = connected(fake("1.10", ALL).0).unwrap();
    assert_eq!(w.hello.version(), Some((1, 10)));
    for id in ["coupled_flight", "manual_motor_refine", "refine"] {
        let f = FEATURES.iter().find(|f| f.id == id).unwrap();
        assert_eq!(w.hello.missing(f), None, "{id}");
    }
    let old = connected(fake("1.9", ALL).0).unwrap();
    let coupled = FEATURES.iter().find(|f| f.id == "coupled_flight").unwrap();
    assert!(old.hello.missing(coupled).unwrap().contains("1.10"));
    let by_hand = FEATURES
        .iter()
        .find(|f| f.id == "manual_motor_refine")
        .unwrap();
    assert_eq!(old.hello.missing(by_hand), None);
    let older = connected(fake("1.8", ALL).0).unwrap();
    assert!(older.hello.missing(by_hand).unwrap().contains("1.9"));

    // The run's package burns in flight on 1.10; an older worker flies the pad curve and says why.
    match coupled::basis(&w, &ff_run()) {
        coupled::Basis::Coupled { motor, inputs } => {
            assert_eq!(motor, "test-motor");
            assert_eq!(
                inputs,
                json!({"oxidizer_mass_kg": 6.5, "nitrogen_to_psig": 700.0, "tank_temperature_c": 18.0})
            );
        }
        other => panic!("{other:?}"),
    }
    match coupled::basis(&old, &ff_run()) {
        coupled::Basis::PadCurve { reason } => assert!(
            reason.contains("pad thrust curve") && reason.contains("1.10"),
            "{reason}"
        ),
        other => panic!("{other:?}"),
    }
    let mut builtin = ff_run();
    builtin["motor_provider"] = json!({"provider": "built-in"});
    match coupled::basis(&w, &builtin) {
        coupled::Basis::PadCurve { reason } => {
            assert!(reason.contains("not a FlightForge motor package"))
        }
        other => panic!("{other:?}"),
    }
    assert!(coupled::checked_values(&json!({"cstar_efficiency": 0.92})).is_ok());
    assert!(coupled::checked_values(&json!({"throat_mm": 30.0})).is_err());
    assert!(coupled::checked_values(&json!({"injector_cd": 0.0})).is_err());
    assert!(coupled::checked_values(&json!({})).is_err());
}

// The serial lock is a std Mutex held for the whole test on purpose: these
// tests share one process-wide slot and must not overlap.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread")]
async fn a_coupled_flight_needs_no_pad_curve_and_keeps_both_impulses() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::contract_fixtures::station(&root.0).await;
    let (conn, calls) = fake("1.10", ALL);
    let worker = Arc::new(connected(conn).unwrap());
    let dir = coupled::flights_dir(&state);
    let doc = json!({"id": "ffflight-1", "run_id": "sim-2", "run_name": "Run B", "created_ms": 1, "state": "running"});
    coupled::save(&dir, &doc).unwrap();
    live::start(
        &progress_id("ffflight-1"),
        live::Source::Flightforge,
        "coupled_flight",
        "Fly Run B",
        None,
        None,
    );
    let craft = checked(true, Some("attached"));
    let (st, w) = (state.clone(), worker.clone());
    tokio::task::spawn_blocking(move || coupled::run_flight(st, w, doc, ff_run(), craft))
        .await
        .unwrap();
    let saved = coupled::load(&dir, "ffflight-1").unwrap();
    assert_eq!(saved["state"], "finished", "{saved}");
    let r = &saved["result"];
    assert_eq!(r["basis"], "coupled");
    assert_eq!(r["coupled"]["converged"], true);
    assert_eq!(r["coupled"]["passes"], 3);
    assert_eq!(r["impulse_ns"], json!(5040.0));
    assert_eq!(r["pad_impulse_ns"], json!(5000.0));
    assert_eq!(r["impulse_gain_percent"], json!(0.8));
    assert!(r["apogee_m"].as_f64().unwrap() > 100.0);
    let calls = calls.lock().unwrap().clone();
    let submit = calls
        .iter()
        .find(|c| c["method"] == "flight.submit")
        .unwrap();
    assert_eq!(submit["params"]["motor"], "test-motor");
    assert_eq!(submit["params"]["nozzle_flow"], "attached");
    assert!(submit["params"].get("motor_file").is_none(), "no pad curve");
    assert!(
        !calls.iter().any(|c| c["method"] == "blob.put"),
        "nothing to upload"
    );
    let ended = live::snapshot()
        .tasks
        .into_iter()
        .find(|t| t.id == progress_id("ffflight-1"))
        .unwrap();
    assert_eq!(ended.result.map(|r| r.kind), Some("ff_flight"));

    // An older worker flies the run's pad curve, uploaded as a motor file, and says so.
    let (conn, calls) = fake("1.8", ALL);
    let old = Arc::new(connected(conn).unwrap());
    let doc = json!({"id": "ffflight-2", "run_id": "sim-2", "run_name": "Run B", "created_ms": 2, "state": "running"});
    coupled::save(&dir, &doc).unwrap();
    live::start(
        &progress_id("ffflight-2"),
        live::Source::Flightforge,
        "coupled_flight",
        "Fly Run B",
        None,
        None,
    );
    let craft = checked(true, None);
    let st = state.clone();
    tokio::task::spawn_blocking(move || coupled::run_flight(st, old, doc, ff_run(), craft))
        .await
        .unwrap();
    let saved = coupled::load(&dir, "ffflight-2").unwrap();
    assert_eq!(saved["result"]["basis"], "pad_curve");
    assert!(
        saved["result"]["basis_reason"]
            .as_str()
            .unwrap()
            .contains("1.10")
    );
    assert!(saved["result"]["coupled"].is_null());
    let calls = calls.lock().unwrap().clone();
    let submit = calls
        .iter()
        .find(|c| c["method"] == "flight.submit")
        .unwrap();
    assert_eq!(submit["params"]["motor_file"]["name"], "motor.csv");
    assert!(submit["params"].get("motor").is_none());
}

// The serial lock is a std Mutex held for the whole test on purpose: these
// tests share one process-wide slot and must not overlap.
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "multi_thread")]
async fn a_motor_burnt_by_hand_passes_only_the_typed_factors() {
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let root = crate::recording_export::tests::TestDirectory::new();
    let state = crate::contract_fixtures::station(&root.0).await;
    let (conn, calls) = fake("1.9", ALL);
    let worker = Arc::new(connected(conn).unwrap());
    let dir = coupled::motor_dir(&state);
    let doc = json!({"id": "motorfit-1", "motor": "test-motor", "values": {"cstar_efficiency": 0.9}, "created_ms": 1, "state": "running"});
    coupled::save(&dir, &doc).unwrap();
    live::start(
        &progress_id("motorfit-1"),
        live::Source::Flightforge,
        "manual_motor_refine",
        "Burn",
        None,
        None,
    );
    let st = state.clone();
    tokio::task::spawn_blocking(move || coupled::run_motor(st, worker, doc))
        .await
        .unwrap();
    let saved = coupled::load(&dir, "motorfit-1").unwrap();
    assert_eq!(saved["state"], "finished", "{saved}");
    assert_eq!(saved["result"]["by_hand"], true);
    assert_eq!(
        saved["result"]["run_inputs"]["cstar_efficiency"],
        json!(0.9)
    );
    let calls = calls.lock().unwrap().clone();
    let adapt = calls.iter().find(|c| c["method"] == "fires.adapt").unwrap();
    assert_eq!(adapt["params"]["values"], json!({"cstar_efficiency": 0.9}));
    assert_eq!(adapt["params"]["motor"], "test-motor");
    assert!(
        adapt["params"].get("factors").is_none(),
        "nothing is fitted"
    );
}

#[test]
fn launch_and_abort_pause_every_task_even_with_simulated_data() {
    use crate::types::NetworkFlightState as N;
    // A real-hardware station with the FlightSim runtime on reads as
    // simulated data; the launch exchange and an abort still get no core,
    // for the live flight as for any other task.
    for live_only in [false, true] {
        for simulated in [false, true] {
            assert_eq!(super::allowance_for(N::Launch, simulated, live_only).0, 0);
            assert_eq!(super::allowance_for(N::Aborted, simulated, live_only).0, 0);
        }
    }
    assert_eq!(
        super::allowance_for(N::Launch, true, true).1,
        Some("The vehicle is launching.")
    );
    // Elsewhere simulated data and the live flight still get their one core.
    for n in [
        N::Startup,
        N::Idle,
        N::Fill,
        N::Armed,
        N::InFlight,
        N::Landed,
    ] {
        assert_eq!(super::allowance_for(n, true, false), (1, None), "{n:?}");
        assert_eq!(super::allowance_for(n, false, true), (1, None), "{n:?}");
    }
    assert_eq!(super::allowance_for(N::Fill, false, false).0, 0);
    assert_eq!(super::allowance_for(N::Idle, false, false), (1, None));
}

/// API 1.21 (`flight_data`): a flight's result adds figures and events, and
/// its track may carry `series` (only in flight.json; task.get leaves it out).
/// The station keeps FlightForge's figures and events as they come, each with
/// its own label, and never the series.
#[test]
fn a_flight_data_result_keeps_new_figures_and_events_and_no_series() {
    let result = json!({
        "flight": {
            "pad": {"lat": 31.0, "lon": -102.0},
            "figures": [
                {"key": "apogee_agl_m", "label": "Apogee above the pad", "value": 3000.0, "unit": "m"},
                {"key": "ground_hit_velocity_m_s", "label": "Ground hit speed", "value": 6.0, "unit": "m/s"},
            ],
            "events": [
                {"name": "ignition", "label": "Ignition", "time_s": 0.0},
                {"name": "liftoff", "label": "Liftoff", "time_s": 0.1},
                {"name": "simulation_end", "label": "Simulation end", "time_s": 120.0},
            ],
            "track": {
                "time_s": [0.0, 10.0, 20.0],
                "east_m": [0.0, 1.0, 2.0],
                "north_m": [0.0, 1.0, 2.0],
                "up_m": [0.0, 600.0, 400.0],
                "series": {"dynamic_pressure_pa": [0.0, 50000.0, null]},
            },
        },
        "model": {"id": "simple", "label": "Simple model", "simulated": true},
    });
    let basis = coupled::Basis::PadCurve {
        reason: "made up".into(),
    };
    let s = coupled::summary(&result, &basis);
    assert_eq!(s["apogee_m"], 600.0);
    assert_eq!(s["figures"], result["flight"]["figures"]);
    assert_eq!(s["events"], result["flight"]["events"]);
    assert!(!s.to_string().contains("dynamic_pressure_pa"), "{s}");
    assert_eq!(s["ground_track"].as_array().map(Vec::len), Some(3));
}

/// The worker of FlightForge dev d0c5bd9 (API 1.21): its station profile's
/// `system.hello` capabilities turn every feature on (docs/flightforge-worker.md,
/// "FlightForge versions").
#[test]
fn an_api_1_21_worker_turns_every_feature_on() {
    const CAPABILITIES: &[&str] = &[
        "blobs",
        "motors",
        "runs",
        "sweeps",
        "ranges",
        "setup",
        "conditions",
        "describe_archive",
        "exports",
        "compare",
        "grain",
        "rockets",
        "flight",
        "tasks",
        "run_bundles",
        "flight_track",
        "flight_simple",
        "flight_data",
        "coupled_flight",
        "motor_details",
        "run_until",
        "data_import",
        "motor_edit",
        "fires",
        "fire_filter",
        "fire_export",
        "fire_bundles",
        "fire_exclude",
        "fire_spectrum",
        "fire_explore",
        "fire_tools",
        "adapt",
        "targets",
        "target_vary",
        "fill_model",
        "openrocket_install",
        "flight_refine",
    ];
    let _turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    set_starter(Some(Arc::new(|| connected(fake("1.21", CAPABILITIES).0))));
    let doc = status_doc();
    assert_eq!(doc["api"], "1.21");
    let features = doc["features"].as_array().unwrap();
    assert_eq!(features.len(), FEATURES.len());
    assert!(features.iter().all(|f| f["available"] == true), "{doc}");
    set_starter(None);
}
