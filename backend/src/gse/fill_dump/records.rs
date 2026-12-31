//! Saved fill and dump test results (`<data>/fill_dump_tests/<id>.json`) and
//! their routes. Records are written on every state change; the final one
//! holds the plot series. A record still running when the station starts is
//! marked "Interrupted" (the run is never resumed).
use super::*;
use axum::extract::{Path as AxumPath, State as AxumState};
use std::path::{Path, PathBuf};

pub(crate) const DIR: &str = "fill_dump_tests";
const VERSION: u32 = 1;

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/gse/fill-dump-tests", get(list_route))
        .route("/api/gse/fill-dump-tests/{id}", get(detail_route))
}

pub(crate) fn dir(root: &Path) -> PathBuf {
    root.join(DIR)
}

fn secs(from: Option<u64>, to: Option<u64>) -> Option<f64> {
    Some((to?.checked_sub(from?)?) as f64 / 1000.0)
}

/// The fields shared by the live status and the saved record.
fn summary(run: &Run) -> serde_json::Value {
    let c = &run.controller;
    let t = &c.timeline;
    let utc = |v: Option<u64>| v.map(|v| run.utc(v));
    let end = t.ended_ms;
    serde_json::json!({
        "version": VERSION,
        "id": run.id,
        "started_utc_ms": run.started_utc_ms,
        "operator": run.operator,
        "dump_operator": run.dump_operator,
        "relief_opened": run.relief_opened,
        "station_mode": run.mode,
        "target_kg": c.target_kg(),
        "empty_rule": c.rule(),
        "state": c.state(),
        "state_label": c.state().label(),
        "terminal": c.state().terminal(),
        "reason": reason(run),
        "dump_by": c.dump_by(),
        "aborted_from": c.aborted_from(),
        "times_utc_ms": {
            "closed": utc(t.closed_ms),
            "fill_started": utc(t.fill_started_ms),
            "full": utc(t.full_ms),
            "dump": utc(t.dump_ms),
            "abort": utc(t.abort_ms),
            "ended": utc(end),
        },
        "durations_s": {
            "fill": secs(t.fill_started_ms, t.full_ms),
            "hold": secs(t.full_ms, t.dump_ms),
            "dump": secs(t.dump_ms, end),
            "total": secs(Some(t.started_ms), end),
        },
        "mass_kg": {
            "at_fill_start": t.mass_at_fill_start_kg,
            "at_full": t.mass_at_full_kg,
            "at_dump": t.mass_at_dump_kg,
            "peak": t.peak_mass_kg,
            "final": t.final_mass_kg,
        },
        "pressure_psi": {
            "at_full": t.pressure_at_full_psi,
            "peak": t.peak_pressure_psi,
            "final": t.final_pressure_psi,
        },
        // To-do 460 may add a station-wide fill rate for every capture; until
        // then this is the test's own average from start of fill to full.
        "fill_rate_kg_s": c.fill_rate_kg_s(),
        "fill_rate_source": "fill_dump_test_average",
        "dump_rate_kg_s": c.dump_rate_kg_s(),
        "warnings": run.warnings,
        "capture": {"kind": "fill_dump_test", "key": run.id},
        "daq_file": daq_file_name(run.started_utc_ms),
    })
}

/// The saved record: the summary plus the plot series.
#[cfg(test)]
pub(super) fn record(run: &Run) -> serde_json::Value {
    snapshot(run).into_record()
}
/// What a record needs, copied under the GSE lock; serialized outside it.
pub(super) struct Snapshot {
    summary: serde_json::Value,
    series: Vec<gse_sequence::fill_dump::Point>,
}
pub(super) fn snapshot(run: &Run) -> Snapshot {
    Snapshot {
        summary: summary(run),
        series: run.controller.series().to_vec(),
    }
}
impl Snapshot {
    pub(super) fn into_record(self) -> serde_json::Value {
        let mut value = self.summary;
        value["series"] = serde_json::to_value(&self.series).unwrap_or_default();
        value
    }
}
/// The prompt of a run the station restart interrupted: nothing is sent.
pub(crate) const INTERRUPTED_PROMPT: &str = "The station restarted during the test. Dump and Vent were not opened automatically: open Dump and Vent by hand if the tank may hold nitrous.";

/// The run's reason, saying when the station opened Dump and Vent at the end.
fn reason(run: &Run) -> Option<String> {
    let c = &run.controller;
    if run.relief_opened {
        let reason = c
            .reason()
            .unwrap_or(c.state().label())
            .trim_end_matches('.');
        return Some(format!("{reason}. The station opened Dump and Vent once."));
    }
    c.reason().map(str::to_owned)
}

