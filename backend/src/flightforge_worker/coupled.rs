//! FlightForge flights of a Simulator run and motor refines by hand
//! (docs/flightforge-worker.md, "Coupled flights" and "Motor by hand").
//!
//! A coupled flight (worker API 1.10, capability `coupled_flight`) burns the
//! run's FlightForge motor package in the air of the heights it flies
//! through: no static-fire run and no pad thrust curve. With an older
//! worker, or a run whose motor is not a FlightForge package, the station
//! flies the run's pad thrust curve instead and says so (`basis`).
//!
//! A motor refine by hand (API 1.9, `fires.adapt` with `values`) burns the
//! motor once with its own values and once with the typed ones, against the
//! newest accepted fire FlightForge holds for it.
use super::refine::{motor_csv, now_ms};
use super::{Worker, put_blob, task_id, track, untrack, wait_task};
use crate::sim_progress::{self, List, ResultRef, Step, TaskState};
use crate::state::AppState;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const FLIGHTS_DIR: &str = "flightforge_flights";
pub(crate) const MOTOR_DIR: &str = "flightforge_motor";
const TASK_LIMIT: Duration = Duration::from_secs(20 * 60);
/// The motor factors `fires.adapt` takes by hand (its API's names) with
/// their labels for people.
pub(crate) const FACTORS: &[(&str, &str)] = &[
    ("injector_cd", "Injector discharge coefficient"),
    ("cstar_efficiency", "C* efficiency"),
    ("regression_scale", "Fuel regression scale"),
    ("vapor_cd_area_mm2", "Vapour flow area (Cd·A, mm²)"),
];
/// Points kept of a coupled flight's curves and track.
const POINTS: usize = 300;

pub(crate) fn flights_dir(state: &AppState) -> PathBuf {
    crate::recording_export::directory(state).join(FLIGHTS_DIR)
}

pub(crate) fn motor_dir(state: &AppState) -> PathBuf {
    crate::recording_export::directory(state).join(MOTOR_DIR)
}

fn valid(id: &str, prefix: &str) -> bool {
    id.starts_with(prefix)
        && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

pub(crate) fn load(dir: &Path, id: &str) -> Option<Value> {
    (valid(id, "ffflight-") || valid(id, "motorfit-"))
        .then(|| crate::sim_runs::store::read_json(&dir.join(format!("{id}.json"))))?
}

pub(crate) fn save(dir: &Path, doc: &Value) -> std::io::Result<()> {
    let id = doc["id"].as_str().unwrap_or_default();
    if !(valid(id, "ffflight-") || valid(id, "motorfit-")) {
        return Err(std::io::Error::other("invalid id"));
    }
    crate::sim_runs::store::write_json(&dir.join(format!("{id}.json")), doc)
}

/// Every record of `dir`, newest first; a record left running by a restart
/// reads (and is saved) as interrupted.
pub(crate) fn list(dir: &Path) -> Vec<Value> {
    let alive: Vec<String> = sim_progress::snapshot()
        .tasks
        .into_iter()
        .filter(|t| !t.state.ended())
        .map(|t| t.id)
        .collect();
    let mut out: Vec<Value> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let mut doc = load(dir, name.strip_suffix(".json")?)?;
            if doc["state"] == "running"
                && !alive.contains(&super::progress_id(doc["id"].as_str().unwrap_or_default()))
            {
                doc["state"] = json!("interrupted");
                doc["error"] = json!("The station restarted while it ran.");
                let _ = save(dir, &doc);
            }
            Some(doc)
        })
        .collect();
    out.sort_by_key(|d| std::cmp::Reverse(d["created_ms"].as_i64().unwrap_or(0)));
    out
}

/// How a run's motor is flown.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Basis {
    /// The FlightForge motor package burnt in flight, with its inputs.
    Coupled { motor: String, inputs: Value },
    /// The run's thrust curve (burnt at the pad's pressure), and why.
    PadCurve { reason: String },
}

/// A run's FlightForge motor package and its inputs, when its motor is one:
/// the fill as `oxidizer_mass_kg`, the supercharge as `nitrogen_to_psig`
/// (both psig above the pad's air) and the tank temperature.
pub(crate) fn package_of(run: &Value) -> Option<(String, Value)> {
    let made = &run["motor_provider"];
    if made["provider"] != crate::motor_provider::FLIGHTFORGE {
        return None;
    }
    let motor = made["motor_file"]["name"]
        .as_str()
        .filter(|m| !m.is_empty())?
        .to_owned();
    let inputs = &run["plan"]["inputs"];
    let mut out = serde_json::Map::new();
    let num = |v: &Value| v.as_f64().filter(|x| x.is_finite());
    if let Some(kg) = num(&inputs["fill_kg"]) {
        out.insert("oxidizer_mass_kg".into(), json!(kg));
    }
    if let Some(psi) = num(&inputs["supercharge_psi"]) {
        out.insert("nitrogen_to_psig".into(), json!(psi));
    }
    if let Some(c) = num(&run["request"]["tank_temp_c"]).or(num(&inputs["tank_temp_c"])) {
        out.insert("tank_temperature_c".into(), json!(c));
    }
    Some((motor, Value::Object(out)))
}

