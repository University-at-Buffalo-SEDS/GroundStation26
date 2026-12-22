//! The live FlightForge flight (docs/flightforge-worker.md, "Live flight"):
//! with the Simulator setting "Live FlightForge flight" on, FlightForge flies
//! the rocket again whenever what the station measures moves. One flight at a
//! time, always from the newest values: values that change while one flies
//! leave one more flight from the values at its end, never a queue.
//!
//! - **On the pad** (Startup, Idle, the fill, Armed): the station's motor
//!   package burnt in flight for the measured fill, tank pressure and N2O
//!   temperature with the launch-site weather. Its burn at the pad's pressure
//!   becomes the live in-flight predictor's motor
//!   (`live_prediction::set_refined_motor`); when the values move past the
//!   last flight's, the motor goes back to the station's own until the next
//!   one ends. The predictor adds the thrust gained with altitude itself.
//! - **In flight and after landing**: flown again with the measured inputs
//!   beside the built-in predictor (`live_measured`).
//! - **Paused** during Launch (the launch exchange) and after an abort: no new
//!   flight starts and the worker gets no core, so the launch path has the
//!   computer to itself; a flight already running waits and goes on after.
//!
//! The worker runs at the lowest priority on one core (`limits`), so the
//! station's own work always comes first. Advisory only: it reads telemetry
//! and settings and changes only predictions.
use super::{flight_form, live_measured};
use crate::sim_progress::{self, List, ResultRef, Source, Step, TaskState};
use crate::state::AppState;
use crate::types::NetworkFlightState as N;
use flight_predictor::geo::round;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Progress ids of live flights start with this (`ff:fflive-<ms>`).
pub(crate) const ID_PREFIX: &str = "fflive-";
const TICK: Duration = Duration::from_secs(5);
const TASK_LIMIT: Duration = Duration::from_secs(10 * 60);
/// The values that start a new flight once they move this much.
const FILL_STEP_KG: f64 = 0.05;
const PSI_STEP: f64 = 10.0;
const TEMP_STEP_C: f64 = 0.5;
const WIND_STEP_M_S: f64 = 1.0;
/// Live flights kept for the view (newest first).
const KEEP: usize = 20;
/// Burn curve points kept.
const POINTS: usize = 300;

/// The measured values a live flight flies.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Inputs {
    pub motor: String,
    pub fill_kg: f64,
    pub tank_psig: f64,
    pub tank_c: f64,
    pub sources: Value,
    pub weather: String,
    pub wind_m_s: Option<f64>,
}

impl Inputs {
    /// Whether `other` moved far enough from these for a new flight.
    pub(crate) fn moved(&self, other: &Inputs) -> bool {
        let wind = match (self.wind_m_s, other.wind_m_s) {
            (Some(a), Some(b)) => (a - b).abs() >= WIND_STEP_M_S,
            (a, b) => a.is_some() != b.is_some(),
        };
        self.motor != other.motor
            || self.weather != other.weather
            || (self.fill_kg - other.fill_kg).abs() >= FILL_STEP_KG
            || (self.tank_psig - other.tank_psig).abs() >= PSI_STEP
            || (self.tank_c - other.tank_c).abs() >= TEMP_STEP_C
            || wind
    }

    fn package_inputs(&self) -> Value {
        json!({"oxidizer_mass_kg": round(self.fill_kg, 3), "nitrogen_to_psig": round(self.tank_psig, 1),
            "tank_temperature_c": round(self.tank_c, 2)})
    }
}

/// What one live flight flies: the pad's measured fill, or the measured flight.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Job {
    Pad(Inputs),
    Measured(live_measured::Key),
}

impl Job {
    pub(crate) fn moved(&self, other: &Job) -> bool {
        match (self, other) {
            (Job::Pad(a), Job::Pad(b)) => a.moved(b),
            (Job::Measured(a), Job::Measured(b)) => a.moved(b),
            _ => true,
        }
    }
}

