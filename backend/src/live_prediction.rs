//! The live predictor (docs/live-prediction.md): a background station task
//! that runs the flight predictor crate (shared/flight_predictor) on the
//! station's live data and keeps a run history.
//!
//! - `pre_fill_targets`: the fill mass and pressure targets for the target
//!   apogee, re-run when its inputs change (debounced), not continuously.
//! - `post_fill_estimate`: the apogee the loaded fill gives (mass, tank
//!   pressure), re-run while those values change before the fire (rate-limited).
//! - `in_flight`: the predicted path ahead of the rocket, per rocket fix,
//!   coalesced (always from the newest fix; never queued).
//! - `post_landing`: where the rocket is: its fresh GPS fix, else a
//!   surface-wind drift from the last good fix.
//!
//! Advisory only: it reads telemetry and settings, writes only its own history
//! file, and never changes the station mode, an output, a setting, a fill
//! target or a command. Its results are predictions, never simulated data.
use crate::apogee_planner as planner;
use crate::auth::Permission;
use crate::state::AppState;
use crate::types::{FlightState, TelemetryRow};
use axum::{
    Json, Router,
    extract::{Path as UrlPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use flight_predictor::inflight::{self, Predictor};
use flight_predictor::predict::{self, Recovery, Stage};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

mod inputs;
#[cfg(test)]
mod tests;
pub(crate) use inputs::Live;

/// Map layer ids (the UI's map layers toggles).
pub(crate) const LAYER_LANDING_AREA: &str = "landing_area";
pub(crate) const LAYER_PREDICTED_PATH: &str = "predicted_path";
const DIR: &str = "live_prediction";
const HISTORY_FILE: &str = "history.jsonl";
const HISTORY_MEMORY: usize = 200;
const HISTORY_FILE_MAX: usize = 2_000;
/// Ground stages: checked this often; a run at most this often.
const GROUND_TICK: Duration = Duration::from_secs(5);
const TARGETS_MIN_GAP_MS: i64 = 30_000;
const TARGETS_REFRESH_MS: i64 = 15 * 60_000;
const ESTIMATE_MIN_GAP_MS: i64 = 10_000;
/// A loaded fill this small is no fill.
const MIN_FILL_KG: f64 = 0.2;
/// The estimate re-runs when the fill or tank pressure moved this much.
const FILL_STEP_KG: f64 = 0.05;
const PSI_STEP: f64 = 10.0;
/// In flight: a history record every this many path updates; post landing every this long.
const PATH_RECORD_EVERY: u64 = 20;
const LANDING_RECORD_MS: i64 = 5 * 60_000;
/// The forecast is refreshed (when the administrator enabled online weather) once older than this,
/// with this back-off after a failure.
const WEATHER_REFRESH_MS: i64 = 15 * 60_000;
const WEATHER_RETRY_MS: i64 = 30 * 60_000;

#[derive(Default)]
struct Inner {
    dir: Option<PathBuf>,
    tank_psi: Option<(f64, i64)>,
    history: VecDeque<Value>,
    targets: Option<Value>,
    targets_key: Option<String>,
    targets_ms: i64,
    estimate: Option<Value>,
    estimate_at: Option<(f64, f64)>,
    estimate_ms: i64,
    path: Option<Value>,
    path_seq: u64,
    predictor: Option<Predictor>,
    landing: Option<Value>,
    landing_source: Option<String>,
    landing_recorded_ms: i64,
    flight_id: Option<String>,
    /// A rocket fix arrived since the path was last computed.
    fix_pending: bool,
}

fn rt() -> &'static Mutex<Inner> {
    static RT: OnceLock<Mutex<Inner>> = OnceLock::new();
    RT.get_or_init(|| Mutex::new(Inner::default()))
}

fn wake() -> &'static tokio::sync::Notify {
    static N: OnceLock<tokio::sync::Notify> = OnceLock::new();
    N.get_or_init(tokio::sync::Notify::new)
}

fn now_ms() -> i64 {
    crate::telemetry_task::get_current_timestamp_ms() as i64
}

