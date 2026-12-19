//! Refine: a station recording of a flight and a Simulator run, fitted with
//! FlightForge's simple flight model (`flights.refine`, worker API 1.8), or
//! flown with values the user chooses. The refined values the user keeps are
//! labelled "refined" and read through [`refined_values`] (for the live
//! prediction to use later; nothing reads them into a plan by itself).
//!
//! Records live in `<data>/flightforge_refine/`: one `<id>.json` per refine
//! and `refined.json` for the values in use. Nothing here changes the
//! planner, the fill targets or any board.
use super::coupled::Basis;
use super::{Worker, progress_id, put_blob, task_id, track, untrack, wait_task};
use crate::sim_progress::{self, List, ResultRef, Step, TaskState};
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub(crate) const DIR: &str = "flightforge_refine";
const REFINED_FILE: &str = "refined.json";
pub(crate) const REFINED_LABEL: &str = "refined";
/// The longest a FlightForge task may take before the station cancels it.
const TASK_LIMIT: Duration = Duration::from_secs(15 * 60);
/// Limits of the manual values (FlightForge's cd_scale bounds).
pub(crate) const CD_SCALE: [f64; 2] = [0.2, 5.0];
pub(crate) const DRY_MASS_KG: [f64; 2] = [0.5, 500.0];
/// Points kept of a manual flight's comparison curve.
const CURVE_POINTS: usize = 300;

pub(crate) fn dir(state: &AppState) -> PathBuf {
    crate::recording_export::directory(state).join(DIR)
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.starts_with("refine-")
        && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn path_of(dir: &Path, id: &str) -> Option<PathBuf> {
    valid_id(id).then(|| dir.join(format!("{id}.json")))
}

pub(crate) fn load(dir: &Path, id: &str) -> Option<Value> {
    crate::sim_runs::store::read_json(&path_of(dir, id)?)
}

/// A record as served: settled first (see [`settle`]).
pub(crate) fn get(dir: &Path, id: &str) -> Option<Value> {
    load(dir, id).map(|d| settle(dir, d))
}

pub(crate) fn save(dir: &Path, doc: &Value) -> std::io::Result<()> {
    let id = doc["id"].as_str().unwrap_or_default();
    let path = path_of(dir, id).ok_or_else(|| std::io::Error::other("invalid refine id"))?;
    crate::sim_runs::store::write_json(&path, doc)
}

/// A record left running by a restart reads (and is saved) as interrupted.
pub(crate) fn settle(dir: &Path, mut doc: Value) -> Value {
    if doc["state"] != "running" {
        return doc;
    }
    let progress = super::progress_id(doc["id"].as_str().unwrap_or_default());
    let alive = sim_progress::snapshot()
        .tasks
        .iter()
        .any(|t| t.id == progress && !t.state.ended());
    if !alive {
        doc["state"] = json!("interrupted");
        doc["error"] = json!("The station restarted while it ran.");
        let _ = save(dir, &doc);
    }
    doc
}

/// Every refine, newest first, without its curves.
pub(crate) fn list(dir: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".json")?;
            let mut doc = settle(dir, load(dir, id)?);
            if let Some(r) = doc.get_mut("result").and_then(|r| r.as_object_mut()) {
                r.remove("curves");
            }
            if let Some(m) = doc.get_mut("manual").and_then(|m| m.as_array_mut()) {
                for f in m {
                    if let Some(o) = f.as_object_mut() {
                        o.remove("curve");
                    }
                }
            }
            Some(doc)
        })
        .collect();
    out.sort_by_key(|d| std::cmp::Reverse(d["created_ms"].as_i64().unwrap_or(0)));
    out
}

/// The refined values in use, labelled "refined".
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Refined {
    pub label: String,
    pub cd_scale: Option<f64>,
    pub dry_mass_kg: Option<f64>,
    pub cd_scale_sigma: Option<f64>,
    pub dry_mass_sigma_kg: Option<f64>,
    /// The refine they came from and how (`fit` or `manual`).
    pub refine_id: String,
    pub method: String,
    pub recording_id: String,
    pub set_ms: i64,
    pub by: Option<String>,
}