#[derive(Default)]
struct Inner {
    /// The inputs of the flight running now.
    running: Option<Job>,
    /// The inputs of the newest finished flight, and its record.
    done: Option<Job>,
    flights: VecDeque<Value>,
    /// Why there is no live flight now (plain words), when there is none.
    idle_reason: Option<String>,
    /// The newest values seen (what a new flight would fly).
    seen: Option<Job>,
}

fn rt() -> &'static Mutex<Inner> {
    static RT: OnceLock<Mutex<Inner>> = OnceLock::new();
    RT.get_or_init(|| Mutex::new(Inner::default()))
}

/// Whether the station is on the pad for a live flight: Startup, Idle, the
/// fill or Armed (the fill as measured; nothing new starts during Launch).
pub(crate) fn on_pad(n: N) -> bool {
    matches!(n, N::Startup | N::Idle | N::Fill | N::Armed)
}

/// Whether live flights run in this phase: every phase but Launch (the
/// launch exchange) and Aborted.
pub(crate) fn runs_in(n: N) -> bool {
    !matches!(n, N::Launch | N::Aborted)
}

/// Why a live flight is paused in a phase it does not run in.
fn paused_reason(n: N) -> String {
    match n {
        N::Launch => {
            "Paused during the launch exchange: the launch path has the computer to itself.".into()
        }
        _ => "Paused after an abort.".into(),
    }
}

/// The measured values now, or why there are none.
pub(crate) fn inputs_now(state: &AppState) -> Result<Inputs, String> {
    let setup = crate::motor_provider::current_setup();
    if setup.provider != crate::motor_provider::FLIGHTFORGE {
        return Err("The station's motor provider is not FlightForge.".into());
    }
    let motor = setup
        .motor
        .map(|m| m.name)
        .filter(|m| !m.is_empty())
        .ok_or("No FlightForge motor is chosen.")?;
    let b =
        crate::motor_prediction::current_basis().ok_or("The motor prediction has no basis yet.")?;
    if !b.fill_source.starts_with("loaded fill") || !b.fill_kg.is_finite() {
        return Err("No fill is loaded: the live flight flies the measured fill.".into());
    }
    let weather = flight_form::default_weather(state).to_owned();
    let wind_m_s = flight_form::weather_of(state, &weather, 0)
        .ok()
        .and_then(|(c, _, _)| c?.wind_m_s.map(|v| v.value));
    Ok(Inputs {
        motor,
        fill_kg: b.fill_kg,
        tank_psig: b.supercharge_psi,
        tank_c: b.tank_temp_c,
        sources: json!({"fill": b.fill_source, "tank_pressure": b.supercharge_source, "tank_temperature": b.tank_temp_source}),
        weather,
        wind_m_s,
    })
}

/// What the person sees: on or off, why idle, the newest flights.
pub(crate) fn view(state: &AppState) -> Value {
    let enabled = crate::sim_weather::live_flightforge(state);
    let inner = rt().lock().unwrap();
    json!({
        "enabled": enabled, "setting": crate::sim_weather::LIVE_FLIGHTFORGE,
        "state": if !enabled { "off" } else if inner.running.is_some() { "running" } else if inner.idle_reason.is_some() { "idle" } else { "ready" },
        "reason": if enabled { inner.idle_reason.clone() } else { Some("Turn on \"Live FlightForge flight\" in the Simulator settings.".into()) },
        "pending": match (&inner.seen, &inner.done) { (Some(s), Some(d)) => s.moved(d), (Some(_), None) => true, _ => false },
        "latest": inner.flights.front(), "flights": inner.flights.iter().skip(1).take(KEEP - 1).collect::<Vec<_>>(),
        "mode": match state.local_flight_state_snapshot().network() { n if on_pad(n) => "pad", N::InFlight => "in_flight", N::Landed => "landed", _ => "paused" },
        "limits": {"cores": 1, "nice": super::limits::NICE, "cpu": super::limits::worker_cpu()},
        "label": "SIMULATION", "advisory": true,
    })
}