/// Reads the stored history (the newest records).
pub(crate) fn load(dir: PathBuf) {
    let path = dir.join(DIR).join(HISTORY_FILE);
    let mut inner = rt().lock().unwrap();
    inner.history = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|r| summary(&r))
        .collect();
    while inner.history.len() > HISTORY_MEMORY {
        inner.history.pop_front();
    }
    inner.dir = Some(dir);
}

/// Every received telemetry row (state::cache_recent_telemetry): the tank
/// pressure, and a wake-up for the path predictor on a rocket position.
pub(crate) fn observe_row(row: &TelemetryRow) {
    if row.data_type == crate::telemetry_schema::OX_TANK_PRESSURE {
        if let Some(p) = row
            .values
            .first()
            .copied()
            .flatten()
            .filter(|p| p.is_finite())
        {
            rt().lock().unwrap().tank_psi = Some((f64::from(p), now_ms()));
        }
    } else if rocket_gps_row(row) {
        rt().lock().unwrap().fix_pending = true;
        wake().notify_one();
    }
}

/// The rocket position rows (one place: a new GNSS type is one more entry).
/// The fixes themselves come from the loss-of-signal module's parser
/// (`los_predict::rocket_fixes`); without a GNSS velocity the velocity is
/// differenced from the fixes ([`sample_from`]).
pub(crate) const ROCKET_GPS_TYPES: [&str; 1] = ["GPS_DATA"];

fn rocket_gps_row(row: &TelemetryRow) -> bool {
    matches!(row.sender_id.as_str(), "FC" | "RF")
        && ROCKET_GPS_TYPES.contains(&row.data_type.as_str())
}

fn flight_state(state: &AppState) -> FlightState {
    state.local_flight_state_snapshot()
}

fn pre_fill(s: FlightState) -> bool {
    matches!(
        s,
        FlightState::Startup
            | FlightState::Idle
            | FlightState::PreFill
            | FlightState::FillTest
            | FlightState::NitrogenFill
    )
}

fn post_landing(s: FlightState) -> bool {
    matches!(s, FlightState::Landed | FlightState::Recovery)
}

fn record_id(stage: Stage, now: i64, seq: u64) -> String {
    let stage = serde_json::to_value(stage)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    format!("lp-{now}-{stage}-{seq}")
}

/// A history record: stage, time, flight, model version, inputs and outputs.
fn record(
    stage: Stage,
    seq: Option<u64>,
    now: i64,
    flight_id: Option<String>,
    model: &predict::Model,
    inputs: Value,
    output: Value,
) -> Value {
    json!({
        "id": record_id(stage, now, seq.unwrap_or(0)), "stage": stage, "seq": seq, "created_ms": now,
        "flight_id": flight_id, "model_version": model.version, "model_source": model.source,
        "predicted": true, "label": predict::LABEL, "inputs": inputs, "output": output,
    })
}

/// The list entry of a record (no inputs, no path).
fn summary(r: &Value) -> Value {
    let o = &r["output"];
    let headline = match r["stage"].as_str() {
        Some("pre_fill_targets") => {
            json!({"fill_mass_kg": o["targets"]["fill_mass_kg"], "pressure_psi": o["targets"]["pressure_psi"], "apogee_m": o["targets"]["flight"]["apogee_m"], "target_apogee_m": o["targets"]["target_apogee_m"]})
        }
        Some("post_fill_estimate") => {
            json!({"fill_kg": o["current_fill"]["fill_kg"], "apogee_m": o["current_fill"]["apogee_m"]})
        }
        Some("in_flight") => json!({"apogee_m_agl": o["apogee_m_agl"], "landing": o["landing"]}),
        _ => {
            json!({"source": o["landing_area"]["source"], "source_label": o["landing_area"]["source_label"]})
        }
    };
    json!({"id": r["id"], "stage": r["stage"], "seq": r["seq"], "created_ms": r["created_ms"], "flight_id": r["flight_id"], "model_version": r["model_version"], "headline": headline})
}