/// The refined values in use, when the user kept some. For the live
/// prediction: they are labelled [`REFINED_LABEL`] wherever they are shown.
pub(crate) fn refined_values(state: &AppState) -> Option<Refined> {
    read_refined(&dir(state))
}

pub(crate) fn read_refined(dir: &Path) -> Option<Refined> {
    crate::sim_runs::store::read_json::<Refined>(&dir.join(REFINED_FILE))
        .filter(|r| r.label == REFINED_LABEL && (r.cd_scale.is_some() || r.dry_mass_kg.is_some()))
}

pub(crate) fn write_refined(dir: &Path, r: &Refined) -> std::io::Result<()> {
    crate::sim_runs::store::write_json(&dir.join(REFINED_FILE), r)
}

pub(crate) fn clear_refined(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(dir.join(REFINED_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// A run's thrust as the motor file FlightForge flies (CSV time_s,thrust_n).
pub(crate) fn motor_csv(run: &Value) -> Option<String> {
    let s = &run["result"]["series"];
    let t = s["t_s"].as_array()?;
    let f = s["thrust_n"].as_array()?;
    let mut out = String::from("time_s,thrust_n\n");
    let mut rows = 0;
    for (t, f) in t.iter().zip(f) {
        let (Some(t), Some(f)) = (t.as_f64(), f.as_f64()) else {
            continue;
        };
        if t.is_finite() && f.is_finite() {
            out.push_str(&format!("{t:.4},{:.2}\n", f.max(0.0)));
            rows += 1;
        }
    }
    (rows >= 2
        && s["thrust_n"]
            .as_array()?
            .iter()
            .any(|v| v.as_f64().is_some_and(|f| f > 0.0)))
    .then_some(out)
}

/// A recorded flight's altitude as FlightForge's CSV (time_s,altitude_m).
pub(crate) fn recording_csv(curve: &[[f64; 2]]) -> Option<String> {
    let mut out = String::from("time_s,altitude_m\n");
    let mut rows = 0;
    for p in curve
        .iter()
        .filter(|p| p[0].is_finite() && p[1].is_finite())
    {
        out.push_str(&format!("{:.3},{:.2}\n", p[0], p[1]));
        rows += 1;
    }
    (rows >= 10).then_some(out)
}

/// The vehicle and rail FlightForge's simple model flies: the planner's,
/// with `over` (cd_scale, dry_mass_kg) when given.
pub(crate) fn vehicle_of(
    state: &AppState,
    over: (Option<f64>, Option<f64>),
) -> Result<(Value, Value), String> {
    let p = crate::apogee_planner::compute::prepare_without_motor(state).map_err(|(_, why)| why)?;
    let cfg = &p.input.cfg;
    let vehicle = json!({
        "dry_mass_kg": over.1.unwrap_or(cfg.vehicle.dry_mass_kg),
        "diameter_m": cfg.vehicle.diameter_m,
        "cd_scale": over.0.unwrap_or(cfg.aero.cd_scale).clamp(CD_SCALE[0], CD_SCALE[1]),
    });
    let rail = json!({
        "length_m": cfg.launch.rail_length_m,
        "angle_deg": cfg.launch.tilt_deg,
        "azimuth_deg": cfg.launch.azimuth_deg,
    });
    Ok((vehicle, rail))
}

/// What a refine needs from the station before it asks FlightForge.
pub(crate) struct Inputs {
    pub motor_csv: String,
    pub recording_csv: String,
    pub measured: Vec<[f64; 2]>,
    pub vehicle: Value,
    pub rail: Value,
    /// The run's whole document (its FlightForge motor package, if any).
    pub run: Value,
}

fn fail(dir: &Path, doc: &mut Value, task: &str, state: TaskState, why: &str) {
    doc["state"] = json!(match state {
        TaskState::Cancelled => "cancelled",
        TaskState::Interrupted => "interrupted",
        _ => "failed",
    });
    doc["error"] = json!(why);
    doc["ended_ms"] = json!(now_ms());
    let _ = save(dir, doc);
    sim_progress::end(task, state, Some(why.to_owned()), None);
    sim_progress::bump(List::Refined);
}

pub(crate) fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

/// Flies the run's motor with `vehicle` (flight.submit, simple model, coupled
/// when it can) and returns (FlightForge flight task, its result).
#[allow(clippy::too_many_arguments)]
fn fly(
    state: &Arc<AppState>,
    worker: &Worker,
    progress: &str,
    basis: &Basis,
    motor_blob: Option<&str>,
    inputs: &Inputs,
    vehicle: &Value,
    label: &str,
) -> Result<(String, Value), (TaskState, String)> {
    let task = task_id("flight");
    let events = worker.conn.watch(&task);
    track(state, &task, progress);
    let submitted = worker.conn.call(
        "flight.submit",
        super::coupled::submit_params(&task, basis, motor_blob, vehicle, &inputs.rail, label, None),
        Duration::from_secs(30),
    );
    let out = match submitted {
        Ok(_) => {
            let _ = worker
                .conn
                .call("task.watch", json!({"task": task}), Duration::from_secs(30));
            wait_task(worker, &task, &events, TASK_LIMIT).map_err(|(s, p)| (s, p.text))
        }
        Err(p) => Err((TaskState::Failed, p.text)),
    };
    worker.conn.unwatch(&task);
    untrack(&task);
    out.map(|r| (task, r))
}

/// The refine itself, on a blocking thread, from its saved running record.
pub(crate) fn run_fit(state: Arc<AppState>, worker: Arc<Worker>, mut doc: Value, inputs: Inputs) {
    let dir = dir(&state);
    let id = doc["id"].as_str().unwrap_or_default().to_owned();
    let progress = progress_id(&id);
    sim_progress::progress(
        &progress,
        Step::stage("Sending the files to FlightForge", 0.05),
    );
    let basis = basis_of(&worker, &inputs, &mut doc);
    let motor_blob = match &basis {
        Basis::PadCurve { .. } => {
            match put_blob(&worker, &format!("{id}-motor"), inputs.motor_csv.as_bytes()) {
                Ok(b) => Some(b),
                Err(p) => return fail(&dir, &mut doc, &progress, TaskState::Failed, &p.text),
            }
        }
        Basis::Coupled { .. } => None,
    };
    let rec_blob = match put_blob(
        &worker,
        &format!("{id}-rec"),
        inputs.recording_csv.as_bytes(),
    ) {
        Ok(b) => b,
        Err(p) => return fail(&dir, &mut doc, &progress, TaskState::Failed, &p.text),
    };
    sim_progress::progress(&progress, Step::stage("Flying the run's motor", 0.1));
    let label = format!(
        "{} (station refine)",
        doc["run_name"].as_str().unwrap_or("Sim run")
    );
    let (flight_task, _) = match fly(
        &state,
        &worker,
        &progress,
        &basis,
        motor_blob.as_deref(),
        &inputs,
        &inputs.vehicle,
        &label,
    ) {
        Ok(f) => f,
        Err((s, why)) => return fail(&dir, &mut doc, &progress, s, &why),
    };
    doc["flight_task"] = json!(flight_task);
    sim_progress::progress(&progress, Step::stage("Fitting to the recording", 0.3));
    let task = task_id("refine");
    doc["task"] = json!(task);
    let _ = save(&dir, &doc);
    let events = worker.conn.watch(&task);
    track(&state, &task, &progress);
    let submitted = worker.conn.call(
        "flights.refine",
        json!({"task": task, "flight": flight_task,
               "recording": {"blob": rec_blob, "name": "recording.csv"},
               "fit": doc["fit"], "label": doc["label"]}),
        Duration::from_secs(30),
    );
    let out = match submitted {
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
            doc["state"] = json!("finished");
            doc["ended_ms"] = json!(now_ms());
            doc["result"] = summary(&result);
            let _ = save(&dir, &doc);
            sim_progress::end(
                &progress,
                TaskState::Finished,
                None,
                Some(ResultRef {
                    kind: "refine",
                    id: id.clone(),
                }),
            );
            sim_progress::bump(List::Refined);
        }
        Err((s, why)) => fail(&dir, &mut doc, &progress, s, &why),
    }
}

/// How the refine's flight burns the motor, noted in the record.
fn basis_of(worker: &Worker, inputs: &Inputs, doc: &mut Value) -> Basis {
    let b = super::coupled::basis(worker, &inputs.run);
    match &b {
        Basis::Coupled { .. } => {
            doc["basis"] = json!("coupled");
            doc["basis_reason"] = Value::Null;
        }
        Basis::PadCurve { reason } => {
            doc["basis"] = json!("pad_curve");
            doc["basis_reason"] = json!(reason);
        }
    }
    b
}

/// What the station keeps of FlightForge's refine result.
pub(crate) fn summary(r: &Value) -> Value {
    let fitted = |k: &str| {
        let f = &r["fitted"][k];
        (!f.is_null()).then(|| {
            json!({"value": f["value"], "sigma": f["sigma"], "start": f["start"], "at_limit": f["at_limit"]})
        })
    };
    let q = &r["quality"];
    json!({
        "fitted": {"cd_scale": fitted("cd_scale"), "dry_mass_kg": fitted("dry_mass_kg")},
        "correlation": r["correlation"],
        "quality": {
            "rms_before_m": q["rms_before_m"], "rms_after_m": q["rms_after_m"],
            "max_abs_residual_m": q["max_abs_residual_m"], "points": q["points"],
            "window_s": q["window_s"], "apogee": q["apogee"], "apogee_time_s": q["apogee_time_s"],
            "max_speed_m_s": q["max_speed_m_s"],
        },
        "curves": r["curves"],
        "warnings": r["warnings"],
    })
}

/// A simulated altitude track `[t, m]` (FlightForge `flight.track`).
pub(crate) fn track_of(result: &Value) -> Vec<[f64; 2]> {
    let tr = &result["flight"]["track"];
    let t = tr["time_s"].as_array().cloned().unwrap_or_default();
    let h = tr["altitude_agl_m"]
        .as_array()
        .or(tr["up_m"].as_array())
        .cloned()
        .unwrap_or_default();
    t.iter()
        .zip(h.iter())
        .filter_map(|(t, h)| Some([t.as_f64()?, h.as_f64()?]))
        .filter(|p| p[0].is_finite() && p[1].is_finite())
        .collect()
}

fn interp(curve: &[[f64; 2]], t: f64) -> Option<f64> {
    let i = curve.partition_point(|p| p[0] < t);
    if i == 0 || i >= curve.len() {
        return (i < curve.len() && (curve[i][0] - t).abs() < 1e-9).then(|| curve[i][1]);
    }
    let (a, b) = (curve[i - 1], curve[i]);
    let span = b[0] - a[0];
    Some(if span <= 0.0 {
        b[1]
    } else {
        a[1] + (b[1] - a[1]) * (t - a[0]) / span
    })
}

fn first_passing(curve: &[[f64; 2]], h: f64) -> Option<f64> {
    curve
        .windows(2)
        .find(|w| w[0][1] < h && w[1][1] >= h)
        .map(|w| {
            let (a, b) = (w[0], w[1]);
            a[0] + (h - a[1]) * (b[0] - a[0]) / (b[1] - a[1])
        })
}

/// How well a simulated track matches the measured altitude: lined up where
/// both pass max(10 m, 3 % of the measured apogee) as FlightForge does, the
/// pad level (median before that) taken off; RMS over the climb.
pub(crate) fn compare(measured: &[[f64; 2]], sim: &[[f64; 2]]) -> Option<Value> {
    if measured.len() < 10 || sim.len() < 2 {
        return None;
    }
    let (apogee_i, _) = measured
        .iter()
        .enumerate()
        .max_by(|a, b| a.1[1].total_cmp(&b.1[1]))?;
    let mut pre: Vec<f64> = measured[..apogee_i.max(1)].iter().map(|p| p[1]).collect();
    pre.sort_by(f64::total_cmp);
    // The pad level: the 5th percentile before apogee (robust to spikes).
    let pad = pre[pre.len() / 20];
    let m: Vec<[f64; 2]> = measured.iter().map(|p| [p[0], p[1] - pad]).collect();
    let apogee = m[apogee_i][1];
    let h = (0.03 * apogee).max(10.0);
    let (tm, ts) = (first_passing(&m, h)?, first_passing(sim, h)?);
    let shift = ts - tm;
    let aligned: Vec<[f64; 2]> = m.iter().map(|p| [p[0] + shift, p[1]]).collect();
    let window = (ts, m[apogee_i][0] + shift);
    let residuals: Vec<f64> = aligned
        .iter()
        .filter(|p| p[0] >= window.0 && p[0] <= window.1)
        .filter_map(|p| Some(interp(sim, p[0])? - p[1]))
        .collect();
    if residuals.is_empty() {
        return None;
    }
    let rms = (residuals.iter().map(|r| r * r).sum::<f64>() / residuals.len() as f64).sqrt();
    let sim_apogee = sim.iter().map(|p| p[1]).fold(f64::NAN, f64::max);
    let step = aligned.len().div_ceil(CURVE_POINTS).max(1);
    let picks: Vec<&[f64; 2]> = aligned.iter().step_by(step).collect();
    Some(json!({
        "rms_m": rms,
        "apogee_m": sim_apogee,
        "measured_apogee_m": apogee,
        "window_s": [window.0, window.1],
        "curve": {
            "time_s": picks.iter().map(|p| p[0]).collect::<Vec<_>>(),
            "measured_m": picks.iter().map(|p| p[1]).collect::<Vec<_>>(),
            "sim_m": picks.iter().map(|p| interp(sim, p[0])).collect::<Vec<_>>(),
        },
    }))
}

/// A manual try: the run's motor flown with the chosen values, compared
/// with the recording here. Appended to the refine's `manual` list.
pub(crate) fn run_manual(
    state: Arc<AppState>,
    worker: Arc<Worker>,
    mut doc: Value,
    inputs: Inputs,
    values: (Option<f64>, Option<f64>),
    progress: String,
) {
    let dir = dir(&state);
    let id = doc["id"].as_str().unwrap_or_default().to_owned();
    sim_progress::progress(
        &progress,
        Step::stage("Sending the motor to FlightForge", 0.05),
    );
    let basis = super::coupled::basis(&worker, &inputs.run);
    let motor_blob = match &basis {
        Basis::PadCurve { .. } => {
            match put_blob(&worker, &format!("{id}-motor"), inputs.motor_csv.as_bytes()) {
                Ok(b) => Some(b),
                Err(p) => {
                    sim_progress::end(&progress, TaskState::Failed, Some(p.text), None);
                    return;
                }
            }
        }
        Basis::Coupled { .. } => None,
    };
    let mut vehicle = inputs.vehicle.clone();
    if let Some(c) = values.0 {
        vehicle["cd_scale"] = json!(c);
    }
    if let Some(m) = values.1 {
        vehicle["dry_mass_kg"] = json!(m);
    }
    sim_progress::progress(&progress, Step::stage("Flying the chosen values", 0.2));
    let label = format!(
        "{} (manual refine)",
        doc["run_name"].as_str().unwrap_or("Sim run")
    );
    match fly(
        &state,
        &worker,
        &progress,
        &basis,
        motor_blob.as_deref(),
        &inputs,
        &vehicle,
        &label,
    ) {
        Ok((_, result)) => {
            let track = track_of(&result);
            let Some(mut cmp) = compare(&inputs.measured, &track) else {
                sim_progress::end(
                    &progress,
                    TaskState::Failed,
                    Some("The flight and the recording do not overlap enough to compare.".into()),
                    None,
                );
                return;
            };
            cmp["basis"] = json!(if matches!(basis, Basis::Coupled { .. }) {
                "coupled"
            } else {
                "pad_curve"
            });
            cmp["cd_scale"] = vehicle["cd_scale"].clone();
            cmp["dry_mass_kg"] = vehicle["dry_mass_kg"].clone();
            cmp["at_ms"] = json!(now_ms());
            // Read again: a fit may have saved the record meanwhile.
            if let Some(fresh) = load(&dir, &id) {
                doc = fresh;
            }
            let mut manual = doc["manual"].as_array().cloned().unwrap_or_default();
            manual.push(cmp);
            let keep = manual.len().saturating_sub(10);
            doc["manual"] = json!(manual[keep..]);
            let _ = save(&dir, &doc);
            sim_progress::end(
                &progress,
                TaskState::Finished,
                None,
                Some(ResultRef { kind: "refine", id }),
            );
            sim_progress::bump(List::Refined);
        }
        Err((s, why)) => sim_progress::end(&progress, s, Some(why), None),
    }
}