/// The basis a worker and a run allow.
pub(crate) fn basis(worker: &Worker, run: &Value) -> Basis {
    let coupled = super::FEATURES
        .iter()
        .find(|f| f.id == "coupled_flight")
        .expect("known");
    if let Some(why) = worker.hello.missing(coupled) {
        return Basis::PadCurve {
            reason: format!("Flown with the run's pad thrust curve: {why}"),
        };
    }
    match package_of(run) {
        Some((motor, inputs)) => Basis::Coupled { motor, inputs },
        None => Basis::PadCurve {
            reason: "Flown with the run's pad thrust curve: this run's motor is not a FlightForge motor package.".into(),
        },
    }
}

fn thin(v: &Value) -> Value {
    let Some(a) = v.as_array() else {
        return v.clone();
    };
    let step = a.len().div_ceil(POINTS).max(1);
    let mut out: Vec<Value> = a.iter().step_by(step).cloned().collect();
    if a.len() > 1 && (a.len() - 1) % step != 0 {
        out.push(a[a.len() - 1].clone());
    }
    Value::Array(out)
}

fn thin_columns(v: &Value) -> Value {
    match v.as_object() {
        Some(o) => Value::Object(o.iter().map(|(k, c)| (k.clone(), thin(c))).collect()),
        None => Value::Null,
    }
}

/// What the station keeps of a flight's result: the coupling (when coupled),
/// the impulses, the apogee and thinned curves and track.
pub(crate) fn summary(result: &Value, basis: &Basis) -> Value {
    let track = &result["flight"]["track"];
    let alt = track["altitude_agl_m"]
        .as_array()
        .or(track["up_m"].as_array());
    let apogee = alt.and_then(|a| a.iter().filter_map(Value::as_f64).reduce(f64::max));
    let c = &result["coupled"];
    json!({
        "basis": match basis { Basis::Coupled { .. } => "coupled", Basis::PadCurve { .. } => "pad_curve" },
        "basis_reason": match basis { Basis::PadCurve { reason } => Some(reason.clone()), _ => None },
        "apogee_m": apogee,
        "coupled": (!c.is_null()).then(|| json!({
            "passes": c["passes"], "converged": c["converged"], "model": c["model"],
            "last_change_m": c["last_change_m"], "tolerance_m": c["tolerance_m"],
            "nozzle_flow": c["nozzle_flow"], "tries": c["tries"],
        })),
        "impulse_ns": result["impulse_ns"],
        "pad_impulse_ns": result["pad_impulse_ns"],
        "impulse_gain_ns": result["impulse_gain_ns"],
        "impulse_gain_percent": result["impulse_gain_percent"],
        "peak_thrust_n": result["peak_thrust_n"],
        "pad_peak_thrust_n": result["pad_peak_thrust_n"],
        "curves": thin_columns(&result["curves"]),
        "track": {"time_s": thin(&track["time_s"]), "altitude_m": thin(&Value::Array(alt.cloned().unwrap_or_default()))},
        "model": result["model"],
        "warnings": result["warnings"],
        // FlightForge's own Flight numbers, Phases, events and Weather flown.
        "figures": result["flight"]["figures"],
        "phases": result["flight"]["phases"],
        "events": result["flight"]["events"],
        "weather": if result["flight"]["weather"].is_null() { result["weather"].clone() } else { result["flight"]["weather"].clone() },
        "notes": result["notes"],
        "flight_model": result["flight"]["model"],
        "landing": super::flight_form::landing_of(&result["flight"]),
        "ground_track": super::flight_form::ground_track(&result["flight"], POINTS),
        // A target's answer (targets.solve), its tries and limits.
        "answer": result["answer"],
        "limits": result["limits"],
        "tries": result["tries"],
    })
}

/// How a run's motor is flown when the person chose (`coupled`): the
/// package burnt in flight, or the run's pad curve with the reason.
pub(crate) fn basis_for(worker: &Worker, run: &Value, coupled: bool) -> Basis {
    match basis(worker, run) {
        Basis::Coupled { .. } if !coupled => Basis::PadCurve {
            reason:
                "Thrust from Saved run: the run's pad thrust curve, burnt at the pad's pressure."
                    .into(),
        },
        b => b,
    }
}

