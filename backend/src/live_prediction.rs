//! The live predictor (docs/live-prediction.md): a background station task
//! that runs the flight predictor crate (shared/flight_predictor) on the
//! station's live data and keeps a run history.
//!
//! - `pre_fill_targets`: the fill mass and pressure targets for the target
//!   apogee, re-run when its inputs change (debounced), not continuously.
//! - `post_fill_estimate`: the apogee the loaded fill gives (mass, tank
//!   pressure), re-run while those values change before the fire (rate-limited).
//! - `in_flight`: the predicted path ahead of the rocket and the live apogee
//!   with its band, from every fresh rocket source (fixes, barometer,
//!   accelerometer), coalesced (always from the newest data; never queued).
//! - `post_landing`: where the rocket is: its fresh GPS fix, else a
//!   surface-wind drift from the last good fix.
//!
//! Advisory only: it reads telemetry and settings, writes only its own history
//! file, and never changes the station mode, an output, a setting, a fill
//! target or a command. Its results are predictions, never simulated data.
use crate::apogee_planner as planner;
use crate::auth::Permission;
use crate::sim_weather::FlightExtras;
use crate::state::AppState;
use crate::types::{FlightState, TelemetryRow};
use axum::{
    Json, Router,
    extract::{Path as UrlPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use flight_predictor::boost::BoostTracker;
use flight_predictor::fusion::{BaroSample, FusionConfig, GpsFix, LIFTOFF_VU, StateEstimator};
use flight_predictor::inflight::{self, Predictor};
use flight_predictor::predict::{self, Recovery, Stage};
use flight_predictor::sources::{Resolved, RocketPressure};
use flight_predictor::winds::{DriftSample, FlightWinds};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

mod burn;
mod inputs;
pub(crate) mod recovery;
#[cfg(test)]
mod tests;
pub(crate) use burn::{Measured, clear_refined_motor, measured};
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
/// The measured thrust is updated this often.
const MEASURED_TICK: Duration = Duration::from_secs(1);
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
/// In flight the weather is re-resolved (new flight-track winds, the gated
/// barometer) at most this often, and at least this often.
const FLIGHT_WEATHER_MIN_MS: i64 = 2_000;
const FLIGHT_WEATHER_MAX_MS: i64 = 10_000;
/// Rocket barometer samples kept for the fusion between path updates.
const BARO_QUEUE: usize = 512;
/// Rocket accelerometer samples kept between path updates (and on the pad,
/// for the burn tracker's axis): about 20 s at 100 Hz.
const ACCEL_QUEUE: usize = 2_048;
/// Path updates run at most this often (every source wakes the predictor;
/// a wake-up during the gap leaves one run, from the newest data).
pub(crate) const MIN_UPDATE_GAP: Duration = Duration::from_millis(100);
/// The live apogee is stale once its newest prediction is this old (s).
pub(crate) const STALE_AFTER_S: f64 = 3.0;
/// Live apogee entries kept in memory for the view's convergence trace.
const APOGEE_TRACE_MAX: usize = 1_200;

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
    /// In flight: the barometer/GPS fusion, the barometer samples not yet
    /// fed to it, the flight-track winds and the weather resolved from them.
    estimator: Option<StateEstimator>,
    baro: VecDeque<BaroSample>,
    flight_winds: FlightWinds,
    fed_fix_ms: i64,
    flight_weather: Option<Resolved>,
    weather_rev: u64,
    weather_ms: i64,
    last_phase: Option<inflight::Phase>,
    event_ms: Option<i64>,
    /// In flight: the accelerometer samples not yet fed to the burn tracker,
    /// the tracker (liftoff, measured thrust), the live apogee entries of this
    /// flight and those not yet written to the history.
    accel: VecDeque<(i64, [f64; 3])>,
    boost: BoostTracker,
    apogee_trace: VecDeque<Value>,
    apogee_unrecorded: Vec<Value>,
    /// A better motor for the burn (`set_refined_motor`), and its label.
    refined_motor: Option<(flight_predictor::flight::Motor, String)>,
    /// The burnout measured, and the live apogee's moves by cause (burn.rs).
    burn_watch: burn::BurnWatch,
    mover: burn::Mover,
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

/// The history file under the station's data directory (read by the flight
/// review's prediction accuracy, `flight_review::accuracy`).
pub(crate) fn history_file(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join(DIR).join(HISTORY_FILE)
}

/// Reads the stored history (the newest records).
pub(crate) fn load(dir: PathBuf) {
    let path = history_file(&dir);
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
    } else if crate::motor_prediction::ROCKET_ACCEL_TYPES.contains(&row.data_type.as_str())
        && matches!(row.sender_id.as_str(), "FC" | "RF")
    {
        // Kept for the burn tracker (a bounded queue, no work here).
        let v = |i: usize| row.values.get(i).copied().flatten().map(f64::from);
        if let (Some(x), Some(y), Some(z)) = (v(0), v(1), v(2)) {
            let mut inner = rt().lock().unwrap();
            inner.accel.push_back((row.timestamp_ms, [x, y, z]));
            while inner.accel.len() > ACCEL_QUEUE {
                inner.accel.pop_front();
            }
        }
        wake().notify_one();
    } else if row.data_type == "BAROMETER_DATA" && matches!(row.sender_id.as_str(), "FC" | "RF") {
        // Kept for the in-flight fusion (cheap: a bounded queue, no work here).
        let v = |i: usize| row.values.get(i).copied().flatten().map(f64::from);
        let sample = BaroSample {
            t_ms: row.timestamp_ms,
            alt_agl_m: v(crate::telemetry_schema::baro::ALTITUDE_M),
            pressure_pa: v(crate::telemetry_schema::baro::PRESSURE_PA),
        };
        let mut inner = rt().lock().unwrap();
        inner.baro.push_back(sample);
        while inner.baro.len() > BARO_QUEUE {
            inner.baro.pop_front();
        }
        drop(inner);
        wake().notify_one();
    }
}

/// The rocket position rows (one place: a new GNSS type is one more entry).
/// The fixes themselves come from the loss-of-signal module's parser
/// (`los_predict::rocket_fixes`); without a GNSS velocity the velocity is
/// differenced from the fixes ([`sample_from`]).
pub(crate) const ROCKET_GPS_TYPES: [&str; 2] = [crate::gps_fix::GPS_NAV, crate::gps_fix::GPS_DATA];

/// One rocket fix as the barometer/GPS fusion reads it. GPS_DATA carries
/// position only, so the velocity is differenced and the accuracies are
/// unknown; GPS_NAV's velocity (when its speed accuracy is known) and
/// accuracies fill `vel_enu_mps`, `h_acc_m` and `v_acc_m`.
pub(crate) fn gps_fix(f: &crate::los_predict::RocketFix) -> GpsFix {
    GpsFix {
        t_ms: f.0,
        lat_deg: f.1,
        lon_deg: f.2,
        alt_msl_m: f.3.is_finite().then_some(f.3),
        // GPS_NAV reports north/east/down; the fusion takes east/north/up.
        vel_enu_mps: f
            .5
            .vel_ned
            .map(|[n, e, d]| [f64::from(e), f64::from(n), -f64::from(d)]),
        h_acc_m: f.5.h_acc_m.map(f64::from),
        v_acc_m: f.5.v_acc_m.map(f64::from),
    }
}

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
    collected: Value,
    output: Value,
) -> Value {
    json!({
        "id": record_id(stage, now, seq.unwrap_or(0)), "stage": stage, "seq": seq, "created_ms": now,
        "flight_id": flight_id, "model_version": model.version, "model_source": model.source,
        "predicted": true, "label": predict::LABEL, "inputs": inputs, "collected": collected, "output": output,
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
    std::fs::read_to_string(history_file(&dir))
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
    Vec<crate::los_predict::RocketFix>,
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

/// Milliseconds since `t`, to 0.1 ms (a run's compute time in its record).
fn elapsed_ms(t: std::time::Instant) -> f64 {
    (t.elapsed().as_secs_f64() * 10_000.0).round() / 10.0
}

/// The planner's motor cannot fly: its reason is published, and no target or
/// estimate of a motor selected before stays on screen as if it were current.
fn no_motor_model(why: &str) {
    crate::motor_prediction::unavailable(why);
    let mut inner = rt().lock().unwrap();
    inner.targets = None;
    inner.targets_key = None;
    inner.targets_ms = 0;
    inner.estimate = None;
    inner.estimate_at = None;
    inner.estimate_ms = 0;
}

/// The ground stages, one step (blocking: run off the runtime).
pub(crate) fn ground_tick(state: &AppState) {
    let now = now_ms();
    let fs = flight_state(state);
    if crate::los_predict::in_flight(fs) {
        crate::motor_prediction::mark_frozen();
        return;
    }
    // Out of flight: the live apogee entries not yet written go to the history.
    flush_apogee(&mut rt().lock().unwrap(), now);
    if pre_fill(fs) {
        // A new flight: the path and landing area of the last one are done.
        let mut inner = rt().lock().unwrap();
        inner.apogee_trace.clear();
        inner.accel.clear();
        inner.boost = BoostTracker::default();
        inner.burn_watch = burn::BurnWatch::default();
        inner.mover = burn::Mover::default();
        inner.predictor = None;
        inner.path = None;
        inner.landing = None;
        inner.landing_source = None;
        inner.estimator = None;
        inner.flight_winds = FlightWinds::default();
        inner.flight_weather = None;
        inner.baro.clear();
    }
    let (prepared, no_motor) = match planner::prepare_with(state, None) {
        Ok(p) => (p, None),
        // After landing no motor flies: the landing area needs only the fixes and the wind.
        Err((_, why)) if post_landing(fs) => match planner::prepare_without_motor(state) {
            Ok(p) => (p, Some(why)),
            Err(_) => return,
        },
        Err((_, why)) => {
            no_motor_model(&why);
            return;
        }
    };
    // The weather by source: the rocket barometer on the pad before Launch,
    // the flight-track winds after landing.
    let extras = FlightExtras {
        rocket_pressure: planner::pad_pressure(state).map(|(pa, age_s)| RocketPressure {
            at: flight_predictor::fusion::PressureAt {
                t_ms: now - (age_s * 1000.0) as i64,
                h_agl_m: 0.0,
                pressure_pa: pa,
            },
            in_flight: false,
        }),
        flight_winds: rt().lock().unwrap().flight_winds.layers(),
    };
    let resolved = crate::sim_weather::resolve(state, &extras);
    let basis = &resolved;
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
    // The motor prediction: every mode and stage, cached by its inputs.
    if no_motor.is_none() {
        crate::motor_prediction::refresh(
            state,
            &prepared,
            &resolved.snapshot,
            live.fill_kg,
            live.tank_psi,
            now,
        );
    }
    if post_landing(fs) {
        let (last_fix, _, stale) = rocket_fix();
        let recovery = Recovery {
            last_fix,
            stale_after_ms: stale,
            predicted_landing: crate::los_predict::predicted_landing(),
        };
        let i = inputs::collect(Stage::PostLanding, &prepared, basis, &live, now, recovery);
        let collected = inputs::collected(&prepared, &model, &i, &live, now);
        let Ok(out) = predict::run_with(&model, &i, inputs::station_motor(&prepared)) else {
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
                collected,
                recovery::with_trace(json!(out), inner.landing.as_ref()),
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
    let collected = inputs::collected(&prepared, &model, &i, &live, now);
    let key = serde_json::to_string(&(
        &i.weather.fetched_ms,
        &i.weather.provider,
        i.weather.wind_mps,
        i.weather.surface_pressure_pa,
        i.weather.levels.len(),
        i.target_apogee_m,
        i.supercharge_psi,
        i.tank_temp_c,
        &model.source,
        model.motor_fit.c_ref_ns_per_kg,
        &model.physics,
        &i.band,
    ))
    .ok();
    let due = {
        let inner = rt().lock().unwrap();
        (inner.targets_key != key && now - inner.targets_ms >= TARGETS_MIN_GAP_MS)
            || now - inner.targets_ms >= TARGETS_REFRESH_MS
    };
    let started = std::time::Instant::now();
    if due && let Ok(out) = predict::run_with(&model, &i, inputs::station_motor(&prepared)) {
        let mut collected = collected;
        collected["compute_ms"] = json!(elapsed_ms(started));
        let r = record(
            Stage::PreFillTargets,
            None,
            now,
            fid.clone(),
            &model,
            json!(i),
            collected,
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
    let started = std::time::Instant::now();
    if let Ok(out) = predict::run_with(&model, &i, inputs::station_motor(&prepared)) {
        let mut collected = inputs::collected(&prepared, &model, &i, &live, now);
        collected["compute_ms"] = json!(elapsed_ms(started));
        let r = record(
            Stage::PostFillEstimate,
            None,
            now,
            fid,
            &model,
            json!(i),
            collected,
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
    fixes: &[crate::los_predict::RocketFix],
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

/// Feeds the fusion the fixes and barometer samples since the last update,
/// in time order, and the flight-track winds the drift of each fix gives.
fn feed(
    inner: &mut Inner,
    fixes: &[crate::los_predict::RocketFix],
    phase: inflight::Phase,
    site_msl: f64,
    now: i64,
) {
    let Inner {
        estimator,
        baro,
        flight_winds,
        fed_fix_ms,
        last_phase,
        event_ms,
        ..
    } = inner;
    let Some(est) = estimator.as_mut() else {
        return;
    };
    if *last_phase != Some(phase) {
        if last_phase.is_some() && matches!(phase, inflight::Phase::Drogue | inflight::Phase::Main)
        {
            *event_ms = Some(now);
        }
        est.set_phase(phase, now);
        *last_phase = Some(phase);
    }
    let from = *fed_fix_ms;
    let mut new_fixes = fixes.iter().filter(|f| f.0 > from).peekable();
    let mut samples: Vec<BaroSample> = baro.drain(..).collect();
    samples.sort_by_key(|b| b.t_ms);
    let mut b = samples.into_iter().peekable();
    loop {
        let take_fix = match (new_fixes.peek(), b.peek()) {
            (Some(f), Some(s)) => f.0 <= s.t_ms,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if take_fix {
            let f = new_fixes.next().unwrap();
            est.gps(&gps_fix(f));
            *fed_fix_ms = f.0;
            if est.horizontal_velocity().is_some()
                && let Some(s) = est.sample(phase)
            {
                let _ = flight_winds.add(&DriftSample {
                    t_ms: s.t_ms,
                    h_agl_m: s.alt_msl_m - site_msl,
                    ve_mps: s.ve_mps,
                    vn_mps: s.vn_mps,
                    vu_mps: s.vu_mps,
                    phase,
                    since_event_s: event_ms.map(|e| (s.t_ms - e) as f64 / 1000.0),
                });
            }
        } else {
            est.baro(&b.next().unwrap());
        }
    }
}

/// The motor the burn is flown on when the predictor is built: a refined
/// motor when one was supplied ([`set_refined_motor`]), else the motor
/// prediction's motor for the loaded fill (docs/live-prediction.md, "Motor
/// prediction"), else the vehicle model's own.
fn burn_motor(inner: &Inner) -> Option<(flight_predictor::flight::Motor, String)> {
    inner.refined_motor.clone().or_else(|| {
        crate::motor_prediction::thrust_upload_basis()
            .map(|(m, _)| (m, "predicted motor for the loaded fill".to_owned()))
    })
}

/// The hook for a refined motor model (a later job's motor fit, or a burn
/// measured on the stand): the in-flight path flies the burn on it from the
/// next update. Advisory like the rest: it changes only predictions.
pub(crate) fn set_refined_motor(motor: flight_predictor::flight::Motor, label: &str) {
    let mut inner = rt().lock().unwrap();
    if let Some(p) = inner.predictor.as_mut() {
        p.set_motor(motor.clone(), label);
    }
    inner.refined_motor = Some((motor, label.to_owned()));
}

/// The compact live apogee entry: kept per update, written in batches with
/// the in-flight records (`apogee_trace`), read by the flight review.
fn apogee_entry(seq: u64, now: i64, a: &inflight::LiveApogee) -> Value {
    json!({"seq": seq, "created_ms": now, "from_t_ms": a.from_t_ms, "apogee_m_agl": a.apogee_m_agl,
        "low_m": a.band.low_m, "high_m": a.band.high_m, "basis": a.basis})
}

/// Writes the live apogee entries not yet in the history as one record
/// (the end of a flight; in flight they ride with the path records).
fn flush_apogee(inner: &mut Inner, now: i64) {
    if inner.apogee_unrecorded.is_empty() {
        return;
    }
    let trace = std::mem::take(&mut inner.apogee_unrecorded);
    let seq = inner.path_seq;
    let model = predict::Model::default();
    let r = json!({
        "id": record_id(Stage::InFlight, now, seq), "stage": Stage::InFlight, "seq": seq, "created_ms": now,
        "flight_id": inner.flight_id, "model_version": model.version, "model_source": "GroundStation26 live",
        "predicted": true, "label": predict::LABEL, "inputs": Value::Null,
        "output": {"apogee": inner.path.as_ref().map(|p| p["apogee"].clone()), "apogee_trace": trace, "trace_only": true},
    });
    store(inner, &r);
}

/// One path update from the newest rocket data (blocking: run off the runtime).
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
    let phase = phase_now(state);
    let now = now_ms();
    let need_predictor = rt().lock().unwrap().predictor.is_none();
    let mut built = None;
    if need_predictor {
        // The path ahead coasts and descends; the burn flies the predicted motor.
        let Ok(prepared) = planner::prepare_without_motor(state) else {
            return;
        };
        let resolved = crate::sim_weather::resolve(state, &FlightExtras::default());
        let model = inputs::station_model(&prepared);
        let mut p = Predictor::new(&model, resolved.snapshot.site, &resolved.snapshot);
        if let Some((m, label)) = burn_motor(&rt().lock().unwrap()) {
            p.set_motor(m, label);
        }
        let env = p.environment();
        let est = StateEstimator::new(FusionConfig {
            site_msl_m: env.site_msl_m,
            temp_offset_k: env.temp_offset_k,
            p_sl_pa: env.p_sl_pa,
            burn_s: p.burn_s(),
        });
        built = Some((p, est, resolved));
    }
    // Feed the fusion; decide whether the weather is re-resolved.
    let (site_msl, extras) = {
        let mut inner = rt().lock().unwrap();
        if let Some((p, est, resolved)) = built.take() {
            inner.predictor = Some(p);
            inner.estimator = Some(est);
            inner.flight_weather = Some(resolved);
            inner.path_seq = 0;
            inner.flight_id = flight_id(state);
            inner.flight_winds = FlightWinds::default();
            inner.fed_fix_ms = i64::MIN;
            inner.weather_rev = 0;
            inner.weather_ms = now;
            inner.last_phase = None;
            inner.event_ms = None;
            inner.boost = BoostTracker::default();
            inner.burn_watch = burn::BurnWatch::default();
            inner.mover = burn::Mover::default();
            inner.apogee_trace.clear();
            inner.apogee_unrecorded.clear();
        }
        let Some(site_msl) = inner.predictor.as_ref().map(|p| p.environment().site_msl_m) else {
            return;
        };
        feed(&mut inner, &fixes, phase, site_msl, now);
        // The accelerometer, in time order (the pad samples first find its axis).
        let mut accel: Vec<(i64, [f64; 3])> = inner.accel.drain(..).collect();
        accel.sort_by_key(|a| a.0);
        for (t, a) in &accel {
            inner.boost.accel(*t, *a);
        }
        let status = inner.boost.status();
        let Inner {
            burn_watch,
            predictor,
            ..
        } = &mut *inner;
        if let Some(p) = predictor.as_ref() {
            burn_watch.feed(&accel, &status, p);
        }
        let due = (inner.flight_winds.revision != inner.weather_rev
            && now - inner.weather_ms >= FLIGHT_WEATHER_MIN_MS)
            || now - inner.weather_ms >= FLIGHT_WEATHER_MAX_MS;
        let extras = due.then(|| FlightExtras {
            rocket_pressure: inner
                .estimator
                .as_ref()
                .and_then(|e| e.pressure_input(now).ok())
                .map(|at| RocketPressure {
                    at,
                    in_flight: true,
                }),
            flight_winds: inner.flight_winds.layers(),
        });
        (site_msl, extras)
    };
    // The blended profile (no lock held: it reads the telemetry cache).
    let resolved = extras.map(|x| crate::sim_weather::resolve(state, &x));
    let mut inner = rt().lock().unwrap();
    if let Some(r) = resolved {
        if let Some(p) = inner.predictor.as_mut() {
            p.set_weather(&r.snapshot);
        }
        inner.weather_rev = inner.flight_winds.revision;
        inner.weather_ms = now;
        inner.flight_weather = Some(r);
    }
    // The newest state: the fusion's at its newest sample (a fix or the
    // barometer), else the fixes differenced.
    let sample = inner
        .estimator
        .as_ref()
        .and_then(|e| e.latest(phase))
        .or_else(|| sample_from(&fixes, phase));
    let Some(sample) = sample else {
        return;
    };
    let altitude = inner.estimator.as_ref().map(|e| e.altitude(now));
    let barometer = inner.estimator.as_ref().map(|e| match e.pressure_input(now) {
        Ok(at) => json!({"used": true, "label": flight_predictor::sources::ROCKET_BARO_LABEL, "at": at}),
        Err(r) => json!({"used": false, "label": flight_predictor::sources::ROCKET_BARO_LABEL, "reason": r.text()}),
    });
    let weather_detail = inner.flight_weather.as_ref().map(|r| r.detail.clone());
    let weather = inner.flight_weather.as_ref().map(|r| r.snapshot.clone());
    let sigma = inner.estimator.as_ref().map(|e| e.state_sigma(now));
    let highest = inner
        .estimator
        .as_ref()
        .and_then(|e| e.highest_msl_m())
        .map(|h| h - site_msl);
    let climb_liftoff = inner.estimator.as_ref().and_then(|e| e.liftoff_ms());
    let weather_rev = inner.weather_rev;
    let preflight_m = inner
        .estimate
        .as_ref()
        .and_then(|e| e["output"]["current_fill"]["apogee_m"].as_f64());
    let Inner {
        predictor,
        boost,
        burn_watch,
        mover,
        ..
    } = &mut *inner;
    let Some(predictor) = predictor.as_mut() else {
        return;
    };
    let started = std::time::Instant::now();
    // The burn: liftoff (accelerometer, else the climb rate), the measured thrust.
    if let Some(l) = climb_liftoff {
        boost.climb_liftoff(predictor, l, LIFTOFF_VU);
    }
    let speed = (sample.ve_mps.powi(2) + sample.vn_mps.powi(2) + sample.vu_mps.powi(2)).sqrt();
    boost.update_thrust(predictor, speed, sample.alt_msl_m - site_msl);
    // The burn ends at the measured burnout even when the model still burns.
    let burn = burn_watch.gate(boost.boost(predictor, sample.t_ms));
    let boost_status = boost.status();
    let burnout = burn_watch.status(predictor);
    let prediction = predictor.update_with(&sample, burn.as_ref());
    let sigma = sigma.unwrap_or(inflight::StateSigma {
        alt_m: 15.0,
        vu_mps: 8.0,
        source: "GPS fixes, differenced",
    });
    let apogee = predictor.apogee(&sample, burn.as_ref(), &sigma, highest);
    let moved = mover.explain(burn::Update {
        predictor,
        sample: &sample,
        burn: burn.as_ref(),
        sigma: &sigma,
        highest,
        apogee: &apogee,
        weather_rev,
        burnout: burn_watch.burnout_s().is_some(),
        preflight_m,
    });
    let compute_us = started.elapsed().as_micros() as u64;
    inner.path_seq += 1;
    let seq = inner.path_seq;
    let actual_apogee = crate::flight_maxima::snapshot()
        .fc_altitude
        .map(|e| e.value);
    let entry = apogee_entry(seq, now, &apogee);
    inner.apogee_trace.push_back(entry.clone());
    while inner.apogee_trace.len() > APOGEE_TRACE_MAX {
        inner.apogee_trace.pop_front();
    }
    inner.apogee_unrecorded.push(entry);
    let flight_inputs = json!({"sample": sample, "altitude": altitude, "rocket_barometer": barometer,
        "weather": weather, "weather_detail": weather_detail, "state_sigma": sigma, "boost": boost_status, "burnout": burnout});
    let view = json!({"stage": Stage::InFlight, "seq": seq, "created_ms": now, "compute_us": compute_us,
        "from": sample, "prediction": prediction, "apogee": apogee, "moved": moved, "actual_apogee_m_agl": actual_apogee,
        "altitude": altitude, "inputs": flight_inputs, "predicted": true});
    inner.path = Some(view);
    if seq == 1 || seq.is_multiple_of(PATH_RECORD_EVERY) {
        let model = predict::Model::default();
        let trace = std::mem::take(&mut inner.apogee_unrecorded);
        let mut output = serde_json::to_value(&prediction).unwrap_or(Value::Null);
        output["apogee"] = serde_json::to_value(&apogee).unwrap_or(Value::Null);
        output["apogee_trace"] = Value::Array(trace);
        let r = json!({
            "id": record_id(Stage::InFlight, now, seq), "stage": Stage::InFlight, "seq": seq, "created_ms": now,
            "flight_id": inner.flight_id, "model_version": model.version, "model_source": "GroundStation26 live",
            "predicted": true, "label": predict::LABEL, "inputs": flight_inputs, "output": output,
        });
        store(&mut inner, &r);
    }
}

/// The in-flight view with its age at `now`: `age_s` since the newest
/// prediction, `data_age_s` of the data it started from, and `stale` once
/// the prediction is older than [`STALE_AFTER_S`] (no fresh rocket data:
/// the link is quiet or the predictor stopped).
fn aged(path: &Value, now: i64) -> Value {
    let mut v = path.clone();
    let created = path["created_ms"].as_i64().unwrap_or(now);
    let from = path["from"]["t_ms"].as_i64().unwrap_or(created);
    let age = ((now - created).max(0) as f64 / 100.0).round() / 10.0;
    v["age_s"] = json!(age);
    v["data_age_s"] = json!(((now - from).max(0) as f64 / 100.0).round() / 10.0);
    v["stale"] = json!(age > STALE_AFTER_S);
    v["stale_after_s"] = json!(STALE_AFTER_S);
    v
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
    } else if let Some(t) = recovery::tracking_layer(
        crate::los_predict::tracking().as_ref(),
        now_ms(),
        LAYER_LANDING_AREA,
    ) {
        landing = t;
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

fn view_of(inner: &Inner, fs: FlightState, motor: Value, display_unit: &str, now: i64) -> Value {
    json!({
        "motor_prediction": motor,
        // The altitude unit the station's settings choose (Settings › Flight ›
        // Apogee planner, `display_unit`: "ft" or "m"); the stored values stay metres.
        "display_unit": display_unit,
        "label": predict::LABEL, "predicted": true, "advisory": true,
        "layers": {"landing_area": LAYER_LANDING_AREA, "predicted_path": LAYER_PREDICTED_PATH},
        "stage_now": stage_for(fs), "flight_state": format!("{fs:?}"),
        "targets": inner.targets, "estimate": inner.estimate, "in_flight": inner.path.as_ref().map(|p| aged(p, now)),
        // This flight's live apogee per update (seq, created_ms, from_t_ms, apogee_m_agl, low_m, high_m, basis).
        "apogee_trace": inner.apogee_trace,
        "landing": inner.landing,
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
    let motor = crate::motor_prediction::view(state);
    let unit = planner::settings_snapshot(state).display_unit;
    let inner = rt().lock().unwrap();
    let mut v = view_of(&inner, fs, motor, &unit, now_ms());
    v["recovery"] = recovery::of(&inner);
    drop(inner);
    v["flightforge_live"] = crate::flightforge_worker::live::view(state);
    v
}

/// Contract fixtures (crate::contract_fixtures): the status with every stage
/// filled from fixed inputs, and one stored record.
#[cfg(test)]
pub(crate) fn contract_examples(t0: i64, motor_prediction: Value) -> (Value, Value) {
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
        (
            "vehicle",
            inputs::vehicle_source("tools/flight_profile/vehicle.json (SWEET_V6.ork)"),
        ),
        ("motor", inputs::motor_source("physics")),
    ] {
        sources.insert(k.to_string(), v);
    }
    // The weather detail the sources give (forecast, manual entry older than
    // it, the provider's observation for the surface, no ground barometer).
    use flight_predictor::sources as src;
    let detail = src::resolve(&src::SourceInputs {
        site,
        now_ms: t0,
        enabled: src::Enabled {
            system: true,
            weather_provider: true,
            manual: true,
        },
        forecast: Some(weather.clone()),
        forecast_label: "forecast (Open-Meteo)".into(),
        observation: None,
        observation_label: "observation (Open-Meteo current conditions)".into(),
        manual: Some(src::ManualEntry {
            entered_ms: t0 - 3_600_000,
            entered_by: "operator".into(),
            surface: src::ManualSurface {
                wind_mps: 6.0,
                wind_from_deg: 220.0,
                gust_mps: 2.0,
                temp_c: 12.0,
                pressure_hpa: None,
                relative_humidity_pct: None,
            },
            levels: Vec::new(),
        }),
        ground_baro: None,
        ground_baro_max_age_s: 120.0,
        rocket_pressure: None,
        flight_winds: Vec::new(),
        system_note: Some(crate::sim_weather::NO_BARO_CHANNEL.into()),
        provider_note: None,
    })
    .detail;
    let base = predict::Inputs {
        now_ms: t0,
        site,
        weather,
        target_apogee_m: Some(3048.0),
        samples: 12,
        sources,
        weather_detail: Some(detail),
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
        json!({"dry_mass_kg": model.vehicle.vehicle.dry_mass_kg, "wet_mass_kg": null, "fill_kg": null,
            "tank_temp_c": targets_in.tank_temp_c, "motor_model": "physics", "model_version": model.version, "model_source": model.source}),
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
        json!({"dry_mass_kg": model.vehicle.vehicle.dry_mass_kg, "wet_mass_kg": model.vehicle.vehicle.dry_mass_kg + 8.2, "fill_kg": 8.2,
            "fill_source": "loadcell (the station's calibrated fill mass)", "tank_pressure_psi": 720.0, "tank_pressure_age_s": 1.0,
            "tank_temp_c": estimate_in.tank_temp_c, "motor_model": "physics", "model_version": model.version, "model_source": model.source}),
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
    let sigma = inflight::StateSigma {
        alt_m: 4.0,
        vu_mps: 3.0,
        source: "barometer and GPS (fused)",
    };
    let apogee = p.apogee(&sample, None, &sigma, Some(2400.0 - 890.0));
    for (i, (dt, a, lo, hi, basis)) in [
        (-9_000, 3105.0, 2810.0, 3420.0, "boost"),
        (-6_000, 3010.0, 2905.0, 3120.0, "coast"),
        (-3_000, 2985.0, 2930.0, 3044.0, "coast"),
        (
            0,
            apogee.apogee_m_agl,
            apogee.band.low_m,
            apogee.band.high_m,
            "coast",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        inner.apogee_trace.push_back(
            json!({"seq": i + 1, "created_ms": t0 + 120_000 + dt, "from_t_ms": t0 + 119_950 + dt,
            "apogee_m_agl": a, "low_m": lo, "high_m": hi, "basis": basis}),
        );
    }
    inner.path = Some({
        // The fusion's view and the flight's weather: GPS and barometer
        // 6 m apart, flight-track winds blended over the forecast.
        let altitude = flight_predictor::fusion::Altitude {
            t_ms: t0 + 120_000,
            fused_msl_m: Some(2400.0),
            vu_mps: Some(90.0),
            gps_msl_m: Some(2403.0),
            gps_age_s: Some(0.2),
            baro_msl_m: Some(2397.0),
            baro_age_s: Some(0.1),
            bias_m: 4.0,
            mach: Some(0.28),
            baro_rejected: None,
            disagree: false,
            gps_altitude_dropout: false,
        };
        let (e, n) = flight_predictor::flight::wind_vector(9.0, 285.0);
        let flight = src::resolve(&src::SourceInputs {
            site,
            now_ms: t0 + 120_000,
            enabled: src::Enabled {
                system: true,
                weather_provider: true,
                manual: true,
            },
            forecast: Some(base.weather.clone()),
            forecast_label: "forecast (Open-Meteo)".into(),
            observation: None,
            observation_label: String::new(),
            manual: None,
            ground_baro: None,
            ground_baro_max_age_s: 120.0,
            rocket_pressure: None,
            flight_winds: vec![flight_predictor::winds::WindLayer {
                h_agl_m: 1425.0,
                e_mps: e,
                n_mps: n,
                weight: 2.0,
                samples: 4,
                newest_ms: t0 + 119_000,
            }],
            system_note: Some(crate::sim_weather::NO_BARO_CHANNEL.into()),
            provider_note: None,
        });
        let barometer = json!({"used": false, "label": src::ROCKET_BARO_LABEL, "reason": flight_predictor::fusion::BaroReject::Burn.text()});
        let boost = flight_predictor::boost::BoostStatus {
            liftoff_ms: Some(t0 + 100_150),
            liftoff_source: Some(flight_predictor::boost::LiftoffSource::Accelerometer),
            accel_samples: 2_400,
            accel_last_ms: Some(t0 + 119_990),
            axis: Some((2, 1.0)),
            thrust_factor: Some(1.024),
            thrust_updates: 61,
        };
        let inputs = json!({"sample": sample, "altitude": altitude, "rocket_barometer": barometer,
                "weather": flight.snapshot, "weather_detail": flight.detail, "state_sigma": sigma, "boost": boost, "burnout": burn::example_burnout()});
        json!({"stage": Stage::InFlight, "seq": 4, "created_ms": t0 + 120_000, "compute_us": 0, "from": sample, "prediction": prediction,
                "apogee": apogee, "moved": burn::example_moved(), "actual_apogee_m_agl": null, "altitude": altitude, "inputs": inputs, "predicted": true})
    });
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
    (
        view_of(
            &inner,
            FlightState::Landed,
            motor_prediction,
            "ft",
            t0 + 121_000,
        ),
        targets,
    )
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

pub(crate) fn spawn(state: Arc<AppState>) {
    // The weather provider's refresh runs on its own (sim_weather::provider).
    crate::sim_weather::provider::spawn(state.clone());
    let ground = state.clone();
    tokio::spawn(async move {
        let mut shutdown = ground.shutdown_subscribe();
        let mut interval = tokio::time::interval(GROUND_TICK);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let st = ground.clone();
                    let _ = tokio::task::spawn_blocking(move || ground_tick(&st)).await;
                }
                _ = shutdown.recv() => break,
            }
        }
    });
    // The measured thrust (load cell, derived): every second, off the runtime.
    let measured = state.clone();
    tokio::spawn(async move {
        let mut shutdown = measured.shutdown_subscribe();
        let mut interval = tokio::time::interval(MEASURED_TICK);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let _ = tokio::task::spawn_blocking(crate::motor_prediction::measured_tick).await;
                }
                _ = shutdown.recv() => break,
            }
        }
    });
    // The path: woken by every rocket fix, barometer and accelerometer
    // sample; a sample arriving during a computation (or the gap after it)
    // leaves one wake-up, so the next run uses the newest data (never a queue).
    tokio::spawn(async move {
        let mut shutdown = state.shutdown_subscribe();
        loop {
            tokio::select! {
                _ = wake().notified() => {
                    let started = tokio::time::Instant::now();
                    let st = state.clone();
                    let _ = tokio::task::spawn_blocking(move || path_tick(&st)).await;
                    tokio::time::sleep_until(started + MIN_UPDATE_GAP).await;
                }
                _ = shutdown.recv() => break,
            }
        }
    });
}