fn store(inner: &mut Inner, r: &Value) {
    inner.history.push_back(summary(r));
    while inner.history.len() > HISTORY_MEMORY {
        inner.history.pop_front();
    }
    let Some(dir) = inner.dir.as_ref().map(|d| d.join(DIR)) else {
        return;
    };
    let path = dir.join(HISTORY_FILE);
    let line = serde_json::to_string(r).unwrap_or_default();
    let result = std::fs::create_dir_all(&dir).and_then(|_| {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        writeln!(f, "{line}")
    });
    if let Err(e) = result {
        log::warn!("Live prediction history not saved: {e}");
        return;
    }
    // Keep the file bounded: the newest half once it grows past the limit.
    if let Ok(text) = std::fs::read_to_string(&path) {
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() > HISTORY_FILE_MAX {
            let keep = lines[lines.len() - HISTORY_FILE_MAX / 2..].join("\n") + "\n";
            let _ = std::fs::write(&path, keep);
        }
    }
}

/// The full record of `id` from the history file.
fn find(id: &str) -> Option<Value> {
    let dir = rt().lock().unwrap().dir.clone()?;
    std::fs::read_to_string(dir.join(DIR).join(HISTORY_FILE))
        .ok()?
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|r| r["id"] == id)
}

fn flight_id(state: &AppState) -> Option<String> {
    state.recording_status_snapshot().db_path.and_then(|p| {
        std::path::Path::new(&p)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    })
}