/// The live flight's burn at the pad's pressure as a motor for the
/// predictor: (time, thrust) from ignition, with the station motor's
/// propellant and nozzle exit; None without two points.
pub(crate) fn burn_motor(
    result: &Value,
    like: Option<&flight_predictor::flight::Motor>,
) -> Option<flight_predictor::flight::Motor> {
    let c = &result["curves"];
    let t: Vec<f64> = c["time_s"]
        .as_array()?
        .iter()
        .map(|v| v.as_f64().unwrap_or(f64::NAN))
        .collect();
    let f: Vec<f64> = c["pad_thrust_n"]
        .as_array()?
        .iter()
        .map(|v| v.as_f64().unwrap_or(f64::NAN))
        .collect();
    let pairs: Vec<(f64, f64)> = t
        .into_iter()
        .zip(f)
        .filter(|(t, f)| t.is_finite() && f.is_finite() && *f >= 0.0)
        .collect();
    if pairs.len() < 2 || pairs.windows(2).any(|w| w[1].0 <= w[0].0) {
        return None;
    }
    let (prop, exit) = like.map_or((0.0, 0.0), |m| (m.prop_kg, m.exit_d));
    let m = flight_predictor::flight::Motor::new(
        pairs.iter().map(|p| p.0).collect(),
        pairs.iter().map(|p| p.1).collect(),
        prop,
        exit,
        0.0,
        0.0,
    );
    (m.impulse > 0.0).then_some(m)
}

/// One look: start a flight when the values moved and none runs.
pub(crate) fn tick(state: &Arc<AppState>) {
    let n = state.local_flight_state_snapshot().network();
    let enabled = crate::sim_weather::live_flightforge(state);
    let idle = |why: Option<String>| rt().lock().unwrap().idle_reason = why;
    if !enabled {
        return idle(None);
    }
    if !runs_in(n) {
        return idle(Some(paused_reason(n)));
    }
    let (job, measured) = if on_pad(n) {
        match inputs_now(state) {
            Ok(i) => (Job::Pad(i), None),
            Err(why) => return idle(Some(why)),
        }
    } else {
        match crate::live_prediction::measured() {
            Some(m) => (Job::Measured(live_measured::Key::of(&m)), Some(m)),
            None => return idle(Some("The in-flight predictor has no flight yet.".into())),
        }
    };
    let start = {
        let mut inner = rt().lock().unwrap();
        inner.seen = Some(job.clone());
        inner.idle_reason = None;
        let fresh = inner.done.as_ref().is_none_or(|d| d.moved(&job));
        if fresh && matches!(inner.done, Some(Job::Pad(_))) && on_pad(n) && n != N::Armed {
            // The last flight no longer fits the values: the station's own motor until the next one.
            crate::live_prediction::clear_refined_motor(super::LIVE_LABEL_PREFIX);
        }
        let start = inner.running.is_none() && fresh;
        if start {
            inner.running = Some(job.clone());
        }
        start
    };
    if !start {
        return;
    }
    let st = state.clone();
    std::thread::Builder::new()
        .name("flightforge-live".into())
        .spawn(move || {
            let doc = match (&job, measured) {
                (Job::Pad(i), _) => fly(&st, i),
                (Job::Measured(k), Some(m)) => fly_measured(&st, k, &m),
                _ => None,
            };
            let mut inner = rt().lock().unwrap();
            inner.running = None;
            // Finished, failed or no worker: the next flight waits for the values to move.
            inner.done = Some(job);
            if let Some(doc) = doc {
                inner.flights.push_front(doc);
                inner.flights.truncate(KEEP);
            }
        })
        .expect("spawn the live flight");
}

fn label(i: &Inputs) -> String {
    format!(
        "{}: {:.2} kg, {:.0} psig, {:.1} °C",
        super::LIVE_LABEL_PREFIX,
        i.fill_kg,
        i.tank_psig,
        i.tank_c
    )
}