/// Puts the checked New flight options into the params: the vehicle, rail,
/// weather and wind profile the person chose, and the nozzle flow.
pub(crate) fn with_checked(p: &mut Value, c: &super::flight_form::Checked) {
    p["vehicle"] = c.vehicle.clone();
    p["rail"] = c.rail.clone();
    if let Some(cond) = &c.conditions {
        p["conditions"] = cond.clone();
    }
    if !c.wind_profile.is_empty() {
        p["wind_profile"] = json!(c.wind_profile);
    }
    match &c.nozzle_flow {
        Some(n) if p.get("motor").is_some() => p["nozzle_flow"] = json!(n),
        _ => {
            if let Some(o) = p.as_object_mut() {
                o.remove("nozzle_flow");
            }
        }
    }
}

/// targets.solve params for a target goal: the package, the target, what is
/// solved for, and the run's inputs without the solved quantities.
pub(crate) fn target_params(
    task: &str,
    basis: &Basis,
    c: &super::flight_form::Checked,
    label: &str,
) -> Option<Value> {
    let (
        Basis::Coupled { motor, inputs },
        super::flight_form::Goal::Target {
            apogee_m,
            tolerance_m,
            vary,
        },
    ) = (basis, &c.goal)
    else {
        return None;
    };
    let mut inputs = inputs.clone();
    if let Some(o) = inputs.as_object_mut() {
        if vary != "nitrogen" {
            o.remove("oxidizer_mass_kg");
        }
        if vary != "fill" {
            o.remove("nitrogen_to_psig");
        }
    }
    let mut p = json!({"task": task, "motor": motor, "target_apogee_m": apogee_m, "vary": vary,
        "inputs": inputs, "model": "simple", "label": label});
    if let Some(t) = tolerance_m {
        p["tolerance_m"] = json!(t);
    }
    with_checked(&mut p, c);
    Some(p)
}

/// The flight.submit params for `basis` (`motor_blob` for the pad curve).
pub(crate) fn submit_params(
    task: &str,
    basis: &Basis,
    motor_blob: Option<&str>,
    vehicle: &Value,
    rail: &Value,
    label: &str,
    nozzle_flow: Option<&str>,
) -> Value {
    let mut p =
        json!({"task": task, "vehicle": vehicle, "rail": rail, "model": "simple", "label": label});
    match basis {
        Basis::Coupled { motor, inputs } => {
            p["motor"] = json!(motor);
            p["inputs"] = inputs.clone();
            if let Some(n) = nozzle_flow {
                p["nozzle_flow"] = json!(n);
            }
        }
        Basis::PadCurve { .. } => {
            p["motor_file"] = json!({"blob": motor_blob, "name": "motor.csv"});
        }
    }
    p
}

/// Flies a run through FlightForge (coupled when it can) with the planner's
/// vehicle and rail, on a blocking thread, from the saved running record.
pub(crate) fn run_flight(
    state: Arc<AppState>,
    worker: Arc<Worker>,
    mut doc: Value,
    run: Value,
    checked: super::flight_form::Checked,
) {
    let dir = flights_dir(&state);
    let id = doc["id"].as_str().unwrap_or_default().to_owned();
    let progress = super::progress_id(&id);
    let end = |doc: &mut Value, state: TaskState, why: Option<String>| {
        doc["state"] = json!(match state {
            TaskState::Finished => "finished",
            TaskState::Cancelled => "cancelled",
            TaskState::Interrupted => "interrupted",
            _ => "failed",
        });
        doc["error"] = json!(why);
        doc["ended_ms"] = json!(now_ms());
        let _ = save(&dir, doc);
        let result = (state == TaskState::Finished).then(|| ResultRef {
            kind: "ff_flight",
            id: id.clone(),
        });
        sim_progress::end(&progress, state, why, result);
        sim_progress::bump(List::Runs);
    };
    let basis = basis_for(&worker, &run, checked.coupled);
    let target = matches!(checked.goal, super::flight_form::Goal::Target { .. });
    let blob = match &basis {
        Basis::PadCurve { .. } => {
            let Some(csv) = motor_csv(&run) else {
                return end(
                    &mut doc,
                    TaskState::Failed,
                    Some("This run has no thrust to fly.".into()),
                );
            };
            sim_progress::progress(
                &progress,
                Step::stage("Sending the motor to FlightForge", 0.05),
            );
            match put_blob(&worker, &format!("{id}-motor"), csv.as_bytes()) {
                Ok(b) => Some(b),
                Err(p) => return end(&mut doc, TaskState::Failed, Some(p.text)),
            }
        }
        Basis::Coupled { .. } => None,
    };
    sim_progress::progress(
        &progress,
        Step::stage(
            if target {
                "Finding what reaches the target"
            } else if matches!(basis, Basis::Coupled { .. }) {
                "Burning the motor in flight"
            } else {
                "Flying the pad thrust curve"
            },
            0.1,
        ),
    );
    let task = task_id("cflight");
    doc["task"] = json!(task);
    let _ = save(&dir, &doc);
    let events = worker.conn.watch(&task);
    track(&state, &task, &progress);
    let label = format!(
        "{} (station)",
        doc["run_name"].as_str().unwrap_or("Sim run")
    );
    let (method, params) = match target_params(&task, &basis, &checked, &label) {
        Some(p) => ("targets.solve", p),
        None => {
            let mut p = submit_params(
                &task,
                &basis,
                blob.as_deref(),
                &checked.vehicle,
                &checked.rail,
                &label,
                None,
            );
            with_checked(&mut p, &checked);
            ("flight.submit", p)
        }
    };
    let out = match worker.conn.call(method, params, Duration::from_secs(30)) {
        Ok(_) => {
            let _ = worker
                .conn
                .call("task.watch", json!({"task": task}), Duration::from_secs(30));
            wait_task(&worker, &task, &events, TASK_LIMIT).map_err(|(s, p)| (s, p.text))
        }
        Err(p) => Err((TaskState::Failed, p.text)),
    };
    worker.conn.unwatch(&task);
    untrack(&task);
    match out {
        Ok(result) => {
            doc["result"] = summary(&result, &basis);
            end(&mut doc, TaskState::Finished, None);
        }
        Err((s, why)) => end(&mut doc, s, Some(why)),
    }
}