/// Operator prompt for the live card.
fn prompt(run: &Run, now: u64) -> Option<String> {
    let c = &run.controller;
    Some(match c.state() {
        State::Closing => "Closing Dump and Vent; the fill starts once both report closed.".into(),
        State::StartingFill => "Dump and Vent closed. Starting the fill.".into(),
        State::Filling => "Filling to the nitrous target. Pause and Cancel work as usual.".into(),
        State::HoldFull => {
            "Full and holding. Optionally disconnect the fill lines, then press Open Dump and Vent."
                .into()
        }
        State::Dumping | State::AbortedRecording if c.sensor_fault().is_some() => c
            .sensor_fault()
            .map(|fault| fault.text())
            .unwrap_or_default(),
        State::Dumping | State::AbortedRecording if c.drift_prompt() => format!(
            "Pressure zero, mass {:.2} kg: End test?",
            c.last_mass().unwrap_or(f32::NAN)
        ),
        State::Dumping | State::AbortedRecording
            if !c.mass_available() || !c.pressure_available() =>
        {
            "Mass or pressure unavailable: empty is not declared; recording continues.".into()
        }
        State::Dumping | State::AbortedRecording => {
            let held = c.empty_hold_ms(now) / 1000;
            if held > 0 {
                format!(
                    "Inside the empty rule for {held} s of {} s.",
                    c.rule().hold_ms / 1000
                )
            } else {
                "Recording until the tank is empty.".into()
            }
        }
        State::Empty => "Tank empty. Dump and Vent stay open; results saved.".into(),
        _ => return reason(run),
    })
}

/// The live test for the status route.
pub(super) fn live(run: &Run, now: u64) -> serde_json::Value {
    let c = &run.controller;
    let mut value = summary(run);
    value["active"] = serde_json::json!(!c.state().terminal());
    value["state_elapsed_s"] = serde_json::json!(now.saturating_sub(c.state_since_ms()) / 1000);
    value["prompt"] = serde_json::json!(prompt(run, now));
    value["warning"] = serde_json::json!(c.phase_warning());
    value["drift_prompt"] = serde_json::json!(c.drift_prompt());
    value["mass_now_kg"] = serde_json::json!(c.mass_available().then(|| c.last_mass()).flatten());
    value["pressure_now_psi"] =
        serde_json::json!(c.pressure_available().then(|| c.last_pressure()).flatten());
    value["mass_available"] = serde_json::json!(c.mass_available());
    value["pressure_available"] = serde_json::json!(c.pressure_available());
    value["mass_frozen"] = serde_json::json!(c.mass_frozen());
    value["pressure_frozen"] = serde_json::json!(c.pressure_frozen());
    value["sensor_fault"] = serde_json::json!(c.sensor_fault().map(|fault| fault.text()));
    value["empty_hold_s"] = serde_json::json!(c.empty_hold_ms(now) / 1000);
    value
}

/// Newest save number written per record file: a slower earlier write never
/// replaces a later one (else a finished run could stay non-terminal on disk
/// and be marked Interrupted at the next start). Keyed by the file's path, so
/// two data folders (stations in one process, or tests) never mix.
static WRITTEN: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, u64>>> =
    std::sync::Mutex::new(None);
static SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The next save number; taken under the GSE lock with the record it numbers.
pub(super) fn next_save() -> u64 {
    SAVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

pub(super) fn save_async(state: &AppState, (number, record): (u64, serde_json::Value)) {
    let root = dir(&crate::recording_export::directory(state));
    let Some(id) = record["id"].as_str().map(str::to_owned) else {
        return;
    };
    let write = move || {
        let path = root.join(format!("{id}.json"));
        let mut written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
        let newest = written.get_or_insert_with(Default::default);
        if newest.get(&path).is_some_and(|&n| n > number) {
            return;
        }
        newest.insert(path.clone(), number);
        let bytes = serde_json::to_vec_pretty(&record).unwrap_or_default();
        if let Err(error) = crate::recording_store::write_atomic(&path, &bytes) {
            log::warn!("fill and dump test record {id} was not saved: {error}");
        }
    };
    #[cfg(test)]
    write();
    #[cfg(not(test))]
    std::thread::spawn(write);
}

/// Records left running by a previous station process become Interrupted.
pub(super) fn mark_interrupted_once(state: &AppState) {
    static DONE: std::sync::Once = std::sync::Once::new();
    DONE.call_once(|| mark_interrupted(&dir(&crate::recording_export::directory(state)), None));
}
pub(super) fn mark_interrupted(dir: &Path, keep: Option<&str>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let Some(mut value) = read_record(&path) else {
            continue;
        };
        if value["terminal"].as_bool() == Some(true) || value["id"].as_str() == keep {
            continue;
        }
        value["state"] = serde_json::json!(State::Interrupted);
        value["state_label"] = serde_json::json!(State::Interrupted.label());
        value["terminal"] = serde_json::json!(true);
        value["reason"] = serde_json::json!(INTERRUPTED_PROMPT);
        value["prompt"] = serde_json::json!(INTERRUPTED_PROMPT);
        let bytes = serde_json::to_vec_pretty(&value).unwrap_or_default();
        let _ = crate::recording_store::write_atomic(&path, &bytes);
    }
}
fn read_record(path: &Path) -> Option<serde_json::Value> {
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (value["version"].as_u64() == Some(VERSION as u64) && value["id"].is_string()).then_some(value)
}
fn safe_id(id: &str) -> bool {
    id.starts_with("fill_dump_")
        && id.len() <= 40
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// At most `PREVIEW_POINTS` `[t_s, mass_kg]` pairs spread over the series,
/// for the result card's small chart.
const PREVIEW_POINTS: usize = 60;
pub(crate) fn preview(series: Option<&serde_json::Value>) -> serde_json::Value {
    let points: Vec<[f64; 2]> = series
        .and_then(|s| s.as_array())
        .into_iter()
        .flatten()
        .filter_map(|p| Some([p["t_s"].as_f64()?, p["mass_kg"].as_f64()?]))
        .collect();
    let step = points.len().div_ceil(PREVIEW_POINTS - 1).max(1);
    let mut out: Vec<[f64; 2]> = points.iter().step_by(step).copied().collect();
    if let Some(last) = points.last()
        && out.last() != Some(last)
    {
        out.push(*last);
    }
    serde_json::json!(out)
}

/// Every saved test, newest first, without the series (with `preview`).
pub(crate) fn list(dir: &Path) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| read_record(&e.path()))
        .map(|mut v| {
            if let Some(map) = v.as_object_mut() {
                let series = map.remove("series");
                map.insert("preview".into(), preview(series.as_ref()));
            }
            v
        })
        .collect();
    out.sort_by_key(|v| std::cmp::Reverse(v["started_utc_ms"].as_i64().unwrap_or(0)));
    out
}

/// The capture of test `id` and its board files: recording id, DAQ cut-out
/// and HTFP (or other board) files, each with its download path.
pub(crate) fn links(root: &Path, id: &str, daq_file: &str) -> serde_json::Value {
    let events = crate::recording_store::events_dir(root)
        .join(crate::recording_store::EventKind::FillDumpTest.id());
    let manifest = std::fs::read_dir(events)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| crate::recording_store::read_manifest(&e.path()))
        .find(|m| m.details["fill_dump_test_id"].as_str() == Some(id));
    let daq_job = crate::sd_download::leadup::load(root)
        .into_iter()
        .find(|j| j.launch_file == daq_file);
    let daq_status = daq_job
        .as_ref()
        .map(|j| serde_json::json!({"phase": j.phase, "message": j.message, "done": j.done}));
    let Some(manifest) = manifest else {
        return serde_json::json!({
            "recording_id": null,
            "capture_status": "recording or not saved yet",
            "board_files": [],
            "daq": daq_status,
        });
    };
    let board_files: Vec<serde_json::Value> = manifest
        .board_sd
        .iter()
        .map(|e| {
            serde_json::json!({
                "board": e.board,
                "file": e.file,
                "rows": e.rows,
                "bytes": e.bytes,
                "url": format!("/api/recordings/{}/board_sd/{}/{}", manifest.id, e.board, e.file),
            })
        })
        .collect();
    serde_json::json!({
        "recording_id": manifest.id,
        "recording_url": format!("/api/recordings/{}/file", manifest.id),
        "capture_status": "saved",
        "board_files": board_files,
        "daq": daq_status,
    })
}

async fn list_route(AxumState(state): AxumState<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(e) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return e;
    }
    let dir = dir(&crate::recording_export::directory(&state));
    let tests = tokio::task::spawn_blocking(move || list(&dir))
        .await
        .unwrap_or_default();
    Json(serde_json::json!({"version": VERSION, "tests": tests})).into_response()
}

async fn detail_route(
    AxumState(state): AxumState<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(e) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return e;
    }
    if !safe_id(&id) {
        return (StatusCode::BAD_REQUEST, "Unknown test id").into_response();
    }
    let root = crate::recording_export::directory(&state);
    let result = tokio::task::spawn_blocking(move || {
        let mut value = read_record(&dir(&root).join(format!("{id}.json")))?;
        let daq = value["daq_file"].as_str().unwrap_or_default().to_owned();
        value["links"] = links(&root, &id, &daq);
        Some(value)
    })
    .await
    .ok()
    .flatten();
    match result {
        Some(value) => Json(value).into_response(),
        None => (StatusCode::NOT_FOUND, "No such fill and dump test").into_response(),
    }
}