/// Flies one live flight (blocking); the record, or None without a worker.
fn fly(state: &Arc<AppState>, i: &Inputs) -> Option<Value> {
    let worker = match super::for_feature("coupled_flight") {
        Ok(w) => w,
        Err(why) => {
            rt().lock().unwrap().idle_reason = Some(why);
            return None;
        }
    };
    let now = super::refine::now_ms();
    let id = format!("{ID_PREFIX}{now}");
    let progress = super::progress_id(&id);
    let name = label(i);
    sim_progress::start(
        &progress,
        Source::Flightforge,
        "live_flight",
        &name,
        None,
        None,
    );
    sim_progress::progress(&progress, Step::stage("Burning the motor in flight", 0.1));
    let mut doc = json!({"format": "gs26.flightforge_live_flight", "id": id, "label": name, "advisory": true, "mode": "pad",
        "created_ms": now, "inputs": {"motor": i.motor, "fill_kg": i.fill_kg, "tank_psig": i.tank_psig, "tank_c": i.tank_c,
            "sources": i.sources, "weather": i.weather},
        "state": "running", "error": null, "ended_ms": null, "result": null, "used_for_burn": false});
    let checked = flight_form::craft_of(state).and_then(|craft| {
        let req = flight_form::Request {
            weather: Some(i.weather.clone()),
            ..Default::default()
        };
        flight_form::check(
            state,
            &req,
            Ok(()),
            craft,
            Err(String::new()),
            Err(String::new()),
            now,
        )
    });
    let checked = match checked {
        Ok(c) => c,
        Err(why) => {
            doc["state"] = json!("failed");
            doc["error"] = json!(why);
            sim_progress::end(&progress, TaskState::Failed, Some(why), None);
            return Some(doc);
        }
    };
    doc["inputs"]["weather_label"] = json!(checked.weather_label);
    let task = super::task_id("live");
    let basis = super::coupled::Basis::Coupled {
        motor: i.motor.clone(),
        inputs: i.package_inputs(),
    };
    let mut params = super::coupled::submit_params(
        &task,
        &basis,
        None,
        &checked.vehicle,
        &checked.rail,
        &name,
        None,
    );
    super::coupled::with_checked(&mut params, &checked);
    let events = worker.conn.watch(&task);
    super::track(state, &task, &progress);
    let out = match worker
        .conn
        .call("flight.submit", params, Duration::from_secs(30))
    {
        Ok(_) => {
            let _ = worker
                .conn
                .call("task.watch", json!({"task": task}), Duration::from_secs(30));
            super::wait_task(&worker, &task, &events, TASK_LIMIT).map_err(|(s, p)| (s, p.text))
        }
        Err(p) => Err((TaskState::Failed, p.text)),
    };
    worker.conn.unwatch(&task);
    super::untrack(&task);
    doc["ended_ms"] = json!(super::refine::now_ms());
    match out {
        Ok(result) => {
            let mut summary = super::coupled::summary(&result, &basis);
            if let Some(o) = summary.as_object_mut() {
                o.remove("track");
            }
            summary["burn"] = json!({"time_s": thin(&result["curves"]["time_s"]), "pad_thrust_n": thin(&result["curves"]["pad_thrust_n"]),
                "flight_thrust_n": thin(&result["curves"]["flight_thrust_n"])});
            let like = crate::motor_prediction::thrust_upload_basis().map(|(m, _)| m);
            if let Some(m) = burn_motor(&result, like.as_ref()) {
                // Still on the pad and the values still fit: the in-flight burn flies FlightForge's.
                let fits = rt()
                    .lock()
                    .unwrap()
                    .seen
                    .as_ref()
                    .is_none_or(|s| !s.moved(&Job::Pad(i.clone())));
                if fits && on_pad(state.local_flight_state_snapshot().network()) {
                    crate::live_prediction::set_refined_motor(m, &name);
                    doc["used_for_burn"] = json!(true);
                }
            }
            doc["result"] = summary;
            doc["state"] = json!("finished");
            sim_progress::end(
                &progress,
                TaskState::Finished,
                None,
                Some(ResultRef {
                    kind: "ff_live_flight",
                    id: id.clone(),
                }),
            );
        }
        Err((s, why)) => {
            doc["state"] = json!(if s == TaskState::Cancelled {
                "cancelled"
            } else {
                "failed"
            });
            doc["error"] = json!(why);
            sim_progress::end(&progress, s, Some(why), None);
        }
    }
    sim_progress::bump(List::Runs);
    Some(doc)
}