/// The typed factors, checked: known names, numbers above 0.
pub(crate) fn checked_values(values: &Value) -> Result<Value, String> {
    let o = values.as_object().ok_or("Give the factors by name.")?;
    if o.is_empty() {
        return Err("Give at least one factor.".into());
    }
    for (k, v) in o {
        if !FACTORS.iter().any(|(f, _)| f == k) {
            return Err(format!("{k} is not a motor factor."));
        }
        if !v.as_f64().is_some_and(|x| x.is_finite() && x > 0.0) {
            return Err(format!("{k} must be a number above 0."));
        }
    }
    Ok(values.clone())
}

/// A motor refine by hand (fires.adapt with values), on a blocking thread.
pub(crate) fn run_motor(state: Arc<AppState>, worker: Arc<Worker>, mut doc: Value) {
    let dir = motor_dir(&state);
    let id = doc["id"].as_str().unwrap_or_default().to_owned();
    let progress = super::progress_id(&id);
    sim_progress::progress(&progress, Step::stage("Burning the motor twice", 0.1));
    let task = task_id("adapt");
    doc["task"] = json!(task);
    let _ = save(&dir, &doc);
    let events = worker.conn.watch(&task);
    track(&state, &task, &progress);
    let mut params = json!({"task": task, "motor": doc["motor"], "values": doc["values"], "label": "station: motor by hand"});
    if let Some(f) = doc["fire"].as_str() {
        params["fire"] = json!(f);
    }
    let out = match worker
        .conn
        .call("fires.adapt", params, Duration::from_secs(30))
    {
        Ok(_) => {
            let _ = worker
                .conn
                .call("task.watch", json!({"task": task}), Duration::from_secs(30));
            wait_task(&worker, &task, &events, TASK_LIMIT).map_err(|(s, p)| (s, p.text))
        }
        Err(p) => Err((TaskState::Failed, p.text)),
    };
    worker.conn.unwatch(&task);
    untrack(&task);
    let state_now = match out {
        Ok(r) => {
            doc["result"] = json!({
                "by_hand": r["by_hand"], "comparison": r["comparison"], "factors": r["factors"],
                "curves": thin_columns(&r["curves"]), "run_inputs": r["run_inputs"],
                "conditions": r["conditions"], "warnings": r["warnings"],
            });
            doc["state"] = json!("finished");
            TaskState::Finished
        }
        Err((s, why)) => {
            doc["state"] = json!(if s == TaskState::Cancelled {
                "cancelled"
            } else {
                "failed"
            });
            doc["error"] = json!(why);
            s
        }
    };
    doc["ended_ms"] = json!(now_ms());
    let _ = save(&dir, &doc);
    let result = (state_now == TaskState::Finished).then(|| ResultRef {
        kind: "motor_refine",
        id: id.clone(),
    });
    sim_progress::end(
        &progress,
        state_now,
        doc["error"].as_str().map(str::to_owned),
        result,
    );
    sim_progress::bump(List::Refined);
}