fn rocket_fix() -> (
    Option<flight_predictor::drift::Fix>,
    Vec<(i64, f64, f64, f64, &'static str)>,
    i64,
) {
    let (fixes, stale) = crate::los_predict::rocket_fixes();
    let last = fixes.last().map(|f| flight_predictor::drift::Fix {
        t_ms: f.0,
        lat_deg: f.1,
        lon_deg: f.2,
        alt_msl_m: f.3,
        source: f.4.into(),
    });
    (last, fixes, stale)
}

/// The ground stages, one step (blocking: run off the runtime).
pub(crate) fn ground_tick(state: &AppState) {
    let now = now_ms();
    let fs = flight_state(state);
    if crate::los_predict::in_flight(fs) {
        return;
    }
    if pre_fill(fs) {
        // A new flight: the path and landing area of the last one are done.
        let mut inner = rt().lock().unwrap();
        inner.predictor = None;
        inner.path = None;
        inner.landing = None;
        inner.landing_source = None;
    }
    let Ok(prepared) = planner::prepare_with(state, None) else {
        return;
    };
    let (_, basis) = planner::flight_weather(state);
    let model = inputs::station_model(&prepared);
    let fid = flight_id(state);
    let live = Live {
        fill_kg: state
            .latest_fill_mass_kg
            .lock()
            .unwrap()
            .map(f64::from)
            .filter(|m| m.is_finite()),
        tank_psi: rt().lock().unwrap().tank_psi,
    };
    if post_landing(fs) {
        let (last_fix, _, stale) = rocket_fix();
        let recovery = Recovery {
            last_fix,
            stale_after_ms: stale,
            predicted_landing: crate::los_predict::predicted_landing(),
        };
        let i = inputs::collect(Stage::PostLanding, &prepared, basis, &live, now, recovery);
        let Ok(out) = predict::run(&model, &i) else {
            return;
        };
        let Some(area) = out.landing_area.clone() else {
            return;
        };
        let mut inner = rt().lock().unwrap();
        let changed = inner.landing_source.as_deref() != Some(area.source.as_str());
        let view = json!({"stage": Stage::PostLanding, "created_ms": now, "area": area, "inputs": i, "predicted": true});
        inner.landing = Some(view);
        if changed || now - inner.landing_recorded_ms >= LANDING_RECORD_MS {
            inner.landing_source = Some(area.source.clone());
            inner.landing_recorded_ms = now;
            let r = record(
                Stage::PostLanding,
                None,
                now,
                fid,
                &model,
                json!(i),
                json!(out),
            );
            store(&mut inner, &r);
        }
        return;
    }
    // Pre-fill: the targets, when their inputs changed.
    let i = inputs::collect(
        Stage::PreFillTargets,
        &prepared,
        basis,
        &live,
        now,
        Recovery::default(),
    );
    let key = serde_json::to_string(&(
        &i.weather.fetched_ms,
        &i.weather.provider,
        i.target_apogee_m,
        i.supercharge_psi,
        i.tank_temp_c,
        &model.source,
        model.motor_fit.c_ref_ns_per_kg,
    ))
    .ok();
    let due = {
        let inner = rt().lock().unwrap();
        (inner.targets_key != key && now - inner.targets_ms >= TARGETS_MIN_GAP_MS)
            || now - inner.targets_ms >= TARGETS_REFRESH_MS
    };
    if due && let Ok(out) = predict::run(&model, &i) {
        let r = record(
            Stage::PreFillTargets,
            None,
            now,
            fid.clone(),
            &model,
            json!(i),
            json!(out),
        );
        let mut inner = rt().lock().unwrap();
        let first_or_changed = inner.targets_key != key;
        inner.targets = Some(r.clone());
        inner.targets_key = key;
        inner.targets_ms = now;
        if first_or_changed {
            store(&mut inner, &r);
        }
    }
    // After the fill, before the fire: the estimate from the loaded fill.
    let Some(fill) = live.fill_kg.filter(|f| *f > MIN_FILL_KG) else {
        return;
    };
    if pre_fill(fs) && fs != FlightState::NitrogenFill {
        return;
    }
    let psi = live.tank_psi.map(|p| p.0).unwrap_or(0.0);
    let due = {
        let inner = rt().lock().unwrap();
        now - inner.estimate_ms >= ESTIMATE_MIN_GAP_MS
            && inner.estimate_at.is_none_or(|(m, p)| {
                (m - fill).abs() >= FILL_STEP_KG || (p - psi).abs() >= PSI_STEP
            })
    };
    if !due {
        return;
    }
    let i = inputs::collect(
        Stage::PostFillEstimate,
        &prepared,
        basis,
        &live,
        now,
        Recovery::default(),
    );
    if let Ok(out) = predict::run(&model, &i) {
        let r = record(
            Stage::PostFillEstimate,
            None,
            now,
            fid,
            &model,
            json!(i),
            json!(out),
        );
        let mut inner = rt().lock().unwrap();
        inner.estimate = Some(r.clone());
        inner.estimate_at = Some((fill, psi));
        inner.estimate_ms = now;
        store(&mut inner, &r);
    }
}

/// The rocket state from the newest fixes: velocity from the fix 1–4 s before.
pub(crate) fn sample_from(
    fixes: &[(i64, f64, f64, f64, &'static str)],
    phase: inflight::Phase,
) -> Option<inflight::Sample> {
    let last = fixes.last()?;
    let prev = fixes
        .iter()
        .rev()
        .find(|f| last.0 - f.0 >= 1000 && last.0 - f.0 <= 4000);
    let (ve, vn, vu) = match prev {
        Some(p) => {
            let dt = (last.0 - p.0) as f64 / 1000.0;
            let o = flight_predictor::geo::Origin {
                lat_deg: p.1,
                lon_deg: p.2,
                alt_msl_m: p.3,
            };
            let (e, n) = o.en(last.1, last.2);
            (e / dt, n / dt, (last.3 - p.3) / dt)
        }
        None => (0.0, 0.0, 0.0),
    };
    Some(inflight::Sample {
        t_ms: last.0,
        lat_deg: last.1,
        lon_deg: last.2,
        alt_msl_m: last.3,
        ve_mps: ve,
        vn_mps: vn,
        vu_mps: vu,
        phase,
    })
}

fn phase_now(state: &AppState) -> inflight::Phase {
    use crate::los_predict::Phase as P;
    match crate::los_predict::current_phase(state) {
        Some(P::Drogue) => inflight::Phase::Drogue,
        Some(P::Main) => inflight::Phase::Main,
        _ if post_landing(flight_state(state)) => inflight::Phase::Landed,
        _ => inflight::Phase::Ascent,
    }
}

/// One path update from the newest rocket fix (blocking: run off the runtime).
pub(crate) fn path_tick(state: &AppState) {
    let fs = flight_state(state);
    let flying = crate::los_predict::in_flight(fs)
        || state.fc_phase.snapshot().is_some_and(|o| {
            crate::los_predict::in_flight(o.phase) && o.phase != FlightState::InFlight
        });
    rt().lock().unwrap().fix_pending = false;
    if !flying {
        return;
    }
    let (_, fixes, _) = rocket_fix();
    let Some(sample) = sample_from(&fixes, phase_now(state)) else {
        return;
    };
    let now = now_ms();
    let need_predictor = rt().lock().unwrap().predictor.is_none();
    let mut built = None;
    if need_predictor {
        let Ok(prepared) = planner::prepare_with(state, None) else {
            return;
        };
        let (weather, _) = planner::flight_weather(state);
        let model = inputs::station_model(&prepared);
        built = Some((Predictor::new(&model, weather.site, &weather), model));
    }
    let mut inner = rt().lock().unwrap();
    if let Some((p, _)) = built.take() {
        inner.predictor = Some(p);
        inner.path_seq = 0;
        inner.flight_id = flight_id(state);
    }
    let Some(predictor) = inner.predictor.as_mut() else {
        return;
    };
    let started = std::time::Instant::now();
    let prediction = predictor.update(&sample);
    let compute_us = started.elapsed().as_micros() as u64;
    inner.path_seq += 1;
    let seq = inner.path_seq;
    let actual_apogee = crate::flight_maxima::snapshot()
        .fc_altitude
        .map(|e| e.value);
    let view = json!({"stage": Stage::InFlight, "seq": seq, "created_ms": now, "compute_us": compute_us,
        "from": sample, "prediction": prediction, "actual_apogee_m_agl": actual_apogee, "predicted": true});
    inner.path = Some(view);
    if seq == 1 || seq.is_multiple_of(PATH_RECORD_EVERY) {
        let model = predict::Model::default();
        let r = json!({
            "id": record_id(Stage::InFlight, now, seq), "stage": Stage::InFlight, "seq": seq, "created_ms": now,
            "flight_id": inner.flight_id, "model_version": model.version, "model_source": "GroundStation26 live",
            "predicted": true, "label": predict::LABEL, "inputs": {"sample": sample}, "output": prediction,
        });
        store(&mut inner, &r);
    }
}

/// The map overlays: the landing area (`landing_area`) and the path ahead (`predicted_path`).
fn overlays(inner: &Inner) -> Value {
    let mut landing = Value::Null;
    if let Some(l) = &inner.landing {
        let a = &l["area"];
        let label = format!(
            "Predicted landing area — {}",
            a["source_label"].as_str().unwrap_or("")
        );
        let fix = &a["estimate"]["last_fix"];
        let markers: Vec<Value> = if fix.is_object() {
            vec![
                json!({"id": "last_known_position", "kind": "last_fix", "label": format!("Last known position ({})", fix["source"].as_str().unwrap_or("GPS")), "lat_deg": fix["lat_deg"], "lon_deg": fix["lon_deg"], "alt_msl_m": fix["alt_msl_m"]}),
            ]
        } else {
            Vec::new()
        };
        landing = json!({"id": LAYER_LANDING_AREA, "kind": LAYER_LANDING_AREA, "label": label, "predicted": true, "tracks": [], "markers": markers,
            "areas": [{"id": LAYER_LANDING_AREA, "kind": "landing_ellipse", "label": label, "polygon": a["polygon"]}]});
    } else if let Some(zone) = inner
        .estimate
        .as_ref()
        .map(|e| &e["output"]["current_fill"]["landing_zone"])
        .or_else(|| {
            inner
                .targets
                .as_ref()
                .map(|t| &t["output"]["targets"]["flight"]["landing_zone"])
        })
        .filter(|z| z.is_object())
    {
        let label = "Predicted 95% landing area (pre-flight)";
        landing = json!({"id": LAYER_LANDING_AREA, "kind": LAYER_LANDING_AREA, "label": label, "predicted": true, "tracks": [], "markers": [{"id": "predicted_landing", "kind": "landing", "label": "Predicted landing", "lat_deg": zone["lat_deg"], "lon_deg": zone["lon_deg"], "alt_msl_m": null}],
            "areas": [{"id": LAYER_LANDING_AREA, "kind": "landing_ellipse", "label": label, "polygon": zone["polygon"]}]});
    }
    let path = inner.path.as_ref().map(|p| {
        let pts: Vec<Value> = p["prediction"]["path"].as_array().map(|a| a.iter().map(|q| json!([q["lat_deg"], q["lon_deg"], q["alt_msl_m"]])).collect()).unwrap_or_default();
        let markers: Vec<Value> = p["prediction"]["events"].as_array().map(|a| a.iter().map(|e| json!({"id": format!("predicted_{}", e["kind"].as_str().unwrap_or("")), "kind": e["kind"], "label": format!("Predicted {}", e["kind"].as_str().unwrap_or("")), "lat_deg": e["lat_deg"], "lon_deg": e["lon_deg"], "alt_msl_m": e["alt_msl_m"]})).collect()).unwrap_or_default();
        json!({"id": LAYER_PREDICTED_PATH, "kind": LAYER_PREDICTED_PATH, "label": "Predicted path (from the live rocket state)", "predicted": true,
            "tracks": [{"id": LAYER_PREDICTED_PATH, "phase": "predicted", "label": "Predicted path", "style": "predicted", "points": pts}], "markers": markers, "areas": []})
    });
    json!({LAYER_LANDING_AREA: landing, LAYER_PREDICTED_PATH: path})
}

fn stage_for(fs: FlightState) -> Stage {
    if crate::los_predict::in_flight(fs) {
        Stage::InFlight
    } else if post_landing(fs) {
        Stage::PostLanding
    } else if pre_fill(fs) {
        Stage::PreFillTargets
    } else {
        Stage::PostFillEstimate
    }
}

fn view_of(inner: &Inner, fs: FlightState) -> Value {
    json!({
        "label": predict::LABEL, "predicted": true, "advisory": true,
        "layers": {"landing_area": LAYER_LANDING_AREA, "predicted_path": LAYER_PREDICTED_PATH},
        "stage_now": stage_for(fs), "flight_state": format!("{fs:?}"),
        "targets": inner.targets, "estimate": inner.estimate, "in_flight": inner.path, "landing": inner.landing,
        "overlays": overlays(inner),
        "history": inner.history.iter().rev().cloned().collect::<Vec<_>>(),
    })
}

/// The newest in-flight prediction (the status's `in_flight`), read in-process
/// by Mission Live's trajectory (media/program/trajectory.rs).
pub(crate) fn in_flight_view() -> Option<Value> {
    rt().lock().unwrap().path.clone()
}

/// `GET /api/live_prediction`.
pub(crate) fn view(state: &AppState) -> Value {
    let fs = flight_state(state);
    view_of(&rt().lock().unwrap(), fs)
}

/// Contract fixtures (crate::contract_fixtures): the status with every stage
/// filled from fixed inputs, and one stored record.
#[cfg(test)]
pub(crate) fn contract_examples(t0: i64) -> (Value, Value) {
    use flight_predictor::weather::{Level, Site, Snapshot};
    let model = predict::Model::default();
    let site = Site {
        lat_deg: 31.758,
        lon_deg: -102.046,
        alt_msl_m: 890.0,
    };
    let mut weather = Snapshot::calm(site);
    weather.provider = "open_meteo".into();
    weather.fetched_ms = t0 - 600_000;
    weather.valid_time_ms = t0;
    weather.wind_mps = 4.0;
    weather.wind_from_deg = 300.0;
    weather.levels = vec![Level {
        h_agl_m: 1000.0,
        speed_mps: 8.0,
        from_deg: 290.0,
        temp_c: Some(14.0),
    }];
    let mut sources = std::collections::BTreeMap::new();
    sources.insert(
        "weather".to_string(),
        predict::InputSource {
            source: "forecast (Open-Meteo), cached forecast".into(),
            age_s: Some(600.0),
            note: None,
        },
    );
    sources.insert(
        "humidity".to_string(),
        predict::InputSource {
            source: inputs::NOT_AVAILABLE.into(),
            age_s: None,
            note: Some("dry air".into()),
        },
    );
    let plain = |s: &str| predict::InputSource {
        source: s.into(),
        age_s: None,
        note: None,
    };
    for (k, v) in [
        (
            "winds_aloft",
            predict::InputSource {
                source: "forecast (Open-Meteo), cached forecast".into(),
                age_s: Some(600.0),
                note: None,
            },
        ),
        (
            "surface_pressure",
            predict::InputSource {
                source: inputs::NOT_AVAILABLE.into(),
                age_s: None,
                note: Some("standard atmosphere for the site altitude".into()),
            },
        ),
        (
            "tank_temp_c",
            plain("apogee planner setting (tank temperature)"),
        ),
        (
            "supercharge_psi",
            plain("planner nominal supercharge (the pressure target)"),
        ),
        (
            "target_apogee_m",
            plain("apogee planner setting (target apogee)"),
        ),
        ("vehicle", plain("SWEET_V6 (committed vehicle.json)")),
        (
            "motor",
            plain("physics motor model, fitted to the fire archive"),
        ),
    ] {
        sources.insert(k.to_string(), v);
    }
    let base = predict::Inputs {
        now_ms: t0,
        site,
        weather,
        target_apogee_m: Some(3048.0),
        samples: 12,
        sources,
        ..Default::default()
    };
    let mut inner = Inner::default();
    let targets_in = predict::Inputs {
        stage: Stage::PreFillTargets,
        ..base.clone()
    };
    let targets = record(
        Stage::PreFillTargets,
        None,
        t0,
        Some("groundstation_recording.db".into()),
        &model,
        json!(targets_in),
        json!(predict::run(&model, &targets_in).unwrap()),
    );
    let mut estimate_in = predict::Inputs {
        stage: Stage::PostFillEstimate,
        now_ms: t0 + 60_000,
        fill_kg: Some(8.2),
        supercharge_psi: 720.0,
        ..base.clone()
    };
    estimate_in.sources.insert(
        "fill_kg".into(),
        plain("loadcell (the station's calibrated fill mass)"),
    );
    estimate_in.sources.insert(
        "supercharge_psi".into(),
        predict::InputSource {
            source: "tank pressure telemetry (OX_TANK_PRESSURE)".into(),
            age_s: Some(1.0),
            note: None,
        },
    );
    let estimate = record(
        Stage::PostFillEstimate,
        None,
        t0 + 60_000,
        Some("groundstation_recording.db".into()),
        &model,
        json!(estimate_in),
        json!(predict::run(&model, &estimate_in).unwrap()),
    );
    let mut p = Predictor::new(&model, site, &base.weather);
    let sample = inflight::Sample {
        t_ms: t0 + 120_000,
        lat_deg: 31.759,
        lon_deg: -102.045,
        alt_msl_m: 2400.0,
        ve_mps: 4.0,
        vn_mps: 1.0,
        vu_mps: 90.0,
        phase: inflight::Phase::Ascent,
    };
    let prediction = p.update(&sample);
    inner.path = Some(
        json!({"stage": Stage::InFlight, "seq": 1, "created_ms": t0 + 120_000, "compute_us": 0, "from": sample, "prediction": prediction, "actual_apogee_m_agl": null, "predicted": true}),
    );
    let landing_in = predict::Inputs {
        stage: Stage::PostLanding,
        now_ms: t0 + 900_000,
        recovery: Recovery {
            last_fix: Some(flight_predictor::drift::Fix {
                t_ms: t0 + 660_000,
                lat_deg: 31.79,
                lon_deg: -102.02,
                alt_msl_m: 891.0,
                source: "RF GPS".into(),
            }),
            stale_after_ms: 5_000,
            predicted_landing: None,
        },
        ..base
    };
    let landing_out = predict::run(&model, &landing_in).unwrap();
    inner.landing = Some(
        json!({"stage": Stage::PostLanding, "created_ms": t0 + 900_000, "area": landing_out.landing_area, "inputs": landing_in, "predicted": true}),
    );
    for r in [&targets, &estimate] {
        inner.history.push_back(summary(r));
    }
    inner.targets = Some(targets.clone());
    inner.estimate = Some(estimate);
    (view_of(&inner, FlightState::Landed), targets)
}

async fn get_view(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return r;
    }
    Json(view(&state)).into_response()
}

async fn get_record(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(r) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return r;
    }
    if id.len() > 96
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return (StatusCode::BAD_REQUEST, "Invalid prediction id.").into_response();
    }
    match tokio::task::spawn_blocking(move || find(&id)).await {
        Ok(Some(r)) => Json(r).into_response(),
        _ => (StatusCode::NOT_FOUND, "No such prediction run.").into_response(),
    }
}