/// Flies the flight again with the measured inputs (blocking); the record, or
/// None without a worker.
fn fly_measured(
    state: &Arc<AppState>,
    key: &live_measured::Key,
    m: &crate::live_prediction::Measured,
) -> Option<Value> {
    let worker = match super::for_feature("progress") {
        Ok(w) => w,
        Err(why) => {
            rt().lock().unwrap().idle_reason = Some(why);
            return None;
        }
    };
    let now = super::refine::now_ms();
    let id = format!("{ID_PREFIX}{now}");
    let progress = super::progress_id(&id);
    let name = format!(
        "{} (measured): thrust ×{:.3}{}, {} wind layers",
        super::LIVE_LABEL_PREFIX,
        key.factor,
        key.burnout_s
            .map(|b| format!(", burnout {b:.2} s"))
            .unwrap_or_default(),
        key.winds.len()
    );
    sim_progress::start(
        &progress,
        Source::Flightforge,
        "live_flight",
        &name,
        None,
        None,
    );
    sim_progress::progress(
        &progress,
        Step::stage("Flying with the measured inputs", 0.1),
    );
    let mut doc = json!({"format": "gs26.flightforge_live_flight", "id": id, "label": name, "advisory": true, "mode": "measured",
        "created_ms": now, "inputs": {"motor_label": key.motor_label, "thrust_factor": key.factor, "burnout_s": key.burnout_s,
            "wind_layers": key.winds.len(), "weather_rev": key.weather_rev},
        "state": "running", "error": null, "ended_ms": null, "result": null, "comparison": null, "used_for_burn": false});
    let fail = |doc: &mut Value, why: String| {
        doc["state"] = json!("failed");
        doc["error"] = json!(why.clone());
        sim_progress::end(&progress, TaskState::Failed, Some(why), None);
    };
    let checked = flight_form::craft_of(state).and_then(|craft| {
        let req = flight_form::Request {
            weather: Some(flight_form::default_weather(state).to_owned()),
            ..Default::default()
        };
        flight_form::check(
            state,
            &req,
            Err(String::new()),
            craft,
            Err(String::new()),
            Err(String::new()),
            now,
        )
    });
    let (checked, csv) = match (checked, live_measured::motor_csv(m)) {
        (Ok(c), Some(csv)) => (c, csv),
        (Err(why), _) => {
            fail(&mut doc, why);
            return Some(doc);
        }
        (_, None) => {
            fail(
                &mut doc,
                "The in-flight predictor's motor has no thrust.".into(),
            );
            return Some(doc);
        }
    };
    let blob = match super::put_blob(&worker, &format!("{id}-motor"), csv.as_bytes()) {
        Ok(b) => b,
        Err(p) => {
            fail(&mut doc, p.text);
            return Some(doc);
        }
    };
    let task = super::task_id("live");
    let basis = super::coupled::Basis::PadCurve {
        reason: "The in-flight predictor's motor, scaled to the measured thrust and cut at the measured burnout.".into(),
    };
    let mut params = super::coupled::submit_params(
        &task,
        &basis,
        Some(&blob),
        &checked.vehicle,
        &checked.rail,
        &name,
        None,
    );
    super::coupled::with_checked(&mut params, &checked);
    params["wind_profile"] = json!(live_measured::wind_profile(key, &checked.wind_profile));
    let events = worker.conn.watch(&task);
    super::track(state, &task, &progress);
    let out = match worker
        .conn
        .call("flight.submit", params, Duration::from_secs(30))
    {
        Ok(_) => {
            let _ = worker
                .conn
                .call("task.watch", json!({"task": task}), Duration::from_secs(30));
            super::wait_task(&worker, &task, &events, TASK_LIMIT).map_err(|(s, p)| (s, p.text))
        }
        Err(p) => Err((TaskState::Failed, p.text)),
    };
    worker.conn.unwatch(&task);
    super::untrack(&task);
    doc["ended_ms"] = json!(super::refine::now_ms());
    match out {
        Ok(result) => {
            let mut summary = super::coupled::summary(&result, &basis);
            if let Some(o) = summary.as_object_mut() {
                o.remove("track");
                o.remove("curves");
            }
            doc["comparison"] = live_measured::comparison(&summary, m);
            doc["result"] = summary;
            doc["state"] = json!("finished");
            sim_progress::end(
                &progress,
                TaskState::Finished,
                None,
                Some(ResultRef {
                    kind: "ff_live_flight",
                    id: id.clone(),
                }),
            );
        }
        Err((s, why)) => {
            doc["state"] = json!(if s == TaskState::Cancelled {
                "cancelled"
            } else {
                "failed"
            });
            doc["error"] = json!(why);
            sim_progress::end(&progress, s, Some(why), None);
        }
    }
    sim_progress::bump(List::Runs);
    Some(doc)
}

/// The newest finished measured flight's landing (for the landing trace).
pub(crate) fn latest_measured_landing() -> Option<(i64, f64, f64)> {
    let inner = rt().lock().unwrap();
    inner
        .flights
        .iter()
        .find(|f| f["mode"] == "measured" && f["state"] == "finished")
        .and_then(|f| {
            let l = &f["result"]["landing"];
            Some((
                f["ended_ms"].as_i64()?,
                l["lat_deg"].as_f64()?,
                l["lon_deg"].as_f64()?,
            ))
        })
}

fn thin(v: &Value) -> Value {
    let Some(a) = v.as_array() else {
        return Value::Null;
    };
    let step = a.len().div_ceil(POINTS).max(1);
    Value::Array(a.iter().step_by(step).cloned().collect())
}

/// Looks every few seconds (its own thread: FlightForge never holds up the station).
pub(crate) fn spawn(state: Arc<AppState>) {
    std::thread::Builder::new()
        .name("flightforge-live-tick".into())
        .spawn(move || {
            loop {
                tick(&state);
                crate::live_prediction::recovery::sample(
                    state.local_flight_state_snapshot().network(),
                );
                std::thread::sleep(TICK);
            }
        })
        .expect("spawn the live flight tick");
}

/// The contract fixture's block: on, one finished flight used for the burn
/// (invented values; the motor name is made up).
#[cfg(test)]
pub(crate) fn contract_example(t0: i64) -> Value {
    let flight = json!({"format": "gs26.flightforge_live_flight", "mode": "pad", "id": format!("{ID_PREFIX}{}", t0 - 60_000),
        "label": format!("{}: 7.50 kg, 700 psig, 15.0 °C", super::LIVE_LABEL_PREFIX), "advisory": true,
        "created_ms": t0 - 60_000, "ended_ms": t0 - 52_000, "state": "finished", "error": null, "used_for_burn": true,
        "inputs": {"motor": "example-motor", "fill_kg": 7.5, "tank_psig": 700.0, "tank_c": 15.0, "weather": "station",
            "weather_label": "Station weather (example)",
            "sources": {"fill": "loaded fill (the station's calibrated fill mass)", "tank_pressure": "tank pressure telemetry (OX_TANK_PRESSURE)",
                "tank_temperature": "apogee planner setting (tank temperature)"}},
        "result": {"apogee_m": 3050.0, "max_speed_m_s": 280.0, "landing": {"lat_deg": 31.004, "lon_deg": -101.997, "distance_m": 520.0, "bearing_deg": 40.0},
            "burn": {"time_s": [0.0, 1.0, 5.0, 6.0], "pad_thrust_n": [0.0, 2400.0, 1800.0, 0.0], "flight_thrust_n": [0.0, 2450.0, 1880.0, 0.0]}}});
    json!({"enabled": true, "setting": crate::sim_weather::LIVE_FLIGHTFORGE, "state": "ready", "reason": null, "pending": false,
        "latest": flight, "flights": [], "mode": "pad", "limits": {"cores": 1, "nice": super::limits::NICE, "cpu": 3},
        "label": "SIMULATION", "advisory": true})
}

/// Forgets every live flight (tests).
#[cfg(test)]
pub(crate) fn reset() {
    *rt().lock().unwrap() = Inner::default();
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