/// `GET /api/live_prediction/model`: the model the station flies now, for the `flight-predict` CLI.
async fn get_model(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(r) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return r;
    }
    let st = state.clone();
    match tokio::task::spawn_blocking(move || {
        planner::prepare_with(&st, None).map(|p| inputs::station_model(&p))
    })
    .await
    {
        Ok(Ok(m)) => Json(m).into_response(),
        Ok(Err((status, text))) => (status, text).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "The model export failed.",
        )
            .into_response(),
    }
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/live_prediction", get(get_view))
        .route("/api/live_prediction/model", get(get_model))
        .route("/api/live_prediction/history/{id}", get(get_record))
}

/// Keeps the forecast fresh while the administrator has online weather on: a
/// refresh once it is older than [`WEATHER_REFRESH_MS`], backing off after a
/// failure. Offline, the cached copy keeps flying; nothing else waits on it.
async fn refresh_weather(state: &AppState, next_try: &mut i64) {
    let now = now_ms();
    if now < *next_try {
        return;
    }
    let (allowed, fetched) = planner::auto_weather(state);
    if !allowed || fetched.is_some_and(|t| now - t < WEATHER_REFRESH_MS) {
        return;
    }
    match planner::fetch_weather_gap(state, None, false, WEATHER_REFRESH_MS).await {
        Ok(_) => *next_try = now + WEATHER_REFRESH_MS,
        Err((_, e)) => {
            log::info!(
                "Live prediction: forecast refresh failed ({e}); the cached weather keeps flying."
            );
            *next_try = now + WEATHER_RETRY_MS;
        }
    }
}

pub(crate) fn spawn(state: Arc<AppState>) {
    let ground = state.clone();
    tokio::spawn(async move {
        let mut shutdown = ground.shutdown_subscribe();
        let mut interval = tokio::time::interval(GROUND_TICK);
        let mut next_weather = 0;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let st = ground.clone();
                    let _ = tokio::task::spawn_blocking(move || ground_tick(&st)).await;
                    refresh_weather(&ground, &mut next_weather).await;
                }
                _ = shutdown.recv() => break,
            }
        }
    });
    // The path: woken per rocket fix; a fix arriving during a computation
    // leaves one wake-up, so the next run uses the newest fix (never a queue).
    tokio::spawn(async move {
        let mut shutdown = state.shutdown_subscribe();
        loop {
            tokio::select! {
                _ = wake().notified() => {
                    let st = state.clone();
                    let _ = tokio::task::spawn_blocking(move || path_tick(&st)).await;
                }
                _ = shutdown.recv() => break,
            }
        }
    });
}
